mod common;

use std::process::Command;

use common::*;
use serde_json::json;

#[tokio::test]
async fn device_flow_pending_confirm_poll_is_one_time_and_csrf_bound() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let started = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"test-cli"}))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), 200);
    let start = started.json::<serde_json::Value>().await.unwrap();
    let code = start["device_code"].as_str().unwrap();
    let user_code = start["user_code"].as_str().unwrap();
    let pending = client
        .post(server.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        pending.json::<serde_json::Value>().await.unwrap(),
        json!({"status":"pending"})
    );
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let denied_csrf = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .json(&json!({"user_code":user_code,"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_csrf.status(), 403);
    let confirmed = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(confirmed.status(), 200);
    let authorized = client
        .post(server.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}))
        .send()
        .await
        .unwrap();
    assert_eq!(authorized.status(), 200);
    let body = authorized.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["status"], "authorized");
    let secret = body["secret"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("clw_token_"));
    let database = std::fs::read(&fixture.db).unwrap();
    assert!(!String::from_utf8_lossy(&database).contains(&secret));
    assert!(!String::from_utf8_lossy(&database).contains(code));
    assert!(!server.logs.lock().unwrap().contains(&secret));
    assert!(!server.logs.lock().unwrap().contains(code));
    let replay = client
        .post(server.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        replay.json::<serde_json::Value>().await.unwrap()["status"],
        "consumed"
    );
    let replay_confirm = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_confirm.status(), 409);
}

#[tokio::test]
async fn device_flow_deny_and_cancel_never_issue_token() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let start = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"test-cli"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let code = start["device_code"].as_str().unwrap();
    let user_code = start["user_code"].as_str().unwrap();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let denied = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"deny"}))
        .send()
        .await
        .unwrap();
    let denied_status = denied.status();
    let denied_body = denied.text().await.unwrap();
    assert_eq!(denied_status, 200, "{denied_body}");
    let poll = client
        .post(server.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        poll.json::<serde_json::Value>().await.unwrap(),
        json!({"status":"denied"})
    );
}

#[tokio::test]
async fn device_flow_cancel_and_expiry_are_persisted_and_never_authorize() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let start = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"cancel-cli"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let code = start["device_code"].as_str().unwrap().to_owned();
    let user_code = start["user_code"].as_str().unwrap().to_owned();
    let cancelled = client
        .post(server.url("/api/device/flow/cancel"))
        .json(&json!({"device_code":code}))
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), 204);
    let poll = client
        .post(server.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        poll.json::<serde_json::Value>().await.unwrap(),
        json!({"status":"cancelled"})
    );
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let confirm = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(confirm.status(), 409);

    let start = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"expiry-cli"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let code = start["device_code"].as_str().unwrap().to_owned();
    let user_code = start["user_code"].as_str().unwrap().to_owned();
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    conn.execute(
        "UPDATE device_codes SET expires_at=0 WHERE code_hash=?1",
        rusqlite::params![clowder_server::auth::hash_token(&code).as_slice()],
    )
    .unwrap();
    let details = client
        .get(server.url(&format!("/api/device/flow?user_code={user_code}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(details["status"], "expired");
    let confirm_before_poll = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(confirm_before_poll.status(), 409);
    let status: String = conn
        .query_row(
            "SELECT status FROM device_codes WHERE code_hash=?1",
            rusqlite::params![clowder_server::auth::hash_token(&code).as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "expired");
    let poll = client
        .post(server.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        poll.json::<serde_json::Value>().await.unwrap(),
        json!({"status":"expired"})
    );
    let confirm = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(confirm.status(), 409);
    assert_eq!(
        confirm.json::<serde_json::Value>().await.unwrap(),
        json!({"error":"device_code_expired"})
    );
}

#[tokio::test]
async fn device_flow_concurrent_confirm_has_one_winner_and_bearer_cannot_confirm() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let start = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"race-cli"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let user_code = start["user_code"].as_str().unwrap().to_owned();
    let code = start["device_code"].as_str().unwrap().to_owned();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let a = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"approve"}));
    let b = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"approve"}));
    let (first, second) = tokio::join!(a.send(), b.send());
    let statuses = [
        first.unwrap().status().as_u16(),
        second.unwrap().status().as_u16(),
    ];
    assert!(statuses.contains(&200));
    assert!(statuses.contains(&409));
    let token = client
        .post(server.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(token["status"], "authorized", "token response: {token}");
    let bearer = token["secret"].as_str().unwrap();
    let start = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"bearer-cli"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let denied = client
        .post(server.url("/api/device/flow/confirm"))
        .bearer_auth(bearer)
        .json(&json!({"user_code":start["user_code"],"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    let token = client
        .post(server.url("/api/tokens"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"name":"device-test-manage","scopes":["manage_tokens"]}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let manage_bearer = token["secret"].as_str().unwrap();
    let start = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"manage-bearer-cli"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let denied = client
        .post(server.url("/api/device/flow/confirm"))
        .bearer_auth(manage_bearer)
        .json(&json!({"user_code":start["user_code"],"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
}

#[tokio::test]
async fn device_flow_create_is_rate_limited_per_source() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let mut last = None;
    for index in 0..31 {
        last = Some(
            client
                .post(server.url("/api/device/flow"))
                .json(&json!({"client_name":format!("rate-{index}")}))
                .send()
                .await
                .unwrap(),
        );
    }
    let response = last.unwrap();
    assert_eq!(response.status(), 429);
    let retry_after = response
        .headers()
        .get("retry-after")
        .unwrap()
        .to_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!((1..=60).contains(&retry_after));
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["error"],
        "too_many_attempts"
    );
}

#[tokio::test]
async fn device_flow_approved_code_is_expired_after_server_restart() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let start = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"restart-cli"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let code = start["device_code"].as_str().unwrap().to_owned();
    let user_code = start["user_code"].as_str().unwrap().to_owned();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let confirmed = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(confirmed.status(), 200);
    drop(server);
    let restarted = fixture.start();
    let poll = client
        .post(restarted.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}))
        .send()
        .await
        .unwrap();
    assert_eq!(poll.status(), 200);
    assert_eq!(
        poll.json::<serde_json::Value>().await.unwrap(),
        json!({"status":"expired"})
    );
}

#[tokio::test]
async fn device_flow_concurrent_poll_has_one_authorized_response() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let start = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"poll-race-cli"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let code = start["device_code"].as_str().unwrap().to_owned();
    let user_code = start["user_code"].as_str().unwrap().to_owned();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let confirmed = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":user_code,"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(confirmed.status(), 200);
    let first = client
        .post(server.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}));
    let second = client
        .post(server.url("/api/device/flow/poll"))
        .json(&json!({"device_code":code}));
    let (first, second) = tokio::join!(first.send(), second.send());
    let first = first.unwrap().json::<serde_json::Value>().await.unwrap();
    let second = second.unwrap().json::<serde_json::Value>().await.unwrap();
    let statuses = [
        first["status"].as_str().unwrap(),
        second["status"].as_str().unwrap(),
    ];
    assert!(statuses.contains(&"authorized"));
    assert!(statuses.contains(&"consumed"));
}

#[tokio::test]
async fn device_flow_unknown_codes_and_browser_boundaries_are_structured() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let duplicate_scope = client
        .post(server.url("/api/device/flow"))
        .json(&json!({"client_name":"duplicate-scope","scopes":["read_targets","read_targets"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate_scope.status(), 422);
    let unauthenticated = client
        .get(server.url("/api/device/flow?user_code=ABCD-EFGH"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), 401);
    assert_eq!(
        unauthenticated.json::<serde_json::Value>().await.unwrap()["error"],
        "unauthenticated"
    );
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let details = client
        .get(server.url("/api/device/flow?user_code=ABCD-EFGH"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(details.status(), 404);
    let unknown_confirm = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":"ABCD-EFGH","decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_confirm.status(), 404);
    assert_eq!(
        unknown_confirm.json::<serde_json::Value>().await.unwrap()["error"],
        "device_code_not_found"
    );
    let unknown_cancel = client
        .post(server.url("/api/device/flow/cancel"))
        .json(&json!({"device_code":"clw_device_unknown-code"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_cancel.status(), 404);
    let cross_origin = client
        .post(server.url("/api/device/flow/confirm"))
        .header("Cookie", &cookie)
        .header("Origin", "https://evil.example")
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"user_code":"ABCD-EFGH","decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), 403);
    let malformed = client
        .post(server.url("/api/device/flow/poll"))
        .body("{")
        .header("Content-Type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    assert_eq!(
        malformed.json::<serde_json::Value>().await.unwrap()["error"],
        "invalid_request"
    );
}

#[test]
fn old_v6_database_without_device_codes_is_rejected_untouched() {
    let fixture = Fixture::new();
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    conn.execute_batch("DROP TABLE device_codes").unwrap();
    drop(conn);
    let before = std::fs::read(&fixture.db).unwrap();
    let mut command = Command::new(BIN);
    clean_env(&mut command);
    let output = command
        .args([
            "serve",
            "--database",
            fixture.db.to_str().unwrap(),
            "--cert",
            fixture.cert.to_str().unwrap(),
            "--key",
            fixture.key.to_str().unwrap(),
            "--web-dir",
            fixture.web.to_str().unwrap(),
            "--port",
            "0",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(std::fs::read(&fixture.db).unwrap(), before);
}

#[test]
fn old_v6_database_without_chat_idempotency_is_rejected_untouched() {
    let fixture = Fixture::new();
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    conn.execute_batch("DROP TABLE chat_idempotency").unwrap();
    drop(conn);
    let before = std::fs::read(&fixture.db).unwrap();
    let mut command = Command::new(BIN);
    clean_env(&mut command);
    let output = command
        .args([
            "serve",
            "--database",
            fixture.db.to_str().unwrap(),
            "--cert",
            fixture.cert.to_str().unwrap(),
            "--key",
            fixture.key.to_str().unwrap(),
            "--web-dir",
            fixture.web.to_str().unwrap(),
            "--port",
            "0",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(std::fs::read(&fixture.db).unwrap(), before);
}
