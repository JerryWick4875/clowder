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
