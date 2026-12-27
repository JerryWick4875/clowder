mod common;

use std::path::Path;
use std::time::Duration;

use common::*;
use futures_util::SinkExt;
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;

async fn get_with_cookie(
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

async fn logout(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: Option<&str>,
    csrf: Option<&str>,
    origin: Option<&str>,
) -> reqwest::Response {
    let mut request = client.post(server.url("/api/auth/logout"));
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

#[tokio::test]
async fn unauthenticated_private_rest_and_websocket_are_rejected() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();

    // The public Web shell is served, but every private API route denies by default.
    assert_eq!(
        client.get(server.url("/")).send().await.unwrap().status(),
        200
    );
    for (method, path) in [
        ("GET", "/api/environments"),
        ("GET", "/api/auth/session"),
        ("GET", "/api/private"),
        ("GET", "/api/ws"),
        ("POST", "/api/init"),
        ("POST", "/api/setup"),
        ("POST", "/api/auth/logout"),
    ] {
        let response = if method == "GET" {
            client
                .get(server.url(path))
                .header("Origin", server.origin())
                .send()
                .await
                .unwrap()
        } else {
            client
                .post(server.url(path))
                .header("Origin", server.origin())
                .json(&json!({ "username": "alice", "password": "correct horse battery" }))
                .send()
                .await
                .unwrap()
        };
        assert_eq!(response.status(), 401, "{method} {path}");
        assert!(
            set_cookies(&response).is_empty(),
            "{method} {path} must not set cookies"
        );
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(
            body,
            json!({ "error": "unauthenticated" }),
            "{method} {path}"
        );
    }

    // WebSocket handshake requires a valid session and same-origin headers.
    let err = ws_connect(
        &server,
        &fixture.ca.ca_der,
        None,
        Some(&server.origin()),
        None,
    )
    .await
    .expect_err("unauthenticated websocket must be rejected");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected HTTP 401 handshake failure, got {other:?}"),
    }
    let err = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some("clowder_session=invalid-token"),
        Some(&server.origin()),
        None,
    )
    .await
    .expect_err("invalid session websocket must be rejected");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected HTTP 401 handshake failure, got {other:?}"),
    }
}

#[tokio::test]
async fn login_errors_are_unified_and_origin_is_required() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();

    let wrong_password = client
        .post(server.url("/api/auth/login"))
        .header("Origin", server.origin())
        .json(&json!({ "username": "alice", "password": "wrong password" }))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_password.status(), 401);
    let wrong_password_body = wrong_password.bytes().await.unwrap();
    assert_eq!(
        &wrong_password_body[..],
        br#"{"error":"invalid_credentials"}"#,
        "wrong password response must be unified"
    );

    let wrong_user = client
        .post(server.url("/api/auth/login"))
        .header("Origin", server.origin())
        .json(&json!({ "username": "nobody", "password": "wrong password" }))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_user.status(), 401);
    assert!(set_cookies(&wrong_user).is_empty());
    let wrong_user_body = wrong_user.bytes().await.unwrap();
    assert_eq!(
        wrong_user_body, wrong_password_body,
        "unknown user and wrong password must be indistinguishable"
    );

    // Missing or cross-origin Origin/Sec-Fetch-Site is rejected before touching credentials.
    for (origin, site) in [
        (None, None),
        (Some("https://evil.example"), None),
        (Some(server.origin().as_str()), Some("cross-site")),
    ] {
        let mut request = client
            .post(server.url("/api/auth/login"))
            .json(&json!({ "username": "alice", "password": fixture.password }));
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        if let Some(site) = site {
            request = request.header("Sec-Fetch-Site", site);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 403, "origin={origin:?} site={site:?}");
        assert!(set_cookies(&response).is_empty());
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            json!({ "error": "cross_origin" })
        );
    }

    // Oversized login bodies are bounded.
    let oversized = "x".repeat(16 * 1024);
    let response = client
        .post(server.url("/api/auth/login"))
        .header("Origin", server.origin())
        .json(&json!({ "username": "alice", "password": oversized }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 413);
}

#[tokio::test]
async fn login_sets_secure_cookie_and_returns_real_empty_environments() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();

    let response = client
        .post(server.url("/api/auth/login"))
        .header("Origin", server.origin())
        .json(&json!({ "username": fixture.username, "password": fixture.password }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.version(),
        reqwest::Version::HTTP_2,
        "browser-like HTTP/2 requests must pass the origin check"
    );
    let status = response.status();
    let set_cookie = set_cookies(&response);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["account"]["username"], json!(fixture.username));
    assert!(body.get("password").is_none());
    let csrf_token = body["csrf_token"].as_str().expect("csrf token").to_owned();
    assert!(csrf_token.len() >= 40);
    assert!(!csrf_token.contains(&fixture.password));

    let session_cookie = set_cookie
        .iter()
        .find(|cookie| cookie.starts_with("clowder_session="))
        .unwrap_or_else(|| panic!("missing session cookie: {set_cookie:?}"));
    for required in [
        "HttpOnly",
        "Secure",
        "SameSite=Strict",
        "Path=/",
        "Max-Age=43200",
    ] {
        assert!(
            session_cookie.contains(required),
            "session cookie missing {required}: {session_cookie}"
        );
    }
    let session_pair = cookie_pair(&set_cookie, "clowder_session").unwrap();
    let session_token = session_pair.strip_prefix("clowder_session=").unwrap();
    assert!(session_token.len() >= 40);
    assert_ne!(session_token, fixture.password);

    let csrf_cookie = set_cookie
        .iter()
        .find(|cookie| cookie.starts_with("clowder_csrf="))
        .unwrap_or_else(|| panic!("missing csrf cookie: {set_cookie:?}"));
    for required in ["Secure", "SameSite=Strict", "Path=/", "Max-Age=43200"] {
        assert!(
            csrf_cookie.contains(required),
            "csrf cookie missing {required}: {csrf_cookie}"
        );
    }
    assert!(!csrf_cookie.contains("HttpOnly"));
    assert_eq!(
        cookie_pair(&set_cookie, "clowder_csrf").unwrap(),
        format!("clowder_csrf={csrf_token}")
    );

    // The session cookie value is stored only as a hash in SQLite.
    let db_bytes = std::fs::read(&fixture.db).unwrap();
    assert!(
        !db_bytes
            .windows(session_token.len())
            .any(|window| window == session_token.as_bytes()),
        "raw session token must not be persisted in SQLite"
    );

    let session = get_with_cookie(&server, &client, "/api/auth/session", Some(&session_pair)).await;
    assert_eq!(session.status(), 200);
    let session_body: serde_json::Value = session.json().await.unwrap();
    assert_eq!(session_body["account"]["username"], json!(fixture.username));
    assert_eq!(session_body["csrf_token"], json!(csrf_token));

    let environments =
        get_with_cookie(&server, &client, "/api/environments", Some(&session_pair)).await;
    assert_eq!(environments.status(), 200);
    assert_eq!(
        environments.json::<serde_json::Value>().await.unwrap(),
        json!({ "environments": [] })
    );

    let private_unknown =
        get_with_cookie(&server, &client, "/api/private", Some(&session_pair)).await;
    assert_eq!(private_unknown.status(), 404);
    assert_eq!(
        private_unknown.json::<serde_json::Value>().await.unwrap(),
        json!({ "error": "not_found" })
    );
}

#[tokio::test]
async fn logout_revokes_old_session_and_closes_same_session_websockets() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();

    let (cookie_a, csrf_a, _) =
        login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (cookie_b, csrf_b, _) =
        login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let (mut ws_a1, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_a),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws_a1).await,
        json!({ "type": "ready" })
    );
    assert_eq!(
        ws_receive_json(&mut ws_a1).await["type"],
        json!("directory")
    );
    let (mut ws_a2, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_a),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        ws_receive_json(&mut ws_a2).await,
        json!({ "type": "ready" })
    );
    assert_eq!(
        ws_receive_json(&mut ws_a2).await["type"],
        json!("directory")
    );
    let (mut ws_b, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_b),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut ws_b).await, json!({ "type": "ready" }));
    assert_eq!(ws_receive_json(&mut ws_b).await["type"], json!("directory"));

    // CSRF token and same-origin are both required for logout.
    let no_csrf = logout(
        &server,
        &client,
        Some(&cookie_a),
        None,
        Some(&server.origin()),
    )
    .await;
    assert_eq!(no_csrf.status(), 403);
    let bad_csrf = logout(
        &server,
        &client,
        Some(&cookie_a),
        Some("wrong"),
        Some(&server.origin()),
    )
    .await;
    assert_eq!(bad_csrf.status(), 403);
    let cross_origin = logout(
        &server,
        &client,
        Some(&cookie_a),
        Some(&csrf_a),
        Some("https://evil.example"),
    )
    .await;
    assert_eq!(cross_origin.status(), 403);
    let missing_origin = logout(&server, &client, Some(&cookie_a), Some(&csrf_a), None).await;
    assert_eq!(missing_origin.status(), 403);
    assert_eq!(
        get_with_cookie(&server, &client, "/api/environments", Some(&cookie_a))
            .await
            .status(),
        200,
        "failed logout attempts must not revoke the session"
    );

    let started = std::time::Instant::now();
    let ok = logout(
        &server,
        &client,
        Some(&cookie_a),
        Some(&csrf_a),
        Some(&server.origin()),
    )
    .await;
    assert_eq!(ok.status(), 204);
    let cleared = set_cookies(&ok);
    assert!(
        cleared
            .iter()
            .any(|cookie| cookie.starts_with("clowder_session=;") && cookie.contains("Max-Age=0")),
        "logout must clear session cookie: {cleared:?}"
    );

    // Old REST and new WS handshakes with the revoked cookie are rejected.
    assert_eq!(
        get_with_cookie(&server, &client, "/api/environments", Some(&cookie_a))
            .await
            .status(),
        401
    );
    assert_eq!(
        get_with_cookie(&server, &client, "/api/auth/session", Some(&cookie_a))
            .await
            .status(),
        401
    );
    let err = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_a),
        Some(&server.origin()),
        None,
    )
    .await
    .expect_err("revoked session must not open new websocket");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => assert_eq!(response.status(), 401),
        other => panic!("expected HTTP 401, got {other:?}"),
    }

    // Already-open WebSockets for the revoked session close promptly without data.
    ws_expect_close(&mut ws_a1, 4401).await;
    ws_expect_close(&mut ws_a2, 4401).await;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "websocket revocation should be prompt"
    );

    // A different login session stays active and can still exchange frames.
    ws_b.send(Message::text("ping")).await.unwrap();
    assert_eq!(ws_receive_json(&mut ws_b).await, json!({ "type": "pong" }));
    assert_eq!(
        get_with_cookie(&server, &client, "/api/environments", Some(&cookie_b))
            .await
            .status(),
        200
    );
    let ok_b = logout(
        &server,
        &client,
        Some(&cookie_b),
        Some(&csrf_b),
        Some(&server.origin()),
    )
    .await;
    assert_eq!(ok_b.status(), 204);
    ws_expect_close(&mut ws_b, 4401).await;
}

#[tokio::test]
async fn login_rate_limit_blocks_online_guessing_and_unknown_users_equally() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();

    for attempt in 0..5 {
        let (status, body, cookies) =
            login(&server, &client, &fixture.username, "wrong password").await;
        assert_eq!(status, 401, "attempt {attempt}: {body}");
        assert_eq!(body, json!({ "error": "invalid_credentials" }));
        assert!(cookies.is_empty());
    }

    let (status, body, cookies) =
        login(&server, &client, &fixture.username, &fixture.password).await;
    assert_eq!(
        status, 429,
        "rate limit should block further attempts: {body}"
    );
    assert_eq!(body, json!({ "error": "too_many_attempts" }));
    assert!(cookies.is_empty());

    // Rate limiting is keyed by source address, not account name, so it does not reveal users.
    let response = client
        .post(server.url("/api/auth/login"))
        .header("Origin", server.origin())
        .json(&json!({ "username": "nobody", "password": "wrong password" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let retry_after: u64 = response
        .headers()
        .get("retry-after")
        .expect("Retry-After header")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(retry_after > 0);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        json!({ "error": "too_many_attempts" })
    );
}

fn assert_login_session_ttl(db: &Path, token: &str, expected_ttl_secs: i64) {
    let token_hash = clowder_server::auth::hash_token(token);
    let conn = rusqlite::Connection::open(db).unwrap();
    let (created_at, expires_at): (i64, i64) = conn
        .query_row(
            "SELECT created_at, expires_at FROM login_sessions WHERE token_hash = ?1",
            rusqlite::params![token_hash.as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        expires_at - created_at,
        expected_ttl_secs,
        "login session expiry must derive from the configured TTL"
    );
}

fn expire_login_session(db: &Path, token: &str) {
    let token_hash = clowder_server::auth::hash_token(token);
    let conn = rusqlite::Connection::open(db).unwrap();
    let changed = conn
        .execute(
            "UPDATE login_sessions SET expires_at = 0 WHERE token_hash = ?1",
            rusqlite::params![token_hash.as_slice()],
        )
        .unwrap();
    assert_eq!(changed, 1, "login session must exist to be expired");
}

#[tokio::test]
async fn login_session_expires_after_its_configured_lifetime() {
    let fixture = Fixture::new();
    const SESSION_TTL_SECS: u64 = 600;
    let server = fixture.start_with(
        None,
        vec![(
            "CLOWDER_SESSION_TTL_SECS".to_owned(),
            SESSION_TTL_SECS.to_string(),
        )],
    );
    let client = fixture.client();
    let (status, body, cookies) =
        login(&server, &client, &fixture.username, &fixture.password).await;
    assert_eq!(status, 200);
    let session = cookie_pair(&cookies, "clowder_session").unwrap();
    assert!(cookies.iter().any(|cookie| {
        cookie.starts_with("clowder_session=")
            && cookie.contains(&format!("Max-Age={SESSION_TTL_SECS}"))
    }));
    let session_token = session.strip_prefix("clowder_session=").unwrap();
    let csrf = body["csrf_token"].as_str().unwrap();
    assert_eq!(
        get_with_cookie(&server, &client, "/api/environments", Some(&session))
            .await
            .status(),
        200
    );

    let (mut ws, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&session),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut ws).await, json!({ "type": "ready" }));
    assert_eq!(ws_receive_json(&mut ws).await["type"], json!("directory"));

    assert_login_session_ttl(&fixture.db, session_token, SESSION_TTL_SECS as i64);
    expire_login_session(&fixture.db, session_token);
    assert_eq!(
        get_with_cookie(&server, &client, "/api/environments", Some(&session))
            .await
            .status(),
        401
    );
    ws_expect_close(&mut ws, 4401).await;
    let err = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&session),
        Some(&server.origin()),
        None,
    )
    .await
    .expect_err("expired session must not open websocket");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => assert_eq!(response.status(), 401),
        other => panic!("expected HTTP 401, got {other:?}"),
    }
    // The expired token is not a credential leak in the DB.
    let db_bytes = std::fs::read(&fixture.db).unwrap();
    assert!(
        !db_bytes
            .windows(session_token.len())
            .any(|window| window == session_token.as_bytes())
    );
    let _ = csrf;
}

#[tokio::test]
async fn account_and_session_survive_restart_and_revocation_persists() {
    let fixture = Fixture::new();
    let client = fixture.client();

    let mut first = fixture.start();
    let (cookie1, csrf1, _) = login_ok(&first, &client, &fixture.username, &fixture.password).await;
    first.stop();

    let mut second = fixture.start();
    // The account still works after restart, and the unrevoked login session remains valid.
    assert_eq!(
        get_with_cookie(&second, &client, "/api/auth/session", Some(&cookie1))
            .await
            .status(),
        200
    );
    let (status, _, _) = login(&second, &client, &fixture.username, &fixture.password).await;
    assert_eq!(status, 200);
    let (cookie2, csrf2, _) =
        login_ok(&second, &client, &fixture.username, &fixture.password).await;

    let ok = logout(
        &second,
        &client,
        Some(&cookie1),
        Some(&csrf1),
        Some(&second.origin()),
    )
    .await;
    assert_eq!(ok.status(), 204);
    assert_eq!(
        get_with_cookie(&second, &client, "/api/environments", Some(&cookie1))
            .await
            .status(),
        401
    );
    second.stop();

    let third = fixture.start();
    assert_eq!(
        get_with_cookie(&third, &client, "/api/environments", Some(&cookie1))
            .await
            .status(),
        401,
        "revoked session must stay revoked after restart"
    );
    assert_eq!(
        get_with_cookie(&third, &client, "/api/environments", Some(&cookie2))
            .await
            .status(),
        200,
        "unrevoked session should survive restart"
    );
    let ok = logout(
        &third,
        &client,
        Some(&cookie2),
        Some(&csrf2),
        Some(&third.origin()),
    )
    .await;
    assert_eq!(ok.status(), 204);
}

#[tokio::test]
async fn websocket_origin_checks_allow_same_origin_and_reject_cross_origin() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, _, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let good_origin = server.origin();
    for (origin, site) in [
        (None, None),
        (Some("https://evil.example"), None),
        (Some(good_origin.as_str()), Some("cross-site")),
    ] {
        let err = ws_connect(&server, &fixture.ca.ca_der, Some(&cookie), origin, site)
            .await
            .expect_err("cross-origin websocket must be rejected");
        match err {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                assert_eq!(response.status(), 403, "origin={origin:?} site={site:?}");
            }
            other => panic!("expected HTTP 403, got {other:?}"),
        }
    }

    let (mut ws, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut ws).await, json!({ "type": "ready" }));
    assert_eq!(ws_receive_json(&mut ws).await["type"], json!("directory"));
    ws.send(Message::text("ping")).await.unwrap();
    assert_eq!(ws_receive_json(&mut ws).await, json!({ "type": "pong" }));
}

#[tokio::test]
async fn logs_redact_passwords_cookies_and_tokens() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();

    let wrong_secret = "wrong-password-to-redact";
    let (_, _, _) = login(&server, &client, &fixture.username, wrong_secret).await;
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let token = cookie.strip_prefix("clowder_session=").unwrap();
    let ok = logout(
        &server,
        &client,
        Some(&cookie),
        Some(&csrf),
        Some(&server.origin()),
    )
    .await;
    assert_eq!(ok.status(), 204);
    tokio::time::sleep(Duration::from_millis(150)).await;

    let logs = server.logs();
    for (category, secret) in [
        ("password", fixture.password.as_str()),
        ("wrong password", wrong_secret),
        ("session cookie", cookie.as_str()),
        ("session token", token),
        ("csrf token", csrf.as_str()),
    ] {
        assert!(
            !logs.contains(secret),
            "server logs leaked sensitive value category: {category}"
        );
    }
}

#[tokio::test]
async fn storage_failures_return_5xx_and_websocket_closes_with_1011() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, _, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    assert_eq!(
        get_with_cookie(&server, &client, "/api/auth/session", Some(&cookie))
            .await
            .status(),
        200
    );
    let (mut ws, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut ws).await, json!({ "type": "ready" }));
    assert_eq!(ws_receive_json(&mut ws).await["type"], json!("directory"));

    // Simulate a storage failure visible to the running server's connection.
    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute_batch("DROP TABLE login_sessions;").unwrap();
    }

    let session = get_with_cookie(&server, &client, "/api/auth/session", Some(&cookie)).await;
    assert_eq!(session.status(), 500);
    assert_eq!(
        session.json::<serde_json::Value>().await.unwrap(),
        json!({ "error": "internal_error" })
    );
    let environments = get_with_cookie(&server, &client, "/api/environments", Some(&cookie)).await;
    assert_eq!(environments.status(), 500);
    assert_eq!(
        environments.json::<serde_json::Value>().await.unwrap(),
        json!({ "error": "internal_error" })
    );

    // An established socket reports a reconnectable internal error, never 4401.
    ws_expect_close(&mut ws, 1011).await;

    let err = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie),
        Some(&server.origin()),
        None,
    )
    .await
    .expect_err("storage failure must reject handshake with 5xx");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert!(
                response.status().is_server_error(),
                "expected 5xx handshake failure, got {}",
                response.status()
            );
        }
        other => panic!("expected HTTP 5xx handshake failure, got {other:?}"),
    }
}

// The Unix SQLite VFS reads a rollback journal before the first query.
#[cfg(unix)]
#[tokio::test]
async fn login_reports_account_read_failure_without_exposing_storage_details() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let journal = fixture.db.with_extension("db-journal");
    std::fs::create_dir(&journal).unwrap();

    let (status, body, cookies) =
        login(&server, &client, &fixture.username, &fixture.password).await;
    assert_eq!(status, 500);
    assert!(body == json!({ "error": "internal_error" }));
    assert!(cookies.is_empty());
    assert_eq!(
        login_storage_failure(&server, 0).await,
        "account_lookup sqlite_extended_code=266"
    );
    let logs = server.logs();
    assert!(!logs.contains(&fixture.username) && !logs.contains(&fixture.password));
    assert!(!logs.contains(fixture.db.to_str().unwrap()));

    std::fs::remove_dir(&journal).unwrap();
    login_ok(&server, &client, &fixture.username, &fixture.password).await;
}

// Unix permits moving an open database. SQLite then rejects writes to the old file.
#[cfg(unix)]
#[tokio::test]
#[should_panic(expected = "login failed: session_create sqlite_extended_code=1032")]
async fn login_setup_reports_session_write_failure_before_logout() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    std::fs::rename(&fixture.db, fixture.db.with_extension("moved")).unwrap();
    login_ok(&server, &client, &fixture.username, &fixture.password).await;
}

#[tokio::test]
async fn logout_revocation_failure_is_not_reported_as_success() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (mut ws, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie),
        Some(&server.origin()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut ws).await, json!({ "type": "ready" }));
    assert_eq!(ws_receive_json(&mut ws).await["type"], json!("directory"));

    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER block_revoke BEFORE DELETE ON login_sessions
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .unwrap();
    }

    let response = logout(
        &server,
        &client,
        Some(&cookie),
        Some(&csrf),
        Some(&server.origin()),
    )
    .await;
    assert_eq!(response.status(), 500);
    assert!(
        set_cookies(&response).is_empty(),
        "failed logout must not clear cookies as if it succeeded"
    );
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        json!({ "error": "internal_error" })
    );
    assert_eq!(
        get_with_cookie(&server, &client, "/api/environments", Some(&cookie))
            .await
            .status(),
        200,
        "failed revocation must leave the session usable"
    );
    ws.send(Message::text("ping")).await.unwrap();
    assert_eq!(
        ws_receive_json(&mut ws).await,
        json!({ "type": "pong" }),
        "failed revocation must not close the WebSocket"
    );
}

#[tokio::test]
async fn unicode_username_and_password_are_counted_as_characters() {
    use common::{
        StartOptions, TestServer, generate_ca_and_server, http_client, init_account, write_file,
        write_web_fixture,
    };

    let dir = tempfile::tempdir().unwrap();
    let (ca, server_cert) = generate_ca_and_server();
    let cert = dir.path().join("server.pem");
    let key = dir.path().join("server.key");
    write_file(&cert, &server_cert.cert_pem);
    write_file(&key, &server_cert.key_pem);
    let web = dir.path().join("web");
    write_web_fixture(&web);
    let db = dir.path().join("clowder.db");
    let username = "用".repeat(64);
    let password = "密".repeat(8);
    assert!(
        username.len() > 64,
        "test username must exceed the old byte cap"
    );
    init_account(&db, &username, &password);

    let server = TestServer::start(StartOptions::new(db, cert, key, web, ca.ca_pem.clone()));
    let client = http_client(&ca.ca_pem);
    let (status, body, cookies) = login(&server, &client, &username, &password).await;
    assert_eq!(status, 200, "64-character username should log in: {body}");
    assert!(!cookies.is_empty());

    let too_long = "用".repeat(65);
    let (status, body, cookies) = login(&server, &client, &too_long, "wrong password").await;
    assert_eq!(status, 401);
    assert_eq!(body, json!({ "error": "invalid_credentials" }));
    assert!(cookies.is_empty());
}
