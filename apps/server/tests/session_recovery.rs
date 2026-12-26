mod common;

use common::*;
use futures_util::SinkExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

struct Setup {
    fixture: Fixture,
    server: TestServer,
    client: reqwest::Client,
    cookie: String,
    csrf: String,
    env_id: String,
    credential: String,
    session_id: String,
    request_id: String,
    daemon: WsStream,
    generation: u64,
}

async fn next_daemon_type(daemon: &mut WsStream, expected: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let frame = timeout(remaining, ws_receive_json(daemon))
            .await
            .expect("daemon frame timeout");
        if frame["type"] == json!(expected) {
            return frame;
        }
    }
}

async fn send_daemon(daemon: &mut WsStream, frame: Value) {
    daemon
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

async fn pair(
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
    let id = invitation["invitation"]["id"].as_str().unwrap();
    let claimed = client
        .post(server.url("/api/daemon/pairing/claim"))
        .json(&json!({
            "invite": invitation["code"],
            "device_name": "laptop",
            "system_account": "alice",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(claimed.status(), 200);
    let claimed: Value = claimed.json().await.unwrap();
    let claim_credential = claimed["claim_credential"].as_str().unwrap();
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

async fn daemon_connect(server: &TestServer, fixture: &Fixture, credential: &str) -> WsStream {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("wss://{}/api/daemon/ws", server.addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {credential}").parse().unwrap(),
    );
    let connector = tokio_tungstenite::Connector::Rustls(rustls_client_config(&fixture.ca.ca_der));
    let (stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await
            .unwrap();
    stream
}

async fn current_generation(setup: &Setup) -> u64 {
    for _ in 0..100 {
        let directory: Value = setup
            .client
            .get(setup.server.url("/api/environments"))
            .header("Cookie", &setup.cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(generation) = directory["environments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == json!(setup.env_id))
            .and_then(|item| item["connection_generation"].as_u64())
        {
            return generation;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("environment did not become online")
}

async fn setup(capabilities: &[&str], supports_interrupt: bool) -> Setup {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) = pair(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_connect(&server, &fixture, &credential).await;
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );

    let mut setup = Setup {
        fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        credential,
        session_id: String::new(),
        request_id: "req_recovery_seed_0001".into(),
        daemon,
        generation: 0,
    };
    setup.generation = current_generation(&setup).await;

    let post = tokio::spawn({
        let client = setup.client.clone();
        let url = setup.server.url("/api/sessions");
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        let env_id = setup.env_id.clone();
        let generation = setup.generation;
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({
                    "request_id": "req_recovery_seed_0001",
                    "environment_id": env_id,
                    "instance_id": "opencode-work",
                    "directory": "/tmp/chat-work",
                    "canonical_directory": "/tmp/chat-work",
                    "connection_generation": generation,
                    "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
                    "text": "恢复测试会话"
                }))
                .send()
                .await
                .unwrap()
        }
    });
    let submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;
    setup.session_id = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_ack",
            "request_id": setup.request_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "ok": true,
            "interactions": capabilities,
            "supports_interrupt": supports_interrupt,
        }),
    )
    .await;
    assert_eq!(post.await.unwrap().status(), 202);
    setup
}

async fn send_event(setup: &mut Setup, event: Value) {
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_event",
            "request_id": setup.request_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "event": event,
        }),
    )
    .await;
}

async fn get_detail_with(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    session_id: &str,
) -> reqwest::Response {
    client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap()
}

async fn detail(setup: &Setup) -> Value {
    let response = get_detail_with(
        &setup.server,
        &setup.client,
        &setup.cookie,
        &setup.session_id,
    )
    .await;
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn events_response(setup: &Setup, query: &str) -> reqwest::Response {
    setup
        .client
        .get(setup.server.url(&format!(
            "/api/sessions/{}/events{}",
            setup.session_id, query
        )))
        .header("Cookie", &setup.cookie)
        .send()
        .await
        .unwrap()
}

async fn wait_latest(setup: &Setup, expected: i64) -> Value {
    for _ in 0..250 {
        let snapshot = detail(setup).await;
        if snapshot["latest_seq"] == json!(expected) {
            return snapshot;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("detail did not reach latest_seq {expected}");
}

fn permission_event(item_id: &str) -> Value {
    json!({
        "kind": "permission",
        "permission_id": item_id,
        "action": "write",
        "resources": [{"raw": "allowed.txt", "resolved": "/tmp/chat-work/allowed.txt", "outside_workspace": false}],
        "message": "Write the requested file",
        "source_tool": "call_1",
        "working_directory": "/tmp/chat-work",
        "options": ["once", "reject"]
    })
}

fn insert_account(db: &std::path::Path, username: &str, password: &str) {
    let hash = clowder_server::auth::hash_password(password).unwrap();
    let now = clowder_server::auth::now_unix_secs();
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO accounts (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![username, hash, now],
    )
    .unwrap();
}

#[tokio::test]
async fn server_session_events_cursor_returns_bounded_pages_and_incremental_since_seq() {
    let mut setup = setup(&[], false).await;
    for index in 1..=650 {
        send_event(
            &mut setup,
            json!({
                "kind": "delta",
                "message_id": "msg_long_recovery",
                "delta": format!("seg-{index}"),
            }),
        )
        .await;
    }
    let snapshot = wait_latest(&setup, 650).await;
    let latest_events = snapshot["events"].as_array().unwrap();
    assert_eq!(latest_events.len(), 200);
    assert_eq!(snapshot["latest_seq"], json!(650));
    assert_eq!(snapshot["last_seq"], json!(650));
    assert_eq!(snapshot["has_more"], json!(true));
    assert_eq!(snapshot["next_cursor"], json!(451));
    assert_eq!(latest_events[0]["seq"], json!(451));
    assert_eq!(latest_events[199]["seq"], json!(650));

    // Backward paging is bounded and strictly ascending within each page.
    let mut recovered: Vec<i64> = latest_events
        .iter()
        .map(|event| event["seq"].as_i64().unwrap())
        .collect();
    let mut cursor = snapshot["next_cursor"].as_i64().unwrap();
    let mut expected_pages = vec![(251, 450), (51, 250), (1, 50)];
    expected_pages.reverse();
    while let Some((first, last)) = expected_pages.pop() {
        let response = events_response(&setup, &format!("?before_seq={cursor}&limit=200")).await;
        assert_eq!(response.status(), 200);
        let page: Value = response.json().await.unwrap();
        assert_eq!(page["session_id"], json!(setup.session_id));
        assert_eq!(page["latest_seq"], json!(650));
        assert_eq!(page["last_seq"], json!(last));
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.len(), (last - first + 1) as usize);
        assert_eq!(events.first().unwrap()["seq"], json!(first));
        assert_eq!(events.last().unwrap()["seq"], json!(last));
        if first == 1 {
            assert_eq!(page["has_more"], json!(false));
            assert!(page["next_cursor"].is_null());
        } else {
            assert_eq!(page["has_more"], json!(true));
            assert_eq!(page["next_cursor"], json!(first));
        }
        recovered.extend(events.iter().map(|event| event["seq"].as_i64().unwrap()));
        if !page["has_more"].as_bool().unwrap() {
            break;
        }
        cursor = page["next_cursor"].as_i64().unwrap();
    }
    recovered.sort_unstable();
    assert_eq!(recovered, (1..=650).collect::<Vec<_>>());

    // Incremental after_seq pages recover the exact missing suffix with no
    // duplicates or gaps.
    let mut suffix = Vec::new();
    let mut after: i64 = 200;
    let mut pages = 0;
    loop {
        let response = events_response(&setup, &format!("?after_seq={after}&limit=100")).await;
        assert_eq!(response.status(), 200);
        let page: Value = response.json().await.unwrap();
        let events = page["events"].as_array().unwrap();
        assert_eq!(page["latest_seq"], json!(650));
        assert_eq!(page["last_seq"], json!(after + events.len() as i64));
        suffix.extend(events.iter().map(|event| event["seq"].as_i64().unwrap()));
        pages += 1;
        if !page["has_more"].as_bool().unwrap() {
            assert!(page["next_cursor"].is_null());
            break;
        }
        assert_eq!(page["next_cursor"], json!(after + events.len() as i64));
        after = page["next_cursor"].as_i64().unwrap();
    }
    assert_eq!(pages, 5);
    assert_eq!(suffix, (201..=650).collect::<Vec<_>>());

    // Explicit maximum page size and empty tail behavior.
    let max_page: Value = events_response(&setup, "?after_seq=0&limit=500")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(max_page["events"].as_array().unwrap().len(), 500);
    assert_eq!(max_page["events"][0]["seq"], json!(1));
    assert_eq!(max_page["events"][499]["seq"], json!(500));
    assert_eq!(max_page["last_seq"], json!(500));
    assert_eq!(max_page["has_more"], json!(true));
    assert_eq!(max_page["next_cursor"], json!(500));
    let rest: Value = events_response(&setup, "?after_seq=500&limit=500")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(rest["events"].as_array().unwrap().len(), 150);
    assert_eq!(rest["events"][0]["seq"], json!(501));
    assert_eq!(rest["has_more"], json!(false));
    assert!(rest["next_cursor"].is_null());
    let empty: Value = events_response(&setup, "?after_seq=650")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(empty["events"], json!([]));
    assert_eq!(empty["last_seq"], json!(0));
    assert_eq!(empty["latest_seq"], json!(650));
    assert_eq!(empty["has_more"], json!(false));
    assert!(empty["next_cursor"].is_null());
}

#[tokio::test]
async fn server_session_detail_and_events_enforce_account_isolation_and_limit_bounds() {
    let mut setup = setup(&[], false).await;
    for index in 1..=3 {
        send_event(
            &mut setup,
            json!({
                "kind": "delta",
                "message_id": "msg_iso",
                "delta": format!("x{index}"),
            }),
        )
        .await;
    }
    wait_latest(&setup, 3).await;

    insert_account(&setup.fixture.db, "bob", "bob correct horse battery");
    let (bob_cookie, _, _) = login_ok(
        &setup.server,
        &setup.client,
        "bob",
        "bob correct horse battery",
    )
    .await;
    for path in [
        format!("/api/sessions/{}", setup.session_id),
        format!("/api/sessions/{}/events", setup.session_id),
        format!(
            "/api/sessions/{}/events?after_seq=0&limit=1",
            setup.session_id
        ),
    ] {
        let response = setup
            .client
            .get(setup.server.url(&path))
            .header("Cookie", &bob_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "cross-account path {path}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body, json!({"error": "not_found"}));
    }
    for path in [
        "/api/sessions/ses_unknown_000000000000".to_owned(),
        "/api/sessions/ses_unknown_000000000000/events".to_owned(),
    ] {
        let response = setup
            .client
            .get(setup.server.url(&path))
            .header("Cookie", &setup.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error": "not_found"})
        );
    }
    let unauthenticated = setup
        .client
        .get(setup.server.url(&format!(
            "/api/sessions/{}/events?after_seq=0",
            setup.session_id
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), 401);

    for (query, code) in [
        ("?limit=0", "invalid_limit"),
        ("?limit=501", "invalid_limit"),
        ("?limit=-1", "invalid_limit"),
        ("?limit=abc", "invalid_limit"),
        ("?after_seq=-1", "invalid_cursor"),
        ("?after_seq=abc", "invalid_cursor"),
        ("?after_seq=1&after_seq=2", "invalid_cursor"),
        ("?before_seq=0", "invalid_cursor"),
        ("?before_seq=-5", "invalid_cursor"),
        ("?before_seq=abc", "invalid_cursor"),
        ("?before_seq=1&before_seq=2", "invalid_cursor"),
        ("?after_seq=1&before_seq=3", "invalid_cursor"),
        ("?unknown=1", "invalid_query"),
    ] {
        let response = events_response(&setup, query).await;
        assert_eq!(response.status(), 400, "query {query}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body, json!({"error": code}), "query {query}");
        assert!(!body.to_string().contains(&setup.session_id));
    }

    let one: Value = events_response(&setup, "?limit=1")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(one["events"].as_array().unwrap().len(), 1);
    assert_eq!(one["events"][0]["seq"], json!(3));
    assert_eq!(one["latest_seq"], json!(3));
    assert_eq!(one["last_seq"], json!(3));
    assert_eq!(one["has_more"], json!(true));
    assert_eq!(one["next_cursor"], json!(3));
    let max: Value = events_response(&setup, "?limit=500")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(max["events"].as_array().unwrap().len(), 3);
    assert_eq!(max["has_more"], json!(false));
    assert!(max["next_cursor"].is_null());
}

#[tokio::test]
async fn server_session_detail_derives_active_stop_and_interactions_beyond_event_page() {
    let mut setup = setup(&["permission", "question"], true).await;
    send_event(&mut setup, permission_event("per_seed")).await;
    wait_latest(&setup, 1).await;
    let pending: Value = detail(&setup).await;
    assert_eq!(pending["interactions"][0]["state"], json!("pending"));

    let stop_post = tokio::spawn({
        let client = setup.client.clone();
        let url = setup
            .server
            .url(&format!("/api/sessions/{}/stop", setup.session_id));
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        let generation = setup.generation;
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({"connection_generation": generation}))
                .send()
                .await
                .unwrap()
        }
    });
    let stop_frame = next_daemon_type(&mut setup.daemon, "chat_stop").await;
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_stop_ack",
            "request_id": stop_frame["request_id"],
            "session_id": setup.session_id,
            "environment_id": setup.env_id,
            "connection_generation": setup.generation,
            "expected_system_account": "alice",
            "ok": true,
            "outcome": "accepted",
        }),
    )
    .await;
    assert_eq!(stop_post.await.unwrap().status(), 202);

    for index in 1..=300 {
        send_event(
            &mut setup,
            json!({
                "kind": "delta",
                "message_id": "msg_after_stop",
                "delta": format!("d{index}"),
            }),
        )
        .await;
    }
    let snapshot = wait_latest(&setup, 302).await;
    let page = snapshot["events"].as_array().unwrap();
    assert_eq!(page.len(), 200);
    assert_eq!(page[0]["seq"], json!(103));
    assert_eq!(page[199]["seq"], json!(302));
    assert!(page.iter().all(|event| event["kind"] == json!("delta")));
    assert_eq!(snapshot["has_more"], json!(true));
    assert_eq!(snapshot["next_cursor"], json!(103));
    assert_eq!(snapshot["active_request_id"], json!(setup.request_id));
    assert_eq!(snapshot["stop_pending"], json!(true));
    assert_eq!(snapshot["interactions"][0]["state"], json!("pending"));
    assert_eq!(snapshot["pending_interaction_count"], json!(1));

    // First page already fetched the permission event while the streamed
    // window moved past it; the authoritative interaction state remains intact.
    let reply = setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_seed/reply",
            setup.session_id
        )))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(outbound["interaction_id"], json!("permission:per_seed"));
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_interaction_ack",
            "interaction_id": "permission:per_seed",
            "request_id": setup.request_id,
            "session_id": setup.session_id,
            "environment_id": setup.env_id,
            "expected_system_account": "alice",
            "kind": "permission",
            "decision": "once",
            "ok": true,
            "outcome": "applied",
        }),
    )
    .await;
    for _ in 0..100 {
        let current = detail(&setup).await;
        if current["interactions"][0]["state"] == json!("applied") {
            assert_eq!(current["interactions"][0]["decision"], json!("once"));
            assert_eq!(current["interactions"][0]["outcome"], json!("applied"));
            assert_eq!(current["pending_interaction_count"], json!(0));
            assert_eq!(current["stop_pending"], json!(true));
            assert_eq!(current["latest_seq"], json!(304));
            assert_eq!(current["events"].as_array().unwrap().len(), 200);
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("interaction did not settle while detail stayed bounded");
}

#[tokio::test]
async fn server_browser_disconnect_keeps_running_and_second_login_recovers_with_continuation() {
    let mut setup = setup(&["permission", "question"], true).await;
    let (first_cookie, _, _) = login_ok(
        &setup.server,
        &setup.client,
        &setup.fixture.username,
        &setup.fixture.password,
    )
    .await;
    let (mut browser_one, _) = ws_connect(
        &setup.server,
        &setup.fixture.ca.ca_der,
        Some(&first_cookie),
        Some(&setup.server.origin()),
        Some("same-origin"),
    )
    .await
    .unwrap();
    assert_eq!(
        ws_receive_json(&mut browser_one).await["type"],
        json!("ready")
    );
    assert_eq!(
        ws_receive_json(&mut browser_one).await["type"],
        json!("directory")
    );
    browser_one.close(None).await.unwrap();

    // The Daemon keeps producing history after the first browser is gone.
    send_event(
        &mut setup,
        json!({"kind": "text", "message_id": "msg_bg", "text": "后台继续的回复"}),
    )
    .await;
    send_event(
        &mut setup,
        json!({"kind": "tool", "message_id": "msg_bg", "tool_call_id": "tool_bg", "name": "read", "state": "succeeded"}),
    )
    .await;
    send_event(&mut setup, permission_event("per_bg")).await;
    wait_latest(&setup, 3).await;

    // A second independent login sees the same session, history and pending
    // interaction without needing the first browser to stay open.
    let (second_cookie, second_csrf, _) = login_ok(
        &setup.server,
        &setup.client,
        &setup.fixture.username,
        &setup.fixture.password,
    )
    .await;
    let list: Value = setup
        .client
        .get(setup.server.url("/api/sessions"))
        .header("Cookie", &second_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["id"], json!(setup.session_id));
    let recovered_response = get_detail_with(
        &setup.server,
        &setup.client,
        &second_cookie,
        &setup.session_id,
    )
    .await;
    assert_eq!(recovered_response.status(), 200);
    let recovered: Value = recovered_response.json().await.unwrap();
    assert_eq!(recovered["latest_seq"], json!(3));
    assert_eq!(recovered["events"].as_array().unwrap().len(), 3);
    assert_eq!(recovered["requests"].as_array().unwrap().len(), 1);
    assert_eq!(
        recovered["interactions"][0]["interaction_id"],
        json!("permission:per_bg")
    );
    assert_eq!(recovered["interactions"][0]["state"], json!("pending"));

    let reply = setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_bg/reply",
            setup.session_id
        )))
        .header("Cookie", &second_cookie)
        .header("X-CSRF-Token", &second_csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(outbound["interaction_id"], json!("permission:per_bg"));
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_interaction_ack",
            "interaction_id": "permission:per_bg",
            "request_id": setup.request_id,
            "session_id": setup.session_id,
            "environment_id": setup.env_id,
            "expected_system_account": "alice",
            "kind": "permission",
            "decision": "once",
            "ok": true,
            "outcome": "applied",
        }),
    )
    .await;
    for _ in 0..100 {
        let snapshot = detail(&setup).await;
        if snapshot["interactions"][0]["state"] == json!("applied") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let applied = wait_latest(&setup, 5).await;
    assert_eq!(applied["interactions"][0]["state"], json!("applied"));
    assert_eq!(applied["interactions"][0]["decision"], json!("once"));
    // A repeat decision after reload is rejected and never forwarded again.
    let replay = setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_bg/reply",
            setup.session_id
        )))
        .header("Cookie", &second_cookie)
        .header("X-CSRF-Token", &second_csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), 409);
    assert!(
        timeout(
            Duration::from_millis(180),
            ws_receive_json(&mut setup.daemon)
        )
        .await
        .is_err(),
        "already applied decision must not be dispatched again"
    );

    send_event(
        &mut setup,
        json!({"kind": "terminal", "status": "succeeded", "error": null}),
    )
    .await;
    wait_latest(&setup, 6).await;

    // Continuation reuses the same Clowder session and never requests a new
    // native session creation.
    let continuation_id = "req_recovery_cont_0001";
    let post = tokio::spawn({
        let client = setup.client.clone();
        let url = setup.server.url("/api/sessions");
        let origin = setup.server.origin();
        let cookie = second_cookie.clone();
        let csrf = second_csrf.clone();
        let session_id = setup.session_id.clone();
        let generation = setup.generation;
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({
                    "request_id": continuation_id,
                    "session_id": session_id,
                    "connection_generation": generation,
                    "text": "续聊沿用同一会话"
                }))
                .send()
                .await
                .unwrap()
        }
    });
    let submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;
    assert_eq!(submit["session_id"], json!(setup.session_id));
    assert_eq!(submit["request_id"], json!(continuation_id));
    assert_eq!(submit["allow_create_session"], json!(false));
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_ack",
            "request_id": continuation_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(post.await.unwrap().status(), 202);
    let continuation_event = json!({
        "type": "chat_event",
        "request_id": continuation_id,
        "environment_id": setup.env_id,
        "session_id": setup.session_id,
        "event": {"kind": "text", "message_id": "msg_cont", "text": "续聊成功"},
    });
    send_daemon(&mut setup.daemon, continuation_event).await;
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_event",
            "request_id": continuation_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "event": {"kind": "terminal", "status": "succeeded", "error": null},
        }),
    )
    .await;
    let final_detail = wait_latest(&setup, 8).await;
    assert_eq!(final_detail["requests"].as_array().unwrap().len(), 2);
    assert_eq!(
        final_detail["requests"][1]["request_id"],
        json!(continuation_id)
    );
    assert_eq!(final_detail["interactions"][0]["state"], json!("applied"));
    let final_list: Value = setup
        .client
        .get(setup.server.url("/api/sessions"))
        .header("Cookie", &second_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(final_list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(final_list["sessions"][0]["id"], json!(setup.session_id));
}

#[tokio::test]
async fn server_restart_converges_stale_submitting_requests_and_interactions_to_uncertain() {
    let mut setup = setup(&["permission", "question"], true).await;
    // Seed a pending permission on request 1 and claim it (in-flight submitting
    // approval), leaving the Daemon ACK unreceived before Server stops.
    send_event(&mut setup, permission_event("per_restart_claimed")).await;
    wait_latest(&setup, 1).await;
    let reply = setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_restart_claimed/reply",
            setup.session_id
        )))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 202);
    let _forwarded_reply = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;

    // Seed a second request stuck in `submitting` (Daemon received chat_submit
    // but never sent chat_ack before Server died).
    let stale_request_id = "req_restart_stale_0001";
    let pending_submit = tokio::spawn({
        let client = setup.client.clone();
        let url = setup.server.url("/api/sessions");
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        let session_id = setup.session_id.clone();
        let generation = setup.generation;
        async move {
            let _ = client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({
                    "request_id": stale_request_id,
                    "session_id": session_id,
                    "connection_generation": generation,
                    "text": "重启前仍在提交中的请求"
                }))
                .send()
                .await;
        }
    });
    let _forwarded_submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;

    // Hard-stop the Server while both the request and the interaction are in flight,
    // simulating a crash/restart where Drop guards never run.
    setup.server.stop();
    let _ = pending_submit.await;

    // Restart Server on the exact same SQLite database. Startup recovery must
    // converge both stale submitting records atomically before serving traffic.
    setup.server = setup.fixture.start();

    let directory: Value = setup
        .client
        .get(setup.server.url("/api/environments"))
        .header("Cookie", &setup.cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let envs = directory["environments"].as_array().unwrap();
    assert_eq!(envs.len(), 1);
    assert_eq!(envs[0]["id"], json!(setup.env_id));
    assert_eq!(envs[0]["status"], json!("offline"));
    assert_eq!(envs[0]["schedulable"], json!(false));

    let sessions: Value = setup
        .client
        .get(setup.server.url("/api/sessions"))
        .header("Cookie", &setup.cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(sessions["sessions"][0]["id"], json!(setup.session_id));

    let recovered = detail(&setup).await;
    let requests = recovered["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["request_id"], json!(setup.request_id));
    assert_eq!(requests[0]["state"], json!("accepted"));
    assert_eq!(requests[1]["request_id"], json!(stale_request_id));
    assert_eq!(requests[1]["state"], json!("uncertain"));
    assert_eq!(requests[1]["error"], json!("server_restarted"));

    let interactions = recovered["interactions"].as_array().unwrap();
    assert_eq!(interactions.len(), 1);
    assert_eq!(
        interactions[0]["interaction_id"],
        json!("permission:per_restart_claimed")
    );
    assert_eq!(interactions[0]["state"], json!("uncertain"));
    assert_eq!(interactions[0]["outcome"], json!("server_restarted"));
    let events = recovered["events"].as_array().unwrap();
    assert!(events.iter().any(|event| {
        event["kind"] == json!("interaction_resolved")
            && event["event"]["state"] == json!("uncertain")
            && event["event"]["outcome"] == json!("server_restarted")
    }));

    // Reconnect Daemon: Server must initiate sync, NEVER auto-resend chat_submit
    // or chat_interaction_reply, and NEVER fake success.
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    let ready = ws_receive_json(&mut setup.daemon).await;
    assert_eq!(ready["type"], json!("daemon_ready"));
    assert_eq!(ready["sync_required"], json!(true));
    let sync_req = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
    assert_eq!(sync_req["environment_id"], json!(setup.env_id));
    assert_eq!(
        sync_req["sessions"][0]["session_id"],
        json!(setup.session_id)
    );
    assert!(
        timeout(
            Duration::from_millis(200),
            ws_receive_json(&mut setup.daemon)
        )
        .await
        .is_err(),
        "Server must never automatically re-dispatch uncertain requests or interactions"
    );

    // Explicit user retry with the SAME request_id claims the uncertain row once.
    setup.generation = current_generation(&setup).await;
    let retry_post = tokio::spawn({
        let client = setup.client.clone();
        let url = setup.server.url("/api/sessions");
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        let session_id = setup.session_id.clone();
        let generation = setup.generation;
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({
                    "request_id": stale_request_id,
                    "session_id": session_id,
                    "connection_generation": generation,
                    "text": "重启前仍在提交中的请求"
                }))
                .send()
                .await
                .unwrap()
        }
    });
    let retried_submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;
    assert_eq!(retried_submit["request_id"], json!(stale_request_id));
    assert_eq!(retried_submit["allow_create_session"], json!(false));
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_ack",
            "request_id": stale_request_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(retry_post.await.unwrap().status(), 202);
}

#[tokio::test]
async fn reconnect_sync_replays_buffered_events_once_and_deduplicates_across_reconnects() {
    let mut setup = setup(&["permission", "question"], true).await;
    let (mut browser, _) = ws_connect(
        &setup.server,
        &setup.fixture.ca.ca_der,
        Some(&setup.cookie),
        Some(&setup.server.origin()),
        Some("same-origin"),
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut browser).await["type"], json!("ready"));
    assert_eq!(
        ws_receive_json(&mut browser).await["type"],
        json!("directory")
    );

    // Live event #1 with daemon_seq=1 must be persisted, broadcast once, and ACKed.
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_event",
            "request_id": setup.request_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "event_id": format!("{}:1", setup.request_id),
            "daemon_seq": 1,
            "event": {"kind": "status", "status": "running"},
        }),
    )
    .await;
    let ack1 = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    assert_eq!(ack1["session_id"], json!(setup.session_id));
    assert_eq!(ack1["through_daemon_seq"], json!(1));
    let b1 = timeout(Duration::from_secs(3), ws_receive_json(&mut browser))
        .await
        .unwrap();
    assert_eq!(b1["type"], json!("chat_event"));
    assert_eq!(b1["seq"], json!(1));

    // Reconnect #1 (generation 2): Server sends chat_sync_request with last_daemon_seq=1.
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    let ready2 = ws_receive_json(&mut setup.daemon).await;
    assert_eq!(ready2["type"], json!("daemon_ready"));
    assert_eq!(ready2["sync_required"], json!(true));
    let sync2 = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
    let gen2 = sync2["connection_generation"].as_u64().unwrap();
    assert!(gen2 > setup.generation);
    assert_eq!(sync2["sessions"][0]["last_daemon_seq"], json!(1));
    assert_eq!(
        sync2["sessions"][0]["active_request_id"],
        json!(setup.request_id)
    );

    // Daemon replays overlapping seq=1 (duplicate!) plus missing 2, 3, 4(terminal).
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_batch",
            "environment_id": setup.env_id,
            "connection_generation": gen2,
            "expected_system_account": "alice",
            "events": [
                {
                    "request_id": setup.request_id,
                    "session_id": setup.session_id,
                    "event_id": format!("{}:1", setup.request_id),
                    "daemon_seq": 1,
                    "event": {"kind": "status", "status": "running"}
                },
                {
                    "request_id": setup.request_id,
                    "session_id": setup.session_id,
                    "event_id": format!("{}:2", setup.request_id),
                    "daemon_seq": 2,
                    "event": {"kind": "delta", "message_id": "msg_sync", "delta": "重连补发"}
                },
                {
                    "request_id": setup.request_id,
                    "session_id": setup.session_id,
                    "event_id": format!("{}:3", setup.request_id),
                    "daemon_seq": 3,
                    "event": {"kind": "text", "message_id": "msg_sync", "text": "重连补发完整正文"}
                },
                {
                    "request_id": setup.request_id,
                    "session_id": setup.session_id,
                    "event_id": format!("{}:4", setup.request_id),
                    "daemon_seq": 4,
                    "event": {"kind": "terminal", "status": "succeeded", "error": null}
                }
            ]
        }),
    )
    .await;
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": gen2,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "synced",
                "interactions": ["permission", "question"],
                "supports_interrupt": true
            }]
        }),
    )
    .await;
    let ack1 = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    assert_eq!(ack1["through_daemon_seq"], json!(1));
    for expected in [2, 3, 4] {
        let ack = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
        assert_eq!(ack["through_daemon_seq"], json!(expected));
    }

    // Browser receives ONLY the 3 newly persisted events (seq 2, 3, 4), never duplicate #1.
    let mut received_seqs = Vec::new();
    for _ in 0..3 {
        let msg = timeout(Duration::from_secs(3), ws_receive_json(&mut browser))
            .await
            .unwrap();
        if msg["type"] == json!("chat_event") {
            received_seqs.push(msg["seq"].as_i64().unwrap());
        } else {
            // Skip directory updates caused by Daemon reconnect.
            let next = timeout(Duration::from_secs(3), ws_receive_json(&mut browser))
                .await
                .unwrap();
            if next["type"] == json!("chat_event") {
                received_seqs.push(next["seq"].as_i64().unwrap());
            }
        }
    }
    while received_seqs.len() < 3 {
        let msg = timeout(Duration::from_secs(3), ws_receive_json(&mut browser))
            .await
            .unwrap();
        if msg["type"] == json!("chat_event") {
            received_seqs.push(msg["seq"].as_i64().unwrap());
        }
    }
    assert_eq!(received_seqs, vec![2, 3, 4]);

    // Reconnect #2 (generation 3): Server reports last_daemon_seq=4 and active_request_id=null.
    // Replaying [1..=4] again is strictly idempotent: no new rows, no new broadcasts, ACK=4.
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    let _ready3 = ws_receive_json(&mut setup.daemon).await;
    let sync3 = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
    let gen3 = sync3["connection_generation"].as_u64().unwrap();
    assert_eq!(sync3["sessions"][0]["last_daemon_seq"], json!(4));
    assert!(sync3["sessions"][0]["active_request_id"].is_null());

    // Drain any directory broadcast from reconnect #2 before checking zero duplicate chat_events.
    while let Ok(msg) = timeout(Duration::from_millis(120), ws_receive_json(&mut browser)).await {
        assert_ne!(
            msg["type"],
            json!("chat_event"),
            "unexpected duplicate chat_event before replay: {msg}"
        );
    }

    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_batch",
            "environment_id": setup.env_id,
            "connection_generation": gen3,
            "expected_system_account": "alice",
            "events": [
                {
                    "request_id": setup.request_id,
                    "session_id": setup.session_id,
                    "event_id": format!("{}:1", setup.request_id),
                    "daemon_seq": 1,
                    "event": {"kind": "status", "status": "running"}
                },
                {
                    "request_id": setup.request_id,
                    "session_id": setup.session_id,
                    "event_id": format!("{}:4", setup.request_id),
                    "daemon_seq": 4,
                    "event": {"kind": "terminal", "status": "succeeded", "error": null}
                }
            ]
        }),
    )
    .await;
    let dup_ack = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    assert_eq!(dup_ack["through_daemon_seq"], json!(1));
    assert!(
        timeout(Duration::from_millis(200), ws_receive_json(&mut browser))
            .await
            .is_err(),
        "duplicate replay must never broadcast chat_event again"
    );
    let snapshot = detail(&setup).await;
    assert_eq!(snapshot["latest_seq"], json!(4));
    assert_eq!(snapshot["events"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn server_sync_needs_verification_stale_generation_cross_env_legacy_and_v4_rejection() {
    let mut setup = setup(&["permission"], true).await;
    let old_gen = setup.generation;
    let mut old_daemon = std::mem::replace(
        &mut setup.daemon,
        daemon_connect(&setup.server, &setup.fixture, &setup.credential).await,
    );
    let _ready = ws_receive_json(&mut setup.daemon).await;
    let sync_req = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
    let current_gen = sync_req["connection_generation"].as_u64().unwrap();
    assert!(current_gen > old_gen);

    // 1. Stale generation sync frames must be rejected and cannot mutate state.
    let _ = old_daemon
        .send(Message::Text(
            json!({
                "type": "chat_sync_done",
                "environment_id": setup.env_id,
                "connection_generation": old_gen,
                "expected_system_account": "alice",
                "sessions": [{
                    "session_id": setup.session_id,
                    "state": "needs_verification",
                    "reason": "buffer_truncated",
                    "unverified_request_id": setup.request_id,
                }]
            })
            .to_string()
            .into(),
        ))
        .await;
    // Also send a wrong-generation frame on the current socket.
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": old_gen,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "needs_verification",
                "reason": "buffer_truncated",
                "unverified_request_id": setup.request_id,
            }]
        }),
    )
    .await;
    // Also send a forged server-authoritative event in a batch.
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_batch",
            "environment_id": setup.env_id,
            "connection_generation": current_gen,
            "expected_system_account": "alice",
            "events": [{
                "request_id": setup.request_id,
                "session_id": setup.session_id,
                "event_id": format!("{}:1", setup.request_id),
                "daemon_seq": 1,
                "event": {"kind": "stop_requested"}
            }]
        }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let untouched = detail(&setup).await;
    assert_eq!(untouched["needs_verification"], json!(false));
    assert_eq!(untouched["latest_seq"], json!(0));

    // 2. Legacy live event (without daemon_seq/event_id) remains accepted without ACK.
    send_event(&mut setup, json!({"kind": "status", "status": "running"})).await;
    wait_latest(&setup, 1).await;

    // 3. Valid current-generation NeedsVerification conservatively persists
    // needs_verification + terminal(incomplete, needs_verification) and exposes
    // continuation_unavailable_reason when mapping is missing.
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": current_gen,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "needs_verification",
                "reason": "session_mapping_missing",
                "unverified_request_id": setup.request_id,
            }]
        }),
    )
    .await;
    let verified = wait_latest(&setup, 2).await;
    assert_eq!(verified["needs_verification"], json!(false));
    assert_eq!(verified["verification_reason"], Value::Null);
    assert_eq!(verified["continuation_available"], json!(false));
    assert_eq!(
        verified["continuation_unavailable_reason"],
        json!("session_mapping_missing")
    );
    assert_eq!(verified["events"][1]["kind"], json!("terminal"));
    assert_eq!(
        verified["events"][1]["event"]["status"],
        json!("incomplete")
    );
    assert_eq!(
        verified["events"][1]["event"]["error"],
        json!("needs_verification")
    );

    // 4. Cross-account isolation on recovered/needs_verification session.
    insert_account(&setup.fixture.db, "carol", "carol correct horse battery");
    let (carol_cookie, _, _) = login_ok(
        &setup.server,
        &setup.client,
        "carol",
        "carol correct horse battery",
    )
    .await;
    assert_eq!(
        get_detail_with(
            &setup.server,
            &setup.client,
            &carol_cookie,
            &setup.session_id
        )
        .await
        .status(),
        404
    );

    // 5. Server schema v4 and tampered dedup index are rejected untouched.
    let v4_fixture = Fixture::new();
    {
        let conn = rusqlite::Connection::open(&v4_fixture.db).unwrap();
        conn.execute_batch(
            "DROP TABLE chat_session_recovery;
             DROP INDEX idx_chat_events_session_daemon_seq;
             DROP INDEX idx_chat_events_session_event_id;
             PRAGMA user_version = 4;",
        )
        .unwrap();
    }
    let v4_before = std::fs::read(&v4_fixture.db).unwrap();
    assert!(matches!(
        clowder_server::db::Store::open_initialized(&v4_fixture.db),
        Err(clowder_server::db::StoreError::UnsupportedSchema(4))
    ));
    assert_eq!(std::fs::read(&v4_fixture.db).unwrap(), v4_before);

    let tampered_fixture = Fixture::new();
    {
        let conn = rusqlite::Connection::open(&tampered_fixture.db).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_chat_events_session_daemon_seq;
             CREATE INDEX idx_chat_events_session_daemon_seq
                 ON chat_events(session_id, daemon_seq);",
        )
        .unwrap();
    }
    let tampered_before = std::fs::read(&tampered_fixture.db).unwrap();
    assert!(matches!(
        clowder_server::db::Store::open_initialized(&tampered_fixture.db),
        Err(clowder_server::db::StoreError::InvalidSchema)
    ));
    assert_eq!(
        std::fs::read(&tampered_fixture.db).unwrap(),
        tampered_before
    );
}

#[tokio::test]
async fn synced_without_snapshot_keeps_recovery_until_request_is_verified() {
    let mut setup = setup(&["permission", "question"], true).await;
    let generation = setup.generation;

    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": generation,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "needs_verification",
                "reason": "history_incomplete",
                "unverified_request_id": setup.request_id,
            }]
        }),
    )
    .await;
    let verified = wait_latest(&setup, 1).await;
    assert_eq!(verified["needs_verification"], json!(true));
    assert_eq!(verified["verification_reason"], json!("history_incomplete"));
    assert_eq!(
        verified["target_capabilities"]["interrupt_capability"],
        "unknown"
    );
    assert_eq!(verified["continuation_available"], json!(true));
    assert_eq!(verified["continuation_unavailable_reason"], Value::Null);

    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": generation,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "synced",
            }]
        }),
    )
    .await;
    let retained = detail(&setup).await;
    assert_eq!(retained["needs_verification"], json!(true));
    assert_eq!(retained["verification_reason"], json!("history_incomplete"));

    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_batch",
            "environment_id": setup.env_id,
            "connection_generation": generation,
            "expected_system_account": "alice",
            "verified_request_id": setup.request_id,
            "events": [{
                "request_id": setup.request_id,
                "session_id": setup.session_id,
                "event_id": format!("{}:999", setup.request_id),
                "daemon_seq": 999,
                "event": {"kind": "terminal", "status": "succeeded"}
            }]
        }),
    )
    .await;

    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": generation,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "synced",
                "unverified_request_id": setup.request_id,
            }]
        }),
    )
    .await;
    for _ in 0..100 {
        let detail = detail(&setup).await;
        if detail["needs_verification"] == json!(false) {
            assert_eq!(detail["verification_reason"], Value::Null);
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("verified recovery state was not cleared");
}

#[tokio::test]
async fn server_self_eviction_frame_fixture_keeps_one_conservative_terminal_last() {
    let mut setup = setup(&[], false).await;
    let generation = setup.generation;
    // This is the exact Daemon self-eviction output fixture: the request is
    // identified, the conservative reason is buffer_truncated, and no partial
    // snapshot chat_event is emitted after the terminal sync status.
    let frame = json!({
        "type": "chat_sync_done",
        "environment_id": setup.env_id,
        "connection_generation": generation,
        "expected_system_account": "alice",
        "sessions": [{
            "session_id": setup.session_id,
            "state": "needs_verification",
            "reason": "buffer_truncated",
            "unverified_request_id": setup.request_id
        }]
    });
    let event_fixture = json!({
        "type": "chat_event",
        "environment_id": setup.env_id,
        "connection_generation": generation,
        "expected_system_account": "alice",
        "request_id": setup.request_id,
        "session_id": setup.session_id,
        "event_id": format!("{}:1", setup.request_id),
        "daemon_seq": 1,
        "event": {"kind": "status", "status": "running"}
    });
    // Same ordered frame fixture recorded by the Daemon self-eviction regression.
    assert_eq!(event_fixture["request_id"], setup.request_id);
    assert_eq!(event_fixture["event_id"], format!("{}:1", setup.request_id));
    assert_eq!(event_fixture["daemon_seq"], 1);
    assert_eq!(
        frame["sessions"][0]["unverified_request_id"],
        setup.request_id
    );
    assert_eq!(frame["sessions"][0]["reason"], "buffer_truncated");
    send_daemon(&mut setup.daemon, event_fixture).await;
    let ack = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    assert_eq!(ack["event_id"], format!("{}:1", setup.request_id));
    assert_eq!(ack["through_daemon_seq"], 1);
    send_daemon(&mut setup.daemon, frame).await;
    let recovered = wait_latest(&setup, 2).await;
    assert_eq!(recovered["needs_verification"], json!(true));
    assert_eq!(recovered["verification_reason"], "buffer_truncated");
    let events = recovered["events"].as_array().unwrap();
    assert_eq!(
        events.len(),
        2,
        "self-eviction must add one conservative terminal after the recorded event"
    );
    assert_eq!(events[0]["request_id"], setup.request_id);
    assert_eq!(events[0]["kind"], "status");
    let stored_identity: (String, i64) = rusqlite::Connection::open(&setup.fixture.db)
        .unwrap()
        .query_row(
            "SELECT event_id, daemon_seq FROM chat_events WHERE request_id = ?1 AND kind = 'status'",
            [&setup.request_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored_identity, (format!("{}:1", setup.request_id), 1));
    assert_eq!(events[1]["request_id"], setup.request_id);
    assert_eq!(events[1]["kind"], "terminal");
    assert_eq!(events[1]["event"]["error"], "needs_verification");
    assert_eq!(events.last().unwrap()["kind"], "terminal");
    assert!(
        timeout(
            Duration::from_millis(200),
            ws_receive_json(&mut setup.daemon)
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn successful_continuation_clears_recovery_state_after_rejection_preserves_reason() {
    let mut setup = setup(&["permission", "question"], true).await;
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": setup.generation,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "needs_verification",
                "reason": "history_incomplete",
                "unverified_request_id": setup.request_id,
            }]
        }),
    )
    .await;
    wait_latest(&setup, 1).await;
    let rejected_id = "req_recovery_reject_0001";
    let rejected = tokio::spawn({
        let client = setup.client.clone();
        let url = setup.server.url("/api/sessions");
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        let session_id = setup.session_id.clone();
        let generation = setup.generation;
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({
                    "request_id": rejected_id,
                    "session_id": session_id,
                    "connection_generation": generation,
                    "text": "映射缺失续聊",
                }))
                .send()
                .await
                .unwrap()
        }
    });
    let submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;
    assert_eq!(submit["request_id"], json!(rejected_id));
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_ack",
            "request_id": rejected_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "ok": false,
            "error": "session_mapping_missing",
        }),
    )
    .await;
    let rejected_response = rejected.await.unwrap();
    assert_eq!(rejected_response.status(), 409);
    let rejected_body: Value = rejected_response.json().await.unwrap();
    assert_eq!(rejected_body["error"], json!("session_mapping_missing"));
    let rejected_detail = detail(&setup).await;
    assert_eq!(rejected_detail["needs_verification"], json!(true));
    assert_eq!(
        rejected_detail["verification_reason"],
        json!("history_incomplete")
    );
    assert_eq!(rejected_detail["continuation_available"], json!(false));
    assert_eq!(
        rejected_detail["continuation_unavailable_reason"],
        json!("session_mapping_missing")
    );

    let accepted_id = "req_recovery_accept_0001";
    let accepted = tokio::spawn({
        let client = setup.client.clone();
        let url = setup.server.url("/api/sessions");
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        let session_id = setup.session_id.clone();
        let generation = setup.generation;
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({
                    "request_id": accepted_id,
                    "session_id": session_id,
                    "connection_generation": generation,
                    "text": "恢复后续聊",
                }))
                .send()
                .await
                .unwrap()
        }
    });
    let submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;
    assert_eq!(submit["request_id"], json!(accepted_id));
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_ack",
            "request_id": accepted_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "ok": true,
        }),
    )
    .await;
    let accepted_response = accepted.await.unwrap();
    assert_eq!(accepted_response.status(), 202);
    let accepted_detail = detail(&setup).await;
    assert_eq!(accepted_detail["needs_verification"], json!(true));
    assert_eq!(
        accepted_detail["verification_reason"],
        json!("history_incomplete")
    );
    assert_eq!(accepted_detail["continuation_available"], json!(true));
    assert_eq!(
        accepted_detail["continuation_unavailable_reason"],
        Value::Null
    );
}

#[tokio::test]
async fn server_sync_rebinds_pending_interaction_and_capabilities_without_reverting_settled() {
    let mut setup = setup(&["permission", "question"], true).await;
    // Send two permissions on generation 1: per_rebind stays pending; per_done is applied.
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_event",
            "request_id": setup.request_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "event_id": format!("{}:1", setup.request_id),
            "daemon_seq": 1,
            "event": permission_event("per_done"),
        }),
    )
    .await;
    let _ = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_event",
            "request_id": setup.request_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "event_id": format!("{}:2", setup.request_id),
            "daemon_seq": 2,
            "event": permission_event("per_rebind"),
        }),
    )
    .await;
    let _ = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    wait_latest(&setup, 2).await;

    // Settle per_done on generation 1.
    let settle_reply = setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_done/reply",
            setup.session_id
        )))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(settle_reply.status(), 202);
    let _ = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_interaction_ack",
            "interaction_id": "permission:per_done",
            "request_id": setup.request_id,
            "session_id": setup.session_id,
            "environment_id": setup.env_id,
            "expected_system_account": "alice",
            "kind": "permission",
            "decision": "once",
            "ok": true,
            "outcome": "applied",
        }),
    )
    .await;
    wait_latest(&setup, 4).await;

    // Restart Server so in-memory capabilities and connection generations reset.
    setup.server.stop();
    setup.server = setup.fixture.start();
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    let ready = ws_receive_json(&mut setup.daemon).await;
    assert_eq!(ready["sync_required"], json!(true));
    let sync_req = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
    let new_gen = sync_req["connection_generation"].as_u64().unwrap();

    // Daemon confirms both in active_interactions: Server MUST re-bind ONLY the
    // still-pending per_rebind and NEVER revert the already-applied per_done.
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": new_gen,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "synced",
                "active_interactions": ["permission:per_done", "permission:per_rebind"],
                "interactions": ["permission", "question"],
                "supports_interrupt": true
            }]
        }),
    )
    .await;

    // Wait for capabilities & re-bind to take effect.
    for _ in 0..100 {
        let snap = detail(&setup).await;
        if snap["target_capabilities"]["supports_interrupt"] == json!(true)
            && snap["interactions"].as_array().unwrap().iter().any(|item| {
                item["interaction_id"] == json!("permission:per_rebind")
                    && item["connection_generation"] == json!(new_gen)
            })
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // per_done remains applied and cannot be re-replied.
    let replay_done = setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_done/reply",
            setup.session_id
        )))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_done.status(), 409);

    // per_rebind succeeds on the new generation after Server restart!
    let rebind_reply = setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_rebind/reply",
            setup.session_id
        )))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rebind_reply.status(), 202);
    let dispatched = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(dispatched["interaction_id"], json!("permission:per_rebind"));
}

#[tokio::test]
async fn idle_reconnect_distinguishes_missing_interrupt_declaration_from_explicit_false() {
    let mut setup = setup(&["permission"], true).await;
    let terminal = json!({
        "type": "chat_event",
        "request_id": setup.request_id,
        "environment_id": setup.env_id,
        "session_id": setup.session_id,
        "event_id": format!("{}:1", setup.request_id),
        "daemon_seq": 1,
        "event": {"kind": "terminal", "status": "succeeded", "error": null}
    });
    send_daemon(&mut setup.daemon, terminal.clone()).await;
    next_daemon_type(&mut setup.daemon, "chat_event_ack").await;

    for (declaration, expected) in [
        (None, "unknown"),
        (Some(false), "unsupported"),
        (Some(true), "supported"),
        (None, "unknown"),
    ] {
        setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
        let sync = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
        let generation = sync["connection_generation"].as_u64().unwrap();
        assert!(generation > setup.generation);
        setup.generation = generation;
        assert_eq!(sync["sessions"][0]["session_id"], setup.session_id);
        assert!(sync["sessions"][0]["active_request_id"].is_null());
        let mut status = json!({"session_id": setup.session_id, "state": "synced"});
        if let Some(supported) = declaration {
            status["supports_interrupt"] = json!(supported);
        }
        send_daemon(
            &mut setup.daemon,
            json!({
                "type": "chat_sync_done",
                "environment_id": setup.env_id,
                "connection_generation": generation,
                "expected_system_account": "alice",
                "sessions": [status]
            }),
        )
        .await;
        // The duplicate ACK fences sync processing on this socket. Reading
        // immediately could observe the new generation's initial unknown.
        send_daemon(&mut setup.daemon, terminal.clone()).await;
        next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
        let snapshot = detail(&setup).await;
        assert_eq!(snapshot["latest_seq"], 1);
        assert_eq!(snapshot["needs_verification"], false);
        let caps = &snapshot["target_capabilities"];
        assert_eq!(
            caps["interrupt_capability"], expected,
            "generation {generation}"
        );
        assert_eq!(caps["supports_interrupt"], declaration == Some(true));
        if declaration.is_none() {
            assert_eq!(caps["capabilities"], Value::Null);
        }
    }
}

#[tokio::test]
async fn server_sync_clears_cached_capabilities_when_reconnect_reports_empty_capabilities() {
    // Start with full capabilities (permission + question + supports_interrupt=true)
    // and an active pending permission so both stop and interaction reply are testable.
    let mut setup = setup(&["permission", "question"], true).await;
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_event",
            "request_id": setup.request_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "event_id": format!("{}:1", setup.request_id),
            "daemon_seq": 1,
            "event": permission_event("per_clear_cap"),
        }),
    )
    .await;
    let _ = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    wait_latest(&setup, 1).await;

    let initial = detail(&setup).await;
    assert_eq!(
        initial["target_capabilities"]["interactions"],
        json!(["permission", "question"])
    );
    assert_eq!(
        initial["target_capabilities"]["supports_interrupt"],
        json!(true)
    );

    // 1. Even on the SAME generation where capabilities were previously cached
    // as true, a chat_sync_done reporting empty capabilities + supports_interrupt=false
    // MUST invoke set_capabilities and clear the cached values to empty/false.
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": setup.generation,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "synced",
                "active_interactions": ["permission:per_clear_cap"],
                "interactions": [],
                "supports_interrupt": false
            }]
        }),
    )
    .await;
    for _ in 0..100 {
        let snap = detail(&setup).await;
        if snap["target_capabilities"]["supports_interrupt"] == json!(false)
            && snap["target_capabilities"]["interactions"] == json!([])
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let cleared = detail(&setup).await;
    assert_eq!(cleared["target_capabilities"]["interactions"], json!([]));
    assert_eq!(
        cleared["target_capabilities"]["interrupt_capability"],
        "unsupported"
    );
    assert_eq!(
        cleared["target_capabilities"]["supports_interrupt"],
        json!(false)
    );

    // 2. Reconnect (gen 2), first report true capabilities, then report empty
    // capabilities (e.g., non-interruptible or unconfirmed instance) -> cleared
    // and Server enforces fail-closed on both /stop and /interactions/.../reply.
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    let ready2 = ws_receive_json(&mut setup.daemon).await;
    assert_eq!(ready2["type"], json!("daemon_ready"));
    assert_eq!(ready2["sync_required"], json!(true));
    let sync2 = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
    let gen2 = sync2["connection_generation"].as_u64().unwrap();
    assert_eq!(ready2["connection_generation"], json!(gen2));

    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": gen2,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "synced",
                "active_interactions": ["permission:per_clear_cap"],
                "interactions": ["permission", "question"],
                "supports_interrupt": true
            }]
        }),
    )
    .await;
    for _ in 0..100 {
        let snap = detail(&setup).await;
        if snap["target_capabilities"]["supports_interrupt"] == json!(true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // An unprobed sync must revoke stale support without declaring false.
    assert_eq!(
        detail(&setup).await["target_capabilities"]["interrupt_capability"],
        "supported"
    );
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done",
            "environment_id": setup.env_id,
            "connection_generation": gen2,
            "expected_system_account": "alice",
            "sessions": [{
                "session_id": setup.session_id,
                "state": "synced",
                "active_interactions": ["permission:per_clear_cap"]
            }]
        }),
    )
    .await;
    for _ in 0..100 {
        let snap = detail(&setup).await;
        if snap["target_capabilities"]["supports_interrupt"] == json!(false)
            && snap["target_capabilities"]["interactions"] == json!([])
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let after_empty = detail(&setup).await;
    assert_eq!(
        after_empty["target_capabilities"]["interrupt_capability"],
        "unknown"
    );
    assert_eq!(
        after_empty["target_capabilities"]["interactions"],
        json!([])
    );
    assert_eq!(
        after_empty["target_capabilities"]["supports_interrupt"],
        json!(false)
    );

    // Server MUST fail closed: reject /stop with 422 interrupt_unsupported and
    // reject interaction reply with 422 without forwarding any frame to Daemon.
    let stop_resp = setup
        .client
        .post(
            setup
                .server
                .url(&format!("/api/sessions/{}/stop", setup.session_id)),
        )
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"connection_generation": gen2}))
        .send()
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), 422);
    let stop_body: Value = stop_resp.json().await.unwrap();
    assert_eq!(stop_body["error"], json!("interrupt_unsupported"));

    let reply_resp = setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_clear_cap/reply",
            setup.session_id
        )))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply_resp.status(), 422);

    assert!(
        timeout(
            Duration::from_millis(150),
            ws_receive_json(&mut setup.daemon)
        )
        .await
        .is_err(),
        "fail-closed stop/interaction rejection must not forward frames to Daemon"
    );
}

#[tokio::test]
async fn server_duplicate_replay_ack_confirms_only_the_exact_event() {
    let mut setup = setup(&["permission", "question"], true).await;
    let (mut browser, _) = ws_connect(
        &setup.server,
        &setup.fixture.ca.ca_der,
        Some(&setup.cookie),
        Some(&setup.server.origin()),
        Some("same-origin"),
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut browser).await["type"], json!("ready"));
    assert_eq!(
        ws_receive_json(&mut browser).await["type"],
        json!("directory")
    );

    // Persist daemon_seq = 1, 2, 3, 4 on generation 1.
    for (seq, event) in [
        (1u64, json!({"kind": "status", "status": "running"})),
        (
            2,
            json!({"kind": "delta", "message_id": "msg_dup", "delta": "part1"}),
        ),
        (
            3,
            json!({"kind": "text", "message_id": "msg_dup", "text": "part1"}),
        ),
        (
            4,
            json!({"kind": "terminal", "status": "succeeded", "error": null}),
        ),
    ] {
        send_daemon(
            &mut setup.daemon,
            json!({
                "type": "chat_event",
                "request_id": setup.request_id,
                "environment_id": setup.env_id,
                "session_id": setup.session_id,
                "event_id": format!("{}:{seq}", setup.request_id),
                "daemon_seq": seq,
                "event": event,
            }),
        )
        .await;
        let ack = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
        assert_eq!(ack["through_daemon_seq"], json!(seq));
        let b = timeout(Duration::from_secs(3), ws_receive_json(&mut browser))
            .await
            .unwrap();
        assert_eq!(b["type"], json!("chat_event"));
        assert_eq!(b["seq"], json!(seq));
    }

    // Reconnect (gen 2) and replay ONLY old daemon_seq = 1 via chat_sync_batch:
    // ACK confirms only the exact replayed event, not persisted MAX(daemon_seq).
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    let _ready2 = ws_receive_json(&mut setup.daemon).await;
    let sync2 = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
    let gen2 = sync2["connection_generation"].as_u64().unwrap();
    assert_eq!(sync2["sessions"][0]["last_daemon_seq"], json!(4));

    // Drain directory update from reconnect.
    while let Ok(msg) = timeout(Duration::from_millis(120), ws_receive_json(&mut browser)).await {
        assert_ne!(msg["type"], json!("chat_event"));
    }

    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_batch",
            "environment_id": setup.env_id,
            "connection_generation": gen2,
            "expected_system_account": "alice",
            "events": [{
                "request_id": setup.request_id,
                "session_id": setup.session_id,
                "event_id": format!("{}:1", setup.request_id),
                "daemon_seq": 1,
                "event": {"kind": "status", "status": "running"}
            }]
        }),
    )
    .await;
    let batch_ack = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    assert_eq!(batch_ack["connection_generation"], json!(gen2));
    assert_eq!(batch_ack["session_id"], json!(setup.session_id));
    assert_eq!(batch_ack["through_daemon_seq"], json!(1));
    assert_eq!(
        batch_ack["event_id"],
        json!(format!("{}:1", setup.request_id))
    );

    // Also replay ONLY old daemon_seq = 2 via live chat_event:
    // ACK confirms only the exact replayed event.
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_event",
            "request_id": setup.request_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "event_id": format!("{}:2", setup.request_id),
            "daemon_seq": 2,
            "event": {"kind": "delta", "message_id": "msg_dup", "delta": "part1"}
        }),
    )
    .await;
    let live_ack = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    assert_eq!(live_ack["connection_generation"], json!(gen2));
    assert_eq!(live_ack["through_daemon_seq"], json!(2));
    assert_eq!(
        live_ack["event_id"],
        json!(format!("{}:2", setup.request_id))
    );

    assert!(
        timeout(Duration::from_millis(200), ws_receive_json(&mut browser))
            .await
            .is_err(),
        "replaying old duplicate seq must not broadcast to browser"
    );
    let snap = detail(&setup).await;
    assert_eq!(snap["latest_seq"], json!(4));
    assert_eq!(snap["events"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn server_out_of_order_insert_ack_does_not_clear_a_later_lower_event() {
    let mut setup = setup(&["permission", "question"], true).await;
    for (seq, event) in [
        (9u64, json!({"kind": "status", "status": "running"})),
        (
            3u64,
            json!({"kind": "delta", "message_id": "msg_ooo", "delta": "late"}),
        ),
    ] {
        send_daemon(
            &mut setup.daemon,
            json!({
                "type": "chat_event",
                "request_id": setup.request_id,
                "environment_id": setup.env_id,
                "session_id": setup.session_id,
                "event_id": format!("{}:{seq}", setup.request_id),
                "daemon_seq": seq,
                "event": event,
            }),
        )
        .await;
        if seq == 9 {
            let ack = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
            assert_eq!(ack["through_daemon_seq"], json!(9));
            assert_eq!(ack["event_id"], json!(format!("{}:9", setup.request_id)));
        } else {
            let ack = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
            assert_eq!(ack["through_daemon_seq"], json!(3));
        }
    }
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_event",
            "request_id": setup.request_id,
            "environment_id": setup.env_id,
            "session_id": setup.session_id,
            "event_id": format!("{}:9", setup.request_id),
            "daemon_seq": 9,
            "event": {"kind": "status", "status": "running"}
        }),
    )
    .await;
    let ack = next_daemon_type(&mut setup.daemon, "chat_event_ack").await;
    assert_eq!(ack["through_daemon_seq"], json!(9));
}

#[tokio::test]
async fn reconnect_confirms_pending_capabilities_without_manual_target_check() {
    confirm_pending(false).await;
}

#[tokio::test]
async fn reconnect_rechecks_empty_catalog_before_restoring_pending_capabilities() {
    confirm_pending(true).await;
}

async fn pending_probe() -> (Setup, u64, Value) {
    start_pending_probe(setup(&["permission"], false).await).await
}

async fn start_pending_probe(mut setup: Setup) -> (Setup, u64, Value) {
    send_event(&mut setup, permission_event("per_live")).await;
    wait_latest(&setup, 1).await;
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    let sync = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
    let generation = sync["connection_generation"].as_u64().unwrap();
    assert!(generation > setup.generation);
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_sync_done", "environment_id": setup.env_id,
            "connection_generation": generation, "expected_system_account": "alice",
            "sessions": [{"session_id": setup.session_id, "state": "synced",
                "active_interactions": ["permission:per_live"]}]
        }),
    )
    .await;
    let request = next_daemon_type(&mut setup.daemon, "target_request").await;
    assert_eq!(request["action"], "check_directory");
    assert_eq!(request["instance_id"], "opencode-work");
    assert_eq!(request["directory"], "/tmp/chat-work");
    assert_eq!(
        detail(&setup).await["target_capabilities"]["interactions"],
        json!([])
    );
    (setup, generation, request)
}

fn live_probe(setup: &Setup, generation: u64, request: &Value) -> Value {
    let mut projection = clowder_protocol::TargetCapabilityProjection::blocked(
        "opencode",
        "opencode-work",
        generation,
    );
    projection.interactions.permission = clowder_protocol::CapabilityEntry::confirmed(
        true,
        clowder_protocol::CapabilitySource::Probe,
    );
    json!({
        "type":"target_response", "request_id":request["request_id"],
        "environment_id":setup.env_id, "action":"check_directory", "ok":true,
        "instance_id":"opencode-work","directory":"/tmp/chat-work",
        "canonical_directory":"/tmp/chat-work","interactions":["permission"],
        "models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":[],"tools":true}],
        "capabilities":projection
    })
}

#[tokio::test]
async fn reconnect_fails_closed_for_stale_unknown_narrowed_or_moved_targets() {
    for case in [
        "old_generation",
        "unknown",
        "narrowed",
        "directory_changed",
        "model_missing",
    ] {
        let (mut setup, generation, request) = pending_probe().await;
        let mut response = live_probe(&setup, generation, &request);
        match case {
            "old_generation" => {
                response["capabilities"]["connection_generation"] = json!(setup.generation)
            }
            "unknown" => {
                response.as_object_mut().unwrap().remove("capabilities");
            }
            "narrowed" => {
                response["capabilities"]["interactions"]["permission"]["state"] =
                    json!("unsupported")
            }
            "directory_changed" => response["canonical_directory"] = json!("/tmp/other"),
            "model_missing" => response["models"][0]["id"] = json!("other"),
            _ => unreachable!(),
        }
        send_daemon(&mut setup.daemon, response).await;
        assert!(
            timeout(
                Duration::from_millis(200),
                ws_receive_json(&mut setup.daemon)
            )
            .await
            .is_err()
        );
        let snapshot = detail(&setup).await;
        assert_eq!(
            snapshot["target_capabilities"]["interactions"],
            json!([]),
            "{case}"
        );
        assert_eq!(snapshot["interactions"][0]["state"], "pending");
    }
}

async fn confirm_pending(delayed: bool) {
    let (mut setup, generation, request) = pending_probe().await;
    let request = if delayed {
        cold_probe(&mut setup, &request).await;
        let retry = next_daemon_type(&mut setup.daemon, "target_request").await;
        assert_ne!(retry["request_id"], request["request_id"]);
        assert_eq!(
            detail(&setup).await["target_capabilities"]["interactions"],
            json!([])
        );
        retry
    } else {
        request
    };
    let answer = live_probe(&setup, generation, &request);
    send_daemon(&mut setup.daemon, answer).await;
    wait_permission(&setup).await;

    // A subsequent loss of capabilities in the same generation must supersede
    // recovery and must not start another probe.
    send_daemon(
        &mut setup.daemon,
        json!({
            "type":"chat_sync_done", "environment_id":setup.env_id,
            "connection_generation": generation, "expected_system_account":"alice",
            "sessions":[{"session_id":setup.session_id, "state":"synced",
                         "active_interactions":["permission:per_live"]}]
        }),
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while detail(&setup).await["target_capabilities"]["interactions"] != json!([]) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        timeout(
            Duration::from_millis(150),
            ws_receive_json(&mut setup.daemon)
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn reconnect_unknown_instance_check_supersedes_pending_probe() {
    for late in [true, false] {
        let (mut setup, generation, request) = pending_probe().await;
        let answer = live_probe(&setup, generation, &request);
        if !late {
            send_daemon(&mut setup.daemon, answer.clone()).await;
            wait_permission(&setup).await;
        }
        revoke_instance(&mut setup, generation, &request).await;
        if late {
            send_daemon(&mut setup.daemon, answer).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(
            detail(&setup).await["target_capabilities"]["interactions"],
            json!([]),
            "late={late}"
        );
    }
}

async fn revoke_instance(setup: &mut Setup, generation: u64, request: &Value) {
    let check = setup
        .client
        .post(
            setup
                .server
                .url(&format!("/api/environments/{}/target/check", setup.env_id)),
        )
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(
            &json!({"instance_id":"opencode-work", "directory":"/tmp/chat-work",
                         "connection_generation":generation}),
        );
    let check = tokio::spawn(check.send());
    let newer = next_daemon_type(&mut setup.daemon, "target_request").await;
    assert_ne!(newer["request_id"], request["request_id"]);
    cold_probe(setup, &newer).await;
    assert_eq!(check.await.unwrap().unwrap().status(), 200);
}

async fn second_pending(setup: &mut Setup) -> String {
    let request_id = "req_recovery_seed_0002";
    let create = setup
        .client
        .post(setup.server.url("/api/sessions"))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({
            "request_id":request_id, "environment_id":setup.env_id,
            "instance_id":"opencode-work", "directory":"/tmp/chat-work",
            "canonical_directory":"/tmp/chat-work","connection_generation":setup.generation,
            "model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"},
            "text":"第二条待办"
        }));
    let create = tokio::spawn(create.send());
    let submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;
    let other = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon(
        &mut setup.daemon,
        json!({
            "type":"chat_ack","request_id":request_id,"environment_id":setup.env_id,
            "session_id":other,"ok":true,"interactions":["permission"]
        }),
    )
    .await;
    assert_eq!(create.await.unwrap().unwrap().status(), 202);
    send_daemon(
        &mut setup.daemon,
        json!({
            "type":"chat_event","request_id":request_id,"environment_id":setup.env_id,
            "session_id":other,"event":permission_event("per_other")
        }),
    )
    .await;
    other
}

async fn sync_second(setup: &mut Setup, generation: u64, other: &str) {
    send_daemon(&mut setup.daemon,json!({
        "type":"chat_sync_done","environment_id":setup.env_id,"connection_generation":generation,
        "expected_system_account":"alice","sessions":[{"session_id":other,"state":"synced",
            "active_interactions":["permission:per_other"]}]
    })).await;
}

async fn assert_second_capabilities(setup: &Setup, other: &str, generation: u64, wanted: Value) {
    let snap: Value = get_detail_with(&setup.server, &setup.client, &setup.cookie, other)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(snap["interactions"][0]["connection_generation"], generation);
    assert_eq!(snap["target_capabilities"]["interactions"], wanted);
}

#[tokio::test]
async fn reconnect_split_sync_cannot_reuse_superseded_instance_probe() {
    for late in [false, true] {
        let mut setup = setup(&["permission"], false).await;
        let other = second_pending(&mut setup).await;
        let (mut setup, generation, request) = start_pending_probe(setup).await;
        let answer = live_probe(&setup, generation, &request);
        if !late {
            send_daemon(&mut setup.daemon, answer.clone()).await;
            wait_permission(&setup).await;
        }
        revoke_instance(&mut setup, generation, &request).await;
        sync_second(&mut setup, generation, &other).await;
        if late {
            send_daemon(&mut setup.daemon, answer).await;
        }
        assert_no_frame(&mut setup, 400).await;
        assert_second_capabilities(&setup, &other, generation, json!([])).await;
    }
}

async fn cold_probe(setup: &mut Setup, request: &Value) {
    send_daemon(
        &mut setup.daemon,
        json!({
            "type":"target_response","request_id":request["request_id"],
            "environment_id":setup.env_id,"action":"check_directory","ok":true,
            "instance_id":"opencode-work","directory":"/tmp/chat-work",
            "canonical_directory":"/tmp/chat-work","models":[]
        }),
    )
    .await;
}

async fn expire_pending(setup: &mut Setup) {
    send_event(
        setup,
        json!({"kind":"terminal","status":"succeeded","error":null}),
    )
    .await;
    assert_eq!(
        wait_latest(setup, 3).await["interactions"][0]["state"],
        "expired"
    );
}

#[tokio::test]
async fn reconnect_backoff_stops_when_pending_expires() {
    let (mut setup, _, request) = pending_probe().await;
    cold_probe(&mut setup, &request).await;
    expire_pending(&mut setup).await;
    assert_no_frame(&mut setup, 1800).await;
}

#[tokio::test]
async fn reconnect_backoff_stops_after_session_narrowing() {
    let (mut setup, generation, request) = pending_probe().await;
    cold_probe(&mut setup, &request).await;
    let mut projection = live_probe(&setup, generation, &request)["capabilities"].clone();
    projection["interactions"]["permission"]["state"] = json!("unsupported");
    send_daemon(&mut setup.daemon,json!({
        "type":"chat_sync_done","environment_id":setup.env_id,"connection_generation":generation,
        "expected_system_account":"alice","sessions":[{"session_id":setup.session_id,
            "state":"synced","active_interactions":["permission:per_live"],"capabilities":projection}]
    })).await;
    assert_no_frame(&mut setup, 1800).await;
}

#[tokio::test]
async fn reconnect_backoff_keeps_other_active_chunk() {
    let mut setup = setup(&["permission"], false).await;
    let other = second_pending(&mut setup).await;
    let (mut setup, generation, request) = start_pending_probe(setup).await;
    cold_probe(&mut setup, &request).await;
    sync_second(&mut setup, generation, &other).await;
    expire_pending(&mut setup).await;
    let retry = next_daemon_type(&mut setup.daemon, "target_request").await;
    let answer = live_probe(&setup, generation, &retry);
    send_daemon(&mut setup.daemon, answer).await;
    assert_no_frame(&mut setup, 400).await;
    assert_second_capabilities(&setup, &other, generation, json!(["permission"])).await;
    assert_eq!(
        detail(&setup).await["target_capabilities"]["interactions"],
        json!([])
    );
}

async fn wait_permission(setup: &Setup) {
    timeout(Duration::from_secs(3), async {
        loop {
            let snap = detail(setup).await;
            if snap["target_capabilities"]["interactions"] == json!(["permission"]) {
                assert_eq!(snap["interactions"][0]["state"], "pending");
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

async fn assert_no_frame(setup: &mut Setup, millis: u64) {
    assert!(
        timeout(
            Duration::from_millis(millis),
            ws_receive_json(&mut setup.daemon)
        )
        .await
        .is_err()
    );
}

async fn projected_sync(
    setup: &mut Setup,
    generation: u64,
    session_id: &str,
    permission: &str,
    allow: bool,
) {
    let mut projection = live_probe(setup, generation, &json!({}))["capabilities"].clone();
    projection["interactions"]["permission"]["source"] = json!("adapter_projection");
    if !allow {
        projection["interactions"]["permission"]["state"] = json!("unsupported");
    }
    send_daemon(&mut setup.daemon, json!({
        "type":"chat_sync_done","environment_id":setup.env_id,"connection_generation":generation,
        "expected_system_account":"alice","sessions":[{
            "session_id":session_id,"state":"synced","active_interactions":[permission],
            "interactions":if allow {json!(["permission"])}else{json!([])},"capabilities":projection
        }]
    })).await;
}

#[tokio::test]
async fn reconnect_projected_session_still_requires_a_matching_instance_probe() {
    for case in ["allowed", "denied", "other_tool"] {
        let mut setup = setup(&["permission"], false).await;
        send_event(&mut setup, permission_event("per_live")).await;
        wait_latest(&setup, 1).await;
        setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
        let sync = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
        let generation = sync["connection_generation"].as_u64().unwrap();
        let id = setup.session_id.clone();
        projected_sync(
            &mut setup,
            generation,
            &id,
            "permission:per_live",
            case != "denied",
        )
        .await;
        if case != "denied" {
            let request = next_daemon_type(&mut setup.daemon, "target_request").await;
            assert_eq!(request["action"], "check_directory");
            assert_eq!(
                detail(&setup).await["target_capabilities"]["interactions"],
                json!([])
            );
            let mut answer = live_probe(&setup, generation, &request);
            if case == "other_tool" {
                answer["capabilities"]["tool"] = json!("codex");
            }
            send_daemon(&mut setup.daemon, answer).await;
        }
        if case == "allowed" {
            wait_permission(&setup).await;
        } else {
            assert_no_frame(&mut setup, 400).await;
            assert_eq!(
                detail(&setup).await["target_capabilities"]["interactions"],
                json!([])
            );
        }
    }
}

#[tokio::test]
async fn reconnect_projected_chunk_only_shares_a_live_instance_probe() {
    for revoke in [false, true] {
        let mut setup = setup(&["permission"], false).await;
        let other = second_pending(&mut setup).await;
        let (mut setup, generation, request) = start_pending_probe(setup).await;
        let answer = live_probe(&setup, generation, &request);
        send_daemon(&mut setup.daemon, answer).await;
        wait_permission(&setup).await;
        if revoke {
            revoke_instance(&mut setup, generation, &request).await;
        }
        projected_sync(&mut setup, generation, &other, "permission:per_other", true).await;
        assert_no_frame(&mut setup, 400).await;
        let wanted = if revoke {
            json!([])
        } else {
            json!(["permission"])
        };
        assert_second_capabilities(&setup, &other, generation, wanted).await;
    }
}

#[tokio::test]
async fn reconnect_projected_denial_does_not_consume_another_sessions_check() {
    let mut setup = setup(&["permission"], false).await;
    let other = second_pending(&mut setup).await;
    send_event(&mut setup, permission_event("per_live")).await;
    wait_latest(&setup, 1).await;
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    let sync = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
    let generation = sync["connection_generation"].as_u64().unwrap();
    let id = setup.session_id.clone();
    projected_sync(&mut setup, generation, &id, "permission:per_live", false).await;
    assert_no_frame(&mut setup, 400).await;
    projected_sync(&mut setup, generation, &other, "permission:per_other", true).await;
    let request = next_daemon_type(&mut setup.daemon, "target_request").await;
    let answer = live_probe(&setup, generation, &request);
    send_daemon(&mut setup.daemon, answer).await;
    assert_no_frame(&mut setup, 400).await;
    assert_second_capabilities(&setup, &other, generation, json!(["permission"])).await;
    assert_eq!(
        detail(&setup).await["target_capabilities"]["interactions"],
        json!([])
    );
}
