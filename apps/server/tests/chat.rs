mod common;

use common::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

async fn create_invitation(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
) -> (String, String) {
    let response = client
        .post(server.url("/api/pairing/invitations"))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let body: Value = response.json().await.unwrap();
    (
        body["invitation"]["id"].as_str().unwrap().to_owned(),
        body["code"].as_str().unwrap().to_owned(),
    )
}

async fn create_write_sessions_token(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
) -> String {
    let response = client
        .post(server.url("/api/tokens"))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .json(&json!({"name":"chat test","scopes":["write_sessions", "read_targets"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    response.json::<Value>().await.unwrap()["secret"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn pair_with_daemon(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    device: &str,
    account: &str,
) -> (String, String) {
    let (id, code) = create_invitation(server, client, cookie, csrf).await;
    let claimed = client
        .post(server.url("/api/daemon/pairing/claim"))
        .json(&json!({"invite": code, "device_name": device, "system_account": account}))
        .send()
        .await
        .unwrap();
    assert_eq!(claimed.status(), 200);
    let claimed: Value = claimed.json().await.unwrap();
    let claim_credential = claimed["claim_credential"].as_str().unwrap().to_owned();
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

async fn daemon_ws_connect(
    server: &TestServer,
    ca_der: &rustls::pki_types::CertificateDer<'static>,
    credential: &str,
) -> WsStream {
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
    let (stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await
            .unwrap();
    stream
}

async fn next_daemon_submit_with_timeout(
    daemon: &mut WsStream,
    duration: Duration,
) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match timeout(remaining, ws_receive_json(daemon)).await {
            Ok(value) if value["type"] == json!("chat_submit") => return Some(value),
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

async fn next_daemon_submit(daemon: &mut WsStream) -> Value {
    next_daemon_submit_with_timeout(daemon, Duration::from_secs(3))
        .await
        .expect("daemon frame timeout")
}

async fn send_daemon_frame(daemon: &mut WsStream, value: Value) {
    daemon
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn post_chat(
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

fn spawn_post_chat(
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

fn spawn_post_chat_with_key(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    key: &str,
    body: Value,
) -> tokio::task::JoinHandle<reqwest::Response> {
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let client = client.clone();
    let cookie = cookie.to_owned();
    let csrf = csrf.to_owned();
    let key = key.to_owned();
    tokio::spawn(async move {
        client
            .post(url)
            .header("Cookie", cookie)
            .header("X-CSRF-Token", csrf)
            .header("Origin", origin)
            .header("Idempotency-Key", key)
            .json(&body)
            .send()
            .await
            .unwrap()
    })
}

async fn send_event(
    daemon: &mut WsStream,
    env_id: &str,
    session_id: &str,
    request_id: &str,
    event: Value,
) {
    send_daemon_frame(
        daemon,
        json!({
            "type": "chat_event",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "event": event,
        }),
    )
    .await;
}

async fn wait_for_browser_chat_event(browser: &mut WsStream) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), ws_receive_json(browser))
            .await
            .expect("browser frame timeout");
        if value["type"] == json!("chat_event") {
            return value;
        }
    }
}

async fn environment_generation(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    env_id: &str,
) -> u64 {
    loop {
        let body: Value = client
            .get(server.url("/api/environments"))
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(entry) = body["environments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == json!(env_id))
            && let Some(generation) = entry["connection_generation"].as_u64()
            && generation > 0
        {
            return generation;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn session_detail(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    session_id: &str,
) -> Value {
    let detail: Value = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for event in detail["events"].as_array().unwrap() {
        let request = detail["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|request| request["request_id"] == event["request_id"])
            .expect("every event must have its request in the same snapshot");
        assert_eq!(request["state"], "accepted");
        assert!(request["error"].is_null());
    }
    detail
}

#[tokio::test]
async fn chat_first_message_retransmit_conflicts_history_and_second_turn() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = ws_receive_json(&mut daemon).await;
    assert_eq!(ready["type"], json!("daemon_ready"));
    let generation = environment_generation(&server, &client, &cookie, &env_id).await;

    let (mut browser, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie),
        Some(&server.origin()),
        Some("same-origin"),
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut browser).await["type"], json!("ready"));
    assert_eq!(
        ws_receive_json(&mut browser).await["type"],
        json!("directory")
    );

    let no_csrf = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .json(&json!({"request_id": "req_no_csrf_000000001", "text": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), 403);

    let first_request_id = "req_first_000000000001";
    let first_text = "你好，\n请记住这轮上下文；执行一轮受控工具记录。";
    let first_body = json!({
        "request_id": first_request_id,
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "directory": "/tmp/clowder-chat-work",
        "canonical_directory": "/tmp/clowder-chat-work",
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
        "text": first_text,
    });
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, first_body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(first_request_id));
    assert_eq!(submit["environment_id"], json!(env_id));
    assert_eq!(submit["instance_id"], json!("opencode-work"));
    assert_eq!(submit["directory"], json!("/tmp/clowder-chat-work"));
    assert_eq!(submit["expected_system_account"], json!("alice"));
    assert_eq!(submit["text"], json!(first_text));
    assert_eq!(submit["provider_id"], json!("litellm"));
    assert_eq!(submit["model_id"], json!("glm--glm-5.4"));
    assert_eq!(submit["variant"], json!("default"));
    assert_eq!(submit["allow_create_session"], json!(true));
    assert!(
        submit.get("native_session_id").is_none(),
        "native session ids stay in the running environment"
    );
    let session_id = submit["session_id"].as_str().unwrap().to_owned();

    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": first_request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    // ACK and the first event arrive back-to-back before HTTP finishes.
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        first_request_id,
        json!({"kind": "delta", "message_id": "msg_a1", "delta": "正在核对"}),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    let accepted: Value = response.json().await.unwrap();
    assert_eq!(accepted["session"]["id"], json!(session_id));
    assert_eq!(accepted["session"]["device_name"], json!("laptop"));
    assert_eq!(accepted["session"]["system_account"], json!("alice"));
    assert_eq!(accepted["request"]["state"], json!("accepted"));
    assert!(accepted["session"].get("native_session_id").is_none());
    assert!(!accepted.to_string().contains("native_session_id"));

    let retransmit = post_chat(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": first_request_id,
            "session_id": session_id,
            "connection_generation": generation,
            "text": first_text,
        }),
    )
    .await;
    assert_eq!(retransmit.status(), 202);
    let retransmit_body: Value = retransmit.json().await.unwrap();
    assert_eq!(retransmit_body["session"]["id"], json!(session_id));

    // Same request id with different text or target is rejected and never forwarded.
    let text_conflict = post_chat(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": first_request_id,
            "session_id": session_id,
            "connection_generation": generation,
            "text": "不同的消息内容",
        }),
    )
    .await;
    assert_eq!(text_conflict.status(), 409);
    let text_conflict_body: Value = text_conflict.json().await.unwrap();
    assert_eq!(text_conflict_body["error"], json!("request_conflict"));
    assert_eq!(text_conflict_body["state"], json!("failed"));
    let mut changed_target = first_body.clone();
    changed_target["directory"] = json!("/tmp/other-dir");
    changed_target["canonical_directory"] = json!("/tmp/other-dir");
    let target_conflict = post_chat(&server, &client, &cookie, &csrf, changed_target).await;
    assert_eq!(target_conflict.status(), 409);
    assert_eq!(
        target_conflict.json::<Value>().await.unwrap()["error"],
        json!("request_conflict")
    );
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none(),
        "conflicting or retransmitted requests must not reach the daemon"
    );

    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        first_request_id,
        json!({"kind": "text", "message_id": "msg_a1", "text": "第一轮完成。"}),
    )
    .await;
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        first_request_id,
        json!({"kind": "tool", "message_id": "msg_a1", "tool_call_id": "tool_1", "name": "read", "state": "succeeded"}),
    )
    .await;
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        first_request_id,
        json!({"kind": "permission", "permission_id": "per_1", "action": "write"}),
    )
    .await;
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        first_request_id,
        json!({"kind": "terminal", "status": "succeeded"}),
    )
    .await;

    for expected_seq in 1..=5 {
        let event = wait_for_browser_chat_event(&mut browser).await;
        assert_eq!(event["session_id"], json!(session_id));
        assert_eq!(event["request_id"], json!(first_request_id));
        assert_eq!(event["seq"], json!(expected_seq));
    }

    let second_request_id = "req_second_0000000002";
    let second_text = "继续，用同一原生上下文。";
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": second_request_id,
            "session_id": session_id,
            "connection_generation": generation,
            "text": second_text,
        }),
    );
    let second_submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(second_submit["request_id"], json!(second_request_id));
    assert_eq!(second_submit["session_id"], json!(session_id));
    assert_eq!(second_submit["text"], json!(second_text));
    assert_eq!(second_submit["allow_create_session"], json!(false));
    assert!(second_submit.get("native_session_id").is_none());
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": second_request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        second_request_id,
        json!({"kind": "text", "message_id": "msg_a2", "text": "第二轮沿用同一原生上下文完成。"}),
    )
    .await;
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        second_request_id,
        json!({"kind": "terminal", "status": "succeeded"}),
    )
    .await;
    let _ = wait_for_browser_chat_event(&mut browser).await;
    let _ = wait_for_browser_chat_event(&mut browser).await;

    let list: Value = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["id"], json!(session_id));
    assert_eq!(list["sessions"][0]["first_message"], json!(first_text));
    assert!(!list.to_string().contains("native_session_id"));

    let detail = session_detail(&server, &client, &cookie, &session_id).await;
    assert_eq!(detail["requests"].as_array().unwrap().len(), 2);
    assert_eq!(detail["events"].as_array().unwrap().len(), 7);
    assert_eq!(detail["requests"][0]["text"], json!(first_text));
    assert_eq!(detail["requests"][1]["text"], json!(second_text));
    assert!(!detail.to_string().contains("native_session_id"));
    let tools = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["event"]["kind"] == json!("tool"))
        .count();
    assert_eq!(tools, 1);
    let permissions = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["event"]["kind"] == json!("permission"))
        .count();
    assert_eq!(permissions, 1);

    // Server schema itself no longer persists a native session column.
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    let native_columns: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('chat_sessions') WHERE name LIKE '%native%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(native_columns, 0);
    drop(conn);

    let anonymous = client
        .get(server.url(&format!("/api/sessions/{session_id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    let logs = server.logs();
    assert!(!logs.contains(first_text), "logs leaked message text");
    assert!(
        !logs.contains("/tmp/clowder-chat-work"),
        "logs leaked directory"
    );
}

#[tokio::test]
async fn cross_account_isolation_and_event_binding_rejections() {
    let fixture = Fixture::new();
    insert_account(&fixture.db, "bob", "bob correct horse battery");
    let server = fixture.start();
    let client = fixture.client();
    let (cookie_a, csrf_a, _) =
        login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (cookie_b, csrf_b, _) =
        login_ok(&server, &client, "bob", "bob correct horse battery").await;
    let (env_a, cred_a) =
        pair_with_daemon(&server, &client, &cookie_a, &csrf_a, "laptop", "alice").await;
    let (env_b, cred_b) =
        pair_with_daemon(&server, &client, &cookie_b, &csrf_b, "desktop", "bob").await;
    let mut daemon_a = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_a).await;
    let mut daemon_b = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_b).await;
    assert_eq!(
        ws_receive_json(&mut daemon_a).await["type"],
        json!("daemon_ready")
    );
    assert_eq!(
        ws_receive_json(&mut daemon_b).await["type"],
        json!("daemon_ready")
    );
    let gen_a = environment_generation(&server, &client, &cookie_a, &env_a).await;
    let gen_b = environment_generation(&server, &client, &cookie_b, &env_b).await;

    let (mut browser_a, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_a),
        Some(&server.origin()),
        Some("same-origin"),
    )
    .await
    .unwrap();
    let _ = ws_receive_json(&mut browser_a).await;
    let _ = ws_receive_json(&mut browser_a).await;
    let (mut browser_b, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_b),
        Some(&server.origin()),
        Some("same-origin"),
    )
    .await
    .unwrap();
    let _ = ws_receive_json(&mut browser_b).await;
    let _ = ws_receive_json(&mut browser_b).await;

    let req_a = "req_alice_000000000001";
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        json!({
            "request_id": req_a,
            "environment_id": env_a,
            "instance_id": "opencode-work",
            "directory": "/tmp/alice-work",
            "canonical_directory": "/tmp/alice-work",
            "connection_generation": gen_a,
            "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
            "text": "alice 的会话",
        }),
    );
    let submit_a = next_daemon_submit(&mut daemon_a).await;
    let session_a = submit_a["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        &mut daemon_a,
        json!({
            "type": "chat_ack",
            "request_id": req_a,
            "environment_id": env_a,
            "session_id": session_a,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);

    // Bob cannot list, read, retry or send into Alice's session/environment.
    let bob_list: Value = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie_b)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bob_list["sessions"], json!([]));
    assert_eq!(
        client
            .get(server.url(&format!("/api/sessions/{session_a}")))
            .header("Cookie", &cookie_b)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        post_chat(
            &server,
            &client,
            &cookie_b,
            &csrf_b,
            json!({
                "request_id": "req_bob_retry_0000001",
                "session_id": session_a,
                "connection_generation": gen_b,
                "text": "alice 的会话",
            }),
        )
        .await
        .status(),
        404
    );
    assert_eq!(
        post_chat(
            &server,
            &client,
            &cookie_b,
            &csrf_b,
            json!({
                "request_id": "req_bob_env_000000001",
                "environment_id": env_a,
                "instance_id": "opencode-work",
                "directory": "/tmp/alice-work",
                "canonical_directory": "/tmp/alice-work",
                "connection_generation": gen_a,
                "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
                "text": "越权",
            }),
        )
        .await
        .status(),
        404
    );
    assert!(
        next_daemon_submit_with_timeout(&mut daemon_b, Duration::from_millis(150))
            .await
            .is_none()
    );
    assert!(
        next_daemon_submit_with_timeout(&mut daemon_a, Duration::from_millis(150))
            .await
            .is_none()
    );

    // Bob creates his own session; lists and history remain separated.
    let req_b = "req_bob_0000000000001";
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie_b,
        &csrf_b,
        json!({
            "request_id": req_b,
            "environment_id": env_b,
            "instance_id": "opencode-work",
            "directory": "/tmp/bob-work",
            "canonical_directory": "/tmp/bob-work",
            "connection_generation": gen_b,
            "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
            "text": "bob 的会话",
        }),
    );
    let submit_b = next_daemon_submit(&mut daemon_b).await;
    let session_b = submit_b["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        &mut daemon_b,
        json!({
            "type": "chat_ack",
            "request_id": req_b,
            "environment_id": env_b,
            "session_id": session_b,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);
    let alice_list: Value = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bob_list: Value = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie_b)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(alice_list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(alice_list["sessions"][0]["id"], json!(session_a));
    assert_eq!(bob_list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(bob_list["sessions"][0]["id"], json!(session_b));
    assert_eq!(
        client
            .get(server.url(&format!("/api/sessions/{session_b}")))
            .header("Cookie", &cookie_a)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    // Legal events are broadcast only to their owning account in both directions.
    send_event(
        &mut daemon_a,
        &env_a,
        &session_a,
        req_a,
        json!({"kind": "delta", "message_id": "msg_a_ok", "delta": "alice-ok"}),
    )
    .await;
    let alice_event = wait_for_browser_chat_event(&mut browser_a).await;
    assert_eq!(alice_event["session_id"], json!(session_a));
    assert_eq!(alice_event["request_id"], json!(req_a));
    assert!(
        timeout(Duration::from_millis(200), ws_receive_json(&mut browser_b))
            .await
            .is_err(),
        "Bob must not receive Alice's legal chat event"
    );
    send_event(
        &mut daemon_b,
        &env_b,
        &session_b,
        req_b,
        json!({"kind": "delta", "message_id": "msg_b_ok", "delta": "bob-ok"}),
    )
    .await;
    let bob_event = wait_for_browser_chat_event(&mut browser_b).await;
    assert_eq!(bob_event["session_id"], json!(session_b));
    assert_eq!(bob_event["request_id"], json!(req_b));
    assert!(
        timeout(Duration::from_millis(200), ws_receive_json(&mut browser_a))
            .await
            .is_err(),
        "Alice must not receive Bob's legal chat event"
    );

    // Daemon B cannot write Alice's session even by spoofing env fields.
    send_event(
        &mut daemon_b,
        &env_a,
        &session_a,
        req_a,
        json!({"kind": "terminal", "status": "succeeded"}),
    )
    .await;
    send_event(
        &mut daemon_b,
        &env_b,
        &session_a,
        req_a,
        json!({"kind": "terminal", "status": "succeeded"}),
    )
    .await;
    // Wrong session/request association from the authenticated daemon is rejected.
    send_event(
        &mut daemon_a,
        &env_a,
        &session_b,
        req_a,
        json!({"kind": "terminal", "status": "succeeded"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        session_detail(&server, &client, &cookie_a, &session_a).await["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        session_detail(&server, &client, &cookie_b, &session_b).await["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        timeout(Duration::from_millis(150), ws_receive_json(&mut browser_a))
            .await
            .is_err()
    );

    // A failed request cannot later receive execution events.
    let req_fail = "req_fail_event_0000001";
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        json!({
            "request_id": req_fail,
            "session_id": session_a,
            "connection_generation": gen_a,
            "text": "会被拒绝的一轮",
        }),
    );
    let submit_fail = next_daemon_submit(&mut daemon_a).await;
    assert_eq!(submit_fail["request_id"], json!(req_fail));
    send_daemon_frame(
        &mut daemon_a,
        json!({
            "type": "chat_ack",
            "request_id": req_fail,
            "environment_id": env_a,
            "session_id": session_a,
            "ok": false,
            "error": "invalid_directory",
        }),
    )
    .await;
    let failed_response = pending.await.unwrap();
    assert_eq!(failed_response.status(), 422);
    let failed_body: Value = failed_response.json().await.unwrap();
    assert_eq!(failed_body["state"], json!("failed"));
    send_event(
        &mut daemon_a,
        &env_a,
        &session_a,
        req_fail,
        json!({"kind": "terminal", "status": "succeeded"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        session_detail(&server, &client, &cookie_a, &session_a).await["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Old connection generation is rejected after a replacement connection.
    let mut daemon_a_new = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_a).await;
    assert_eq!(
        ws_receive_json(&mut daemon_a_new).await["type"],
        json!("daemon_ready")
    );
    let stale_frame = json!({
        "type": "chat_event",
        "request_id": req_a,
        "environment_id": env_a,
        "session_id": session_a,
        "event": {"kind": "delta", "message_id": "msg_old", "delta": "旧代次"},
    });
    let _ = timeout(
        Duration::from_millis(500),
        daemon_a.send(Message::Text(stale_frame.to_string().into())),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        session_detail(&server, &client, &cookie_a, &session_a).await["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let gen_a_new = environment_generation(&server, &client, &cookie_a, &env_a).await;
    assert_ne!(gen_a_new, gen_a);
}

#[tokio::test]
async fn cross_account_request_id_collision_returns_request_conflict_without_leaking_owner_data() {
    let fixture = Fixture::new();
    insert_account(&fixture.db, "bob", "bob correct horse battery");
    let server = fixture.start();
    let client = fixture.client();
    let (cookie_a, csrf_a, _) =
        login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (cookie_b, csrf_b, _) =
        login_ok(&server, &client, "bob", "bob correct horse battery").await;
    let (env_a, cred_a) =
        pair_with_daemon(&server, &client, &cookie_a, &csrf_a, "laptop", "alice").await;
    let (env_b, cred_b) =
        pair_with_daemon(&server, &client, &cookie_b, &csrf_b, "desktop", "bob").await;
    let mut daemon_a = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_a).await;
    let mut daemon_b = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_b).await;
    assert_eq!(
        ws_receive_json(&mut daemon_a).await["type"],
        json!("daemon_ready")
    );
    assert_eq!(
        ws_receive_json(&mut daemon_b).await["type"],
        json!("daemon_ready")
    );
    let gen_a = environment_generation(&server, &client, &cookie_a, &env_a).await;
    let gen_b = environment_generation(&server, &client, &cookie_b, &env_b).await;

    let request_id = "req_cross_owner_0001";
    let alice_text = "alice 的私密消息";
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        json!({
            "request_id": request_id,
            "environment_id": env_a,
            "instance_id": "opencode-work",
            "directory": "/tmp/alice-work",
            "canonical_directory": "/tmp/alice-work",
            "connection_generation": gen_a,
            "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
            "text": alice_text,
        }),
    );
    let submit_a = next_daemon_submit(&mut daemon_a).await;
    let session_a = submit_a["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        &mut daemon_a,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_a,
            "session_id": session_a,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);

    let bob_attempt = post_chat(
        &server,
        &client,
        &cookie_b,
        &csrf_b,
        json!({
            "request_id": request_id,
            "environment_id": env_b,
            "instance_id": "opencode-work",
            "directory": "/tmp/bob-work",
            "canonical_directory": "/tmp/bob-work",
            "connection_generation": gen_b,
            "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
            "text": "bob 复用同一个 request_id",
        }),
    )
    .await;
    assert_eq!(bob_attempt.status(), 409);
    let bob_attempt_body: Value = bob_attempt.json().await.unwrap();
    assert_eq!(
        bob_attempt_body,
        json!({"error": "request_conflict", "state": "failed"})
    );
    let serialized = bob_attempt_body.to_string();
    assert!(!serialized.contains(&session_a));
    assert!(!serialized.contains(&env_a));
    assert!(!serialized.contains(alice_text));
    assert!(!serialized.contains("/tmp/alice-work"));

    assert!(
        next_daemon_submit_with_timeout(&mut daemon_b, Duration::from_millis(150))
            .await
            .is_none(),
        "colliding request must not be dispatched to Bob's daemon"
    );
    assert!(
        next_daemon_submit_with_timeout(&mut daemon_a, Duration::from_millis(150))
            .await
            .is_none(),
        "colliding request must not disturb Alice's daemon"
    );

    let bob_list: Value = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie_b)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bob_list["sessions"], json!([]));
    let detail = session_detail(&server, &client, &cookie_a, &session_a).await;
    assert_eq!(detail["requests"].as_array().unwrap().len(), 1);
    assert_eq!(detail["requests"][0]["request_id"], json!(request_id));
    assert_eq!(detail["requests"][0]["text"], json!(alice_text));
    assert_eq!(detail["requests"][0]["state"], json!("accepted"));
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    let session_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| row.get(0))
        .unwrap();
    let request_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM chat_requests", [], |row| row.get(0))
        .unwrap();
    assert_eq!(session_count, 1);
    assert_eq!(request_count, 1);
}

#[tokio::test]
async fn concurrent_same_request_and_uncertain_retry_deduplicate_and_keep_accepted() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );
    let generation = environment_generation(&server, &client, &cookie, &env_id).await;

    let request_id = "req_barrier_0000000001";
    let body = json!({
        "request_id": request_id,
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "directory": "/tmp/clowder-chat-work",
        "canonical_directory": "/tmp/clowder-chat-work",
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
        "text": "并发首条消息",
    });
    let first = spawn_post_chat(&server, &client, &cookie, &csrf, body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    // Second concurrent click sees submitting and does not enqueue another frame.
    let second = post_chat(&server, &client, &cookie, &csrf, body.clone()).await;
    assert_eq!(second.status(), 409);
    let second_body: Value = second.json().await.unwrap();
    assert_eq!(second_body["error"], json!("request_in_flight"));
    assert_eq!(second_body["state"], json!("submitting"));
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none()
    );
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(first.await.unwrap().status(), 202);
    let retransmit = post_chat(&server, &client, &cookie, &csrf, body).await;
    assert_eq!(retransmit.status(), 202);
    let retransmitted: Value = retransmit.json().await.unwrap();
    assert_eq!(retransmitted["session"]["id"], json!(session_id));
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none()
    );

    // An uncertain request (connection dropped before ACK) has exactly one retry
    // winner; concurrent retries cannot enqueue duplicate Daemon submissions.
    let uncertain_request = "req_uncertain_0000001";
    let uncertain_body = json!({
        "request_id": uncertain_request,
        "session_id": session_id,
        "connection_generation": generation,
        "text": "ACK 丢失后的重试",
    });
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, uncertain_body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(uncertain_request));
    drop(daemon);
    let uncertain_response = pending.await.unwrap();
    assert_eq!(uncertain_response.status(), 503);
    let uncertain_json: Value = uncertain_response.json().await.unwrap();
    assert_eq!(uncertain_json["state"], json!("uncertain"));
    assert_eq!(uncertain_json["error"], json!("target_unavailable"));

    // A retransmit with changed content is a conflict and does not alter state.
    let conflict = post_chat(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": uncertain_request,
            "session_id": session_id,
            "connection_generation": generation,
            "text": "被篡改的重试内容",
        }),
    )
    .await;
    assert_eq!(conflict.status(), 409);
    let conflict_body: Value = conflict.json().await.unwrap();
    assert_eq!(conflict_body["error"], json!("request_conflict"));
    assert_eq!(conflict_body["state"], json!("failed"));

    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );
    let generation2 = environment_generation(&server, &client, &cookie, &env_id).await;
    let mut retry_body = uncertain_body;
    retry_body["connection_generation"] = json!(generation2);
    let retry_first = spawn_post_chat(&server, &client, &cookie, &csrf, retry_body.clone());
    let retry_submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(retry_submit["request_id"], json!(uncertain_request));
    // While the retry is in flight, a concurrent retry gets submitting and no frame.
    let retry_second = post_chat(&server, &client, &cookie, &csrf, retry_body.clone()).await;
    assert_eq!(retry_second.status(), 409);
    let retry_second_body: Value = retry_second.json().await.unwrap();
    assert_eq!(retry_second_body["state"], json!("submitting"));
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none()
    );
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": uncertain_request,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(retry_first.await.unwrap().status(), 202);
    let after_retry = post_chat(&server, &client, &cookie, &csrf, retry_body).await;
    assert_eq!(after_retry.status(), 202);
    let after_retry_body: Value = after_retry.json().await.unwrap();
    assert_eq!(after_retry_body["session"]["id"], json!(session_id));
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none()
    );

    let detail = session_detail(&server, &client, &cookie, &session_id).await;
    let states: Vec<&str> = detail["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, vec!["accepted", "accepted"]);
}

async fn wait_request_state(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    session_id: &str,
    request_id: &str,
    expected: &str,
) -> Value {
    for _ in 0..100 {
        let detail = session_detail(server, client, cookie, session_id).await;
        if let Some(request) = detail["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["request_id"] == json!(request_id))
            && request["state"] == json!(expected)
        {
            return detail;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("request {request_id} did not reach state {expected}");
}

async fn setup_chat_session() -> (
    Fixture,
    TestServer,
    reqwest::Client,
    String,
    String,
    String,
    String,
    WsStream,
    String,
    u64,
) {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );
    let generation = environment_generation(&server, &client, &cookie, &env_id).await;
    let session_id = create_chat_session(
        &server,
        &client,
        &cookie,
        &csrf,
        (&env_id, generation),
        &mut daemon,
        "req_seed_000000000001",
    )
    .await;
    (
        fixture, server, client, cookie, csrf, env_id, session_id, daemon, credential, generation,
    )
}

#[tokio::test]
async fn bearer_client_key_repeats_original_and_conflicts_on_fingerprint_change() {
    let (
        fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    let bearer = ws_keepalive_while(
        &mut daemon,
        create_write_sessions_token(&server, &client, &cookie, &csrf),
    )
    .await;
    let request_id = "req_key_submit_000001";
    let body = json!({
        "request_id": request_id,
        "session_id": session_id,
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "directory": "/tmp/chat-work",
        "canonical_directory": "/tmp/chat-work",
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
        "text": "idempotent turn",
    });
    let first = tokio::spawn(
        client
            .post(server.url("/api/sessions"))
            .bearer_auth(&bearer)
            .header("Idempotency-Key", "owner-key-1")
            .json(&body)
            .send(),
    );
    let submit = next_daemon_submit(&mut daemon).await;
    let daemon_session = submit["session_id"].as_str().unwrap();
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack", "request_id": request_id, "environment_id": env_id,
            "session_id": daemon_session, "ok": true,
        }),
    )
    .await;
    assert_eq!(first.await.unwrap().unwrap().status(), 202);
    ws_keepalive_while(&mut daemon, async {
        let state = client
            .get(server.url(&format!("/api/requests/{request_id}")))
            .bearer_auth(&bearer)
            .send()
            .await
            .unwrap();
        assert_eq!(state.status(), 200);
        let state = state.json::<Value>().await.unwrap();
        assert_eq!(state["request"]["request_id"], request_id);
        assert_eq!(state["request"]["state"], "accepted");
        assert!(state.get("session_id").is_some());
        assert!(state.get("connection_generation").is_some());
        assert!(state.get("continuation_available").is_some());
        insert_account(&fixture.db, "bob_request_state", "BobRequestState!password");
        let (bob_cookie, _bob_csrf, _) = login_ok(
            &server,
            &client,
            "bob_request_state",
            "BobRequestState!password",
        )
        .await;
        let foreign = client
            .get(server.url(&format!("/api/requests/{request_id}")))
            .header("Cookie", bob_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(foreign.status(), 404);
        assert_eq!(foreign.json::<Value>().await.unwrap()["error"], "not_found");
        {
            let conn = rusqlite::Connection::open(&fixture.db).unwrap();
            conn.execute(
                "INSERT INTO chat_session_recovery
                    (session_id, needs_verification, verification_reason,
                     continuation_unavailable_reason, updated_at)
                 VALUES (?1, 1, 'server_restarted', 'session_mapping_missing', 99)
                 ON CONFLICT(session_id) DO UPDATE SET
                    needs_verification=1, verification_reason='server_restarted',
                    continuation_unavailable_reason='session_mapping_missing', updated_at=99",
                rusqlite::params![session_id],
            )
            .unwrap();
        }
        let recovery = client
            .get(server.url(&format!("/api/requests/{request_id}")))
            .bearer_auth(&bearer)
            .send()
            .await
            .unwrap();
        assert_eq!(recovery.status(), 200);
        let recovery = recovery.json::<Value>().await.unwrap();
        assert_eq!(recovery["needs_verification"], true);
        assert_eq!(recovery["continuation_available"], false);
        assert_eq!(
            recovery["continuation_unavailable_reason"],
            "session_mapping_missing"
        );

        let mut repeated_body = body.clone();
        repeated_body["request_id"] = json!("req_key_other_000001");
        let repeated = client
            .post(server.url("/api/sessions"))
            .bearer_auth(&bearer)
            .header("Idempotency-Key", "owner-key-1")
            .json(&repeated_body)
            .send()
            .await
            .unwrap();
        assert_eq!(repeated.status(), 202);
        assert_eq!(
            repeated.json::<Value>().await.unwrap()["request"]["request_id"],
            request_id
        );

        let mut conflict_body = body.clone();
        conflict_body["text"] = json!("changed");
        let conflict = client
            .post(server.url("/api/sessions"))
            .bearer_auth(&bearer)
            .header("Idempotency-Key", "owner-key-1")
            .json(&conflict_body)
            .send()
            .await
            .unwrap();
        assert_eq!(conflict.status(), 409);
        assert_eq!(
            conflict.json::<Value>().await.unwrap(),
            json!({"error":"idempotency_conflict","state":"failed"})
        );
    })
    .await;
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none()
    );
    drop(daemon);
    let mut offline_state = None;
    for _ in 0..20 {
        let response = client
            .get(server.url(&format!("/api/requests/{request_id}")))
            .bearer_auth(&bearer)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let value = response.json::<Value>().await.unwrap();
        if value["connection_generation"].is_null() {
            offline_state = Some(value);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        offline_state.is_some(),
        "request-state did not converge offline"
    );
    drop(server);
    let restarted_server = fixture.start();
    let restarted = client
        .get(restarted_server.url(&format!("/api/requests/{request_id}")))
        .bearer_auth(&bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(restarted.status(), 200);
    let restarted = restarted.json::<Value>().await.unwrap();
    assert_eq!(restarted["request"]["request_id"], request_id);
    assert_eq!(restarted["needs_verification"], true);
    assert_eq!(restarted["continuation_available"], false);
}

#[tokio::test]
async fn concurrent_same_idempotency_key_dispatches_once_and_returns_original_request() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    let bearer = create_write_sessions_token(&server, &client, &cookie, &csrf).await;
    let body = json!({
        "request_id": "req_concurrent_key_0001",
        "session_id": session_id,
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "directory": "/tmp/chat-work",
        "canonical_directory": "/tmp/chat-work",
        "connection_generation": generation,
        "model": {"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"},
        "text": "concurrent idempotency",
    });
    let mut second_body = body.clone();
    second_body["request_id"] = json!("req_concurrent_key_0002");
    let url = server.url("/api/sessions");
    let first = tokio::spawn(
        client
            .clone()
            .post(&url)
            .bearer_auth(&bearer)
            .header("Idempotency-Key", "concurrent-key")
            .json(&body)
            .send(),
    );
    let submit = next_daemon_submit(&mut daemon).await;
    let second = tokio::spawn(
        client
            .clone()
            .post(&url)
            .bearer_auth(&bearer)
            .header("Idempotency-Key", "concurrent-key")
            .json(&second_body)
            .send(),
    );
    send_daemon_frame(
        &mut daemon,
        json!({
            "type":"chat_ack", "request_id":"req_concurrent_key_0001",
            "environment_id":env_id, "session_id":submit["session_id"], "ok":true,
        }),
    )
    .await;
    let first = first.await.unwrap().unwrap();
    let second = second.await.unwrap().unwrap();
    assert!(first.status().is_success() || first.status() == 409);
    let second_status = second.status();
    let second_body = second.json::<Value>().await.unwrap();
    assert!(
        second_status.is_success() || second_status == 409,
        "unexpected concurrent second response: {second_status} {second_body}"
    );
    let first_body = first.json::<Value>().await.unwrap();
    assert_eq!(
        first_body["request"]["request_id"],
        "req_concurrent_key_0001"
    );
    assert_eq!(
        second_body["request"]["request_id"],
        "req_concurrent_key_0001"
    );
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none()
    );
}

#[tokio::test]
async fn idempotency_key_binds_existing_request_read_only_and_rejects_other_key() {
    let (
        fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    let request_id = "req_bind_existing_0001";
    let body = json!({
        "request_id": request_id,
        "session_id": session_id,
        "connection_generation": generation,
        "text": "既有请求绑定幂等键",
    });
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(request_id));
    assert_eq!(submit["session_id"], json!(session_id));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);

    // Replaying an existing request_id with a new key binds that key to the
    // persisted request without changing state or dispatching another turn.
    let bound = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .header("Idempotency-Key", "bind-key-1")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(bound.status(), 202);
    let bound_body: Value = bound.json().await.unwrap();
    assert_eq!(bound_body["request"]["request_id"], json!(request_id));
    assert_eq!(bound_body["request"]["state"], json!("accepted"));
    assert_eq!(bound_body["session"]["id"], json!(session_id));
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none(),
        "binding an idempotency key to an existing request must not redispatch"
    );

    // Reusing the same request_id with a different key conflicts and leaves
    // the original request and its key mapping unchanged.
    let conflict = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .header("Idempotency-Key", "bind-key-2")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409);
    assert_eq!(
        conflict.json::<Value>().await.unwrap(),
        json!({"error": "request_conflict", "state": "failed"})
    );
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none(),
        "a conflicting key on an existing request must not dispatch"
    );
    let detail = session_detail(&server, &client, &cookie, &session_id).await;
    let requests = detail["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().any(|request| {
        request["request_id"] == json!(request_id) && request["state"] == json!("accepted")
    }));
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    let key_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM chat_idempotency", [], |row| {
            row.get(0)
        })
        .unwrap();
    let mapped_key: String = conn
        .query_row(
            "SELECT client_key FROM chat_idempotency WHERE request_id = ?1",
            [request_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(key_count, 1);
    assert_eq!(mapped_key, "bind-key-1");
}

#[tokio::test]
async fn invalid_or_duplicate_idempotency_headers_are_rejected_before_dispatch() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    let body = json!({"request_id":"req_invalid_key_0001","session_id":session_id,"environment_id":env_id,"connection_generation":generation,"text":"invalid key"});
    for header in ["", "   ", &"x".repeat(201)] {
        let response = client
            .post(server.url("/api/sessions"))
            .header("Cookie", &cookie)
            .header("X-CSRF-Token", &csrf)
            .header("Origin", server.origin())
            .header("Idempotency-Key", header)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "invalid_idempotency_key"
        );
    }
    let response = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .header("Idempotency-Key", "one")
        .header("Idempotency-Key", "two")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none()
    );
}

#[tokio::test]
async fn idempotency_reuses_submitting_uncertain_and_failed_without_dispatching_again() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    let body = |request_id: &str, text: &str| {
        json!({
            "request_id": request_id, "session_id": session_id, "environment_id": env_id,
            "instance_id": "opencode-work", "directory": "/tmp/chat-work",
            "canonical_directory": "/tmp/chat-work", "connection_generation": generation,
            "model": {"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"},
            "text": text,
        })
    };
    let first_body = body("req_key_submitting_0001", "submitting");
    let first = spawn_post_chat_with_key(
        &server,
        &client,
        &cookie,
        &csrf,
        "key-submitting",
        first_body,
    );
    let submit = next_daemon_submit(&mut daemon).await;
    let second = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .header("Idempotency-Key", "key-submitting")
        .json(&body("req_key_submitting_0002", "submitting"))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 409);
    assert_eq!(
        second.json::<Value>().await.unwrap()["request"]["request_id"],
        "req_key_submitting_0001"
    );
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none()
    );
    send_daemon_frame(&mut daemon, json!({"type":"chat_ack","request_id":"req_key_submitting_0001","environment_id":env_id,"session_id":submit["session_id"],"ok":true})).await;
    assert_eq!(first.await.unwrap().status(), 202);

    for (
        request_id,
        key,
        error,
        expected_status,
        expected_error,
        repeated_status,
        repeated_error,
    ) in [
        (
            "req_key_uncertain_0001",
            "key-uncertain",
            "request_in_progress",
            503,
            "request_in_progress",
            409,
            "request_uncertain",
        ),
        (
            "req_key_failed_0001",
            "key-failed",
            "invalid_directory",
            422,
            "invalid_directory",
            422,
            "invalid_directory",
        ),
    ] {
        let first = spawn_post_chat_with_key(
            &server,
            &client,
            &cookie,
            &csrf,
            key,
            body(request_id, error),
        );
        let submit = next_daemon_submit(&mut daemon).await;
        send_daemon_frame(&mut daemon, json!({"type":"chat_ack","request_id":request_id,"environment_id":env_id,"session_id":submit["session_id"],"ok":false,"error":error})).await;
        let response = first.await.unwrap();
        assert_eq!(response.status(), expected_status);
        let response_body = response.json::<Value>().await.unwrap();
        assert_eq!(response_body["error"], expected_error);
        let repeated = client
            .post(server.url("/api/sessions"))
            .header("Cookie", &cookie)
            .header("X-CSRF-Token", &csrf)
            .header("Origin", server.origin())
            .header("Idempotency-Key", key)
            .json(&body("req_repeated_other_0001", error))
            .send()
            .await
            .unwrap();
        assert_eq!(repeated.status(), repeated_status);
        let repeated_body = repeated.json::<Value>().await.unwrap();
        assert_eq!(repeated_body["request"]["request_id"], request_id);
        assert_eq!(repeated_body["error"], repeated_error);
        assert!(
            next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
                .await
                .is_none()
        );
    }
}

#[tokio::test]
async fn wrong_session_ack_success_or_failure_keeps_request_uncertain() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;

    // Wrong-session success ACK must be rejected as a binding mismatch.
    let req_ok = "req_wrong_ack_ok_0001";
    let body_ok = json!({
        "request_id": req_ok,
        "session_id": session_id,
        "connection_generation": generation,
        "text": "错误会话成功 ACK",
    });
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body_ok.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(req_ok));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": req_ok,
            "environment_id": env_id,
            "session_id": "clw_wrong_session",
            "ok": true,
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["state"], json!("uncertain"));
    assert_eq!(body["error"], json!("target_mismatch"));
    let detail =
        wait_request_state(&server, &client, &cookie, &session_id, req_ok, "uncertain").await;
    let request = detail["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["request_id"] == json!(req_ok))
        .unwrap();
    assert_eq!(request["state"], json!("uncertain"));

    // Same-generation retry can still accept the original request.
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body_ok);
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(req_ok));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": req_ok,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);

    // Wrong-session failure ACK must also stay uncertain instead of failed.
    let req_fail = "req_wrong_ack_fl_0001";
    let body_fail = json!({
        "request_id": req_fail,
        "session_id": session_id,
        "connection_generation": generation,
        "text": "错误会话失败 ACK",
    });
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body_fail.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(req_fail));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": req_fail,
            "environment_id": env_id,
            "session_id": "clw_wrong_session",
            "ok": false,
            "error": "invalid_directory",
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["state"], json!("uncertain"));
    assert_eq!(body["error"], json!("target_mismatch"));
    wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        req_fail,
        "uncertain",
    )
    .await;

    // Retrying with correct session binding allows the real failure to commit.
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body_fail);
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(req_fail));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": req_fail,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": false,
            "error": "invalid_directory",
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 422);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["state"], json!("failed"));
    wait_request_state(&server, &client, &cookie, &session_id, req_fail, "failed").await;
}

#[tokio::test]
async fn request_in_progress_and_unverified_are_uncertain_and_retry_completes_with_events() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;

    for (request_id, daemon_error, expected_status) in [
        ("req_in_progress_0000001", "request_in_progress", 503),
        ("req_unverified_0000001", "request_unverified", 503),
    ] {
        let body = json!({
            "request_id": request_id,
            "session_id": session_id,
            "connection_generation": generation,
            "text": format!("等待中的请求 {request_id}"),
        });
        let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body.clone());
        let submit = next_daemon_submit(&mut daemon).await;
        assert_eq!(submit["request_id"], json!(request_id));
        assert_eq!(submit["allow_create_session"], json!(false));
        send_daemon_frame(
            &mut daemon,
            json!({
                "type": "chat_ack",
                "request_id": request_id,
                "environment_id": env_id,
                "session_id": session_id,
                "ok": false,
                "error": daemon_error,
            }),
        )
        .await;
        let response = pending.await.unwrap();
        assert_eq!(response.status(), expected_status);
        let response_body: Value = response.json().await.unwrap();
        assert_eq!(response_body["state"], json!("uncertain"));
        assert_eq!(response_body["error"], json!(daemon_error));
        let detail = wait_request_state(
            &server,
            &client,
            &cookie,
            &session_id,
            request_id,
            "uncertain",
        )
        .await;
        let request = detail["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["request_id"] == json!(request_id))
            .unwrap();
        assert_eq!(request["error"], json!(daemon_error));

        // Same connection generation retransmit reuses the same request id.
        let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body);
        let submit = next_daemon_submit(&mut daemon).await;
        assert_eq!(submit["request_id"], json!(request_id));
        assert_eq!(submit["session_id"], json!(session_id));
        send_daemon_frame(
            &mut daemon,
            json!({
                "type": "chat_ack",
                "request_id": request_id,
                "environment_id": env_id,
                "session_id": session_id,
                "ok": true,
            }),
        )
        .await;
        let accepted = pending.await.unwrap();
        assert_eq!(accepted.status(), 202);
        let accepted_body: Value = accepted.json().await.unwrap();
        assert_eq!(accepted_body["session"]["id"], json!(session_id));
        assert_eq!(accepted_body["request"]["state"], json!("accepted"));

        // Original operation eventually succeeds and terminal event is persisted.
        send_event(
            &mut daemon,
            &env_id,
            &session_id,
            request_id,
            json!({"kind": "text", "message_id": format!("msg_{request_id}"), "text": "最终成功"}),
        )
        .await;
        send_event(
            &mut daemon,
            &env_id,
            &session_id,
            request_id,
            json!({"kind": "terminal", "status": "succeeded", "error": null}),
        )
        .await;
        for _ in 0..50 {
            let detail = session_detail(&server, &client, &cookie, &session_id).await;
            let has_terminal = detail["events"].as_array().unwrap().iter().any(|item| {
                item["request_id"] == json!(request_id)
                    && item["event"]["kind"] == json!("terminal")
            });
            if has_terminal {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let detail = session_detail(&server, &client, &cookie, &session_id).await;
        assert!(
            detail["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["request_id"] == json!(request_id)
                    && item["event"]["status"] == json!("succeeded")),
            "terminal event must be persisted for {request_id}"
        );
    }

    // Missing local native mapping on a continuation is a definite failure.
    let req_missing = "req_mapping_missing_001";
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": req_missing,
            "session_id": session_id,
            "connection_generation": generation,
            "text": "映射缺失续聊",
        }),
    );
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["allow_create_session"], json!(false));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": req_missing,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": false,
            "error": "session_mapping_missing",
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 409);
    let response_body: Value = response.json().await.unwrap();
    assert_eq!(response_body["state"], json!("failed"));
    assert_eq!(response_body["error"], json!("session_mapping_missing"));
    let detail = wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        req_missing,
        "failed",
    )
    .await;
    assert_eq!(detail["requests"].as_array().unwrap().len(), 4);
    assert_eq!(detail["requests"][0]["state"], json!("accepted"));
}

#[tokio::test]
async fn cancelled_http_waiter_marks_uncertain_and_same_request_retry_completes() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    let request_id = "req_cancel_waiter_0001";
    let body = json!({
        "request_id": request_id,
        "session_id": session_id,
        "connection_generation": generation,
        "text": "ACK 前取消等待",
    });
    let task = spawn_post_chat(&server, &client, &cookie, &csrf, body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(request_id));
    task.abort();
    let _ = task.await;
    let detail = wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        request_id,
        "uncertain",
    )
    .await;
    let request = detail["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["request_id"] == json!(request_id))
        .unwrap();
    assert_eq!(request["state"], json!("uncertain"));
    assert_eq!(request["error"], json!("request_cancelled"));

    // Retransmit on same generation reuses the same request and can complete.
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body);
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(request_id));
    assert_eq!(submit["session_id"], json!(session_id));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        request_id,
        json!({"kind": "terminal", "status": "succeeded", "error": null}),
    )
    .await;
    for _ in 0..50 {
        let detail = session_detail(&server, &client, &cookie, &session_id).await;
        if detail["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["request_id"] == json!(request_id))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let detail = wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        request_id,
        "accepted",
    )
    .await;
    assert!(
        detail["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["request_id"] == json!(request_id)
                && item["event"]["status"] == json!("succeeded"))
    );
}

#[tokio::test]
async fn cancelled_waiter_late_execution_events_converge_uncertain_to_accepted_without_retry() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    let request_id = "req_cancel_converge_01";
    let body = json!({
        "request_id": request_id,
        "session_id": session_id,
        "connection_generation": generation,
        "text": "取消等待后迟到事件收敛",
    });
    let task = spawn_post_chat(&server, &client, &cookie, &csrf, body);
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(request_id));
    assert_eq!(submit["session_id"], json!(session_id));
    task.abort();
    let _ = task.await;
    let detail = wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        request_id,
        "uncertain",
    )
    .await;
    let request = detail["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["request_id"] == json!(request_id))
        .unwrap();
    assert_eq!(request["error"], json!("request_cancelled"));

    // The Daemon may still acknowledge and execute the request after the HTTP
    // waiter left. The late ACK is dropped, but execution events prove the
    // request was accepted.
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        request_id,
        json!({"kind": "delta", "message_id": "msg_late_ack", "delta": "迟到执行"}),
    )
    .await;
    let detail = wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        request_id,
        "accepted",
    )
    .await;
    let request = detail["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["request_id"] == json!(request_id))
        .unwrap();
    assert_eq!(request["state"], json!("accepted"));
    assert!(request["error"].is_null());
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        request_id,
        json!({"kind": "text", "message_id": "msg_late_ack", "text": "迟到执行完成"}),
    )
    .await;
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        request_id,
        json!({"kind": "terminal", "status": "succeeded", "error": null}),
    )
    .await;
    for _ in 0..50 {
        let detail = session_detail(&server, &client, &cookie, &session_id).await;
        if detail["events"].as_array().unwrap().iter().any(|item| {
            item["request_id"] == json!(request_id) && item["event"]["status"] == json!("succeeded")
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let detail = session_detail(&server, &client, &cookie, &session_id).await;
    let request = detail["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["request_id"] == json!(request_id))
        .unwrap();
    assert_eq!(request["state"], json!("accepted"));
    assert!(request["error"].is_null());
    let events: Vec<_> = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["request_id"] == json!(request_id))
        .collect();
    assert!(
        events
            .iter()
            .any(|item| item["event"]["kind"] == json!("delta"))
    );
    assert!(
        events
            .iter()
            .any(|item| item["event"]["kind"] == json!("text"))
    );
    assert!(
        events
            .iter()
            .any(|item| item["event"]["status"] == json!("succeeded"))
    );
    // No retransmit happened: no second dispatch frame was sent to the Daemon.
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(250))
            .await
            .is_none(),
        "late execution events must not trigger a retry dispatch"
    );
}

#[tokio::test]
async fn first_message_failure_is_hidden_from_list_and_recovery_creates_single_session() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );
    let generation = environment_generation(&server, &client, &cookie, &env_id).await;

    let bad_request = "req_first_bad_0000001";
    let body = json!({
        "request_id": bad_request,
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "directory": "/tmp/not-ready",
        "canonical_directory": "/tmp/not-ready",
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
        "text": "首次失败消息",
    });
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["allow_create_session"], json!(true));
    let failed_session_id = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": bad_request,
            "environment_id": env_id,
            "session_id": failed_session_id,
            "ok": false,
            "error": "invalid_directory",
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 422);
    let body_json: Value = response.json().await.unwrap();
    assert_eq!(body_json["state"], json!("failed"));
    let list: Value = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        list["sessions"],
        json!([]),
        "failed-only session must be hidden"
    );

    // Retransmit of original failed request still returns the original error
    // and does not create a request or send another Daemon frame.
    let retransmit = post_chat(&server, &client, &cookie, &csrf, body).await;
    assert_eq!(retransmit.status(), 422);
    assert_eq!(
        retransmit.json::<Value>().await.unwrap()["error"],
        json!("invalid_directory")
    );
    assert!(
        next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(150))
            .await
            .is_none()
    );

    // Directory recovery with a new request id creates one usable session.
    let good_request = "req_first_good_000001";
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": good_request,
            "environment_id": env_id,
            "instance_id": "opencode-work",
            "directory": "/tmp/recovered",
            "canonical_directory": "/tmp/recovered",
            "connection_generation": generation,
            "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
            "text": "恢复后成功消息",
        }),
    );
    let good_submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(good_submit["allow_create_session"], json!(true));
    let good_session_id = good_submit["session_id"].as_str().unwrap().to_owned();
    assert_ne!(good_session_id, failed_session_id);
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": good_request,
            "environment_id": env_id,
            "session_id": good_session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);
    let list: Value = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["id"], json!(good_session_id));
    // Failed request/session rows remain for idempotency.
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    let failed_requests: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chat_requests WHERE request_id = ?1 AND state = 'failed'",
            [bad_request],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(failed_requests, 1);
    let ghost_sessions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chat_sessions WHERE id = ?1",
            [&failed_session_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(ghost_sessions, 1);
}

#[tokio::test]
async fn first_continuation_with_conflicting_target_fields_is_rejected_before_record_or_dispatch() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    let conflicts = [
        ("env", json!({"environment_id": "env_other"})),
        ("instance", json!({"instance_id": "other-instance"})),
        ("directory", json!({"directory": "/tmp/other"})),
        ("canonical", json!({"canonical_directory": "/tmp/other"})),
        (
            "provider",
            json!({"model": {"provider_id": "other", "id": "glm--glm-5.4", "variant": "default"}}),
        ),
        (
            "model",
            json!({"model": {"provider_id": "litellm", "id": "other-model", "variant": "default"}}),
        ),
        (
            "variant",
            json!({"model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "high"}}),
        ),
    ];
    for (index, (name, extra)) in conflicts.into_iter().enumerate() {
        let mut body = json!({
            "request_id": format!("req_conflict_cont_{index:04}"),
            "session_id": session_id,
            "connection_generation": generation,
            "text": format!("冲突续聊 {name}"),
        });
        if let (Some(map), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                map.insert(key.clone(), value.clone());
            }
        }
        let response = post_chat(&server, &client, &cookie, &csrf, body).await;
        assert_eq!(response.status(), 409, "conflict field {name}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], json!("request_conflict"), "{name}");
        assert_eq!(body["state"], json!("failed"), "{name}");
        assert!(
            next_daemon_submit_with_timeout(&mut daemon, Duration::from_millis(100))
                .await
                .is_none(),
            "conflicting continuation {name} must not reach daemon"
        );
        let detail = session_detail(&server, &client, &cookie, &session_id).await;
        assert_eq!(
            detail["requests"].as_array().unwrap().len(),
            1,
            "conflicting continuation {name} must not create request record"
        );
    }
    // Matching explicit target fields are accepted and share the same path.
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": "req_matching_cont_001",
            "session_id": session_id,
            "environment_id": env_id,
            "instance_id": "opencode-work",
            "directory": "/tmp/chat-work",
            "canonical_directory": "/tmp/chat-work",
            "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
            "connection_generation": generation,
            "text": "目标一致的续聊",
        }),
    );
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!("req_matching_cont_001"));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": "req_matching_cont_001",
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);
}

#[tokio::test]
async fn accept_update_failure_settles_uncertain_and_same_request_retry_completes() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );
    let generation = environment_generation(&server, &client, &cookie, &env_id).await;
    // Real SQLite failure: accepting the request temporarily aborts while the
    // uncertain settlement update (a different state) still works.
    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_accept BEFORE UPDATE OF state ON chat_requests
             WHEN NEW.state = 'accepted'
             BEGIN SELECT RAISE(ABORT, 'accept update temporarily blocked'); END;",
        )
        .unwrap();
    }
    let request_id = "req_accept_fail_00001";
    let body = json!({
        "request_id": request_id,
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "directory": "/tmp/accept-fail",
        "canonical_directory": "/tmp/accept-fail",
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
        "text": "接受更新暂时失败",
    });
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 500);
    let response_body: Value = response.json().await.unwrap();
    assert_eq!(response_body["state"], json!("uncertain"));
    assert_eq!(response_body["error"], json!("request_settlement_failed"));
    let detail = wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        request_id,
        "uncertain",
    )
    .await;
    assert_eq!(
        detail["requests"][0]["error"],
        json!("request_settlement_failed")
    );
    let logs = server.logs();
    assert!(
        logs.contains("request_settlement_failed"),
        "settlement failure must be logged with safe category"
    );

    // Restore storage, retransmit the same request id; it claims the single
    // retry right and completes without creating a second request/session.
    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute_batch("DROP TRIGGER fail_accept;").unwrap();
    }
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body);
    let retry_submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(retry_submit["request_id"], json!(request_id));
    assert_eq!(retry_submit["session_id"], json!(session_id));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    let accepted = pending.await.unwrap();
    assert_eq!(accepted.status(), 202);
    let accepted_body: Value = accepted.json().await.unwrap();
    assert_eq!(accepted_body["session"]["id"], json!(session_id));
    assert_eq!(accepted_body["request"]["state"], json!("accepted"));
    let detail = wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        request_id,
        "accepted",
    )
    .await;
    assert_eq!(detail["requests"].as_array().unwrap().len(), 1);
    let list: Value = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["id"], json!(session_id));
}

#[tokio::test]
async fn missing_unknown_or_contradictory_ack_error_keeps_request_uncertain() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    let request_id = "req_ack_semantics_001";
    let body = json!({
        "request_id": request_id,
        "session_id": session_id,
        "connection_generation": generation,
        "text": "ACK 语义校验",
    });
    let ack_variants = [
        json!({"type": "chat_ack", "request_id": request_id, "environment_id": env_id, "session_id": session_id, "ok": false}),
        json!({"type": "chat_ack", "request_id": request_id, "environment_id": env_id, "session_id": session_id, "ok": false, "error": "unknown_made_up_error"}),
        json!({"type": "chat_ack", "request_id": request_id, "environment_id": env_id, "session_id": session_id, "ok": true, "error": "invalid_directory"}),
    ];
    for ack in ack_variants {
        let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body.clone());
        let submit = next_daemon_submit(&mut daemon).await;
        assert_eq!(submit["request_id"], json!(request_id));
        send_daemon_frame(&mut daemon, ack).await;
        let response = pending.await.unwrap();
        assert_eq!(response.status(), 502);
        let response_body: Value = response.json().await.unwrap();
        assert_eq!(response_body["state"], json!("uncertain"));
        assert_eq!(response_body["error"], json!("target_mismatch"));
        let detail = wait_request_state(
            &server,
            &client,
            &cookie,
            &session_id,
            request_id,
            "uncertain",
        )
        .await;
        let request = detail["requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["request_id"] == json!(request_id))
            .unwrap();
        assert_eq!(request["state"], json!("uncertain"));
    }
    // A valid failure finally commits as failed on the same request id.
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body);
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(request_id));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": false,
            "error": "invalid_directory",
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap()["state"],
        json!("failed")
    );
    wait_request_state(&server, &client, &cookie, &session_id, request_id, "failed").await;
}

#[tokio::test]
async fn all_state_updates_blocked_until_recovery_same_request_retry_converges_once() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );
    let generation = environment_generation(&server, &client, &cookie, &env_id).await;
    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_all_state_updates BEFORE UPDATE OF state ON chat_requests
             BEGIN SELECT RAISE(ABORT, 'all state updates temporarily blocked'); END;",
        )
        .unwrap();
    }
    let request_id = "req_all_blocked_00001";
    let body = json!({
        "request_id": request_id,
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "directory": "/tmp/all-blocked",
        "canonical_directory": "/tmp/all-blocked",
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
        "text": "全部状态更新暂时失败",
    });
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 500);
    let response_body: Value = response.json().await.unwrap();
    assert_eq!(response_body["state"], json!("uncertain"));
    assert_eq!(response_body["error"], json!("request_settlement_failed"));
    // Database still says submitting because every update was blocked.
    let detail = session_detail(&server, &client, &cookie, &session_id).await;
    assert_eq!(detail["requests"][0]["state"], json!("submitting"));

    // Retry while trigger still present cannot steal active? Old attempt has
    // exited, but storage still rejects recovery; response stays uncertain.
    let blocked_retry = post_chat(&server, &client, &cookie, &csrf, body.clone()).await;
    assert_eq!(blocked_retry.status(), 500);
    let blocked_body: Value = blocked_retry.json().await.unwrap();
    assert_eq!(blocked_body["state"], json!("uncertain"));

    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute_batch("DROP TRIGGER fail_all_state_updates;")
            .unwrap();
    }
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body);
    let retry_submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(retry_submit["request_id"], json!(request_id));
    assert_eq!(retry_submit["session_id"], json!(session_id));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    let accepted = pending.await.unwrap();
    assert_eq!(accepted.status(), 202);
    let accepted_body: Value = accepted.json().await.unwrap();
    assert_eq!(accepted_body["session"]["id"], json!(session_id));
    assert_eq!(accepted_body["request"]["state"], json!("accepted"));
    let detail = wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        request_id,
        "accepted",
    )
    .await;
    assert_eq!(detail["requests"].as_array().unwrap().len(), 1);
    let list: Value = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn restart_recovery_converges_persisted_submitting_on_same_request_retry() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );
    let generation = environment_generation(&server, &client, &cookie, &env_id).await;
    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_all_state_updates BEFORE UPDATE OF state ON chat_requests
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .unwrap();
    }
    let request_id = "req_restart_stuck_001";
    let body = json!({
        "request_id": request_id,
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "directory": "/tmp/restart-stuck",
        "canonical_directory": "/tmp/restart-stuck",
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
        "text": "重启后收敛",
    });
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 500);
    {
        let conn = rusqlite::Connection::open(&fixture.db).unwrap();
        conn.execute_batch("DROP TRIGGER fail_all_state_updates;")
            .unwrap();
    }
    drop(daemon);
    drop(server);
    // New Server process: in-memory attempt tracker is empty, proving the old
    // attempt has exited; same request id retry converges the stored row.
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut daemon).await["type"],
        json!("daemon_ready")
    );
    let generation2 = environment_generation(&server, &client, &cookie, &env_id).await;
    let mut retry_body = body;
    retry_body["connection_generation"] = json!(generation2);
    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, retry_body);
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(request_id));
    assert_eq!(submit["session_id"], json!(session_id));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": request_id,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    let accepted = pending.await.unwrap();
    assert_eq!(accepted.status(), 202);
    let detail = wait_request_state(
        &server,
        &client,
        &cookie,
        &session_id,
        request_id,
        "accepted",
    )
    .await;
    assert_eq!(detail["requests"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn contradictory_or_duplicate_terminal_events_are_rejected_for_persistence_and_broadcast() {
    let (
        fixture,
        server,
        client,
        cookie,
        _csrf,
        env_id,
        session_id,
        mut daemon,
        _credential,
        _generation,
    ) = setup_chat_session().await;
    let seed_request = "req_seed_000000000001";
    let (mut browser, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie),
        Some(&server.origin()),
        Some("same-origin"),
    )
    .await
    .unwrap();
    let _ = ws_receive_json(&mut browser).await;
    let _ = ws_receive_json(&mut browser).await;

    for (status, error) in [("succeeded", "stream_closed"), ("succeeded", "timeout")] {
        send_event(
            &mut daemon,
            &env_id,
            &session_id,
            seed_request,
            json!({"kind": "terminal", "status": status, "error": error}),
        )
        .await;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        timeout(Duration::from_millis(150), ws_receive_json(&mut browser))
            .await
            .is_err()
    );
    let detail = session_detail(&server, &client, &cookie, &session_id).await;
    assert_eq!(detail["events"].as_array().unwrap().len(), 0);

    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        seed_request,
        json!({"kind": "terminal", "status": "incomplete", "error": "stream_closed"}),
    )
    .await;
    let event = wait_for_browser_chat_event(&mut browser).await;
    assert_eq!(event["event"]["status"], json!("incomplete"));
    // Later unverified success cannot overwrite the persisted/broadcast terminal.
    send_event(
        &mut daemon,
        &env_id,
        &session_id,
        seed_request,
        json!({"kind": "terminal", "status": "succeeded", "error": null}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        timeout(Duration::from_millis(150), ws_receive_json(&mut browser))
            .await
            .is_err()
    );
    let detail = session_detail(&server, &client, &cookie, &session_id).await;
    assert_eq!(detail["events"].as_array().unwrap().len(), 1);
    assert_eq!(detail["events"][0]["event"]["status"], json!("incomplete"));
}

fn assert_pressure_page(events: &[Value], first_seq: i64) {
    assert_eq!(events.len(), 200);
    for (event, seq) in events.iter().zip(first_seq..) {
        assert_eq!(event["seq"], seq);
        assert_eq!(event["event"]["delta"], format!("d{seq}"));
    }
}

// Run the spawned heartbeat on a worker even when the event sender cannot yield.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pressure_1000_events_and_second_environment_target_check_without_loss() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env1, cred1) = pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let (env2, cred2) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "desktop", "alice").await;
    let mut daemon1 = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred1).await;
    let mut daemon2 = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred2).await;
    assert_eq!(
        ws_receive_json(&mut daemon1).await["type"],
        json!("daemon_ready")
    );
    assert_eq!(
        ws_receive_json(&mut daemon2).await["type"],
        json!("daemon_ready")
    );
    let gen1 = environment_generation(&server, &client, &cookie, &env1).await;
    let gen2 = environment_generation(&server, &client, &cookie, &env2).await;
    let seed_request = "req_pressure_seed_01";
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": seed_request,
            "environment_id": env1,
            "instance_id": "opencode-work",
            "directory": "/tmp/pressure",
            "canonical_directory": "/tmp/pressure",
            "connection_generation": gen1,
            "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
            "text": "压测会话",
        }),
    );
    let submit = next_daemon_submit(&mut daemon1).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        &mut daemon1,
        json!({
            "type": "chat_ack",
            "request_id": seed_request,
            "environment_id": env1,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);

    // Start a target check on environment 2 and hold its response while 1000
    // events are sent from environment 1.
    let check_url = server.url(&format!("/api/environments/{env2}/target/check"));
    let client_check = client.clone();
    let cookie_check = cookie.clone();
    let csrf_check = csrf.clone();
    let origin_check = server.origin();
    // Keep the entire burst and its acknowledgements within the target request budget.
    let target_budget = Duration::from_secs(40);
    let deadline = tokio::time::Instant::now() + target_budget;
    let check_task = tokio::spawn(async move {
        client_check
            .post(check_url)
            .header("Cookie", cookie_check)
            .header("X-CSRF-Token", csrf_check)
            .header("Origin", origin_check)
            .json(&json!({
                "instance_id": "opencode-work",
                "directory": "/tmp/second-env",
                "connection_generation": gen2,
            }))
            .send()
            .await
            .unwrap()
    });
    let target_request = loop {
        let value = timeout(Duration::from_secs(3), ws_receive_json(&mut daemon2))
            .await
            .expect("target request timeout");
        if value["type"] == json!("target_request") {
            break value;
        }
    };
    // Keep daemon 2 protocol-compliant while its target response is held and
    // while the target check is finalized. A dedicated heartbeat task keeps the
    // connection alive independently of pressure-loop backpressure or parallel
    // CPU load.
    let (daemon2_sink, _daemon2_stream) = daemon2.split();
    let (daemon2_tx, mut daemon2_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let daemon2_heartbeat = tokio::spawn(async move {
        let mut daemon2_sink = daemon2_sink;
        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(250),
            Duration::from_millis(250),
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                message = daemon2_rx.recv() => {
                    let Some(message) = message else {
                        break;
                    };
                    if daemon2_sink.send(message).await.is_err() {
                        break;
                    }
                }
                _ = heartbeat.tick() => {
                    if daemon2_sink.send(Message::Text("ping".into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    let started = std::time::Instant::now();
    for seq in 1..=1000 {
        send_daemon_frame(
            &mut daemon1,
            json!({
                "type": "chat_event",
                "request_id": seed_request,
                "environment_id": env1,
                "session_id": session_id,
                "event_id": format!("{seed_request}:{seq}"),
                "daemon_seq": seq,
                "event": {"kind": "delta", "message_id": "msg_pressure", "delta": format!("d{seq}")},
            }),
        )
        .await;
    }
    daemon2_tx
        .send(Message::Text(
            json!({
                "type": "target_response",
                "request_id": target_request["request_id"],
                "environment_id": env2,
                "action": "check_directory",
                "ok": true,
                "instance_id": "opencode-work",
                "directory": "/tmp/second-env",
                "canonical_directory": "/tmp/second-env",
                "models": [],
            })
            .to_string()
            .into(),
        ))
        .unwrap();
    let check_response = check_task.await.unwrap();
    drop(daemon2_tx);
    daemon2_heartbeat.await.expect("daemon 2 heartbeat task");
    assert_eq!(check_response.status(), 200);
    let check_body: Value = check_response.json().await.unwrap();
    assert_eq!(check_body["target"]["environment_id"], json!(env2.as_str()));
    assert_eq!(check_body["target"]["instance_id"], json!("opencode-work"));
    assert_eq!(check_body["target"]["directory"], json!("/tmp/second-env"));
    assert_eq!(
        check_body["target"]["canonical_directory"],
        json!("/tmp/second-env")
    );
    assert_eq!(check_body["target"]["connection_generation"], json!(gen2));

    // Socket writes can finish long before persistence. Drain the post-commit ACKs
    // only after the burst and the other environment's independent response.
    // A busy writer may deliver ACKs in bursts. Bound the whole stream, not the gap
    // between two ACKs; heartbeats must not reset the deadline.
    tokio::time::timeout_at(deadline, async {
        for seq in 1..=1000 {
            let ack = ws_receive_json_with_frame_timeout(&mut daemon1, target_budget).await;
            assert_eq!(ack["type"], "chat_event_ack");
            assert_eq!(ack["environment_id"], env1);
            assert_eq!(ack["connection_generation"], gen1);
            assert_eq!(ack["session_id"], session_id);
            assert_eq!(ack["through_daemon_seq"], seq);
            assert_eq!(ack["event_id"], format!("{seed_request}:{seq}"));
        }
    })
    .await
    .expect("chat event ACKs exceeded target request deadline");

    let detail = session_detail(&server, &client, &cookie, &session_id).await;
    assert_eq!(detail["latest_seq"], 1000);
    // The detail response is bounded to the latest page (200 events);
    // older pages are recovered by cursor without loss or duplicates.
    assert_pressure_page(detail["events"].as_array().unwrap(), 801);
    assert_eq!(detail["has_more"], json!(true));
    assert_eq!(detail["last_seq"], json!(1000));
    assert_eq!(detail["events"][0]["seq"], json!(801));
    assert_eq!(detail["events"][199]["seq"], json!(1000));
    let mut seqs: Vec<i64> = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["seq"].as_i64().unwrap())
        .collect();
    let mut cursor = detail["next_cursor"].as_i64().expect("older cursor");
    for expected_first in [601, 401, 201, 1] {
        assert_eq!(cursor, expected_first + 200);
        let page: Value = client
            .get(server.url(&format!(
                "/api/sessions/{session_id}/events?before_seq={cursor}&limit=200"
            )))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let page_events = page["events"].as_array().unwrap();
        assert_pressure_page(page_events, expected_first);
        assert_eq!(page["has_more"], expected_first > 1);
        seqs.extend(
            page_events
                .iter()
                .map(|event| event["seq"].as_i64().unwrap()),
        );
        if page["has_more"] == json!(true) {
            cursor = page["next_cursor"].as_i64().expect("older cursor");
        } else {
            assert!(page["next_cursor"].is_null());
            break;
        }
    }
    seqs.sort_unstable();
    assert_eq!(seqs, (1..=1000).collect::<Vec<_>>());
    let elapsed = started.elapsed();
    println!(
        "PRESSURE_OK events=1000 bounded_detail=200 second_env_target_check=200 elapsed_ms={}",
        elapsed.as_millis()
    );
}

#[tokio::test]
async fn cancel_b_waiter_keeps_active_a_event_persistence_and_connection_reusable() {
    let (
        _fixture,
        server,
        client,
        cookie,
        csrf,
        env_id,
        session_a,
        mut daemon,
        _credential,
        generation,
    ) = setup_chat_session().await;
    // Create an independent session B in the same environment.
    let req_b1 = "req_double_b_first_01";
    let pending = spawn_post_chat(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({
            "request_id": req_b1,
            "environment_id": env_id,
            "instance_id": "opencode-work",
            "directory": "/tmp/double-b",
            "canonical_directory": "/tmp/double-b",
            "connection_generation": generation,
            "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
            "text": "乙会话",
        }),
    );
    let submit = next_daemon_submit(&mut daemon).await;
    let session_b = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": req_b1,
            "environment_id": env_id,
            "session_id": session_b,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);

    // B waits for ACK; cancel the HTTP waiter before ACK arrives.
    let req_b2 = "req_double_b_cancel_1";
    let b2_body = json!({
        "request_id": req_b2,
        "session_id": session_b,
        "connection_generation": generation,
        "text": "乙被取消等待",
    });
    let b2_task = spawn_post_chat(&server, &client, &cookie, &csrf, b2_body.clone());
    let submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(submit["request_id"], json!(req_b2));
    b2_task.abort();
    let _ = b2_task.await;
    wait_request_state(&server, &client, &cookie, &session_b, req_b2, "uncertain").await;

    // Session A is already active; its terminal event must still persist and
    // broadcast-capable connection remains usable for B's same-id retry.
    let seed_request = "req_seed_000000000001";
    send_event(
        &mut daemon,
        &env_id,
        &session_a,
        seed_request,
        json!({"kind": "terminal", "status": "succeeded", "error": null}),
    )
    .await;
    for _ in 0..50 {
        let detail = session_detail(&server, &client, &cookie, &session_a).await;
        if detail["events"].as_array().unwrap().iter().any(|item| {
            item["request_id"] == json!(seed_request)
                && item["event"]["status"] == json!("succeeded")
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let detail_a = session_detail(&server, &client, &cookie, &session_a).await;
    assert!(detail_a["events"].as_array().unwrap().iter().any(|item| {
        item["request_id"] == json!(seed_request) && item["event"]["status"] == json!("succeeded")
    }));

    let pending = spawn_post_chat(&server, &client, &cookie, &csrf, b2_body);
    let retry_submit = next_daemon_submit(&mut daemon).await;
    assert_eq!(retry_submit["request_id"], json!(req_b2));
    assert_eq!(retry_submit["session_id"], json!(session_b));
    send_daemon_frame(
        &mut daemon,
        json!({
            "type": "chat_ack",
            "request_id": req_b2,
            "environment_id": env_id,
            "session_id": session_b,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);
    wait_request_state(&server, &client, &cookie, &session_b, req_b2, "accepted").await;
    let detail_b = session_detail(&server, &client, &cookie, &session_b).await;
    assert_eq!(detail_b["requests"].as_array().unwrap().len(), 2);
}

async fn create_chat_session(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    environment: (&str, u64),
    daemon: &mut WsStream,
    seed_request: &str,
) -> String {
    let (env_id, generation) = environment;
    let pending = spawn_post_chat(
        server,
        client,
        cookie,
        csrf,
        json!({
            "request_id": seed_request,
            "environment_id": env_id,
            "instance_id": "opencode-work",
            "directory": "/tmp/chat-work",
            "canonical_directory": "/tmp/chat-work",
            "connection_generation": generation,
            "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "default"},
            "text": "初始会话消息",
        }),
    );
    let submit = next_daemon_submit(daemon).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    send_daemon_frame(
        daemon,
        json!({
            "type": "chat_ack",
            "request_id": seed_request,
            "environment_id": env_id,
            "session_id": session_id,
            "ok": true,
        }),
    )
    .await;
    assert_eq!(pending.await.unwrap().status(), 202);
    session_id
}

#[tokio::test]
async fn large_escaped_text_survives_wss_and_another_session_finishes_on_same_connection() {
    let (fixture, server, client, cookie, csrf, env_id, a, mut daemon, _, generation) =
        setup_chat_session().await;
    let ra = "req_seed_000000000001";
    let rb = "req_other_00000000002";
    let b = create_chat_session(
        &server,
        &client,
        &cookie,
        &csrf,
        (&env_id, generation),
        &mut daemon,
        rb,
    )
    .await;
    assert_ne!(a, b);
    let (mut browser, _) = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie),
        Some(&server.origin()),
        Some("same-origin"),
    )
    .await
    .unwrap();
    assert_eq!(ws_receive_json(&mut browser).await["type"], json!("ready"));
    assert_eq!(
        ws_receive_json(&mut browser).await["type"],
        json!("directory")
    );

    let prefix = "中文\n\"\\";
    let text = format!("{prefix}{}", "\u{1}".repeat(512 * 1024 - prefix.len()));
    let delta = "\"".repeat(65535);
    for (sid, rid, event) in [
        (
            &a,
            ra,
            json!({"kind":"delta","message_id":"msg_a","delta":delta}),
        ),
        (
            &a,
            ra,
            json!({"kind":"text","message_id":"msg_a","text":text}),
        ),
        (
            &b,
            rb,
            json!({"kind":"terminal","status":"succeeded","error":null}),
        ),
        (
            &a,
            ra,
            json!({"kind":"terminal","status":"succeeded","error":null}),
        ),
    ] {
        send_event(&mut daemon, &env_id, sid, rid, event.clone()).await;
        let pushed = wait_for_browser_chat_event(&mut browser).await;
        assert_eq!(pushed["session_id"], *sid);
        assert_eq!(pushed["request_id"], rid);
        assert_eq!(pushed["event"], event);
    }
    let history = session_detail(&server, &client, &cookie, &a).await;
    assert_eq!(history["events"][1]["event"]["text"], text);
    assert_eq!(
        session_detail(&server, &client, &cookie, &b).await["events"][0]["event"]["status"],
        "succeeded"
    );
    assert_eq!(
        environment_generation(&server, &client, &cookie, &env_id).await,
        generation
    );
}
