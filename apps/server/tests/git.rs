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
        .json(&json!({"name": "git-test-token", "scopes": scopes}))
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

async fn next_git_request(ws: &mut WsStream) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), ws_receive_json(ws))
            .await
            .expect("git_request timeout");
        if value["type"] == json!("git_request") {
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

fn make_ok_status_response(req: &Value) -> Value {
    json!({
        "type": "git_response",
        "request_id": req["request_id"],
        "session_id": req["session_id"],
        "environment_id": req["environment_id"],
        "instance_id": req["instance_id"],
        "connection_generation": req["expected_generation"],
        "root": req["root"],
        "action": "git_status",
        "path": "",
        "ok": true,
        "complete": true,
        "truncated": false,
        "content_kind": "git_status",
        "repo": {
            "is_worktree": true,
            "branch": "main",
            "head_oid": "1111111111111111111111111111111111111111",
            "unborn": false,
            "clean": false
        },
        "status_entries": [{
            "path": "src/lib.rs",
            "staged": "modified",
            "unstaged": "unmodified",
            "untracked": false,
            "renamed": false,
            "binary": false,
            "submodule": false,
            "invalid_utf8": false
        }],
        "binary": false,
        "submodule": false,
        "renamed": false
    })
}

fn make_ok_diff_response(req: &Value, content: &str, digest: &str) -> Value {
    let scope = req["scope"].as_str().unwrap_or("unstaged");
    let baseline = if scope == "staged" {
        "head_to_index"
    } else {
        "index_to_worktree"
    };
    json!({
        "type": "git_response",
        "request_id": req["request_id"],
        "session_id": req["session_id"],
        "environment_id": req["environment_id"],
        "instance_id": req["instance_id"],
        "connection_generation": req["expected_generation"],
        "root": req["root"],
        "action": "git_diff",
        "path": req["path"],
        "scope": scope,
        "ok": true,
        "complete": true,
        "truncated": false,
        "content_kind": "diff",
        "repo": {
            "is_worktree": false,
            "branch": "main",
            "head_oid": "2222222222222222222222222222222222222222",
            "unborn": false,
            "clean": false
        },
        "baseline": baseline,
        "status_entries": [],
        "content": content,
        "size_bytes": content.len(),
        "digest": digest,
        "binary": false,
        "submodule": false,
        "renamed": false
    })
}

fn make_error_response(req: &Value, error: &str) -> Value {
    let mut obj = json!({
        "type": "git_response",
        "request_id": req["request_id"],
        "session_id": req["session_id"],
        "environment_id": req["environment_id"],
        "instance_id": req["instance_id"],
        "connection_generation": req["expected_generation"],
        "root": req["root"],
        "action": req["action"],
        "path": req["path"],
        "ok": false,
        "complete": false,
        "truncated": false,
        "status_entries": [],
        "binary": false,
        "submodule": false,
        "renamed": false,
        "error": error
    });
    if !req["scope"].is_null() {
        obj["scope"] = req["scope"].clone();
    }
    obj
}

#[tokio::test]
async fn bearer_files_scope_required_for_git_routes() {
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
        "ses_git_scope",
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

    // 1. Bearer missing `files` scope returns 403 forbidden on both status and diff.
    for path in [
        format!("/api/sessions/ses_git_scope/git/status?expected_generation={generation}"),
        format!(
            "/api/sessions/ses_git_scope/git/diff?expected_generation={generation}&scope=staged&path=src%2Flib.rs"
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

    // 2. Non-GET method on Git routes is rejected fail-closed with 403 forbidden.
    let post_resp = client
        .post(server.url(&format!(
            "/api/sessions/ses_git_scope/git/status?expected_generation={generation}"
        )))
        .bearer_auth(&files_secret)
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status(), 403);

    // 3. Bearer + Cookie conflict returns 401 bearer_cookie_conflict.
    let conflict = client
        .get(server.url(&format!(
            "/api/sessions/ses_git_scope/git/status?expected_generation={generation}"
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

    // 4. Bob's Bearer WITH `files` scope gets 404 not_found on Alice's session (binding: null).
    let cross_owner = client
        .get(server.url(&format!(
            "/api/sessions/ses_git_scope/git/status?expected_generation={generation}"
        )))
        .bearer_auth(&bob_files_secret)
        .send()
        .await
        .unwrap();
    assert_eq!(cross_owner.status(), 404);
    let cross_body = cross_owner.json::<Value>().await.unwrap();
    assert_eq!(cross_body["error"], json!("not_found"));
    assert_eq!(cross_body["binding"], Value::Null);

    // 5. Alice's Bearer WITH `files` scope succeeds on /git/status and /git/diff.
    let status_client = client.clone();
    let status_url = server.url(&format!(
        "/api/sessions/ses_git_scope/git/status?expected_generation={generation}"
    ));
    let secret_clone = files_secret.clone();
    let http_task = tokio::spawn(async move {
        status_client
            .get(status_url)
            .bearer_auth(secret_clone)
            .send()
            .await
            .unwrap()
    });
    let daemon_req = next_git_request(&mut daemon_ws).await;
    assert_eq!(daemon_req["action"], json!("git_status"));
    assert_eq!(daemon_req["session_id"], json!("ses_git_scope"));
    assert_eq!(daemon_req["environment_id"], json!(env_id));
    assert_eq!(daemon_req["instance_id"], json!("opencode-work"));
    assert_eq!(daemon_req["expected_system_account"], json!("alice_os"));
    assert_eq!(daemon_req["expected_generation"], json!(generation));
    assert_eq!(daemon_req["root"], json!("/tmp/work/repo"));
    daemon_ws
        .send(Message::Text(
            make_ok_status_response(&daemon_req).to_string().into(),
        ))
        .await
        .unwrap();

    let ok_resp = http_task.await.unwrap();
    assert_eq!(ok_resp.status(), 200);
    let body = ok_resp.json::<Value>().await.unwrap();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["action"], json!("git_status"));
    assert_eq!(body["binding"]["account"], json!(fixture.username));
    assert_eq!(body["binding"]["session_id"], json!("ses_git_scope"));
    assert_eq!(body["binding"]["environment_id"], json!(env_id));
    assert_eq!(body["binding"]["instance_id"], json!("opencode-work"));
    assert_eq!(body["binding"]["system_account"], json!("alice_os"));
    assert_eq!(body["binding"]["connection_generation"], json!(generation));
    assert_eq!(body["binding"]["root"], json!("/tmp/work/repo"));
    assert_eq!(body["repo"]["is_worktree"], json!(true));
    assert_eq!(body["status_entries"][0]["path"], json!("src/lib.rs"));

    // 6. Revoking owner's `files` capability immediately denies existing token with 403.
    set_owner_capabilities(&fixture.db, 1, &["read_targets", "manage_tokens"]);
    let revoked_cap = client
        .get(server.url(&format!(
            "/api/sessions/ses_git_scope/git/diff?expected_generation={generation}&scope=staged"
        )))
        .bearer_auth(&files_secret)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked_cap.status(), 403);
    assert_eq!(
        revoked_cap.json::<Value>().await.unwrap(),
        json!({"error": "forbidden"})
    );

    // 7. Revoking the token itself immediately returns 401 unauthenticated.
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
            "/api/sessions/ses_git_scope/git/status?expected_generation={generation}"
        )))
        .bearer_auth(&files_secret)
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), 401);
}

#[tokio::test]
async fn git_routes_enforce_binding_query_validation_error_mapping_and_response_invariants() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let (env_id, cred) =
        pair_environment(&server, &client, &cookie, &csrf, "dev-box", "alice_os").await;
    seed_session(
        &fixture.db,
        1,
        "ses_git_bind",
        &env_id,
        "opencode-work",
        "/tmp/persisted/repo",
    );

    // 1. Offline environment returns 409 environment_offline with binding attached.
    let offline = client
        .get(server.url("/api/sessions/ses_git_bind/git/status?expected_generation=1"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(offline.status(), 409);
    let offline_body = offline.json::<Value>().await.unwrap();
    assert_eq!(offline_body["error"], json!("environment_offline"));
    assert_eq!(
        offline_body["binding"]["root"],
        json!("/tmp/persisted/repo")
    );

    let (mut daemon_ws, generation) = connect_daemon_ws(&server, &fixture.ca.ca_der, &cred).await;

    // 2. Reject query tampering, unknown keys, bad scope, missing/zero generation.
    for bad_query in [
        "/api/sessions/ses_git_bind/git/status".to_owned(),
        "/api/sessions/ses_git_bind/git/status?expected_generation=0".to_owned(),
        format!("/api/sessions/ses_git_bind/git/status?expected_generation={generation}&root=/etc"),
        format!(
            "/api/sessions/ses_git_bind/git/status?expected_generation={generation}&path=a.txt"
        ),
        format!(
            "/api/sessions/ses_git_bind/git/diff?expected_generation={generation}&scope=HEAD~5"
        ),
        format!(
            "/api/sessions/ses_git_bind/git/diff?expected_generation={generation}&baseline=HEAD~5"
        ),
        format!(
            "/api/sessions/ses_git_bind/git/diff?expected_generation={generation}&expected_generation={generation}"
        ),
    ] {
        let resp = client
            .get(server.url(&bad_query))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{bad_query}");
        let body = resp.json::<Value>().await.unwrap();
        assert_eq!(body["error"], json!("invalid_query"), "{bad_query}");
    }

    // 3. Reject traversal (400 invalid_path) and `.git` paths (403 git_path_forbidden) pre-dispatch.
    let trav = client
        .get(server.url(&format!(
            "/api/sessions/ses_git_bind/git/diff?expected_generation={generation}&path=..%2Fsecret"
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(trav.status(), 400);
    assert_eq!(
        trav.json::<Value>().await.unwrap()["error"],
        json!("invalid_path")
    );

    let dotgit = client
        .get(server.url(&format!(
            "/api/sessions/ses_git_bind/git/diff?expected_generation={generation}&path=.git%2Fconfig"
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(dotgit.status(), 403);
    assert_eq!(
        dotgit.json::<Value>().await.unwrap()["error"],
        json!("git_path_forbidden")
    );

    // 4. Generation mismatch returns 409 generation_mismatch.
    let wrong_gen = client
        .get(server.url(&format!(
            "/api/sessions/ses_git_bind/git/status?expected_generation={}",
            generation + 1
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

    // 5. Successful diff with default scope (`unstaged`) and explicit `staged`.
    let diff_text = "diff --git a/src/lib.rs b/src/lib.rs\n+hello\n";
    let digest = "a".repeat(64);
    let http_client = client.clone();
    let cookie_clone = cookie.clone();
    let url = server.url(&format!(
        "/api/sessions/ses_git_bind/git/diff?expected_generation={generation}&scope=staged&path=src%2Flib.rs"
    ));
    let task = tokio::spawn(async move {
        http_client
            .get(url)
            .header("Cookie", cookie_clone)
            .send()
            .await
            .unwrap()
    });
    let req = next_git_request(&mut daemon_ws).await;
    assert_eq!(req["action"], json!("git_diff"));
    assert_eq!(req["scope"], json!("staged"));
    assert_eq!(req["path"], json!("src/lib.rs"));
    daemon_ws
        .send(Message::Text(
            make_ok_diff_response(&req, diff_text, &digest)
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let diff_resp = task.await.unwrap();
    assert_eq!(diff_resp.status(), 200);
    let diff_body = diff_resp.json::<Value>().await.unwrap();
    assert_eq!(diff_body["ok"], json!(true));
    assert_eq!(diff_body["diff_scope"], json!("staged"));
    assert_eq!(diff_body["baseline"], json!("head_to_index"));
    assert_eq!(diff_body["digest"], json!(digest));
    assert_eq!(diff_body["content"], json!(diff_text));

    // 6. Daemon Git-specific error mapping table.
    for (err_code, expected_status) in [
        ("not_a_git_repository", 422),
        ("git_metadata_outside_root", 403),
        ("git_config_forbidden", 403),
        ("invalid_git_metadata", 422),
        ("git_unavailable", 503),
        ("git_failed", 422),
        ("response_too_large", 413),
    ] {
        let http_client = client.clone();
        let cookie_clone = cookie.clone();
        let url = server.url(&format!(
            "/api/sessions/ses_git_bind/git/status?expected_generation={generation}"
        ));
        let task = tokio::spawn(async move {
            http_client
                .get(url)
                .header("Cookie", cookie_clone)
                .send()
                .await
                .unwrap()
        });
        let req = next_git_request(&mut daemon_ws).await;
        daemon_ws
            .send(Message::Text(
                make_error_response(&req, err_code).to_string().into(),
            ))
            .await
            .unwrap();
        let resp = task.await.unwrap();
        assert_eq!(resp.status(), expected_status, "error={err_code}");
        let body = resp.json::<Value>().await.unwrap();
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["error"], json!(err_code));
    }

    // 7. Tampered Daemon response (raw stderr error or truncated diff with digest) returns 502 target_mismatch.
    for tamper_kind in ["raw_stderr", "truncated_with_digest"] {
        let http_client = client.clone();
        let cookie_clone = cookie.clone();
        let url = server.url(&format!(
            "/api/sessions/ses_git_bind/git/diff?expected_generation={generation}&path=src%2Flib.rs"
        ));
        let task = tokio::spawn(async move {
            http_client
                .get(url)
                .header("Cookie", cookie_clone)
                .send()
                .await
                .unwrap()
        });
        let req = next_git_request(&mut daemon_ws).await;
        let bad_resp = if tamper_kind == "raw_stderr" {
            make_error_response(&req, "fatal: raw stderr leaked /etc/shadow")
        } else {
            let mut r = make_ok_diff_response(&req, diff_text, &digest);
            r["complete"] = json!(false);
            r["truncated"] = json!(true);
            r["truncation_reason"] = json!("max_bytes");
            r
        };
        daemon_ws
            .send(Message::Text(bad_resp.to_string().into()))
            .await
            .unwrap();
        let resp = task.await.unwrap();
        assert_eq!(resp.status(), 502, "tamper={tamper_kind}");
        let body = resp.json::<Value>().await.unwrap();
        assert_eq!(body["error"], json!("target_mismatch"));
    }
}
