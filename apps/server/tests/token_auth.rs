mod common;

use common::*;
use serde_json::{Value, json};

async fn create_token(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    scopes: Value,
) -> reqwest::Response {
    client
        .post(server.url("/api/tokens"))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .json(&json!({"name": "local CLI", "scopes": scopes}))
        .send()
        .await
        .unwrap()
}

fn set_owner_capabilities(db: &std::path::Path, capabilities: &[&str]) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "UPDATE accounts SET capabilities = ?1 WHERE id = 1",
        rusqlite::params![serde_json::to_string(capabilities).unwrap()],
    )
    .unwrap();
}

async fn create_token_ok(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    scopes: Value,
) -> Value {
    let response = create_token(server, client, cookie, csrf, scopes).await;
    assert_eq!(response.status(), 201);
    response.json::<Value>().await.unwrap()
}

#[tokio::test]
async fn token_create_list_revoke_and_secret_is_one_time() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let created = create_token(&server, &client, &cookie, &csrf, json!(["read_targets"])).await;
    assert_eq!(created.status(), 201);
    let created_body = created.json::<Value>().await.unwrap();
    let secret = created_body["secret"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("clw_token_"));
    assert_eq!(created_body["token"]["name"], "local CLI");
    assert_eq!(created_body["token"]["scopes"], json!(["read_targets"]));
    assert_eq!(created_body["token"]["revoked_at"], Value::Null);
    let created_at = created_body["token"]["created_at"].as_i64().unwrap();
    let expires_at = created_body["token"]["expires_at"].as_i64().unwrap();
    assert_eq!(expires_at - created_at, 300);
    let token_id = created_body["token"]["id"].as_str().unwrap().to_owned();

    let db_bytes = std::fs::read(&fixture.db).unwrap();
    assert!(
        !db_bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()),
        "SQLite must contain only the token digest"
    );
    let digest = clowder_server::auth::hash_token(&secret);
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    let stored_hash: Vec<u8> = conn
        .query_row(
            "SELECT token_hash FROM external_tokens WHERE id = ?1",
            rusqlite::params![token_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_hash, digest);

    let listed = client
        .get(server.url("/api/tokens"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    let listed_body = listed.json::<Value>().await.unwrap();
    assert_eq!(listed_body["tokens"].as_array().unwrap().len(), 1);
    assert_eq!(listed_body["tokens"][0]["id"], token_id);
    assert!(listed_body.to_string().find(&secret).is_none());

    let revoked = client
        .post(server.url(&format!("/api/tokens/{token_id}/revoke")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 204);
    assert!(server.logs().find(&secret).is_none());

    let replayed_revoke = client
        .post(server.url(&format!("/api/tokens/{token_id}/revoke")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(replayed_revoke.status(), 409);
    assert_eq!(
        replayed_revoke.json::<Value>().await.unwrap(),
        json!({"error": "token_revoked"})
    );
}

#[tokio::test]
async fn token_management_scope_cannot_mint_broader_token() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let caller = create_token_ok(
        &server,
        &client,
        &cookie,
        &csrf,
        json!(["manage_tokens", "read_targets"]),
    )
    .await;
    let secret = caller["secret"].as_str().unwrap();

    let broader = client
        .post(server.url("/api/tokens"))
        .bearer_auth(secret)
        .json(&json!({"name": "escalation", "scopes": ["manage_tokens", "write_sessions"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(broader.status(), 403);
    assert_eq!(
        broader.json::<Value>().await.unwrap(),
        json!({"error": "forbidden"})
    );

    let full = client
        .post(server.url("/api/tokens"))
        .bearer_auth(secret)
        .json(&json!({"name": "bounded child", "scopes": "all"}))
        .send()
        .await
        .unwrap();
    assert_eq!(full.status(), 201);
    let full = full.json::<Value>().await.unwrap();
    assert_eq!(
        full["token"]["scopes"],
        json!(["read_targets", "manage_tokens"])
    );
}

#[tokio::test]
async fn token_scope_cannot_exceed_owner() {
    let fixture = Fixture::new();
    set_owner_capabilities(&fixture.db, &["read_targets"]);
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let response = create_token(&server, &client, &cookie, &csrf, json!(["write_sessions"])).await;
    assert_eq!(response.status(), 403);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": "forbidden"})
    );
    let tokens = client
        .get(server.url("/api/tokens"))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(tokens["tokens"], json!([]));
}

#[tokio::test]
async fn full_scope_token_is_creation_snapshot_and_effective_scope_intersects_owner() {
    let fixture = Fixture::new();
    set_owner_capabilities(&fixture.db, &["read_targets"]);
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let created = create_token_ok(&server, &client, &cookie, &csrf, json!("all")).await;
    assert_eq!(created["token"]["scopes"], json!(["read_targets"]));
    let secret = created["secret"].as_str().unwrap();

    set_owner_capabilities(
        &fixture.db,
        &[
            "read_targets",
            "write_sessions",
            "control_interactions",
            "control_stop",
            "manage_tokens",
        ],
    );
    let read = client
        .get(server.url("/api/environments"))
        .bearer_auth(secret)
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), 200);
    let future_capability = client
        .post(server.url("/api/sessions"))
        .bearer_auth(secret)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(future_capability.status(), 403);

    set_owner_capabilities(&fixture.db, &[]);
    let reduced = client
        .get(server.url("/api/environments"))
        .bearer_auth(secret)
        .send()
        .await
        .unwrap();
    assert_eq!(reduced.status(), 403);
}

#[tokio::test]
async fn bearer_cookie_conflict_and_browser_mutation_csrf_are_enforced() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let created = create_token_ok(&server, &client, &cookie, &csrf, json!(["read_targets"])).await;
    let secret = created["secret"].as_str().unwrap();

    let conflict = client
        .get(server.url("/api/environments"))
        .bearer_auth(secret)
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 401);
    assert_eq!(
        conflict.json::<Value>().await.unwrap(),
        json!({"error": "bearer_cookie_conflict"})
    );

    for (origin, csrf_header) in [(None, Some(csrf.as_str())), (Some(server.origin()), None)] {
        let mut request = client
            .post(server.url("/api/tokens"))
            .header("Cookie", &cookie)
            .json(&json!({"name": "CSRF", "scopes": ["read_targets"]}));
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        if let Some(csrf) = csrf_header {
            request = request.header("X-CSRF-Token", csrf);
        }
        assert_eq!(request.send().await.unwrap().status(), 403);
    }

    let invalid = client
        .get(server.url("/api/environments"))
        .bearer_auth("clw_token_invalid-invalid-invalid-invalid-invalid")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 401);
}

#[tokio::test]
async fn capability_catalog_registers_bot_and_delegation_scopes() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let catalog = client
        .get(server.url("/api/capabilities"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(catalog.status(), 200);
    let catalog = catalog.json::<Value>().await.unwrap();
    let entries = catalog["capabilities"].as_array().unwrap();
    assert_eq!(entries.len(), 8);
    for name in [
        "read_targets",
        "write_sessions",
        "control_interactions",
        "control_stop",
        "manage_tokens",
        "files",
        "bot",
        "delegation",
    ] {
        assert!(
            entries
                .iter()
                .any(|entry| { entry["name"] == name && entry["implemented"] == true })
        );
    }
    let bot = create_token(&server, &client, &cookie, &csrf, json!(["bot"])).await;
    assert_eq!(bot.status(), 201);
    let delegation = create_token(&server, &client, &cookie, &csrf, json!(["delegation"])).await;
    assert_eq!(delegation.status(), 201);
    let explicit_all = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        json!([
            "read_targets",
            "write_sessions",
            "control_interactions",
            "control_stop",
            "manage_tokens",
            "files",
            "bot",
            "delegation"
        ]),
    )
    .await;
    assert_eq!(explicit_all.status(), 201);
    let explicit_all = explicit_all.json::<Value>().await.unwrap();
    assert_eq!(explicit_all["token"]["scopes"].as_array().unwrap().len(), 8);
    let all = create_token(&server, &client, &cookie, &csrf, json!("all")).await;
    assert_eq!(all.status(), 201);
    let all = all.json::<Value>().await.unwrap();
    assert!(
        all["token"]["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|scope| scope == "bot")
    );
    assert!(
        all["token"]["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|scope| scope == "delegation")
    );
    let unknown = create_token(&server, &client, &cookie, &csrf, json!(["unknown_scope"])).await;
    assert_eq!(unknown.status(), 422);
    assert_eq!(
        unknown.json::<Value>().await.unwrap(),
        json!({"error": "invalid_scope"})
    );
}

#[tokio::test]
async fn route_scopes_allow_and_deny_implemented_entries() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let mut secrets = std::collections::BTreeMap::new();
    for (key, scopes) in [
        ("read", json!(["read_targets"])),
        ("write", json!(["write_sessions"])),
        ("interaction", json!(["control_interactions"])),
        ("stop", json!(["control_stop"])),
        ("manage", json!(["manage_tokens"])),
        ("bot", json!(["bot"])),
    ] {
        let created = create_token_ok(&server, &client, &cookie, &csrf, scopes).await;
        secrets.insert(key, created["secret"].as_str().unwrap().to_owned());
    }
    let send = |method: &str, path: &str, key: &str| {
        let client = client.clone();
        let url = server.url(path);
        let secret = secrets[key].clone();
        let request = match method {
            "GET" => client.get(url),
            "POST" => client.post(url).json(&json!({})),
            _ => unreachable!(),
        };
        async move { request.bearer_auth(secret).send().await.unwrap() }
    };

    assert_eq!(send("GET", "/api/environments", "read").await.status(), 200);
    assert_eq!(
        send("GET", "/api/environments/env/schedulability", "read")
            .await
            .status(),
        404
    );
    assert_eq!(
        send("GET", "/api/environments/env/instances", "read")
            .await
            .status(),
        404
    );
    assert_eq!(send("GET", "/api/sessions", "read").await.status(), 200);
    assert_eq!(
        send("GET", "/api/sessions/missing", "read").await.status(),
        404
    );
    assert_eq!(
        send("GET", "/api/sessions/missing/events", "read")
            .await
            .status(),
        404
    );
    assert_eq!(
        send("GET", "/api/requests/missing", "read").await.status(),
        404
    );
    assert_eq!(
        send("POST", "/api/environments/env/target/check", "read")
            .await
            .status(),
        400
    );
    assert_eq!(send("POST", "/api/sessions", "read").await.status(), 403);
    assert_eq!(
        send("POST", "/api/sessions/ses/interactions/item/reply", "read")
            .await
            .status(),
        403
    );
    assert_eq!(
        send("POST", "/api/sessions/ses/stop", "read")
            .await
            .status(),
        403
    );

    assert_eq!(send("POST", "/api/sessions", "write").await.status(), 400);
    assert_eq!(send("GET", "/api/sessions", "write").await.status(), 403);
    assert_eq!(
        send("GET", "/api/requests/missing", "write").await.status(),
        403
    );
    assert_eq!(
        send(
            "POST",
            "/api/sessions/ses/interactions/item/reply",
            "interaction"
        )
        .await
        .status(),
        400
    );
    assert_eq!(
        send("GET", "/api/sessions", "interaction").await.status(),
        403
    );
    assert_eq!(
        send("POST", "/api/sessions/ses/stop", "stop")
            .await
            .status(),
        400
    );
    assert_eq!(send("GET", "/api/environments", "stop").await.status(), 403);

    assert_eq!(send("GET", "/api/tokens", "manage").await.status(), 200);
    assert_eq!(
        send("GET", "/api/capabilities", "manage").await.status(),
        200
    );
    assert_eq!(
        send("POST", "/api/tokens/missing/revoke", "manage")
            .await
            .status(),
        404
    );
    assert_eq!(
        send("GET", "/api/environments", "manage").await.status(),
        403
    );
    assert_eq!(send("GET", "/api/bots", "bot").await.status(), 200);
    assert_eq!(send("POST", "/api/bots", "bot").await.status(), 400);
    assert_eq!(send("GET", "/api/bots/missing", "bot").await.status(), 404);
    assert_eq!(send("GET", "/api/bots", "read").await.status(), 403);
    assert_eq!(send("POST", "/api/bots", "read").await.status(), 403);
    assert_eq!(send("GET", "/api/bots/missing", "read").await.status(), 403);
    for path in ["/api/environments", "/api/sessions", "/api/tokens"] {
        assert_eq!(send("GET", path, "bot").await.status(), 403, "GET {path}");
    }
    assert_eq!(
        send("GET", "/api/not-registered", "manage").await.status(),
        403
    );
}

fn seed_accepted_request(db: &std::path::Path) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO environments (id, name, created_at) VALUES ('env_accepted', 'test', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO chat_sessions
            (id, account_id, environment_id, instance_id, directory, canonical_directory,
             provider_id, model_id, variant, created_at, updated_at)
         VALUES ('ses_accepted', 1, 'env_accepted', 'opencode', '/tmp/work', '/tmp/work',
                 'provider', 'model', 'default', 1, 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO chat_requests
            (request_id, session_id, account_id, environment_id, instance_id, directory,
             canonical_directory, provider_id, model_id, variant, text, references_json,
             state, attempt_id, created_at, updated_at)
         VALUES ('req_accepted_00001', 'ses_accepted', 1, 'env_accepted', 'opencode',
                 '/tmp/work', '/tmp/work', 'provider', 'model', 'default', 'synthetic',
                 '[]', 'accepted', 'att_accepted', 1, 1)",
        [],
    )
    .unwrap();
}

#[tokio::test]
async fn bearer_cannot_access_daemon_browser_only_or_device_confirmation_routes() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let created = create_token_ok(&server, &client, &cookie, &csrf, json!("all")).await;
    let secret = created["secret"].as_str().unwrap();

    for path in [
        "/api/pairing",
        "/api/auth/session",
        "/api/auth/logout",
        "/api/ws",
        "/api/device/flow/confirm",
        "/api/not-registered",
    ] {
        let response = client
            .get(server.url(path))
            .bearer_auth(secret)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "GET {path}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error": "forbidden"}),
            "GET {path}"
        );
    }

    let ticket = server.url("/api/github/ticket");
    for request in [
        client.post(&ticket).bearer_auth(secret),
        client
            .post(&ticket)
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf),
    ] {
        // Even a browser login cannot opt an ordinary installation into the trial.
        let response = request.json(&json!({})).send().await.unwrap();
        assert_eq!(response.status(), 403);
    }

    let daemon = client
        .post(server.url("/api/daemon/pairing/status"))
        .bearer_auth(secret)
        .json(&json!({"claim_credential": "not-a-daemon-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(daemon.status(), 403);
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("wss://{}/api/daemon/ws", server.addr)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {secret}").parse().unwrap());
    let connector = tokio_tungstenite::Connector::Rustls(rustls_client_config(&fixture.ca.ca_der));
    let error =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await
            .expect_err("external token must not authenticate as a Daemon");
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 401)
        }
        other => panic!("expected Daemon handshake rejection, got {other:?}"),
    }
}

#[tokio::test]
async fn revocation_rejects_immediately_and_preserves_accepted_request() {
    let fixture = Fixture::new();
    seed_accepted_request(&fixture.db);
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let created = create_token_ok(&server, &client, &cookie, &csrf, json!(["read_targets"])).await;
    let secret = created["secret"].as_str().unwrap();
    let token_id = created["token"]["id"].as_str().unwrap();

    let before = client
        .get(server.url("/api/sessions/ses_accepted"))
        .bearer_auth(secret)
        .send()
        .await
        .unwrap();
    assert_eq!(before.status(), 200);
    assert_eq!(
        before.json::<Value>().await.unwrap()["requests"][0]["state"],
        "accepted"
    );

    let revoked = client
        .post(server.url(&format!("/api/tokens/{token_id}/revoke")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 204);

    let after = client
        .get(server.url("/api/sessions/ses_accepted"))
        .bearer_auth(secret)
        .send()
        .await
        .unwrap();
    assert_eq!(after.status(), 401);
    let authoritative = client
        .get(server.url("/api/sessions/ses_accepted"))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(authoritative.status(), 200);
    assert_eq!(
        authoritative.json::<Value>().await.unwrap()["requests"][0]["state"],
        "accepted"
    );
}

#[tokio::test]
async fn active_token_limit_is_atomic_under_concurrent_create() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let mut tasks = Vec::new();
    for index in 0..12 {
        let client = client.clone();
        let url = server.url("/api/tokens");
        let origin = server.origin();
        let cookie = cookie.clone();
        let csrf = csrf.clone();
        tasks.push(tokio::spawn(async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("Origin", origin)
                .header("X-CSRF-Token", csrf)
                .json(&json!({"name": format!("token {index}"), "scopes": ["read_targets"]}))
                .send()
                .await
                .unwrap()
        }));
    }
    let mut created = 0;
    let mut limited = 0;
    for task in tasks {
        let response = task.await.unwrap();
        match response.status().as_u16() {
            201 => {
                created += 1;
                assert!(response.json::<Value>().await.unwrap()["secret"].is_string());
            }
            409 => {
                limited += 1;
                assert_eq!(
                    response.json::<Value>().await.unwrap(),
                    json!({"error": "token_limit_reached"})
                );
            }
            status => panic!("unexpected create status {status}"),
        }
    }
    assert_eq!(created, 8);
    assert_eq!(limited, 4);
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    let active: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM external_tokens WHERE revoked_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active, 8);
}

#[tokio::test]
async fn revoke_race_has_one_winner() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let created = create_token_ok(&server, &client, &cookie, &csrf, json!(["read_targets"])).await;
    let id = created["token"]["id"].as_str().unwrap();
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let client = client.clone();
        let url = server.url(&format!("/api/tokens/{id}/revoke"));
        let origin = server.origin();
        let cookie = cookie.clone();
        let csrf = csrf.clone();
        tasks.push(tokio::spawn(async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("Origin", origin)
                .header("X-CSRF-Token", csrf)
                .send()
                .await
                .unwrap()
        }));
    }
    let mut winners = 0;
    let mut losers = 0;
    for task in tasks {
        let response = task.await.unwrap();
        match response.status().as_u16() {
            204 => winners += 1,
            409 => {
                losers += 1;
                assert_eq!(
                    response.json::<Value>().await.unwrap(),
                    json!({"error": "token_revoked"})
                );
            }
            status => panic!("unexpected revoke status {status}"),
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(losers, 5);
}

#[tokio::test]
async fn token_create_revoke_and_validation_rate_limits_are_bounded() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    for attempt in 0..16 {
        let response = client
            .post(server.url("/api/tokens"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"name": "", "scopes": ["read_targets"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 422, "create attempt {attempt}");
    }
    let limited = client
        .post(server.url("/api/tokens"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"name": "valid", "scopes": ["read_targets"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status(), 429);
    assert!(limited.headers().contains_key("retry-after"));

    for attempt in 0..32 {
        let response = client
            .post(server.url("/api/tokens/missing/revoke"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "revoke attempt {attempt}");
    }
    let limited = client
        .post(server.url("/api/tokens/missing/revoke"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status(), 429);

    for attempt in 0..120 {
        let authorization = if attempt % 2 == 0 {
            format!("Bearer clw_token_rate_limit_invalid_{attempt:032}")
        } else {
            format!("Basic malformed-{attempt}")
        };
        let response = client
            .get(server.url("/api/environments"))
            .header("Authorization", authorization)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401, "validation attempt {attempt}");
    }
    let limited = client
        .get(server.url("/api/environments"))
        .header("Authorization", "Basic malformed-after-limit")
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status(), 429);
    assert_eq!(
        limited.json::<Value>().await.unwrap(),
        json!({"error": "too_many_attempts"})
    );
}

#[tokio::test]
async fn owner_isolation_and_expiry_use_persistent_store_state() {
    let fixture = Fixture::new();
    seed_accepted_request(&fixture.db);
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
    let alice = create_token_ok(
        &server,
        &client,
        &alice_cookie,
        &alice_csrf,
        json!(["read_targets"]),
    )
    .await;
    let alice_id = alice["token"]["id"].as_str().unwrap();
    let alice_secret = alice["secret"].as_str().unwrap();
    let bob = create_token_ok(
        &server,
        &client,
        &bob_cookie,
        &bob_csrf,
        json!(["read_targets"]),
    )
    .await;
    let bob_secret = bob["secret"].as_str().unwrap();

    let bob_list = client
        .get(server.url("/api/tokens"))
        .header("Cookie", &bob_cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(bob_list["tokens"].as_array().unwrap().len(), 1);
    assert_ne!(bob_list["tokens"][0]["id"], alice_id);
    let cross_revoke = client
        .post(server.url(&format!("/api/tokens/{alice_id}/revoke")))
        .header("Cookie", &bob_cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &bob_csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(cross_revoke.status(), 404);

    assert_eq!(
        client
            .get(server.url("/api/sessions/ses_accepted"))
            .bearer_auth(alice_secret)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .get(server.url("/api/sessions/ses_accepted"))
            .bearer_auth(bob_secret)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE external_tokens SET expires_at = 0 WHERE id = ?1",
            rusqlite::params![alice_id],
        )
        .unwrap();
    }
    assert_eq!(
        client
            .get(server.url("/api/environments"))
            .bearer_auth(alice_secret)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
}
