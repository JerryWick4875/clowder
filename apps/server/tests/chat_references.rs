mod common;

use clowder_protocol::{
    ChatReference, FileSessionBinding, GitDiffScope, ReferenceKind, canonical_chat_references,
};
use common::*;
use futures_util::SinkExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

async fn pair_environment(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    device: &str,
    account: &str,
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
    let id = invitation["invitation"]["id"].as_str().unwrap().to_owned();
    let code = invitation["code"].as_str().unwrap().to_owned();
    let claimed = client
        .post(server.url("/api/daemon/pairing/claim"))
        .json(&json!({"invite": code, "device_name": device, "system_account": account}))
        .send()
        .await
        .unwrap();
    assert_eq!(claimed.status(), 200);
    let claim_credential = claimed.json::<Value>().await.unwrap()["claim_credential"]
        .as_str()
        .unwrap()
        .to_owned();
    let approved = client
        .post(server.url(&format!("/api/pairing/{id}/approve")))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(approved.status(), 200);
    let completed = client
        .post(server.url("/api/daemon/pairing/complete"))
        .json(&json!({"claim_credential": claim_credential}))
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

async fn create_token(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    name: &str,
    scopes: Value,
) -> String {
    let response = client
        .post(server.url("/api/tokens"))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .json(&json!({"name": name, "scopes": scopes}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    response.json::<Value>().await.unwrap()["secret"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn connect_daemon(
    server: &TestServer,
    ca_der: &rustls::pki_types::CertificateDer<'static>,
    credential: &str,
    capabilities: Option<&str>,
) -> (WsStream, u64) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("wss://{}/api/daemon/ws", server.addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {credential}").parse().unwrap(),
    );
    if let Some(capabilities) = capabilities {
        request.headers_mut().insert(
            "X-Clowder-Daemon-Capabilities",
            capabilities.parse().unwrap(),
        );
    }
    let connector = tokio_tungstenite::Connector::Rustls(rustls_client_config(ca_der));
    let (mut stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await
            .unwrap();
    let ready = timeout(Duration::from_secs(3), ws_receive_json(&mut stream))
        .await
        .expect("daemon_ready timeout");
    assert_eq!(ready["type"], json!("daemon_ready"));
    assert!(ready.get("supports_chat_references").is_none());
    let generation = ready["connection_generation"].as_u64().unwrap();
    (stream, generation)
}

async fn next_daemon_type(daemon: &mut WsStream, kind: &str) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), ws_receive_json(daemon))
            .await
            .expect("daemon frame timeout");
        if value["type"] == json!(kind) {
            return value;
        }
    }
}

async fn expect_no_daemon_frame(daemon: &mut WsStream) {
    loop {
        match timeout(Duration::from_millis(180), ws_receive_json(daemon)).await {
            Err(_) => return,
            Ok(value)
                if matches!(
                    value["type"].as_str(),
                    Some("ping")
                        | Some("pong")
                        | Some("chat_sync_request")
                        | Some("chat_sync_batch")
                        | Some("chat_sync_done")
                ) =>
            {
                continue;
            }
            Ok(value) => panic!("unexpected daemon frame: {value}"),
        }
    }
}

async fn send_daemon(daemon: &mut WsStream, value: Value) {
    daemon
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

fn seed_session(db: &Path, session_id: &str, environment_id: &str, instance_id: &str, root: &str) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO chat_sessions
            (id, account_id, environment_id, instance_id, directory, canonical_directory,
             provider_id, model_id, variant, created_at, updated_at)
         VALUES (?1, 1, ?2, ?3, ?4, ?4, 'litellm', 'glm--glm-5.4', 'default', 1, 1)",
        rusqlite::params![session_id, environment_id, instance_id, root],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO chat_requests
            (request_id, session_id, account_id, environment_id, instance_id, directory,
             canonical_directory, provider_id, model_id, variant, text, references_json,
             state, attempt_id, created_at, updated_at)
         VALUES (?1, ?2, 1, ?3, ?4, ?5, ?5, 'litellm', 'glm--glm-5.4', 'default',
                 'seed', '[]', 'accepted', 'att_seed', 1, 1)",
        rusqlite::params![
            format!("req_seed_{session_id}"),
            session_id,
            environment_id,
            instance_id,
            root
        ],
    )
    .unwrap();
}

fn seed_ghost_session(
    db: &Path,
    session_id: &str,
    environment_id: &str,
    instance_id: &str,
    root: &str,
) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO chat_sessions
            (id, account_id, environment_id, instance_id, directory, canonical_directory,
             provider_id, model_id, variant, created_at, updated_at)
         VALUES (?1, 1, ?2, ?3, ?4, ?4, 'litellm', 'glm--glm-5.4', 'default', 1, 1)",
        rusqlite::params![session_id, environment_id, instance_id, root],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO chat_requests
            (request_id, session_id, account_id, environment_id, instance_id, directory,
             canonical_directory, provider_id, model_id, variant, text, references_json,
             state, error, attempt_id, created_at, updated_at)
         VALUES (?1, ?2, 1, ?3, ?4, ?5, ?5, 'litellm', 'glm--glm-5.4', 'default',
                 'seed fail', '[]', 'failed', 'invalid_directory', 'att_seed', 1, 1)",
        rusqlite::params![
            format!("req_seed_{session_id}"),
            session_id,
            environment_id,
            instance_id,
            root
        ],
    )
    .unwrap();
}

async fn answer_bot_probe(daemon: &mut WsStream, target_request: &Value, root: &str) {
    send_daemon(
        daemon,
        json!({
            "type": "target_response",
            "request_id": target_request["request_id"],
            "environment_id": target_request["environment_id"],
            "action": "check_directory",
            "ok": true,
            "instance_id": "opencode-work",
            "directory": root,
            "canonical_directory": root,
            "models": [{
                "provider_id": "litellm",
                "id": "glm--glm-5.4",
                "name": "GLM",
                "variants": ["default"],
                "tools": true
            }],
            "interactions": [],
            "supports_bot_prompt":true,
            "supports_interrupt": false
        }),
    )
    .await;
}

fn seed_bot_session(
    db: &Path,
    bot_id: &str,
    session_id: &str,
    environment_id: &str,
    instance_id: &str,
    root: &str,
    generation: u64,
) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO bots
            (id, account_id, name, environment_id, instance_id, directory, canonical_directory,
             connection_generation, provider_id, model_id, variant, prompt,
             status, version, deleted_at, created_at, updated_at)
         VALUES (?1, 1, 'refs-bot', ?2, ?3, ?4, ?4, ?5, 'litellm', 'glm--glm-5.4', 'default',
                 'stable prompt', 'enabled', 1, NULL, 1, 1)",
        rusqlite::params![bot_id, environment_id, instance_id, root, generation as i64],
    )
    .unwrap();
    let snapshot = json!({
        "bot_id": bot_id,
        "version": 1,
        "environment_id": environment_id,
        "instance_id": instance_id,
        "directory": root,
        "canonical_directory": root,
        "connection_generation": generation,
        "provider_id": "litellm",
        "model_id": "glm--glm-5.4",
        "variant": "default",
        "prompt": "stable prompt"
    })
    .to_string();
    conn.execute(
        "INSERT INTO chat_sessions
            (id, account_id, environment_id, instance_id, directory, canonical_directory,
             provider_id, model_id, variant, created_at, updated_at, bot_id, bot_snapshot)
         VALUES (?1, 1, ?2, ?3, ?4, ?4, 'litellm', 'glm--glm-5.4', 'default', 1, 1, ?5, ?6)",
        rusqlite::params![
            session_id,
            environment_id,
            instance_id,
            root,
            bot_id,
            snapshot
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO chat_requests
            (request_id, session_id, account_id, environment_id, instance_id, directory,
             canonical_directory, provider_id, model_id, variant, text, references_json,
             state, attempt_id, created_at, updated_at)
         VALUES (?1, ?2, 1, ?3, ?4, ?5, ?5, 'litellm', 'glm--glm-5.4', 'default',
                 'seed', '[]', 'accepted', 'att_seed', 1, 1)",
        rusqlite::params![
            format!("req_seed_{session_id}"),
            session_id,
            environment_id,
            instance_id,
            root
        ],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn seed_request_with_references(
    db: &Path,
    request_id: &str,
    session_id: &str,
    environment_id: &str,
    instance_id: &str,
    root: &str,
    state: &str,
    text: &str,
    references_json: &str,
) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO chat_requests
            (request_id, session_id, account_id, environment_id, instance_id, directory,
             canonical_directory, provider_id, model_id, variant, text, references_json,
             state, error, attempt_id, created_at, updated_at)
         VALUES (?1, ?2, 1, ?3, ?4, ?5, ?5, 'litellm', 'glm--glm-5.4', 'default',
                 ?6, ?7, ?8, 'request_timeout', 'att_seed_uncertain', 1, 1)",
        rusqlite::params![
            request_id,
            session_id,
            environment_id,
            instance_id,
            root,
            text,
            references_json,
            state
        ],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn file_reference(
    path: &str,
    digest: &str,
    session_id: &str,
    environment_id: &str,
    instance_id: &str,
    system_account: &str,
    root: &str,
    generation: u64,
) -> ChatReference {
    ChatReference {
        kind: ReferenceKind::File,
        path: path.into(),
        digest: digest.into(),
        binding: FileSessionBinding {
            account: "alice".into(),
            session_id: session_id.into(),
            environment_id: environment_id.into(),
            instance_id: instance_id.into(),
            system_account: system_account.into(),
            connection_generation: generation,
            root: root.into(),
        },
        diff_scope: None,
        baseline: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn diff_reference(
    path: &str,
    scope: GitDiffScope,
    digest: &str,
    session_id: &str,
    environment_id: &str,
    instance_id: &str,
    system_account: &str,
    root: &str,
    generation: u64,
) -> ChatReference {
    ChatReference {
        kind: ReferenceKind::Diff,
        path: path.into(),
        digest: digest.into(),
        binding: FileSessionBinding {
            account: "alice".into(),
            session_id: session_id.into(),
            environment_id: environment_id.into(),
            instance_id: instance_id.into(),
            system_account: system_account.into(),
            connection_generation: generation,
            root: root.into(),
        },
        diff_scope: Some(scope),
        baseline: Some(scope.baseline_str().into()),
    }
}

fn http_reference(reference: &ChatReference) -> Value {
    serde_json::to_value(reference).unwrap()
}

async fn post_sessions_cookie(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    body: Value,
) -> reqwest::Response {
    client
        .post(server.url("/api/sessions"))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .json(&body)
        .send()
        .await
        .unwrap()
}

fn spawn_post_sessions_cookie(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    body: Value,
) -> tokio::task::JoinHandle<reqwest::Response> {
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let client = client.clone();
    let cookie = cookie.to_owned();
    let csrf = csrf.to_owned();
    tokio::spawn(async move {
        client
            .post(url)
            .header("Cookie", cookie)
            .header("X-CSRF-Token", csrf)
            .header("Origin", origin)
            .json(&body)
            .send()
            .await
            .unwrap()
    })
}

fn spawn_post_bearer(
    server: &TestServer,
    client: &reqwest::Client,
    token: &str,
    body: Value,
    idempotency_key: Option<&str>,
) -> tokio::task::JoinHandle<reqwest::Response> {
    let url = server.url("/api/sessions");
    let client = client.clone();
    let token = token.to_owned();
    let key = idempotency_key.map(str::to_owned);
    tokio::spawn(async move {
        let mut request = client.post(url).bearer_auth(token).json(&body);
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        request.send().await.unwrap()
    })
}

async fn post_bearer(
    server: &TestServer,
    client: &reqwest::Client,
    token: &str,
    body: Value,
) -> reqwest::Response {
    client
        .post(server.url("/api/sessions"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

fn file_response_ok(request: &Value, content: &str) -> Value {
    json!({
        "type": "file_response",
        "request_id": request["request_id"],
        "session_id": request["session_id"],
        "environment_id": request["environment_id"],
        "instance_id": request["instance_id"],
        "connection_generation": request["expected_generation"],
        "root": request["root"],
        "action": "read",
        "path": request["path"],
        "ok": true,
        "complete": true,
        "truncated": false,
        "content_kind": "text",
        "nodes": [],
        "content": content,
        "size_bytes": content.len(),
        "digest": sha256_hex(content.as_bytes())
    })
}

fn file_response_error(request: &Value, error: &str) -> Value {
    json!({
        "type": "file_response",
        "request_id": request["request_id"],
        "session_id": request["session_id"],
        "environment_id": request["environment_id"],
        "instance_id": request["instance_id"],
        "connection_generation": request["expected_generation"],
        "root": request["root"],
        "action": "read",
        "path": request["path"],
        "ok": false,
        "complete": false,
        "truncated": false,
        "nodes": [],
        "error": error
    })
}

fn git_diff_response(request: &Value, content: &str, digest: Option<&str>) -> Value {
    let scope = request["scope"].as_str().unwrap_or("unstaged");
    let baseline = if scope == "staged" {
        "head_to_index"
    } else {
        "index_to_worktree"
    };
    json!({
        "type": "git_response",
        "request_id": request["request_id"],
        "session_id": request["session_id"],
        "environment_id": request["environment_id"],
        "instance_id": request["instance_id"],
        "connection_generation": request["expected_generation"],
        "root": request["root"],
        "action": "git_diff",
        "path": request["path"],
        "scope": request["scope"],
        "ok": true,
        "complete": true,
        "truncated": false,
        "content_kind": "diff",
        "repo": {
            "is_worktree": false,
            "branch": "main",
            "head_oid": "0000000000000000000000000000000000000000",
            "unborn": false,
            "clean": false
        },
        "baseline": baseline,
        "status_entries": [],
        "content": content,
        "size_bytes": content.len(),
        "digest": digest.unwrap_or(&sha256_hex(content.as_bytes())),
        "binary": false,
        "submodule": false,
        "renamed": false
    })
}

async fn ack_submit(daemon: &mut WsStream, submit: &Value, ok: bool, error: Option<&str>) {
    let mut ack = json!({
        "type": "chat_ack",
        "request_id": submit["request_id"],
        "environment_id": submit["environment_id"],
        "session_id": submit["session_id"],
        "ok": ok
    });
    if let Some(error) = error {
        ack["error"] = json!(error);
    }
    send_daemon(daemon, ack).await;
}

fn chat_body_file_continuation(
    request_id: &str,
    session_id: &str,
    generation: u64,
    text: &str,
    references: &[ChatReference],
) -> Value {
    json!({
        "request_id": request_id,
        "session_id": session_id,
        "connection_generation": generation,
        "text": text,
        "references": references.iter().map(http_reference).collect::<Vec<_>>()
    })
}

#[tokio::test]
async fn chat_reference_capability_header_gates_old_new_daemon_ready_and_replacement() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_environment(&server, &client, &cookie, &csrf, "refs-device", "alice_os").await;
    let root = "/tmp/clowder-refs-work";
    let session_id = "ses_ref_capability_01";
    seed_session(&fixture.db, session_id, &env_id, "opencode-work", root);
    let content = "hello complete reference\n";
    let digest = sha256_hex(content.as_bytes());

    // Offline environment cannot send references even before any Daemon connects.
    let offline_ref = file_reference(
        "note.txt",
        &digest,
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        1,
    );
    let offline = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        chat_body_file_continuation(
            "req_ref_offline_00001",
            session_id,
            1,
            "offline refs",
            &[offline_ref],
        ),
    )
    .await;
    assert_eq!(offline.status(), 409);
    assert_eq!(
        offline.json::<Value>().await.unwrap(),
        json!({"error": "environment_offline", "state": "failed"})
    );

    // Old Daemon: no capability header. DaemonReady fields cannot enable it.
    let (mut old_daemon, old_generation) =
        connect_daemon(&server, &fixture.ca.ca_der, &credential, None).await;
    let reference = file_reference(
        "note.txt",
        &digest,
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        old_generation,
    );
    let response = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        chat_body_file_continuation(
            "req_ref_old_000000001",
            session_id,
            old_generation,
            "with old daemon",
            &[reference],
        ),
    )
    .await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": "tool_unavailable", "state": "failed"})
    );
    expect_no_daemon_frame(&mut old_daemon).await;

    // Unknown capability token alone never enables the feature.
    let (mut unknown_daemon, unknown_generation) = connect_daemon(
        &server,
        &fixture.ca.ca_der,
        &credential,
        Some("unknown_token"),
    )
    .await;
    let reference = file_reference(
        "note.txt",
        &digest,
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        unknown_generation,
    );
    let response = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        chat_body_file_continuation(
            "req_ref_unknown_000001",
            session_id,
            unknown_generation,
            "with unknown capability",
            &[reference],
        ),
    )
    .await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": "tool_unavailable", "state": "failed"})
    );
    expect_no_daemon_frame(&mut unknown_daemon).await;

    // New Daemon with allowlisted capability header enables references.
    let (mut new_daemon, new_generation) = connect_daemon(
        &server,
        &fixture.ca.ca_der,
        &credential,
        Some("chat_references,unknown_token"),
    )
    .await;
    assert_ne!(new_generation, unknown_generation);
    let reference = file_reference(
        "note.txt",
        &digest,
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        new_generation,
    );
    let request_id = "req_ref_new_000000001";
    let client_clone = client.clone();
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let cookie_clone = cookie.clone();
    let csrf_clone = csrf.clone();
    let body = chat_body_file_continuation(
        request_id,
        session_id,
        new_generation,
        "with new daemon",
        &[reference],
    );
    let pending = tokio::spawn(async move {
        client_clone
            .post(url)
            .header("Cookie", cookie_clone)
            .header("X-CSRF-Token", csrf_clone)
            .header("Origin", origin)
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    let file_request = next_daemon_type(&mut new_daemon, "file_request").await;
    assert_eq!(file_request["action"], json!("read"));
    assert_eq!(file_request["path"], json!("note.txt"));
    send_daemon(&mut new_daemon, file_response_ok(&file_request, content)).await;
    let submit = next_daemon_type(&mut new_daemon, "chat_submit").await;
    assert_eq!(submit["request_id"], json!(request_id));
    assert!(submit.get("delegation_generation").is_none());
    assert_eq!(submit["references"][0]["kind"], json!("file"));
    assert_eq!(submit["references"][0]["path"], json!("note.txt"));
    assert!(submit["references"][0]["diff_scope"].is_null());
    assert!(submit["references"][0]["baseline"].is_null());
    ack_submit(&mut new_daemon, &submit, true, None).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["request"]["state"], json!("accepted"));
    assert_eq!(
        body["request"]["references"],
        json!([http_reference(&file_reference(
            "note.txt",
            &digest,
            session_id,
            &env_id,
            "opencode-work",
            "alice_os",
            root,
            new_generation
        ))])
    );

    // Replacing the capable connection with an old Daemon clears the bit.
    let (mut replaced, replaced_generation) =
        connect_daemon(&server, &fixture.ca.ca_der, &credential, None).await;
    assert!(replaced_generation > new_generation);
    let stale_true = file_reference(
        "note.txt",
        &digest,
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        replaced_generation,
    );
    let response = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        chat_body_file_continuation(
            "req_ref_replaced_00001",
            session_id,
            replaced_generation,
            "after replacement",
            &[stale_true],
        ),
    )
    .await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": "tool_unavailable", "state": "failed"})
    );
    expect_no_daemon_frame(&mut replaced).await;
}

#[tokio::test]
async fn chat_reference_http_dto_deny_unknown_body_limit_and_stable_size_error() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    // HTTP-only DTO rejects unknown fields at top level and nested binding.
    let unknown_top = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_ref_json_000001","text":"x","unexpected":true}),
    )
    .await;
    assert_eq!(unknown_top.status(), 400);
    assert_eq!(
        unknown_top.json::<Value>().await.unwrap(),
        json!({"error": "invalid_request"})
    );
    let server_only = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_qsup_0123456789abcdef01234567","text":"x","delegation_generation":1}),
    )
    .await;
    assert_eq!(server_only.status(), 400);
    assert_eq!(
        server_only.json::<Value>().await.unwrap(),
        json!({"error": "invalid_request"})
    );

    let mut reference = file_reference(
        "note.txt",
        &sha256_hex(b"x"),
        "ses_json",
        "env_json",
        "opencode-work",
        "alice_os",
        "/tmp/root",
        1,
    );
    let mut value = http_reference(&reference);
    value["binding"]["unknown_binding_field"] = json!("nope");
    let unknown_binding = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_ref_json_000002","text":"x","references":[value]}),
    )
    .await;
    assert_eq!(unknown_binding.status(), 400);
    assert_eq!(
        unknown_binding.json::<Value>().await.unwrap(),
        json!({"error": "invalid_request"})
    );

    // POST /api/sessions accepts 80 KiB bodies (fails later validation, not 413).
    let large_text = "a".repeat(70 * 1024);
    let large_body = json!({"request_id":"req_ref_body_000001","text":large_text});
    let response = post_sessions_cookie(&server, &client, &cookie, &csrf, large_body).await;
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        json!("invalid_text")
    );

    // Bodies over 80 KiB are rejected by the route body limit.
    let too_large_body = json!({"request_id":"req_ref_body_big_001","text":"a".repeat(81 * 1024)});
    let too_large = post_sessions_cookie(&server, &client, &cookie, &csrf, too_large_body).await;
    assert_eq!(too_large.status(), 413);

    // Other routes stay at 8 KiB.
    let login_too_large = client
        .post(server.url("/api/auth/login"))
        .header("Content-Type", "application/json")
        .body(format!(
            "{{\"username\":\"alice\",\"password\":\"{}\"}}",
            "p".repeat(9 * 1024)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(login_too_large.status(), 413);

    // Parsed body whose normalized references exceed 32 KiB returns stable JSON.
    reference.binding.root = format!("/{}", "r".repeat(3900));
    let mut refs = Vec::new();
    for index in 0..8 {
        let mut item = reference.clone();
        item.path = format!("file-{index}.txt");
        refs.push(item);
    }
    let oversized = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": "req_ref_size_00000001",
            "text": "oversized references",
            "references": refs.iter().map(http_reference).collect::<Vec<_>>()
        }),
    )
    .await;
    assert_eq!(oversized.status(), 400);
    assert_eq!(
        oversized.json::<Value>().await.unwrap(),
        json!({"error": "invalid_request", "state": "failed"})
    );

    // Malformed JSON uses the JsonRejection path (no state field), distinct
    // from the parsed normalized-size validation error above.
    let malformed = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .header("Content-Type", "application/json")
        .body("{not-json")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    assert_eq!(
        malformed.json::<Value>().await.unwrap(),
        json!({"error": "invalid_request"})
    );
}

#[tokio::test]
async fn chat_reference_serial_verification_aborts_on_first_failure_and_maps_concurrency() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) = pair_environment(
        &server,
        &client,
        &cookie,
        &csrf,
        "serial-device",
        "alice_os",
    )
    .await;
    let root = "/tmp/clowder-refs-serial";
    let session_id = "ses_ref_serial_00001";
    seed_session(&fixture.db, session_id, &env_id, "opencode-work", root);
    let (mut daemon, generation) = connect_daemon(
        &server,
        &fixture.ca.ca_der,
        &credential,
        Some("chat_references"),
    )
    .await;
    let mut refs = Vec::new();
    for index in 0..8 {
        refs.push(file_reference(
            &format!("f{index}.txt"),
            &sha256_hex(format!("content-{index}").as_bytes()),
            session_id,
            &env_id,
            "opencode-work",
            "alice_os",
            root,
            generation,
        ));
    }
    let body = chat_body_file_continuation(
        "req_ref_serial_fail_01",
        session_id,
        generation,
        "fail first",
        &refs,
    );
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let client_clone = client.clone();
    let cookie_clone = cookie.clone();
    let csrf_clone = csrf.clone();
    let pending = tokio::spawn(async move {
        client_clone
            .post(url)
            .header("Cookie", cookie_clone)
            .header("X-CSRF-Token", csrf_clone)
            .header("Origin", origin)
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    let first = next_daemon_type(&mut daemon, "file_request").await;
    assert_eq!(first["path"], json!("f0.txt"));
    send_daemon(
        &mut daemon,
        file_response_error(&first, "concurrency_limit_exceeded"),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 502);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": "query_failed", "state": "failed"})
    );
    // First error aborts; later references are never accessed and no submit is dispatched.
    expect_no_daemon_frame(&mut daemon).await;
}

#[tokio::test]
async fn chat_reference_serial_verification_eight_items_one_slot_and_canonical_order() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_environment(&server, &client, &cookie, &csrf, "serial-ok", "alice_os").await;
    let root = "/tmp/clowder-refs-eight";
    let session_id = "ses_ref_eight_000001";
    seed_session(&fixture.db, session_id, &env_id, "opencode-work", root);
    let (mut daemon, generation) = connect_daemon(
        &server,
        &fixture.ca.ca_der,
        &credential,
        Some("chat_references"),
    )
    .await;
    let mut refs = Vec::new();
    // Deliberately unsorted input; server must persist/send canonical order.
    for index in [7usize, 2, 0, 5, 1, 6, 3, 4] {
        refs.push(file_reference(
            &format!("f{index}.txt"),
            &sha256_hex(format!("content-{index}").as_bytes()),
            session_id,
            &env_id,
            "opencode-work",
            "alice_os",
            root,
            generation,
        ));
    }
    let body = chat_body_file_continuation(
        "req_ref_eight_0000001",
        session_id,
        generation,
        "eight references",
        &refs,
    );
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let client_clone = client.clone();
    let cookie_clone = cookie.clone();
    let csrf_clone = csrf.clone();
    let pending = tokio::spawn(async move {
        client_clone
            .post(url)
            .header("Cookie", cookie_clone)
            .header("X-CSRF-Token", csrf_clone)
            .header("Origin", origin)
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    for index in 0..8 {
        let request = next_daemon_type(&mut daemon, "file_request").await;
        assert_eq!(request["path"], json!(format!("f{index}.txt")));
        // The next serial reference must not be sent until this response completes.
        use futures_util::StreamExt;
        assert!(
            timeout(Duration::from_millis(45), daemon.next())
                .await
                .is_err(),
            "second file_reference was dispatched concurrently"
        );
        let content = format!("content-{index}");
        send_daemon(&mut daemon, file_response_ok(&request, &content)).await;
    }
    let submit = next_daemon_type(&mut daemon, "chat_submit").await;
    let sent_refs = submit["references"].as_array().unwrap();
    assert_eq!(sent_refs.len(), 8);
    for (index, reference) in sent_refs.iter().enumerate() {
        assert_eq!(reference["path"], json!(format!("f{index}.txt")));
        assert!(reference["diff_scope"].is_null());
        assert!(reference["baseline"].is_null());
    }
    ack_submit(&mut daemon, &submit, true, None).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    let stored_refs = body["request"]["references"].as_array().unwrap();
    let (expected, _) = canonical_chat_references(&refs).unwrap();
    assert_eq!(stored_refs.len(), 8);
    assert_eq!(stored_refs[0]["path"], json!("f0.txt"));
    assert_eq!(
        stored_refs,
        &expected.iter().map(http_reference).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn chat_reference_server_diff_complete_and_stale_digest_mapping() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_environment(&server, &client, &cookie, &csrf, "diff-device", "alice_os").await;
    let root = "/tmp/clowder-refs-diff";
    let session_id = "ses_ref_diff_0000001";
    seed_session(&fixture.db, session_id, &env_id, "opencode-work", root);
    let (mut daemon, generation) = connect_daemon(
        &server,
        &fixture.ca.ca_der,
        &credential,
        Some("chat_references"),
    )
    .await;
    let diff_text = "diff --git a/x.txt b/x.txt\n+complete diff\n";
    let digest = sha256_hex(diff_text.as_bytes());
    let reference = diff_reference(
        "",
        GitDiffScope::Unstaged,
        &digest,
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        generation,
    );
    let body = chat_body_file_continuation(
        "req_ref_diff_00000001",
        session_id,
        generation,
        "diff request",
        std::slice::from_ref(&reference),
    );
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let client_clone = client.clone();
    let cookie_clone = cookie.clone();
    let csrf_clone = csrf.clone();
    let pending = tokio::spawn(async move {
        client_clone
            .post(url)
            .header("Cookie", cookie_clone)
            .header("X-CSRF-Token", csrf_clone)
            .header("Origin", origin)
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    let git_request = next_daemon_type(&mut daemon, "git_request").await;
    assert_eq!(git_request["action"], json!("git_diff"));
    assert_eq!(git_request["path"], json!(""));
    assert_eq!(git_request["scope"], json!("unstaged"));
    send_daemon(
        &mut daemon,
        git_diff_response(&git_request, diff_text, None),
    )
    .await;
    let submit = next_daemon_type(&mut daemon, "chat_submit").await;
    assert_eq!(submit["references"][0]["kind"], json!("diff"));
    assert_eq!(
        submit["references"][0]["baseline"],
        json!("index_to_worktree")
    );
    assert_eq!(submit["references"][0]["diff_scope"], json!("unstaged"));
    ack_submit(&mut daemon, &submit, true, None).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);

    // Stale digest is rejected before request persistence and maps to request_conflict.
    let stale = diff_reference(
        "",
        GitDiffScope::Unstaged,
        &sha256_hex(b"different diff"),
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        generation,
    );
    let body = chat_body_file_continuation(
        "req_ref_diff_stale_001",
        session_id,
        generation,
        "stale diff",
        &[stale],
    );
    let pending = tokio::spawn(async move {
        client
            .post(server.url("/api/sessions"))
            .header("Cookie", cookie)
            .header("X-CSRF-Token", csrf)
            .header("Origin", server.origin())
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    let git_request = next_daemon_type(&mut daemon, "git_request").await;
    send_daemon(
        &mut daemon,
        git_diff_response(&git_request, diff_text, None),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": "request_conflict", "state": "failed"})
    );
}

#[tokio::test]
async fn chat_reference_scope_projection_idempotency_request_and_uncertain_retry_recheck() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_environment(&server, &client, &cookie, &csrf, "scope-device", "alice_os").await;
    let root = "/tmp/clowder-refs-scope";
    let session_id = "ses_ref_scope_000001";
    seed_session(&fixture.db, session_id, &env_id, "opencode-work", root);
    let (mut daemon, generation) = connect_daemon(
        &server,
        &fixture.ca.ca_der,
        &credential,
        Some("chat_references"),
    )
    .await;

    let write_read = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "write-read",
        json!(["write_sessions", "read_targets"]),
    )
    .await;
    let files_token = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "write-read-files",
        json!(["write_sessions", "read_targets", "files"]),
    )
    .await;
    let read_only = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "read-only",
        json!(["read_targets"]),
    )
    .await;

    let content = "scoped file content\n";
    let digest = sha256_hex(content.as_bytes());
    let reference = file_reference(
        "scope.txt",
        &digest,
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        generation,
    );
    // Missing Files scope is rejected before any online verification.
    let body = chat_body_file_continuation(
        "req_ref_scope_0000001",
        session_id,
        generation,
        "scope check",
        std::slice::from_ref(&reference),
    );
    let denied = post_bearer(&server, &client, &write_read, body.clone()).await;
    assert_eq!(denied.status(), 403);
    assert_eq!(
        denied.json::<Value>().await.unwrap(),
        json!({"error": "forbidden"})
    );
    expect_no_daemon_frame(&mut daemon).await;

    // Token with WriteSessions + Files succeeds and gets canonical projection.
    let pending = spawn_post_bearer(&server, &client, &files_token, body.clone(), None);
    let file_request = next_daemon_type(&mut daemon, "file_request").await;
    send_daemon(&mut daemon, file_response_ok(&file_request, content)).await;
    let submit = next_daemon_type(&mut daemon, "chat_submit").await;
    ack_submit(&mut daemon, &submit, true, None).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    let accepted: Value = response.json().await.unwrap();
    let request_id = "req_ref_scope_0000001";
    assert_eq!(
        accepted["request"]["references"][0]["path"],
        json!("scope.txt")
    );
    assert!(accepted["request"]["references"][0]["diff_scope"].is_null());

    // Cookie and Files-bearing bearer see references; missing-files bearer omits the key.
    let cookie_detail: Value = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cookie_request = cookie_detail["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|request| request["request_id"] == json!(request_id))
        .unwrap();
    assert_eq!(cookie_request["references"][0]["path"], json!("scope.txt"));

    let read_detail = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .bearer_auth(&read_only)
        .send()
        .await
        .unwrap();
    assert_eq!(read_detail.status(), 200);
    let read_detail: Value = read_detail.json().await.unwrap();
    let read_request = read_detail["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|request| request["request_id"] == json!(request_id))
        .unwrap();
    assert!(read_request.get("references").is_none());
    let read_request_state = client
        .get(server.url(&format!("/api/requests/{request_id}")))
        .bearer_auth(&read_only)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(read_request_state["request"].get("references").is_none());
    let files_request_state = client
        .get(server.url(&format!("/api/requests/{request_id}")))
        .bearer_auth(&files_token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        files_request_state["request"]["references"][0]["path"],
        json!("scope.txt")
    );

    // Historical request_id hit rechecks Files scope.
    let denied_request_id = post_bearer(&server, &client, &write_read, body.clone()).await;
    assert_eq!(denied_request_id.status(), 403);
    expect_no_daemon_frame(&mut daemon).await;

    // Idempotency hit rechecks Files scope as well.
    let idem_request_id = "req_ref_idem_00000001";
    let idem_body = chat_body_file_continuation(
        idem_request_id,
        session_id,
        generation,
        "idempotent scope",
        std::slice::from_ref(&reference),
    );
    let pending = spawn_post_bearer(
        &server,
        &client,
        &files_token,
        idem_body.clone(),
        Some("ref-idem-key"),
    );
    let file_request = next_daemon_type(&mut daemon, "file_request").await;
    send_daemon(&mut daemon, file_response_ok(&file_request, content)).await;
    let submit = next_daemon_type(&mut daemon, "chat_submit").await;
    ack_submit(&mut daemon, &submit, true, None).await;
    assert_eq!(pending.await.unwrap().status(), 202);
    let denied_idem = client
        .post(server.url("/api/sessions"))
        .bearer_auth(&write_read)
        .header("Idempotency-Key", "ref-idem-key")
        .json(&idem_body)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_idem.status(), 403);
    expect_no_daemon_frame(&mut daemon).await;

    // Uncertain retry replays persisted references without any online digest check,
    // and rechecks Files scope first.
    let uncertain_session = "ses_ref_uncertain_01";
    seed_session(
        &fixture.db,
        uncertain_session,
        &env_id,
        "opencode-work",
        root,
    );
    let uncertain_reference = file_reference(
        "scope.txt",
        &digest,
        uncertain_session,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        generation,
    );
    let (_canonical, references_json) =
        canonical_chat_references(std::slice::from_ref(&uncertain_reference)).unwrap();
    seed_request_with_references(
        &fixture.db,
        "req_ref_uncertain_0001",
        uncertain_session,
        &env_id,
        "opencode-work",
        root,
        "uncertain",
        "retry uncertain",
        &references_json,
    );
    let uncertain_body = chat_body_file_continuation(
        "req_ref_uncertain_0001",
        uncertain_session,
        generation,
        "retry uncertain",
        std::slice::from_ref(&uncertain_reference),
    );
    let denied_uncertain = post_bearer(&server, &client, &write_read, uncertain_body.clone()).await;
    assert_eq!(denied_uncertain.status(), 403);
    expect_no_daemon_frame(&mut daemon).await;
    let pending = spawn_post_bearer(&server, &client, &files_token, uncertain_body, None);
    // The very next frame is chat_submit, never an online file_request.
    let submit = next_daemon_type(&mut daemon, "chat_submit").await;
    assert_eq!(submit["request_id"], json!("req_ref_uncertain_0001"));
    assert_eq!(
        submit["references"],
        json!([http_reference(&uncertain_reference)])
    );
    ack_submit(&mut daemon, &submit, true, None).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(
        response.json::<Value>().await.unwrap()["request"]["state"],
        json!("accepted")
    );
}

fn seed_bot(
    db: &Path,
    bot_id: &str,
    environment_id: &str,
    instance_id: &str,
    root: &str,
    generation: u64,
) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO bots
            (id, account_id, name, environment_id, instance_id, directory, canonical_directory,
             connection_generation, provider_id, model_id, variant, prompt,
             status, version, deleted_at, created_at, updated_at)
         VALUES (?1, 1, 'new-bot', ?2, ?3, ?4, ?4, ?5, 'litellm', 'glm--glm-5.4', 'default',
                 'prompt', 'enabled', 1, NULL, 1, 1)",
        rusqlite::params![bot_id, environment_id, instance_id, root, generation as i64],
    )
    .unwrap();
}

#[tokio::test]
async fn chat_reference_session_eligibility_new_bot_ghost_and_valid_continuation() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_environment(&server, &client, &cookie, &csrf, "eligibility", "alice_os").await;
    let root = "/tmp/clowder-refs-eligibility";
    seed_session(
        &fixture.db,
        "ses_ref_valid_000001",
        &env_id,
        "opencode-work",
        root,
    );
    seed_ghost_session(
        &fixture.db,
        "ses_ref_ghost_000001",
        &env_id,
        "opencode-work",
        root,
    );
    let (mut daemon, generation) = connect_daemon(
        &server,
        &fixture.ca.ca_der,
        &credential,
        Some("chat_references, bot_prompt"),
    )
    .await;
    let content = "eligible content\n";
    let digest = sha256_hex(content.as_bytes());

    // Ordinary new session with references is rejected before touching Daemon.
    let new_ref = file_reference(
        "new.txt",
        &digest,
        "ses_new_ref_00000001",
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        generation,
    );
    let body = json!({
        "request_id": "req_ref_new_session_01",
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "directory": root,
        "canonical_directory": root,
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
        "text": "new session refs",
        "references": [http_reference(&new_ref)]
    });
    let response = post_sessions_cookie(&server, &client, &cookie, &csrf, body).await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": "request_conflict", "state": "failed"})
    );
    expect_no_daemon_frame(&mut daemon).await;

    // Bot new_session with references is rejected before target probe/Daemon.
    let bot_new_id = "bot_refs_new_000001";
    seed_bot(
        &fixture.db,
        bot_new_id,
        &env_id,
        "opencode-work",
        root,
        generation,
    );
    let response = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": "req_ref_bot_new_0001",
            "bot_id": bot_new_id,
            "choice": "new_session",
            "text": "bot new refs",
            "references": [http_reference(&new_ref)]
        }),
    )
    .await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": "request_conflict", "state": "failed"})
    );
    expect_no_daemon_frame(&mut daemon).await;

    // Ghost session (only failed request) cannot send references.
    let ghost_ref = file_reference(
        "ghost.txt",
        &digest,
        "ses_ref_ghost_000001",
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        generation,
    );
    let response = post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        chat_body_file_continuation(
            "req_ref_ghost_0000001",
            "ses_ref_ghost_000001",
            generation,
            "ghost refs",
            &[ghost_ref],
        ),
    )
    .await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": "request_conflict", "state": "failed"})
    );
    expect_no_daemon_frame(&mut daemon).await;

    // Valid Bot recent_session with an existing non-ghost session allows references,
    // and the Bearer transaction requires WriteSessions + Bot + Files together.
    let bot_id = "bot_refs_recent_01";
    let bot_session = "ses_ref_bot_00000001";
    seed_bot_session(
        &fixture.db,
        bot_id,
        bot_session,
        &env_id,
        "opencode-work",
        root,
        generation,
    );
    let bot_ref = file_reference(
        "bot.txt",
        &digest,
        bot_session,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        generation,
    );
    let files_no_bot = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "write-files-no-bot",
        json!(["write_sessions", "files"]),
    )
    .await;
    let session_only_body = json!({
        "request_id": "req_ref_bot_nobot_01",
        "session_id": bot_session,
        "connection_generation": generation,
        "text": "bot refs without bot scope",
        "references": [http_reference(&bot_ref)]
    });
    let denied = post_bearer(&server, &client, &files_no_bot, session_only_body).await;
    assert_eq!(denied.status(), 403);
    expect_no_daemon_frame(&mut daemon).await;

    let bot_no_files = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "write-bot-no-files",
        json!(["write_sessions", "bot"]),
    )
    .await;
    let bot_ref_body = json!({
        "request_id": "req_ref_bot_nofiles_1",
        "bot_id": bot_id,
        "choice": "recent_session",
        "session_id": bot_session,
        "connection_generation": generation,
        "text": "bot refs without files scope",
        "references": [http_reference(&bot_ref)]
    });
    let denied_files = post_bearer(&server, &client, &bot_no_files, bot_ref_body).await;
    assert_eq!(denied_files.status(), 403);
    expect_no_daemon_frame(&mut daemon).await;

    let three_capability = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "write-bot-files",
        json!(["write_sessions", "read_targets", "bot", "files"]),
    )
    .await;
    let bot_body = json!({
        "request_id": "req_ref_bot_ok_000001",
        "bot_id": bot_id,
        "choice": "recent_session",
        "session_id": bot_session,
        "connection_generation": generation,
        "text": "bot recent refs",
        "references": [http_reference(&bot_ref)]
    });
    let pending = spawn_post_bearer(&server, &client, &three_capability, bot_body, None);
    let probe = next_daemon_type(&mut daemon, "target_request").await;
    assert_eq!(probe["action"], "check_directory");
    answer_bot_probe(&mut daemon, &probe, root).await;
    let file_request = next_daemon_type(&mut daemon, "file_request").await;
    assert_eq!(file_request["session_id"], json!(bot_session));
    send_daemon(&mut daemon, file_response_ok(&file_request, content)).await;
    let submit = next_daemon_type(&mut daemon, "chat_submit").await;
    assert_eq!(submit["session_id"], json!(bot_session));
    assert_eq!(submit["references"][0]["path"], json!("bot.txt"));
    ack_submit(&mut daemon, &submit, true, None).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(
        response.json::<Value>().await.unwrap()["request"]["references"][0]["path"],
        json!("bot.txt")
    );
}

#[tokio::test]
async fn chat_reference_server_binding_seven_dimension_mismatches_conflict_without_daemon_access() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_environment(&server, &client, &cookie, &csrf, "seven-dims", "alice_os").await;
    let root = "/tmp/clowder-refs-seven-dims";
    let session_id = "ses_ref_seven_dims_01";
    seed_session(&fixture.db, session_id, &env_id, "opencode-work", root);
    let (mut daemon, generation) = connect_daemon(
        &server,
        &fixture.ca.ca_der,
        &credential,
        Some("chat_references"),
    )
    .await;
    let content = "seven dimension content\n";
    let digest = sha256_hex(content.as_bytes());
    let base = file_reference(
        "seven.txt",
        &digest,
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        generation,
    );
    let mut mismatches: Vec<(&str, ChatReference)> = Vec::new();
    let mut bad = base.clone();
    bad.binding.account = "mallory".into();
    mismatches.push(("account", bad));
    let mut bad = base.clone();
    bad.binding.session_id = "ses_other_ref_000001".into();
    mismatches.push(("session_id", bad));
    let mut bad = base.clone();
    bad.binding.environment_id = "env_other_ref_000001".into();
    mismatches.push(("environment_id", bad));
    let mut bad = base.clone();
    bad.binding.instance_id = "other-instance".into();
    mismatches.push(("instance_id", bad));
    let mut bad = base.clone();
    bad.binding.system_account = "bob_os".into();
    mismatches.push(("system_account", bad));
    let mut bad = base.clone();
    bad.binding.connection_generation = generation.checked_add(1).unwrap();
    mismatches.push(("connection_generation", bad));
    let mut bad = base.clone();
    bad.binding.root = "/tmp/clowder-refs-other-root".into();
    mismatches.push(("root", bad));

    for (index, (dimension, bad)) in mismatches.into_iter().enumerate() {
        let request_id = format!("req_ref_dim_{index:04}");
        let response = post_sessions_cookie(
            &server,
            &client,
            &cookie,
            &csrf,
            chat_body_file_continuation(
                &request_id,
                session_id,
                generation,
                "binding dimension mismatch",
                &[bad],
            ),
        )
        .await;
        assert_eq!(response.status(), 409, "dimension={dimension}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error": "request_conflict", "state": "failed"}),
            "dimension={dimension}"
        );
        expect_no_daemon_frame(&mut daemon).await;
    }

    // The fully matching positive binding still reaches online verification and dispatch.
    let request_id = "req_ref_dim_ok_000001";
    let pending = spawn_post_sessions_cookie(
        &server,
        &client,
        &cookie,
        &csrf,
        chat_body_file_continuation(
            request_id,
            session_id,
            generation,
            "matching binding",
            std::slice::from_ref(&base),
        ),
    );
    let file_request = next_daemon_type(&mut daemon, "file_request").await;
    assert_eq!(file_request["path"], json!("seven.txt"));
    send_daemon(&mut daemon, file_response_ok(&file_request, content)).await;
    let submit = next_daemon_type(&mut daemon, "chat_submit").await;
    assert_eq!(submit["request_id"], json!(request_id));
    ack_submit(&mut daemon, &submit, true, None).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(
        response.json::<Value>().await.unwrap()["request"]["references"][0]["path"],
        json!("seven.txt")
    );
}

#[tokio::test]
async fn chat_reference_damaged_references_projection_omits_field_fail_closed() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, _credential) =
        pair_environment(&server, &client, &cookie, &csrf, "damaged-refs", "alice_os").await;
    let root = "/tmp/clowder-refs-damaged";
    let session_id = "ses_ref_damaged_0001";
    seed_session(&fixture.db, session_id, &env_id, "opencode-work", root);
    let reference = file_reference(
        "damaged.txt",
        &sha256_hex(b"damaged projection\n"),
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        1,
    );
    let (_canonical, references_json) =
        canonical_chat_references(std::slice::from_ref(&reference)).unwrap();
    let request_id = "req_ref_damaged_00001";
    seed_request_with_references(
        &fixture.db,
        request_id,
        session_id,
        &env_id,
        "opencode-work",
        root,
        "accepted",
        "damaged projection",
        &references_json,
    );
    let files_read = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "refs-read",
        json!(["read_targets", "files"]),
    )
    .await;

    // Before tampering both cookie and Files-bearing Bearer project the array.
    let before: Value = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let before_request = before["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|request| request["request_id"] == json!(request_id))
        .unwrap();
    assert_eq!(
        before_request["references"][0]["path"],
        json!("damaged.txt")
    );
    let before_state: Value = client
        .get(server.url(&format!("/api/requests/{request_id}")))
        .bearer_auth(&files_read)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        before_state["request"]["references"][0]["path"],
        json!("damaged.txt")
    );

    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE chat_requests SET references_json = '{broken' WHERE request_id = ?1",
            rusqlite::params![request_id],
        )
        .unwrap();
    }

    // Fail closed: never project an empty array that disguises references as none.
    let after: Value = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let after_request = after["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|request| request["request_id"] == json!(request_id))
        .unwrap();
    assert!(after_request.get("references").is_none());
    assert_eq!(after_request["text"], json!("damaged projection"));
    let after_state: Value = client
        .get(server.url(&format!("/api/requests/{request_id}")))
        .bearer_auth(&files_read)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(after_state["request"].get("references").is_none());
}

#[tokio::test]
async fn chat_reference_idempotency_hit_rechecks_files_and_bot_scope_before_conflict() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_environment(&server, &client, &cookie, &csrf, "idem-race", "alice_os").await;
    let root = "/tmp/clowder-refs-idem-race";
    let session_id = "ses_ref_idem_race_01";
    seed_session(&fixture.db, session_id, &env_id, "opencode-work", root);
    let (mut daemon, generation) = connect_daemon(
        &server,
        &fixture.ca.ca_der,
        &credential,
        Some("chat_references, bot_prompt"),
    )
    .await;
    let bot_id = "bot_refs_idem_race01";
    seed_bot(
        &fixture.db,
        bot_id,
        &env_id,
        "opencode-work",
        root,
        generation,
    );
    let files_token = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "idem-files",
        json!(["write_sessions", "read_targets", "files", "bot"]),
    )
    .await;
    let attacker_token = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "idem-attacker",
        json!(["write_sessions", "bot"]),
    )
    .await;
    let content = "idempotency race content\n";
    let reference = file_reference(
        "race.txt",
        &sha256_hex(content.as_bytes()),
        session_id,
        &env_id,
        "opencode-work",
        "alice_os",
        root,
        generation,
    );
    let legit_body = chat_body_file_continuation(
        "req_ref_idem_race_001",
        session_id,
        generation,
        "legit idempotency",
        std::slice::from_ref(&reference),
    );

    // Legit request blocks in online reference verification before writing the
    // idempotency mapping.
    let legit_pending = spawn_post_bearer(
        &server,
        &client,
        &files_token,
        legit_body.clone(),
        Some("race-oracle-key"),
    );
    let file_request = next_daemon_type(&mut daemon, "file_request").await;
    assert_eq!(file_request["path"], json!("race.txt"));

    // Attacker (no Files scope) guesses the same key and spends time in a Bot
    // new_session target probe, so it reaches start_chat_request after the legit
    // request commits its mapping.
    let attacker_body = json!({
        "request_id": "req_ref_idem_attack1",
        "bot_id": bot_id,
        "choice": "new_session",
        "text": "attacker probe"
    });
    let attacker_pending = spawn_post_bearer(
        &server,
        &client,
        &attacker_token,
        attacker_body,
        Some("race-oracle-key"),
    );
    let target_request = next_daemon_type(&mut daemon, "target_request").await;
    assert_eq!(target_request["action"], json!("check_directory"));

    // Finish the legit request first: mapping now exists with non-empty
    // references_json.
    send_daemon(&mut daemon, file_response_ok(&file_request, content)).await;
    let submit = next_daemon_type(&mut daemon, "chat_submit").await;
    assert_eq!(submit["request_id"], json!("req_ref_idem_race_001"));
    ack_submit(&mut daemon, &submit, true, None).await;
    let legit_response = legit_pending.await.unwrap();
    assert_eq!(legit_response.status(), 202);
    assert_eq!(
        legit_response.json::<Value>().await.unwrap()["request"]["state"],
        json!("accepted")
    );

    // Let the attacker finish its Bot probe; the store must reject the existing
    // reference-bearing mapping's scope before comparing fingerprints (403
    // forbidden, never 409 idempotency_conflict).
    answer_bot_probe(&mut daemon, &target_request, root).await;
    let attacker_response = attacker_pending.await.unwrap();
    assert_eq!(attacker_response.status(), 403);
    assert_eq!(
        attacker_response.json::<Value>().await.unwrap(),
        json!({"error": "forbidden"})
    );
    expect_no_daemon_frame(&mut daemon).await;

    // Authorized holder of Files + Bot still gets the normal idempotent replay.
    let repeated = client
        .post(server.url("/api/sessions"))
        .bearer_auth(&files_token)
        .header("Idempotency-Key", "race-oracle-key")
        .json(&legit_body)
        .send()
        .await
        .unwrap();
    assert_eq!(repeated.status(), 202);
    let repeated_body: Value = repeated.json().await.unwrap();
    assert_eq!(
        repeated_body["request"]["request_id"],
        json!("req_ref_idem_race_001")
    );
    assert_eq!(repeated_body["request"]["state"], json!("accepted"));
}

#[tokio::test]
async fn chat_reference_schema_v7_rejects_old_future_and_invalid_without_mutation() {
    use clowder_server::db::{SCHEMA_VERSION, Store, StoreError};

    assert_eq!(SCHEMA_VERSION, 11);
    let fixture = Fixture::new();
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 11);
    let columns = conn
        .prepare("PRAGMA table_info(\"chat_requests\")")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)? != 0,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let index = columns
        .iter()
        .position(|column| column.0 == "references_json")
        .expect("references_json column");
    assert_eq!(columns[index - 1].0, "text");
    assert_eq!(columns[index + 1].0, "state");
    assert_eq!(columns[index].1, "TEXT");
    assert!(columns[index].2, "references_json must be NOT NULL");
    assert!(
        columns[index].3.is_none(),
        "references_json must have no DEFAULT"
    );
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'chat_requests'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(sql.contains("references_json TEXT NOT NULL CHECK (length(references_json) <= 32768)"));
    assert!(!sql.contains("references_json TEXT NOT NULL DEFAULT"));
    drop(conn);

    // Old v6, v7, v8, v9 and v10 headers are rejected untouched.
    let old_dir = fixture.dir.path();
    for old_version in [6i64, 7i64, 8i64, 9i64, 10i64] {
        let old = old_dir.join(format!("old-v{old_version}.db"));
        std::fs::copy(&fixture.db, &old).unwrap();
        {
            let conn = rusqlite::Connection::open(&old).unwrap();
            conn.execute_batch(&format!("PRAGMA user_version = {old_version};"))
                .unwrap();
        }
        let before = std::fs::read(&old).unwrap();
        assert!(matches!(
            Store::open_initialized(&old),
            Err(StoreError::UnsupportedSchema(v)) if v == old_version
        ));
        assert_eq!(std::fs::read(&old).unwrap(), before);
    }

    // Future version is rejected untouched.
    let future = old_dir.join("future-v12.db");
    std::fs::copy(&fixture.db, &future).unwrap();
    {
        let conn = rusqlite::Connection::open(&future).unwrap();
        conn.execute_batch("PRAGMA user_version = 12;").unwrap();
    }
    let before = std::fs::read(&future).unwrap();
    assert!(matches!(
        Store::open_initialized(&future),
        Err(StoreError::UnsupportedSchema(12))
    ));
    assert_eq!(std::fs::read(&future).unwrap(), before);

    // Missing slash broken references CHECK/NOT NULL shape is rejected untouched.
    let broken = old_dir.join("broken-v7.db");
    std::fs::copy(&fixture.db, &broken).unwrap();
    {
        let conn = rusqlite::Connection::open(&broken).unwrap();
        conn.execute_batch(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
             SET sql = replace(sql, ' CHECK (length(references_json) <= 32768)', '')
             WHERE type = 'table' AND name = 'chat_requests';
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
    }
    let before = std::fs::read(&broken).unwrap();
    assert!(matches!(
        Store::open_initialized(&broken),
        Err(StoreError::InvalidSchema)
    ));
    assert_eq!(std::fs::read(&broken).unwrap(), before);

    let defaulted = old_dir.join("defaulted-v7.db");
    std::fs::copy(&fixture.db, &defaulted).unwrap();
    {
        let conn = rusqlite::Connection::open(&defaulted).unwrap();
        conn.execute_batch(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
             SET sql = replace(sql,
                 'references_json TEXT NOT NULL CHECK',
                 'references_json TEXT NOT NULL DEFAULT ''[]'' CHECK')
             WHERE type = 'table' AND name = 'chat_requests';
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
    }
    let before = std::fs::read(&defaulted).unwrap();
    assert!(matches!(
        Store::open_initialized(&defaulted),
        Err(StoreError::InvalidSchema)
    ));
    assert_eq!(std::fs::read(&defaulted).unwrap(), before);
}
