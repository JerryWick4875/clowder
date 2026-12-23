mod common;

use common::*;
use futures_util::SinkExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

async fn create_token_with_scopes(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    scopes: Value,
) -> (String, String) {
    let response = client
        .post(server.url("/api/tokens"))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .json(&json!({"name": "files-test-token", "scopes": scopes}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let body = response.json::<Value>().await.unwrap();
    (
        body["token"]["id"].as_str().unwrap().to_owned(),
        body["secret"].as_str().unwrap().to_owned(),
    )
}

async fn pair_environment(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    device: &str,
    account: &str,
) -> (String, String) {
    let invite = client
        .post(server.url("/api/pairing/invitations"))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(invite.status(), 201);
    let invite_body: Value = invite.json().await.unwrap();
    let id = invite_body["invitation"]["id"].as_str().unwrap().to_owned();
    let code = invite_body["code"].as_str().unwrap().to_owned();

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
    let completed_body: Value = completed.json().await.unwrap();
    (
        completed_body["environment_id"]
            .as_str()
            .unwrap()
            .to_owned(),
        completed_body["credential"].as_str().unwrap().to_owned(),
    )
}

async fn connect_daemon_ws(
    server: &TestServer,
    ca_der: &rustls::pki_types::CertificateDer<'static>,
    credential: &str,
) -> (WsStream, u64) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = format!("wss://{}/api/daemon/ws", server.addr);
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert(
        "Authorization",
        tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
            "Bearer {credential}"
        ))
        .unwrap(),
    );
    let connector = tokio_tungstenite::Connector::Rustls(rustls_client_config(ca_der));
    let (mut stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await
            .unwrap();
    let ready = timeout(Duration::from_secs(3), ws_receive_json(&mut stream))
        .await
        .expect("daemon_ready timeout");
    assert_eq!(ready["type"], json!("daemon_ready"));
    let generation = ready["connection_generation"].as_u64().unwrap();
    assert!(generation >= 1);
    (stream, generation)
}

async fn next_file_request(ws: &mut WsStream) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), ws_receive_json(ws))
            .await
            .expect("file_request timeout");
        if value["type"] == json!("file_request") {
            return value;
        }
    }
}

fn seed_session(
    db: &std::path::Path,
    account_id: i64,
    session_id: &str,
    environment_id: &str,
    instance_id: &str,
    canonical_dir: &str,
) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO chat_sessions
            (id, account_id, environment_id, instance_id, directory, canonical_directory,
             provider_id, model_id, variant, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'litellm', 'glm--glm-5.4', 'default', 1, 1)",
        rusqlite::params![
            session_id,
            account_id,
            environment_id,
            instance_id,
            canonical_dir
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO chat_requests
            (request_id, session_id, account_id, environment_id, instance_id, directory,
             canonical_directory, provider_id, model_id, variant, text, references_json,
             state, attempt_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, 'litellm', 'glm--glm-5.4', 'default',
                 'seed', '[]', 'accepted', 'att_seed', 1, 1)",
        rusqlite::params![
            format!("req_seed_{session_id}"),
            session_id,
            account_id,
            environment_id,
            instance_id,
            canonical_dir
        ],
    )
    .unwrap();
}

fn set_owner_capabilities(db: &std::path::Path, account_id: i64, capabilities: &[&str]) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "UPDATE accounts SET capabilities = ?1 WHERE id = ?2",
        rusqlite::params![serde_json::to_string(capabilities).unwrap(), account_id],
    )
    .unwrap();
}

fn make_ok_read_response(req: &Value, content: &str, digest: &str) -> Value {
    json!({
        "type": "file_response",
        "request_id": req["request_id"],
        "session_id": req["session_id"],
        "environment_id": req["environment_id"],
        "instance_id": req["instance_id"],
        "connection_generation": req["expected_generation"],
        "root": req["root"],
        "action": "read",
        "path": req["path"],
        "ok": true,
        "complete": true,
        "truncated": false,
        "content_kind": "text",
        "nodes": [],
        "content": content,
        "size_bytes": content.len(),
        "digest": digest,
    })
}

fn make_ok_tree_response(req: &Value) -> Value {
    json!({
        "type": "file_response",
        "request_id": req["request_id"],
        "session_id": req["session_id"],
        "environment_id": req["environment_id"],
        "instance_id": req["instance_id"],
        "connection_generation": req["expected_generation"],
        "root": req["root"],
        "action": "tree",
        "path": req["path"],
        "ok": true,
        "complete": true,
        "truncated": false,
        "content_kind": "tree",
        "nodes": [{
            "path": "src/main.rs",
            "parent_path": "src",
            "name": "main.rs",
            "kind": "file",
            "depth": 2,
            "size_bytes": 12,
            "readable": true,
            "truncated": false
        }],
    })
}

#[tokio::test]
async fn bearer_files_scope_required() {
    let fixture = Fixture::new();
    let bob_password = "bob test password";
    let bob_hash = clowder_server::auth::hash_password(bob_password).unwrap();
    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO accounts (username, password_hash, created_at) VALUES ('bob', ?1, 1)",
            rusqlite::params![bob_hash],
        )
        .unwrap();
    }
    let server = fixture.start();
    let client = fixture.client();
    let (alice_cookie, alice_csrf, _) =
        login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (bob_cookie, bob_csrf, _) = login_ok(&server, &client, "bob", bob_password).await;

    let (env_id, cred) = pair_environment(
        &server,
        &client,
        &alice_cookie,
        &alice_csrf,
        "dev-box",
        "alice_os",
    )
    .await;
    seed_session(
        &fixture.db,
        1,
        "ses_files_scope",
        &env_id,
        "opencode-work",
        "/tmp/work/repo",
    );
    let (mut daemon_ws, generation) = connect_daemon_ws(&server, &fixture.ca.ca_der, &cred).await;

    let (_, no_files_secret) = create_token_with_scopes(
        &server,
        &client,
        &alice_cookie,
        &alice_csrf,
        json!(["read_targets", "write_sessions"]),
    )
    .await;
    let (files_token_id, files_secret) = create_token_with_scopes(
        &server,
        &client,
        &alice_cookie,
        &alice_csrf,
        json!(["files"]),
    )
    .await;
    let (_, bob_files_secret) =
        create_token_with_scopes(&server, &client, &bob_cookie, &bob_csrf, json!(["files"])).await;

    // 1. Bearer missing `files` scope gets 403 forbidden on both tree and read.
    for path in [
        format!("/api/sessions/ses_files_scope/files/tree?expected_generation={generation}"),
        format!(
            "/api/sessions/ses_files_scope/files/read?expected_generation={generation}&path=README.md"
        ),
    ] {
        let resp = client
            .get(server.url(&path))
            .bearer_auth(&no_files_secret)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "{path}");
        assert_eq!(
            resp.json::<Value>().await.unwrap(),
            json!({"error": "forbidden"})
        );
    }

    // 2. Bearer + Cookie conflict returns 401 bearer_cookie_conflict.
    let conflict = client
        .get(server.url(&format!(
            "/api/sessions/ses_files_scope/files/tree?expected_generation={generation}"
        )))
        .bearer_auth(&files_secret)
        .header("Cookie", &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 401);
    assert_eq!(
        conflict.json::<Value>().await.unwrap(),
        json!({"error": "bearer_cookie_conflict"})
    );

    // 3. Bob's Bearer WITH `files` scope gets 404 not_found on Alice's session (owner isolation).
    let cross_owner = client
        .get(server.url(&format!(
            "/api/sessions/ses_files_scope/files/tree?expected_generation={generation}"
        )))
        .bearer_auth(&bob_files_secret)
        .send()
        .await
        .unwrap();
    assert_eq!(cross_owner.status(), 404);
    let cross_body = cross_owner.json::<Value>().await.unwrap();
    assert_eq!(cross_body["error"], json!("not_found"));
    assert_eq!(cross_body["binding"], Value::Null);

    // 4. Alice's Bearer WITH `files` scope succeeds and returns full bound envelope.
    let req_client = client.clone();
    let url = server.url(&format!(
        "/api/sessions/ses_files_scope/files/read?expected_generation={generation}&path=src%2Fmain.rs"
    ));
    let secret_clone = files_secret.clone();
    let http_task = tokio::spawn(async move {
        req_client
            .get(url)
            .bearer_auth(secret_clone)
            .send()
            .await
            .unwrap()
    });
    let frame = next_file_request(&mut daemon_ws).await;
    assert_eq!(frame["session_id"], json!("ses_files_scope"));
    assert_eq!(frame["environment_id"], json!(env_id));
    assert_eq!(frame["instance_id"], json!("opencode-work"));
    assert_eq!(frame["expected_system_account"], json!("alice_os"));
    assert_eq!(frame["expected_generation"], json!(generation));
    assert_eq!(frame["root"], json!("/tmp/work/repo"));
    assert_eq!(frame["path"], json!("src/main.rs"));

    let digest = "a".repeat(64);
    let reply = make_ok_read_response(&frame, "fn main() {}\n", &digest);
    daemon_ws
        .send(Message::Text(reply.to_string().into()))
        .await
        .unwrap();
    let http_resp = http_task.await.unwrap();
    assert_eq!(http_resp.status(), 200);
    let body = http_resp.json::<Value>().await.unwrap();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["complete"], json!(true));
    assert_eq!(body["content_kind"], json!("text"));
    assert_eq!(body["content"], json!("fn main() {}\n"));
    assert_eq!(body["digest"], json!(digest));
    assert_eq!(body["binding"]["account"], json!(fixture.username));
    assert_eq!(body["binding"]["session_id"], json!("ses_files_scope"));
    assert_eq!(body["binding"]["environment_id"], json!(env_id));
    assert_eq!(body["binding"]["instance_id"], json!("opencode-work"));
    assert_eq!(body["binding"]["system_account"], json!("alice_os"));
    assert_eq!(body["binding"]["connection_generation"], json!(generation));
    assert_eq!(body["binding"]["root"], json!("/tmp/work/repo"));

    // 5. Reducing owner capabilities removes `files` immediately from existing token.
    set_owner_capabilities(&fixture.db, 1, &["read_targets"]);
    let reduced = client
        .get(server.url(&format!(
            "/api/sessions/ses_files_scope/files/tree?expected_generation={generation}"
        )))
        .bearer_auth(&files_secret)
        .send()
        .await
        .unwrap();
    assert_eq!(reduced.status(), 403);
    assert_eq!(
        reduced.json::<Value>().await.unwrap(),
        json!({"error": "forbidden"})
    );

    // 6. Revoking token returns 401 unauthenticated.
    set_owner_capabilities(
        &fixture.db,
        1,
        &[
            "read_targets",
            "write_sessions",
            "control_interactions",
            "control_stop",
            "manage_tokens",
            "files",
        ],
    );
    let revoke = client
        .post(server.url(&format!("/api/tokens/{files_token_id}/revoke")))
        .header("Cookie", &alice_cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &alice_csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(revoke.status(), 204);
    let after_revoke = client
        .get(server.url(&format!(
            "/api/sessions/ses_files_scope/files/tree?expected_generation={generation}"
        )))
        .bearer_auth(&files_secret)
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), 401);
}

#[tokio::test]
async fn file_request_uses_persisted_session_binding_and_rejects_generation_mismatch() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) =
        pair_environment(&server, &client, &cookie, &csrf, "dev-box", "alice_os").await;
    seed_session(
        &fixture.db,
        1,
        "ses_bound",
        &env_id,
        "opencode-work",
        "/tmp/persisted/workspace",
    );

    // Offline environment returns 409 environment_offline.
    let offline = client
        .get(server.url("/api/sessions/ses_bound/files/tree?expected_generation=1"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(offline.status(), 409);
    assert_eq!(
        offline.json::<Value>().await.unwrap()["error"],
        json!("environment_offline")
    );

    let (daemon_ws1, gen1) = connect_daemon_ws(&server, &fixture.ca.ca_der, &cred).await;

    // Missing or zero expected_generation -> 400 invalid_query.
    for bad_query in [
        "/api/sessions/ses_bound/files/tree",
        "/api/sessions/ses_bound/files/tree?expected_generation=0",
        "/api/sessions/ses_bound/files/tree?expected_generation=1&root=/etc",
        "/api/sessions/ses_bound/files/tree?expected_generation=1&environment_id=env_other",
        "/api/sessions/ses_bound/files/tree?expected_generation=1&depth=9",
        "/api/sessions/ses_bound/files/read?expected_generation=1&path=a.txt&depth=2",
    ] {
        let resp = client
            .get(server.url(bad_query))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{bad_query}");
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            json!("invalid_query"),
            "{bad_query}"
        );
    }

    // Wrong expected_generation -> 409 generation_mismatch.
    let wrong_gen = client
        .get(server.url(&format!(
            "/api/sessions/ses_bound/files/tree?expected_generation={}",
            gen1 + 1
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_gen.status(), 409);
    assert_eq!(
        wrong_gen.json::<Value>().await.unwrap()["error"],
        json!("generation_mismatch")
    );

    // Reconnect Daemon -> generation increments; old generation is rejected, new generation works.
    let (mut daemon_ws2, gen2) = connect_daemon_ws(&server, &fixture.ca.ca_der, &cred).await;
    assert!(gen2 > gen1);
    drop(daemon_ws1);

    let stale = client
        .get(server.url(&format!(
            "/api/sessions/ses_bound/files/tree?expected_generation={gen1}"
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.json::<Value>().await.unwrap()["error"],
        json!("generation_mismatch")
    );

    let req_client = client.clone();
    let cookie_clone = cookie.clone();
    let url = server.url(&format!(
        "/api/sessions/ses_bound/files/tree?expected_generation={gen2}&depth=4"
    ));
    let http_task = tokio::spawn(async move {
        req_client
            .get(url)
            .header("Cookie", cookie_clone)
            .send()
            .await
            .unwrap()
    });
    let frame = next_file_request(&mut daemon_ws2).await;
    assert_eq!(frame["root"], json!("/tmp/persisted/workspace"));
    assert_eq!(frame["expected_generation"], json!(gen2));
    assert_eq!(frame["max_depth"], json!(4));
    let reply = make_ok_tree_response(&frame);
    daemon_ws2
        .send(Message::Text(reply.to_string().into()))
        .await
        .unwrap();
    let ok_resp = http_task.await.unwrap();
    assert_eq!(ok_resp.status(), 200);
    let body = ok_resp.json::<Value>().await.unwrap();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["content_kind"], json!("tree"));
    assert_eq!(body["binding"]["connection_generation"], json!(gen2));
    assert_eq!(body["binding"]["root"], json!("/tmp/persisted/workspace"));
}

#[tokio::test]
async fn server_rejects_git_traversal_and_maps_error_table_and_tampered_responses() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) =
        pair_environment(&server, &client, &cookie, &csrf, "dev-box", "alice_os").await;
    seed_session(
        &fixture.db,
        1,
        "ses_errors",
        &env_id,
        "opencode-work",
        "/tmp/persisted/workspace",
    );
    let (mut daemon_ws, generation) = connect_daemon_ws(&server, &fixture.ca.ca_der, &cred).await;

    // .git paths rejected at Server before reaching Daemon.
    for git_path in [".git", ".git%2FHEAD", "sub%2F.git%2Fconfig"] {
        let resp = client
            .get(server.url(&format!(
                "/api/sessions/ses_errors/files/read?expected_generation={generation}&path={git_path}"
            )))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "{git_path}");
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            json!("git_path_forbidden")
        );
    }

    // Traversal and absolute paths rejected at Server.
    for bad_path in ["..", "..%2Fetc%2Fpasswd", "%2Fetc%2Fpasswd", "a%5Cb"] {
        let resp = client
            .get(server.url(&format!(
                "/api/sessions/ses_errors/files/read?expected_generation={generation}&path={bad_path}"
            )))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{bad_path}");
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            json!("invalid_path")
        );
    }

    // Daemon error codes map to stable HTTP status table.
    for (daemon_err, expected_status) in [
        ("symlink_not_allowed", 403),
        ("non_regular_file", 422),
        ("file_not_found", 404),
        ("permission_denied", 403),
        ("response_too_large", 413),
        ("concurrency_limit_exceeded", 429),
        ("unsupported_platform", 501),
    ] {
        let req_client = client.clone();
        let cookie_clone = cookie.clone();
        let url = server.url(&format!(
            "/api/sessions/ses_errors/files/read?expected_generation={generation}&path=item.txt"
        ));
        let task = tokio::spawn(async move {
            req_client
                .get(url)
                .header("Cookie", cookie_clone)
                .send()
                .await
                .unwrap()
        });
        let frame = next_file_request(&mut daemon_ws).await;
        let reply = json!({
            "type": "file_response",
            "request_id": frame["request_id"],
            "session_id": frame["session_id"],
            "environment_id": frame["environment_id"],
            "instance_id": frame["instance_id"],
            "connection_generation": generation,
            "root": frame["root"],
            "action": "read",
            "path": frame["path"],
            "ok": false,
            "complete": false,
            "truncated": false,
            "nodes": [],
            "error": daemon_err,
        });
        daemon_ws
            .send(Message::Text(reply.to_string().into()))
            .await
            .unwrap();
        let resp = task.await.unwrap();
        assert_eq!(resp.status(), expected_status, "{daemon_err}");
        let body = resp.json::<Value>().await.unwrap();
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["error"], json!(daemon_err));
    }

    // Tampered Daemon response (truncated=true with complete=true) is rejected as 502 target_mismatch.
    let req_client = client.clone();
    let cookie_clone = cookie.clone();
    let url = server.url(&format!(
        "/api/sessions/ses_errors/files/read?expected_generation={generation}&path=item.txt"
    ));
    let task = tokio::spawn(async move {
        req_client
            .get(url)
            .header("Cookie", cookie_clone)
            .send()
            .await
            .unwrap()
    });
    let frame = next_file_request(&mut daemon_ws).await;
    let mut bad_reply = make_ok_read_response(&frame, "abc", &"a".repeat(64));
    bad_reply["truncated"] = json!(true);
    daemon_ws
        .send(Message::Text(bad_reply.to_string().into()))
        .await
        .unwrap();
    let resp = task.await.unwrap();
    assert_eq!(resp.status(), 502);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["error"],
        json!("target_mismatch")
    );
}
