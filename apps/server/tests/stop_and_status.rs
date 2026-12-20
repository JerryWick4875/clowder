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
    supports_interrupt: bool,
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

async fn expect_no_daemon_type(daemon: &mut WsStream, unexpected: &str, duration: Duration) {
    // Inherently negative assertion: wait a bounded quiet window to prove the
    // Server sent no such frame; positive synchronization elsewhere uses
    // sentinel events instead of sleeps.
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        match timeout(remaining, ws_receive_json(daemon)).await {
            Ok(frame) => assert_ne!(
                frame["type"],
                json!(unexpected),
                "unexpected daemon frame: {frame}"
            ),
            Err(_) => return,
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
        .json(&json!({"invite": invitation["code"], "device_name": "laptop", "system_account": "alice"}))
        .send()
        .await
        .unwrap();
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

async fn setup_with(supports_interrupt: bool, capabilities: &[&str]) -> Setup {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) = pair(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_connect(&server, &fixture, &credential).await;
    assert_eq!(ws_receive_json(&mut daemon).await["type"], "daemon_ready");

    let mut setup = Setup {
        fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        credential,
        session_id: String::new(),
        request_id: "req_stop_seed_0001".into(),
        daemon,
        generation: 0,
        supports_interrupt,
    };
    setup.generation = current_generation(&setup).await;

    let pending = tokio::spawn({
        let client = setup.client.clone();
        let url = setup
            .server
            .url(&format!("/api/environments/{}/target/check", setup.env_id));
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
                .json(&json!({
                    "instance_id": "opencode-work",
                    "directory": "/tmp/chat-work",
                    "connection_generation": generation
                }))
                .send()
                .await
                .unwrap()
        }
    });
    let target = next_daemon_type(&mut setup.daemon, "target_request").await;
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "target_response",
            "request_id": target["request_id"],
            "environment_id": setup.env_id,
            "action": "check_directory",
            "ok": true,
            "instance_id": "opencode-work",
            "directory": "/tmp/chat-work",
            "canonical_directory": "/tmp/chat-work",
            "models": [],
            "interactions": capabilities,
            "supports_interrupt": supports_interrupt,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 200);

    let post = tokio::spawn({
        let client = setup.client.clone();
        let url = setup.server.url("/api/sessions");
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        let env_id = setup.env_id.clone();
        let generation = setup.generation;
        let request_id = setup.request_id.clone();
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({
                    "request_id": request_id,
                    "environment_id": env_id,
                    "instance_id": "opencode-work",
                    "directory": "/tmp/chat-work",
                    "canonical_directory": "/tmp/chat-work",
                    "connection_generation": generation,
                    "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
                    "text": "需要支持停止的会话"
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

async fn start_setup(supports_interrupt: bool, capabilities: &[&str]) -> Setup {
    setup_with(supports_interrupt, capabilities).await
}

async fn create_additional_session(setup: &mut Setup, request_id: &'static str) -> String {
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
                    "request_id": request_id,
                    "environment_id": env_id,
                    "instance_id": "opencode-work",
                    "directory": "/tmp/chat-work",
                    "canonical_directory": "/tmp/chat-work",
                    "connection_generation": generation,
                    "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
                    "text": "第二个可停止会话"
                }))
                .send()
                .await
                .unwrap()
        }
    });
    let submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": setup.env_id,
            "session_id": session_id,
            "ok": true,
            "interactions": ["permission", "question"],
            "supports_interrupt": setup.supports_interrupt,
        }),
    )
    .await;
    assert_eq!(post.await.unwrap().status(), 202);
    session_id
}

fn stop_body(generation: u64) -> Value {
    json!({"connection_generation": generation})
}

async fn post_stop_with(
    setup: &Setup,
    session_id: &str,
    cookie: &str,
    csrf: &str,
    generation: u64,
) -> reqwest::Response {
    setup
        .client
        .post(
            setup
                .server
                .url(&format!("/api/sessions/{session_id}/stop")),
        )
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", setup.server.origin())
        .json(&stop_body(generation))
        .send()
        .await
        .unwrap()
}

async fn detail_for(setup: &Setup, cookie: &str, session_id: &str) -> Value {
    let response = setup
        .client
        .get(setup.server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn detail(setup: &Setup) -> Value {
    detail_for(setup, &setup.cookie, &setup.session_id).await
}

async fn wait_detail<F>(setup: &Setup, session_id: &str, pred: F) -> Value
where
    F: Fn(&Value) -> bool,
{
    for _ in 0..150 {
        let snapshot = detail_for(setup, &setup.cookie, session_id).await;
        if pred(&snapshot) {
            return snapshot;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("detail condition not reached for {session_id}");
}

fn send_event_frame(setup: &Setup, session_id: &str, request_id: &str, event: Value) -> Value {
    json!({
        "type": "chat_event",
        "request_id": request_id,
        "environment_id": setup.env_id,
        "session_id": session_id,
        "event": event,
    })
}

async fn send_event(setup: &mut Setup, session_id: &str, request_id: &str, event: Value) {
    let frame = send_event_frame(setup, session_id, request_id, event);
    send_daemon(&mut setup.daemon, frame).await;
}

async fn ack_stop(
    setup: &mut Setup,
    request_id: &str,
    session_id: &str,
    generation: u64,
    ok: bool,
    outcome: &str,
) {
    send_daemon(
        &mut setup.daemon,
        json!({
            "type": "chat_stop_ack",
            "request_id": request_id,
            "session_id": session_id,
            "environment_id": setup.env_id,
            "connection_generation": generation,
            "expected_system_account": "alice",
            "ok": ok,
            "outcome": outcome,
        }),
    )
    .await;
}

async fn browser(setup: &Setup, cookie: &str) -> WsStream {
    let (mut socket, _) = ws_connect(
        &setup.server,
        &setup.fixture.ca.ca_der,
        Some(cookie),
        Some(&setup.server.origin()),
        Some("same-origin"),
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut socket).await["type"], "ready");
    assert_eq!(ws_receive_json(&mut socket).await["type"], "directory");
    socket
}

async fn wait_browser_event(socket: &mut WsStream, kind: &str) -> Value {
    loop {
        let event = ws_receive_json(socket).await;
        if event["type"] == json!("chat_event") && event["event"]["kind"] == json!(kind) {
            return event;
        }
    }
}

async fn collect_browser_events_until(socket: &mut WsStream, kind: &str) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let event = ws_receive_json(socket).await;
        if event["type"] == json!("chat_event") {
            events.push(event.clone());
            if event["event"]["kind"] == json!(kind) {
                return events;
            }
        }
    }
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

#[tokio::test]
async fn session_detail_distinguishes_unknown_new_generation_from_successful_chat_ack_capability() {
    for acknowledged_support in [true, false] {
        let mut setup = start_setup(true, &["permission", "question"]).await;
        let initial = detail(&setup).await;
        assert_eq!(
            initial["target_capabilities"]["interrupt_capability"],
            json!("supported")
        );
        assert_eq!(
            initial["target_capabilities"]["supports_interrupt"],
            json!(true)
        );

        // A replacement connection starts with an empty per-generation cache.
        // Before sync or a successful chat ACK, false is only the fail-closed
        // compatibility value; the capability itself is still unknown.
        setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
        let ready = ws_receive_json(&mut setup.daemon).await;
        assert_eq!(ready["type"], json!("daemon_ready"));
        assert_eq!(ready["sync_required"], json!(true));
        let sync = next_daemon_type(&mut setup.daemon, "chat_sync_request").await;
        let new_generation = sync["connection_generation"].as_u64().unwrap();
        assert!(new_generation > setup.generation);
        let unknown = wait_detail(&setup, &setup.session_id, |snapshot| {
            snapshot["target_capabilities"]["interrupt_capability"] == json!("unknown")
        })
        .await;
        assert_eq!(
            unknown["target_capabilities"]["supports_interrupt"],
            json!(false)
        );

        // Unknown remains fail-closed for the existing stop authorization gate.
        let rejected = post_stop_with(
            &setup,
            &setup.session_id,
            &setup.cookie,
            &setup.csrf,
            new_generation,
        )
        .await;
        assert_eq!(rejected.status(), 422);
        assert_eq!(
            rejected.json::<Value>().await.unwrap()["error"],
            json!("interrupt_unsupported")
        );
        expect_no_daemon_type(&mut setup.daemon, "chat_stop", Duration::from_millis(100)).await;

        let request_id = if acknowledged_support {
            "req_new_gen_supported_01"
        } else {
            "req_new_gen_unsupported1"
        };
        let post = tokio::spawn({
            let client = setup.client.clone();
            let url = setup.server.url("/api/sessions");
            let origin = setup.server.origin();
            let cookie = setup.cookie.clone();
            let csrf = setup.csrf.clone();
            let session_id = setup.session_id.clone();
            async move {
                client
                    .post(url)
                    .header("Cookie", cookie)
                    .header("X-CSRF-Token", csrf)
                    .header("Origin", origin)
                    .json(&json!({
                        "request_id": request_id,
                        "session_id": session_id,
                        "connection_generation": new_generation,
                        "text": "新代次确认停止能力"
                    }))
                    .send()
                    .await
                    .unwrap()
            }
        });
        let submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;
        assert_eq!(submit["request_id"], json!(request_id));
        send_daemon(
            &mut setup.daemon,
            json!({
                "type": "chat_ack",
                "request_id": request_id,
                "environment_id": setup.env_id,
                "session_id": setup.session_id,
                "ok": true,
                "interactions": ["permission", "question"],
                "supports_interrupt": acknowledged_support,
            }),
        )
        .await;
        assert_eq!(post.await.unwrap().status(), 202);

        let expected = if acknowledged_support {
            "supported"
        } else {
            "unsupported"
        };
        let confirmed = wait_detail(&setup, &setup.session_id, |snapshot| {
            snapshot["target_capabilities"]["interrupt_capability"] == json!(expected)
        })
        .await;
        assert_eq!(
            confirmed["target_capabilities"]["supports_interrupt"],
            json!(acknowledged_support)
        );
    }
}

#[tokio::test]
async fn server_stop_rejects_cross_account_offline_or_inactive_session_without_faking_interrupted()
{
    // Cross-account, unknown, stale generation, invalid auth/CSRF and inactive
    // sessions are rejected without emitting `chat_stop` or faking interrupted.
    let mut setup = start_setup(true, &["permission", "question"]).await;
    let unknown = post_stop_with(
        &setup,
        "ses_unknown",
        &setup.cookie,
        &setup.csrf,
        setup.generation,
    )
    .await;
    assert_eq!(unknown.status(), 404);

    let unauthenticated = setup
        .client
        .post(
            setup
                .server
                .url(&format!("/api/sessions/{}/stop", setup.session_id)),
        )
        .json(&stop_body(setup.generation))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), 401);

    let wrong_origin = setup
        .client
        .post(
            setup
                .server
                .url(&format!("/api/sessions/{}/stop", setup.session_id)),
        )
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", "https://evil.invalid")
        .json(&stop_body(setup.generation))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_origin.status(), 403);

    let missing_csrf = setup
        .client
        .post(
            setup
                .server
                .url(&format!("/api/sessions/{}/stop", setup.session_id)),
        )
        .header("Cookie", &setup.cookie)
        .header("Origin", setup.server.origin())
        .json(&stop_body(setup.generation))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_csrf.status(), 403);

    let hash = clowder_server::auth::hash_password("bob correct horse battery").unwrap();
    let conn = rusqlite::Connection::open(&setup.fixture.db).unwrap();
    conn.execute(
        "INSERT INTO accounts (username,password_hash,created_at) VALUES ('bob',?1,1)",
        rusqlite::params![hash],
    )
    .unwrap();
    drop(conn);
    let (bob_cookie, bob_csrf, _) = login_ok(
        &setup.server,
        &setup.client,
        "bob",
        "bob correct horse battery",
    )
    .await;
    let cross_account = post_stop_with(
        &setup,
        &setup.session_id,
        &bob_cookie,
        &bob_csrf,
        setup.generation,
    )
    .await;
    assert_eq!(cross_account.status(), 404);

    let stale = post_stop_with(
        &setup,
        &setup.session_id,
        &setup.cookie,
        &setup.csrf,
        setup.generation + 100,
    )
    .await;
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.json::<Value>().await.unwrap()["error"],
        "target_generation_mismatch"
    );
    expect_no_daemon_type(&mut setup.daemon, "chat_stop", Duration::from_millis(180)).await;

    let snapshot = detail(&setup).await;
    assert_eq!(snapshot["stop_pending"], false);
    assert_eq!(snapshot["active_request_id"], setup.request_id);
    assert!(
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| !matches!(
                event["kind"].as_str(),
                Some("stop_requested" | "stop_failed" | "terminal")
            ))
    );

    // Complete the turn naturally; stopping an inactive session must fail
    // without faking interrupted or overwriting succeeded.
    let inactive_session = setup.session_id.clone();
    let inactive_request = setup.request_id.clone();
    send_event(
        &mut setup,
        &inactive_session,
        &inactive_request,
        json!({"kind": "terminal", "status": "succeeded", "error": null}),
    )
    .await;
    wait_detail(&setup, &inactive_session, |snapshot| {
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "terminal")
    })
    .await;
    let inactive = post_stop_with(
        &setup,
        &setup.session_id,
        &setup.cookie,
        &setup.csrf,
        setup.generation,
    )
    .await;
    assert_eq!(inactive.status(), 409);
    assert_eq!(
        inactive.json::<Value>().await.unwrap()["error"],
        "no_active_turn"
    );
    expect_no_daemon_type(&mut setup.daemon, "chat_stop", Duration::from_millis(150)).await;
    let snapshot = detail(&setup).await;
    let terminals: Vec<Value> = snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "terminal")
        .cloned()
        .collect();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0]["event"]["status"], "succeeded");
    assert!(
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["kind"] != "stop_requested")
    );

    // An instance without interrupt capability is rejected before any frame.
    let mut unsupported = start_setup(false, &["permission", "question"]).await;
    let response = post_stop_with(
        &unsupported,
        &unsupported.session_id,
        &unsupported.cookie,
        &unsupported.csrf,
        unsupported.generation,
    )
    .await;
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        "interrupt_unsupported"
    );
    expect_no_daemon_type(
        &mut unsupported.daemon,
        "chat_stop",
        Duration::from_millis(180),
    )
    .await;
    let snapshot = detail(&unsupported).await;
    assert_eq!(snapshot["stop_pending"], false);
    assert!(
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| !matches!(
                event["kind"].as_str(),
                Some("stop_requested" | "stop_failed" | "terminal")
            ))
    );

    // Offline environments also reject without pretending the turn stopped.
    let mut offline = start_setup(true, &["permission", "question"]).await;
    offline.daemon.close(None).await.unwrap();
    for _ in 0..150 {
        let directory: Value = offline
            .client
            .get(offline.server.url("/api/environments"))
            .header("Cookie", &offline.cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let status = directory["environments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == json!(offline.env_id))
            .and_then(|item| item["status"].as_str())
            .map(str::to_owned);
        if status.as_deref() == Some("offline") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let response = post_stop_with(
        &offline,
        &offline.session_id,
        &offline.cookie,
        &offline.csrf,
        offline.generation,
    )
    .await;
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        "environment_offline"
    );
    let snapshot = detail(&offline).await;
    assert_eq!(snapshot["stop_pending"], false);
    assert!(
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| !matches!(
                event["kind"].as_str(),
                Some("stop_requested" | "stop_failed" | "terminal")
            ))
    );
    assert_eq!(snapshot["target_capabilities"]["supports_interrupt"], false);
    assert_eq!(
        snapshot["target_capabilities"]["interrupt_capability"],
        "unknown"
    );
}

#[tokio::test]
async fn server_stop_dispatches_bound_frame_and_only_persists_interrupted_after_terminal() {
    let mut setup = start_setup(true, &["permission", "question"]).await;
    let mut browser_socket = browser(&setup, &setup.cookie).await;
    let session_id = setup.session_id.clone();
    let request_id = setup.request_id.clone();
    let generation = setup.generation;

    let stop_task = tokio::spawn({
        let client = setup.client.clone();
        let url = setup
            .server
            .url(&format!("/api/sessions/{session_id}/stop"));
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&stop_body(generation))
                .send()
                .await
                .unwrap()
        }
    });
    let stop_frame = next_daemon_type(&mut setup.daemon, "chat_stop").await;
    assert_eq!(stop_frame["request_id"], request_id);
    assert_eq!(stop_frame["session_id"], session_id);
    assert_eq!(stop_frame["environment_id"], setup.env_id);
    assert_eq!(stop_frame["connection_generation"], generation);
    assert_eq!(stop_frame["expected_system_account"], "alice");

    let broadcast = wait_browser_event(&mut browser_socket, "stop_requested").await;
    assert_eq!(broadcast["request_id"], request_id);
    assert_eq!(broadcast["session_id"], session_id);

    let pending = wait_detail(&setup, &session_id, |snapshot| {
        snapshot["stop_pending"] == true
    })
    .await;
    assert_eq!(pending["active_request_id"], request_id);
    assert_eq!(pending["requests"][0]["state"], "accepted");
    assert!(
        pending["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["kind"] != "terminal")
    );
    assert_eq!(
        pending["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["kind"] == "stop_requested")
            .count(),
        1
    );

    // Repeated stop clicks are idempotent and do not send a second frame or
    // append another marker while the same stop is pending.
    let repeated =
        post_stop_with(&setup, &session_id, &setup.cookie, &setup.csrf, generation).await;
    assert_eq!(repeated.status(), 202);
    let repeated_body: Value = repeated.json().await.unwrap();
    assert_eq!(repeated_body["state"], "stop_requested");
    expect_no_daemon_type(&mut setup.daemon, "chat_stop", Duration::from_millis(150)).await;

    // A stale/wrongly-bound stop ACK is ignored; the first request keeps waiting.
    let mut wrong_ack = json!({
        "type": "chat_stop_ack",
        "request_id": request_id,
        "session_id": session_id,
        "environment_id": setup.env_id,
        "connection_generation": generation + 1,
        "expected_system_account": "alice",
        "ok": true,
        "outcome": "accepted",
    });
    send_daemon(&mut setup.daemon, wrong_ack.clone()).await;
    wrong_ack["connection_generation"] = json!(generation);
    wrong_ack["expected_system_account"] = json!("mallory");
    send_daemon(&mut setup.daemon, wrong_ack).await;
    // Reader frames are processed in order; a valid sentinel event proves both
    // rejected ACKs were consumed without relying on wall-clock timing.
    send_event(
        &mut setup,
        &session_id,
        &request_id,
        json!({"kind": "status", "status": "running"}),
    )
    .await;
    wait_detail(&setup, &session_id, |snapshot| {
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "status")
    })
    .await;
    assert!(!stop_task.is_finished());

    // The valid ACK only acknowledges receipt/forwarding, not interruption.
    ack_stop(
        &mut setup,
        &request_id,
        &session_id,
        generation,
        true,
        "accepted",
    )
    .await;
    let response = stop_task.await.unwrap();
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["state"], "stop_requested");
    assert_eq!(body["request_id"], request_id);
    let after_ack = detail(&setup).await;
    assert_eq!(after_ack["stop_pending"], true);
    assert_eq!(after_ack["requests"][0]["state"], "accepted");
    assert!(
        after_ack["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["kind"] != "terminal")
    );

    // Only the upstream-confirmed terminal(interrupted) persists and broadcasts.
    send_event(
        &mut setup,
        &session_id,
        &request_id,
        json!({"kind": "terminal", "status": "interrupted", "error": "user"}),
    )
    .await;
    let terminal_broadcast = wait_browser_event(&mut browser_socket, "terminal").await;
    assert_eq!(terminal_broadcast["event"]["status"], "interrupted");
    assert_eq!(terminal_broadcast["event"]["error"], "user");
    let finished = wait_detail(&setup, &session_id, |snapshot| {
        snapshot["stop_pending"] == false
            && snapshot["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["kind"] == "terminal")
    })
    .await;
    assert_eq!(
        finished["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "terminal")
            .count(),
        1
    );
    assert_eq!(finished["active_request_id"], Value::Null);
    let after_finish =
        post_stop_with(&setup, &session_id, &setup.cookie, &setup.csrf, generation).await;
    assert_eq!(after_finish.status(), 409);
    assert_eq!(
        after_finish.json::<Value>().await.unwrap()["error"],
        "no_active_turn"
    );
    expect_no_daemon_type(&mut setup.daemon, "chat_stop", Duration::from_millis(150)).await;

    // Stop racing with natural completion: succeeded must win and a later
    // interrupted terminal must not overwrite it.
    let race_session = create_additional_session(&mut setup, "req_stop_race_0001").await;
    let race_request = "req_stop_race_0001";
    let stop_task = tokio::spawn({
        let client = setup.client.clone();
        let url = setup
            .server
            .url(&format!("/api/sessions/{race_session}/stop"));
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&stop_body(generation))
                .send()
                .await
                .unwrap()
        }
    });
    let race_frame = next_daemon_type(&mut setup.daemon, "chat_stop").await;
    assert_eq!(race_frame["request_id"], race_request);
    ack_stop(
        &mut setup,
        race_request,
        &race_session,
        generation,
        true,
        "accepted",
    )
    .await;
    assert_eq!(stop_task.await.unwrap().status(), 202);
    send_event(
        &mut setup,
        &race_session,
        race_request,
        json!({"kind": "terminal", "status": "succeeded", "error": null}),
    )
    .await;
    let race_finished = wait_detail(&setup, &race_session, |snapshot| {
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "terminal")
    })
    .await;
    assert_eq!(race_finished["stop_pending"], false);
    send_event(
        &mut setup,
        &race_session,
        race_request,
        json!({"kind": "terminal", "status": "interrupted", "error": "user"}),
    )
    .await;
    // Negative quiet window: duplicate/rejected terminal produces no persisted
    // event or broadcast, so we wait briefly before confirming success stayed.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let race_after = detail_for(&setup, &setup.cookie, &race_session).await;
    let race_terminals: Vec<Value> = race_after["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "terminal")
        .cloned()
        .collect();
    assert_eq!(race_terminals.len(), 1);
    assert_eq!(race_terminals[0]["event"]["status"], "succeeded");
}

#[tokio::test]
async fn server_stop_while_waiting_approval_expires_pending_interaction() {
    let mut setup = start_setup(true, &["permission", "question"]).await;
    let mut browser_socket = browser(&setup, &setup.cookie).await;
    let session_id = setup.session_id.clone();
    let request_id = setup.request_id.clone();
    let generation = setup.generation;
    send_event(
        &mut setup,
        &session_id,
        &request_id,
        permission_event("per_stop_wait"),
    )
    .await;
    let pending = wait_detail(&setup, &session_id, |snapshot| {
        snapshot["interactions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item["interaction_id"] == "permission:per_stop_wait" && item["state"] == "pending"
            })
    })
    .await;
    assert_eq!(pending["pending_interaction_count"], 1);

    let stop_task = tokio::spawn({
        let client = setup.client.clone();
        let url = setup
            .server
            .url(&format!("/api/sessions/{session_id}/stop"));
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&stop_body(generation))
                .send()
                .await
                .unwrap()
        }
    });
    let frame = next_daemon_type(&mut setup.daemon, "chat_stop").await;
    assert_eq!(frame["request_id"], request_id);
    ack_stop(
        &mut setup,
        &request_id,
        &session_id,
        generation,
        true,
        "accepted",
    )
    .await;
    assert_eq!(stop_task.await.unwrap().status(), 202);

    send_event(
        &mut setup,
        &session_id,
        &request_id,
        json!({"kind": "terminal", "status": "interrupted", "error": "user"}),
    )
    .await;
    let resolved = wait_browser_event(&mut browser_socket, "interaction_resolved").await;
    assert_eq!(resolved["event"]["item_id"], "per_stop_wait");
    assert_eq!(resolved["event"]["state"], "expired");
    assert_eq!(resolved["event"]["outcome"], "expired");
    let snapshot = wait_detail(&setup, &session_id, |snapshot| {
        snapshot["interactions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["state"] == "expired")
    })
    .await;
    assert_eq!(snapshot["pending_interaction_count"], 0);
    assert_eq!(snapshot["interactions"][0]["state"], "expired");
    assert_eq!(snapshot["interactions"][0]["outcome"], "expired");
    assert_ne!(snapshot["interactions"][0]["decision"], "once");
}

#[tokio::test]
async fn server_rejects_forged_stop_lifecycle_events_from_daemon() {
    let mut setup = start_setup(true, &["permission", "question"]).await;
    let mut browser_socket = browser(&setup, &setup.cookie).await;
    let session_id = setup.session_id.clone();
    let request_id = setup.request_id.clone();
    let forged_secret = "FORGED_STOP_FAILED_SECRET";
    send_event(
        &mut setup,
        &session_id,
        &request_id,
        json!({"kind": "stop_requested"}),
    )
    .await;
    send_event(
        &mut setup,
        &session_id,
        &request_id,
        json!({"kind": "stop_failed", "error": forged_secret}),
    )
    .await;
    // A valid sentinel frame processed after the forged frames proves the
    // Daemon reader has consumed them without relying on a wall-clock sleep.
    send_event(
        &mut setup,
        &session_id,
        &request_id,
        json!({"kind": "status", "status": "running"}),
    )
    .await;
    let browser_events = collect_browser_events_until(&mut browser_socket, "status").await;
    assert_eq!(browser_events.len(), 1);
    assert_eq!(browser_events[0]["event"]["kind"], "status");
    assert!(browser_events.iter().all(|event| !matches!(
        event["event"]["kind"].as_str(),
        Some("stop_requested" | "stop_failed")
    )));
    let snapshot = detail(&setup).await;
    assert_eq!(snapshot["stop_pending"], false);
    assert_eq!(snapshot["latest_seq"], 1);
    assert!(
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| !matches!(
                event["kind"].as_str(),
                Some("stop_requested" | "stop_failed")
            ))
    );
    assert_eq!(snapshot["events"][0]["event"]["kind"], "status");
    assert!(!setup.server.logs().contains(forged_secret));
}

#[tokio::test]
async fn server_stop_ack_failure_clears_pending_without_faking_interrupted() {
    let mut setup = start_setup(true, &["permission", "question"]).await;
    let session_id = setup.session_id.clone();
    let request_id = setup.request_id.clone();
    let generation = setup.generation;
    let stop_task = tokio::spawn({
        let client = setup.client.clone();
        let url = setup
            .server
            .url(&format!("/api/sessions/{session_id}/stop"));
        let origin = setup.server.origin();
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&stop_body(generation))
                .send()
                .await
                .unwrap()
        }
    });
    next_daemon_type(&mut setup.daemon, "chat_stop").await;
    ack_stop(
        &mut setup,
        &request_id,
        &session_id,
        generation,
        false,
        "not_active",
    )
    .await;
    let response = stop_task.await.unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        "not_active"
    );
    let snapshot = detail(&setup).await;
    assert_eq!(snapshot["stop_pending"], false);
    assert!(
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "stop_failed" && event["event"]["error"] == "not_active")
    );
    assert!(
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["kind"] != "terminal")
    );
    assert_eq!(snapshot["requests"][0]["state"], "accepted");
}

#[tokio::test]
async fn daemon_and_server_rate_limited_failure_never_switches_account_or_leaks_upstream_body() {
    let mut setup = start_setup(true, &["permission", "question"]).await;
    let mut browser_socket = browser(&setup, &setup.cookie).await;
    let session_id = setup.session_id.clone();
    let request_id = setup.request_id.clone();

    // A forged raw error body is rejected by the terminal whitelist and never
    // logged or broadcast.
    let secret = "UPSTREAM_429_BODY_SECRET";
    send_event(
        &mut setup,
        &session_id,
        &request_id,
        json!({"kind": "terminal", "status": "failed", "error": secret}),
    )
    .await;
    // A valid sentinel processed after the forged frame proves the reader
    // consumed and rejected it without a sleep.
    send_event(
        &mut setup,
        &session_id,
        &request_id,
        json!({"kind": "status", "status": "running"}),
    )
    .await;
    let snapshot = wait_detail(&setup, &session_id, |snapshot| {
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "status")
    })
    .await;
    assert!(
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["kind"] != "terminal")
    );
    assert!(!setup.server.logs().contains(secret));

    // The whitelist rate_limited failure from the Daemon is persisted and
    // broadcast without any server retry, model switch or account switch.
    send_event(
        &mut setup,
        &session_id,
        &request_id,
        json!({"kind": "terminal", "status": "failed", "error": "rate_limited"}),
    )
    .await;
    let broadcast = wait_browser_event(&mut browser_socket, "terminal").await;
    assert_eq!(broadcast["event"]["status"], "failed");
    assert_eq!(broadcast["event"]["error"], "rate_limited");
    let snapshot = wait_detail(&setup, &session_id, |snapshot| {
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "terminal")
    })
    .await;
    assert_eq!(
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["kind"] == "terminal")
            .unwrap()["event"]["error"],
        "rate_limited"
    );
    assert!(!snapshot.to_string().contains(secret));
    assert!(!setup.server.logs().contains(secret));
    expect_no_daemon_type(&mut setup.daemon, "chat_submit", Duration::from_millis(180)).await;
    expect_no_daemon_type(&mut setup.daemon, "chat_stop", Duration::from_millis(100)).await;

    // quota_exhausted is also accepted as a safe whitelist terminal category.
    let second = create_additional_session(&mut setup, "req_quota_terminal_01").await;
    send_event(
        &mut setup,
        &second,
        "req_quota_terminal_01",
        json!({"kind": "terminal", "status": "failed", "error": "quota_exhausted"}),
    )
    .await;
    let snapshot = wait_detail(&setup, &second, |snapshot| {
        snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "terminal")
    })
    .await;
    assert_eq!(snapshot["events"][0]["event"]["error"], "quota_exhausted");
    expect_no_daemon_type(&mut setup.daemon, "chat_submit", Duration::from_millis(150)).await;
    assert_eq!(
        detail_for(&setup, &setup.cookie, &second).await["requests"][0]["state"],
        "accepted"
    );
}
