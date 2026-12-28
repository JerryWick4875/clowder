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

fn interaction_capabilities_projection(
    generation: u64,
    capabilities: &[&str],
    reject_message_supported: bool,
) -> Value {
    let entry = |supported: bool| {
        if supported {
            json!({"state": "supported", "source": "probe"})
        } else {
            json!({"state": "unsupported", "source": "probe"})
        }
    };
    json!({
        "tool": "opencode",
        "instance_id": "opencode-work",
        "connection_generation": generation,
        "interactions": {
            "permission": entry(capabilities.contains(&"permission")),
            "question": entry(capabilities.contains(&"question")),
        },
        "supports_interrupt": entry(false),
        "supports_history_replay": {"state": "supported", "source": "adapter_projection"},
        "supports_permission_reject_message": entry(reject_message_supported),
        "supports_steer": {"state": "unsupported", "source": "adapter_projection"},
        "supports_tool_injection": {"state": "supported", "source": "probe"},
        "supports_config_options": {"state": "unsupported", "source": "adapter_projection"},
        "config_options": [],
    })
}

async fn setup(capabilities: &[&str]) -> Setup {
    setup_inner(capabilities, None).await
}

async fn setup_with_capabilities(capabilities: &[&str], reject_message_supported: bool) -> Setup {
    setup_inner(capabilities, Some(reject_message_supported)).await
}

async fn setup_inner(capabilities: &[&str], reject_message_supported: Option<bool>) -> Setup {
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
        request_id: "req_interaction_seed_001".into(),
        daemon,
        generation: 0,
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
                .json(&json!({"instance_id":"opencode-work","directory":"/tmp/chat-work","connection_generation":generation}))
                .send()
                .await
                .unwrap()
        }
    });
    let target = next_daemon_type(&mut setup.daemon, "target_request").await;
    let mut target_response = json!({
        "type":"target_response",
        "request_id":target["request_id"],
        "environment_id":setup.env_id,
        "action":"check_directory",
        "ok":true,
        "instance_id":"opencode-work",
        "directory":"/tmp/chat-work",
        "canonical_directory":"/tmp/chat-work",
        "models":[],
        "interactions":capabilities,
    });
    if let Some(reject_message_supported) = reject_message_supported {
        target_response["capabilities"] = interaction_capabilities_projection(
            setup.generation,
            capabilities,
            reject_message_supported,
        );
    }
    send_daemon(&mut setup.daemon, target_response).await;
    assert_eq!(pending.await.unwrap().status(), 200);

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
                    "request_id":"req_interaction_seed_001",
                    "environment_id":env_id,
                    "instance_id":"opencode-work",
                    "directory":"/tmp/chat-work",
                    "canonical_directory":"/tmp/chat-work",
                    "connection_generation":generation,
                    "model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"},
                    "text":"需要真实决定的交互测试"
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
        json!({"type":"chat_ack","request_id":setup.request_id,"environment_id":setup.env_id,"session_id":setup.session_id,"ok":true}),
    )
    .await;
    assert_eq!(post.await.unwrap().status(), 202);
    setup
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
                    "request_id":request_id,
                    "environment_id":env_id,
                    "instance_id":"opencode-work",
                    "directory":"/tmp/chat-work",
                    "canonical_directory":"/tmp/chat-work",
                    "connection_generation":generation,
                    "model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"},
                    "text":"第二个真实会话"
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
        json!({"type":"chat_ack","request_id":request_id,"environment_id":setup.env_id,"session_id":session_id,"ok":true}),
    )
    .await;
    assert_eq!(post.await.unwrap().status(), 202);
    session_id
}

async fn create_additional_session_with_capabilities(
    setup: &mut Setup,
    request_id: &'static str,
    capabilities: &[&str],
    projection: Value,
) -> String {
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
                    "request_id":request_id,
                    "environment_id":env_id,
                    "instance_id":"opencode-work",
                    "directory":"/tmp/chat-work",
                    "canonical_directory":"/tmp/chat-work",
                    "connection_generation":generation,
                    "model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"},
                    "text":"带会话能力收窄的交互测试"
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
            "type":"chat_ack",
            "request_id":request_id,
            "environment_id":setup.env_id,
            "session_id":session_id,
            "ok":true,
            "interactions":capabilities,
            "supports_interrupt":false,
            "capabilities":projection,
        }),
    )
    .await;
    assert_eq!(post.await.unwrap().status(), 202);
    session_id
}

fn permission_event(item_id: &str) -> Value {
    json!({
        "kind":"permission",
        "permission_id":item_id,
        "action":"write",
        "resources":[{"raw":"allowed.txt","resolved":"/tmp/chat-work/allowed.txt","outside_workspace":false}],
        "message":"Write the requested file",
        "source_tool":"call_1",
        "working_directory":"/tmp/chat-work",
        "options":["once","reject"]
    })
}

async fn send_event(setup: &mut Setup, event: Value) {
    send_daemon(
        &mut setup.daemon,
        json!({"type":"chat_event","request_id":setup.request_id,"environment_id":setup.env_id,"session_id":setup.session_id,"event":event}),
    )
    .await;
}

async fn detail(setup: &Setup) -> Value {
    let response = setup
        .client
        .get(
            setup
                .server
                .url(&format!("/api/sessions/{}", setup.session_id)),
        )
        .header("Cookie", &setup.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn wait_interaction_state(setup: &Setup, id: &str, state: &str) -> Value {
    for _ in 0..100 {
        let snapshot = detail(setup).await;
        if snapshot["interactions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["interaction_id"] == json!(id) && item["state"] == json!(state))
        {
            return snapshot;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("interaction {id} did not reach {state}")
}

async fn reply(
    setup: &Setup,
    cookie: &str,
    csrf: &str,
    id: &str,
    body: Value,
) -> reqwest::Response {
    setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/{id}/reply",
            setup.session_id
        )))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", setup.server.origin())
        .json(&body)
        .send()
        .await
        .unwrap()
}

fn interaction_ack(setup: &Setup, id: &str, decision: &str, outcome: &str) -> Value {
    json!({
        "type":"chat_interaction_ack",
        "interaction_id":id,
        "request_id":setup.request_id,
        "session_id":setup.session_id,
        "environment_id":setup.env_id,
        "expected_system_account":"alice",
        "kind":"permission",
        "decision":decision,
        "ok":outcome == "applied",
        "outcome":outcome,
    })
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

#[test]
fn server_schema_v3_is_rejected_without_migration() {
    let fixture = Fixture::new();
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    conn.execute_batch(
        "DROP INDEX idx_chat_interactions_session_state;
         DROP TABLE chat_interactions;
         PRAGMA user_version = 3;",
    )
    .unwrap();
    drop(conn);
    let before = std::fs::read(&fixture.db).unwrap();
    assert!(matches!(
        clowder_server::db::Store::open_initialized(&fixture.db),
        Err(clowder_server::db::StoreError::UnsupportedSchema(3))
    ));
    assert!(matches!(
        clowder_server::db::Store::open_for_init(&fixture.db),
        Err(clowder_server::db::StoreError::UnsupportedSchema(3))
    ));
    assert_eq!(std::fs::read(&fixture.db).unwrap(), before);
}

#[tokio::test]
async fn server_interaction_concurrent_replies_allow_single_winner_and_broadcast_result() {
    let mut setup = setup(&["permission", "question"]).await;
    let (cookie_two, csrf_two, _) = login_ok(
        &setup.server,
        &setup.client,
        &setup.fixture.username,
        &setup.fixture.password,
    )
    .await;
    let mut browser_one = browser(&setup, &setup.cookie).await;
    let mut browser_two = browser(&setup, &cookie_two).await;
    send_event(&mut setup, permission_event("per_race")).await;
    let first = wait_browser_event(&mut browser_one, "permission").await;
    let second = wait_browser_event(&mut browser_two, "permission").await;
    assert_eq!(first["event"]["resources"][0]["raw"], "allowed.txt");
    assert_eq!(second["event"]["options"], json!(["once", "reject"]));

    let post = |cookie: String, csrf: String, decision: &'static str| {
        let client = setup.client.clone();
        let url = setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_race/reply",
            setup.session_id
        ));
        let origin = setup.server.origin();
        tokio::spawn(async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({"decision":decision}))
                .send()
                .await
                .unwrap()
        })
    };
    let one = post(setup.cookie.clone(), setup.csrf.clone(), "once");
    let two = post(cookie_two, csrf_two, "reject");
    let responses = vec![one.await.unwrap(), two.await.unwrap()];
    let mut statuses = Vec::new();
    for response in responses {
        statuses.push(response.status().as_u16());
    }
    statuses.sort_unstable();
    assert_eq!(statuses, vec![202, 409]);

    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(outbound["interaction_id"], "permission:per_race");
    assert_eq!(outbound["request_id"], setup.request_id);
    assert_eq!(outbound["session_id"], setup.session_id);
    assert_eq!(outbound["environment_id"], setup.env_id);
    assert_eq!(outbound["expected_system_account"], "alice");
    assert!(outbound.get("native_session_id").is_none());
    assert!(
        timeout(
            Duration::from_millis(150),
            next_daemon_type(&mut setup.daemon, "chat_interaction_reply")
        )
        .await
        .is_err()
    );

    let claimed_one = wait_browser_event(&mut browser_one, "interaction_claimed").await;
    let claimed_two = wait_browser_event(&mut browser_two, "interaction_claimed").await;
    assert_eq!(claimed_one["event"]["item_id"], "per_race");
    assert_eq!(claimed_two["event"]["interaction_kind"], "permission");

    let decision = outbound["decision"].as_str().unwrap().to_owned();
    let ack = interaction_ack(&setup, "permission:per_race", &decision, "applied");
    send_daemon(&mut setup.daemon, ack).await;
    let snapshot = wait_interaction_state(&setup, "permission:per_race", "applied").await;
    let stored = snapshot["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("permission:per_race"))
        .unwrap();
    assert_eq!(stored["decision"], decision);
    assert_eq!(stored["outcome"], "applied");
    let resolved_one = wait_browser_event(&mut browser_one, "interaction_resolved").await;
    let resolved_two = wait_browser_event(&mut browser_two, "interaction_resolved").await;
    assert_eq!(resolved_one["event"]["item_id"], "per_race");
    assert_eq!(resolved_two["event"]["state"], "applied");
    assert!(claimed_one["seq"].as_i64().unwrap() < resolved_one["seq"].as_i64().unwrap());
    assert!(claimed_two["seq"].as_i64().unwrap() < resolved_two["seq"].as_i64().unwrap());
}

#[tokio::test]
async fn server_existing_session_reconnect_refreshes_interaction_capabilities_from_chat_ack() {
    let mut setup = setup(&["permission", "question"]).await;
    let existing_session = setup.session_id.clone();
    let old_generation = setup.generation;
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    assert_eq!(
        ws_receive_json(&mut setup.daemon).await["type"],
        "daemon_ready"
    );
    setup.generation = current_generation(&setup).await;
    assert_ne!(setup.generation, old_generation);

    let request_id = "req_reconnect_interaction_01";
    setup.request_id = request_id.into();
    let post = tokio::spawn({
        let client = setup.client.clone();
        let url = setup.server.url("/api/sessions");
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        let origin = setup.server.origin();
        let session_id = existing_session.clone();
        let environment_id = setup.env_id.clone();
        let generation = setup.generation;
        async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({
                    "request_id": request_id,
                    "session_id": session_id,
                    "environment_id": environment_id,
                    "connection_generation": generation,
                    "text": "续聊并触发审批"
                }))
                .send()
                .await
                .unwrap()
        }
    });
    let submit = next_daemon_type(&mut setup.daemon, "chat_submit").await;
    assert_eq!(submit["session_id"], existing_session);
    send_daemon(
        &mut setup.daemon,
        json!({
            "type":"chat_ack",
            "request_id":request_id,
            "environment_id":setup.env_id,
            "session_id":existing_session,
            "ok":true,
            "interactions":["permission","question"]
        }),
    )
    .await;
    assert_eq!(post.await.unwrap().status(), 202);

    send_event(&mut setup, permission_event("per_reconnect")).await;
    send_event(&mut setup, json!({
        "kind":"question","form_id":"frm_reconnect","title":"Choose","cancellable":true,"unsupported":false,
        "fields":[{"key":"color","kind":"string","title":"Color","required":true,"custom":false,"options":[{"value":"blue","label":"Blue"}]}]
    })).await;
    wait_interaction_state(&setup, "permission:per_reconnect", "pending").await;
    wait_interaction_state(&setup, "question:frm_reconnect", "pending").await;
    let snapshot = detail(&setup).await;
    assert_eq!(
        snapshot["target_capabilities"]["interactions"],
        json!(["permission", "question"])
    );
    let response = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_reconnect",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(response.status(), 202);
}

#[tokio::test]
async fn server_rejects_question_form_ids_that_make_unreplyable_interaction_ids() {
    let mut setup = setup(&["question"]).await;
    let form_id = "f".repeat(201);
    send_event(&mut setup, json!({
        "kind":"question","form_id":form_id,"title":"Too long","cancellable":true,"unsupported":false,
        "fields":[]
    })).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        detail(&setup).await["interactions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn server_failed_directory_validation_does_not_cache_interaction_capabilities() {
    let mut setup = setup(&[]).await;
    for (canonical_directory, models) in [
        ("relative/path", json!([])),
        (
            "/tmp/chat-work",
            json!([
                {"provider_id":"litellm","id":"duplicate","name":"A","variants":[],"tools":true},
                {"provider_id":"litellm","id":"duplicate","name":"B","variants":[],"tools":true}
            ]),
        ),
    ] {
        let client = setup.client.clone();
        let url = setup
            .server
            .url(&format!("/api/environments/{}/target/check", setup.env_id));
        let cookie = setup.cookie.clone();
        let csrf = setup.csrf.clone();
        let origin = setup.server.origin();
        let generation = setup.generation;
        let pending = tokio::spawn(async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("X-CSRF-Token", csrf)
                .header("Origin", origin)
                .json(&json!({
                    "instance_id":"opencode-work",
                    "directory":"/tmp/chat-work",
                    "connection_generation":generation
                }))
                .send()
                .await
                .unwrap()
        });
        let request = next_daemon_type(&mut setup.daemon, "target_request").await;
        send_daemon(
            &mut setup.daemon,
            json!({
                "type":"target_response",
                "request_id":request["request_id"],
                "environment_id":setup.env_id,
                "action":"check_directory",
                "ok":true,
                "instance_id":"opencode-work",
                "directory":"/tmp/chat-work",
                "canonical_directory":canonical_directory,
                "models":models,
                "interactions":["permission","question"]
            }),
        )
        .await;
        let response = pending.await.unwrap();
        assert_eq!(response.status(), 502);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"],
            "target_mismatch"
        );
        assert_eq!(
            detail(&setup).await["target_capabilities"]["interactions"],
            json!([])
        );
    }
}

#[tokio::test]
async fn server_interaction_rejects_expired_duplicate_cross_session_cross_account_and_wrong_environment()
 {
    let mut setup = setup_with_capabilities(&["permission", "question"], true).await;
    send_event(&mut setup, permission_event("per_rules")).await;
    wait_interaction_state(&setup, "permission:per_rules", "pending").await;

    let unknown = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:unknown",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(unknown.status(), 404);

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
    let cross_account = reply(
        &setup,
        &bob_cookie,
        &bob_csrf,
        "permission:per_rules",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(cross_account.status(), 404);

    let first_session = setup.session_id.clone();
    let first_request = setup.request_id.clone();
    let second_session = create_additional_session(&mut setup, "req_interaction_second_01").await;
    setup.session_id = second_session;
    setup.request_id = "req_interaction_second_01".into();
    send_event(&mut setup, permission_event("per_other_session")).await;
    wait_interaction_state(&setup, "permission:per_other_session", "pending").await;
    setup.session_id = first_session;
    setup.request_id = first_request;
    let cross_session = setup
        .client
        .post(setup.server.url(&format!(
            "/api/sessions/{}/interactions/permission:per_other_session/reply",
            setup.session_id
        )))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision":"once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_session.status(), 404);

    let accepted = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_rules",
        json!({"decision":"reject","message":"not now"}),
    )
    .await;
    assert_eq!(accepted.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(outbound["decision"], "reject");
    assert_eq!(outbound["message"], "not now");
    let mut wrong_environment =
        interaction_ack(&setup, "permission:per_rules", "reject", "applied");
    wrong_environment["environment_id"] = json!("env_wrong");
    send_daemon(&mut setup.daemon, wrong_environment).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        wait_interaction_state(&setup, "permission:per_rules", "claimed").await["interactions"][0]
            ["state"],
        "claimed"
    );
    let ack = interaction_ack(&setup, "permission:per_rules", "reject", "applied");
    send_daemon(&mut setup.daemon, ack).await;
    let settled = wait_interaction_state(&setup, "permission:per_rules", "applied").await;
    assert!(!settled.to_string().contains("not now"));
    assert!(!setup.server.logs().contains("not now"));
    let duplicate = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_rules",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(duplicate.status(), 409);
    assert_eq!(duplicate.json::<Value>().await.unwrap()["state"], "applied");

    send_event(&mut setup, permission_event("per_expired")).await;
    wait_interaction_state(&setup, "permission:per_expired", "pending").await;
    send_event(&mut setup, permission_event("per_claimed_at_terminal")).await;
    wait_interaction_state(&setup, "permission:per_claimed_at_terminal", "pending").await;
    let claimed = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_claimed_at_terminal",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(claimed.status(), 202);
    next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    send_event(&mut setup, json!({"kind":"terminal","status":"succeeded"})).await;
    wait_interaction_state(&setup, "permission:per_expired", "expired").await;
    wait_interaction_state(&setup, "permission:per_claimed_at_terminal", "expired").await;
    let expired = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_expired",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(expired.status(), 409);
    assert_eq!(expired.json::<Value>().await.unwrap()["state"], "expired");
    assert!(
        timeout(
            Duration::from_millis(150),
            next_daemon_type(&mut setup.daemon, "chat_interaction_reply")
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn server_interaction_rejects_stale_generation_without_dispatch() {
    let mut setup = setup(&["permission"]).await;
    send_event(&mut setup, permission_event("per_stale_generation")).await;
    wait_interaction_state(&setup, "permission:per_stale_generation", "pending").await;
    let old_generation = setup.generation;
    setup.daemon = daemon_connect(&setup.server, &setup.fixture, &setup.credential).await;
    assert_eq!(
        ws_receive_json(&mut setup.daemon).await["type"],
        "daemon_ready"
    );
    setup.generation = current_generation(&setup).await;
    assert_ne!(setup.generation, old_generation);
    let stale = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_stale_generation",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.json::<Value>().await.unwrap()["error"],
        "target_generation_mismatch"
    );
    assert!(
        timeout(
            Duration::from_millis(150),
            next_daemon_type(&mut setup.daemon, "chat_interaction_reply")
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn server_same_item_id_in_two_sessions_has_independent_reply_waiters() {
    let mut setup = setup(&["permission"]).await;
    send_event(&mut setup, permission_event("per_shared")).await;
    wait_interaction_state(&setup, "permission:per_shared", "pending").await;
    let first_session = setup.session_id.clone();
    let first_request = setup.request_id.clone();
    let second_session = create_additional_session(&mut setup, "req_shared_item_second_01").await;
    setup.session_id = second_session.clone();
    setup.request_id = "req_shared_item_second_01".into();
    send_event(&mut setup, permission_event("per_shared")).await;
    wait_interaction_state(&setup, "permission:per_shared", "pending").await;

    setup.session_id = first_session.clone();
    setup.request_id = first_request.clone();
    let first = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_shared",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(first.status(), 202);
    let first_outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(first_outbound["session_id"], first_session);

    setup.session_id = second_session.clone();
    setup.request_id = "req_shared_item_second_01".into();
    let second = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_shared",
        json!({"decision":"reject"}),
    )
    .await;
    assert_eq!(second.status(), 202);
    let second_outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(second_outbound["session_id"], second_session);
    assert_eq!(second_outbound["decision"], "reject");

    setup.session_id = first_session.clone();
    setup.request_id = first_request.clone();
    let first_ack = interaction_ack(&setup, "permission:per_shared", "once", "applied");
    send_daemon(&mut setup.daemon, first_ack).await;
    setup.session_id = second_session;
    setup.request_id = "req_shared_item_second_01".into();
    let second_ack = interaction_ack(&setup, "permission:per_shared", "reject", "applied");
    send_daemon(&mut setup.daemon, second_ack).await;
    wait_interaction_state(&setup, "permission:per_shared", "applied").await;
    setup.session_id = first_session;
    setup.request_id = first_request;
    wait_interaction_state(&setup, "permission:per_shared", "applied").await;
}

#[tokio::test]
async fn server_interaction_reply_rejects_auth_csrf_always_and_forged_authority_events() {
    let mut setup = setup(&["permission", "question"]).await;
    send_event(&mut setup, permission_event("per_negative")).await;
    wait_interaction_state(&setup, "permission:per_negative", "pending").await;
    let path = format!(
        "/api/sessions/{}/interactions/permission:per_negative/reply",
        setup.session_id
    );
    let unauthenticated = setup
        .client
        .post(setup.server.url(&path))
        .json(&json!({"decision":"once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), 401);
    let wrong_origin = setup
        .client
        .post(setup.server.url(&path))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", "https://evil.invalid")
        .json(&json!({"decision":"once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_origin.status(), 403);
    let missing_csrf = setup
        .client
        .post(setup.server.url(&path))
        .header("Cookie", &setup.cookie)
        .header("Origin", setup.server.origin())
        .json(&json!({"decision":"once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_csrf.status(), 403);
    let always = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_negative",
        json!({"decision":"always"}),
    )
    .await;
    assert_eq!(always.status(), 422);
    assert_eq!(
        always.json::<Value>().await.unwrap()["error"],
        "invalid_decision"
    );

    send_event(
        &mut setup,
        json!({"kind":"interaction_claimed","interaction_kind":"permission","item_id":"per_forged","by":"account:1"}),
    )
    .await;
    send_event(
        &mut setup,
        json!({"kind":"interaction_resolved","interaction_kind":"permission","item_id":"per_forged","state":"applied","outcome":"applied"}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let snapshot = detail(&setup).await;
    assert_eq!(snapshot["interactions"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["latest_seq"], 1);
    assert!(snapshot["events"].as_array().unwrap().iter().all(|event| {
        !matches!(
            event["kind"].as_str(),
            Some("interaction_claimed" | "interaction_resolved")
        )
    }));
    assert_eq!(
        snapshot["interactions"][0]["interaction_id"],
        "permission:per_negative"
    );
    assert_eq!(snapshot["interactions"][0]["state"], "pending");
}

#[tokio::test]
async fn server_permission_reject_message_is_rejected_before_claim_when_unsupported() {
    let mut setup = setup_with_capabilities(&["permission"], false).await;
    send_event(&mut setup, permission_event("per_reject_msg_reject")).await;
    wait_interaction_state(&setup, "permission:per_reject_msg_reject", "pending").await;

    let before = detail(&setup).await;
    let denied = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_reject_msg_reject",
        json!({"decision":"reject","message":"private reject note"}),
    )
    .await;
    assert_eq!(denied.status(), 422);
    let denied_body: Value = denied.json().await.unwrap();
    assert_eq!(denied_body["error"], json!("unsupported"));
    assert_eq!(denied_body["state"], json!("pending"));
    assert!(
        timeout(
            Duration::from_millis(150),
            next_daemon_type(&mut setup.daemon, "chat_interaction_reply")
        )
        .await
        .is_err(),
        "an unsupported reject message must not be dispatched to the Daemon"
    );
    let after = detail(&setup).await;
    assert_eq!(
        after["latest_seq"], before["latest_seq"],
        "a capability refusal must not append claim or settlement events"
    );
    let stored = after["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("permission:per_reject_msg_reject"))
        .unwrap();
    assert_eq!(stored["state"], json!("pending"));
    assert!(stored["decision"].is_null());
    assert!(stored["outcome"].is_null());
    assert!(!after.to_string().contains("private reject note"));
    assert!(!setup.server.logs().contains("private reject note"));

    let accepted = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_reject_msg_reject",
        json!({"decision":"reject"}),
    )
    .await;
    assert_eq!(accepted.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(
        outbound["interaction_id"],
        json!("permission:per_reject_msg_reject")
    );
    assert_eq!(outbound["decision"], json!("reject"));
    assert!(outbound.get("message").is_none());
    let ack = interaction_ack(
        &setup,
        "permission:per_reject_msg_reject",
        "reject",
        "applied",
    );
    send_daemon(&mut setup.daemon, ack).await;
    let settled =
        wait_interaction_state(&setup, "permission:per_reject_msg_reject", "applied").await;
    let stored = settled["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("permission:per_reject_msg_reject"))
        .unwrap();
    assert_eq!(stored["decision"], json!("reject"));
    assert_eq!(stored["outcome"], json!("applied"));

    send_event(&mut setup, permission_event("per_reject_msg_once")).await;
    wait_interaction_state(&setup, "permission:per_reject_msg_once", "pending").await;
    let denied = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_reject_msg_once",
        json!({"decision":"reject","message":"another private note"}),
    )
    .await;
    assert_eq!(denied.status(), 422);
    assert_eq!(
        denied.json::<Value>().await.unwrap()["error"],
        json!("unsupported")
    );
    assert!(
        timeout(
            Duration::from_millis(150),
            next_daemon_type(&mut setup.daemon, "chat_interaction_reply")
        )
        .await
        .is_err()
    );
    let pending = wait_interaction_state(&setup, "permission:per_reject_msg_once", "pending").await;
    let stored = pending["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("permission:per_reject_msg_once"))
        .unwrap();
    assert_eq!(stored["state"], json!("pending"));
    assert!(stored["outcome"].is_null());

    let accepted = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_reject_msg_once",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(accepted.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(
        outbound["interaction_id"],
        json!("permission:per_reject_msg_once")
    );
    assert_eq!(outbound["decision"], json!("once"));
    let ack = interaction_ack(&setup, "permission:per_reject_msg_once", "once", "applied");
    send_daemon(&mut setup.daemon, ack).await;
    let settled = wait_interaction_state(&setup, "permission:per_reject_msg_once", "applied").await;
    let stored = settled["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("permission:per_reject_msg_once"))
        .unwrap();
    assert_eq!(stored["decision"], json!("once"));
    assert_eq!(stored["outcome"], json!("applied"));
}

#[tokio::test]
async fn server_permission_reject_message_is_forwarded_when_capability_supported() {
    let mut setup = setup_with_capabilities(&["permission"], true).await;
    send_event(&mut setup, permission_event("per_reject_msg_supported")).await;
    wait_interaction_state(&setup, "permission:per_reject_msg_supported", "pending").await;
    let accepted = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_reject_msg_supported",
        json!({"decision":"reject","message":"private supported note"}),
    )
    .await;
    assert_eq!(accepted.status(), 202);
    assert_eq!(
        accepted.json::<Value>().await.unwrap()["state"],
        json!("claimed")
    );
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(
        outbound["interaction_id"],
        json!("permission:per_reject_msg_supported")
    );
    assert_eq!(outbound["decision"], json!("reject"));
    assert_eq!(outbound["message"], json!("private supported note"));
    let ack = interaction_ack(
        &setup,
        "permission:per_reject_msg_supported",
        "reject",
        "applied",
    );
    send_daemon(&mut setup.daemon, ack).await;
    let settled =
        wait_interaction_state(&setup, "permission:per_reject_msg_supported", "applied").await;
    let stored = settled["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("permission:per_reject_msg_supported"))
        .unwrap();
    assert_eq!(stored["decision"], json!("reject"));
    assert_eq!(stored["outcome"], json!("applied"));
    assert!(!settled.to_string().contains("private supported note"));
    assert!(!setup.server.logs().contains("private supported note"));
}

#[tokio::test]
async fn server_session_narrowed_reject_message_capability_still_rejects_before_claim() {
    let mut setup = setup_with_capabilities(&["permission"], true).await;
    let narrowed_projection =
        interaction_capabilities_projection(setup.generation, &["permission"], false);
    let narrowed_session = create_additional_session_with_capabilities(
        &mut setup,
        "req_reject_msg_narrowed",
        &["permission"],
        narrowed_projection,
    )
    .await;
    setup.session_id = narrowed_session;
    setup.request_id = "req_reject_msg_narrowed".into();
    send_event(&mut setup, permission_event("per_reject_msg_narrowed")).await;
    wait_interaction_state(&setup, "permission:per_reject_msg_narrowed", "pending").await;
    let denied = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_reject_msg_narrowed",
        json!({"decision":"reject","message":"session narrowed note"}),
    )
    .await;
    assert_eq!(denied.status(), 422);
    let body: Value = denied.json().await.unwrap();
    assert_eq!(body["error"], json!("unsupported"));
    assert_eq!(body["state"], json!("pending"));
    assert!(
        timeout(
            Duration::from_millis(150),
            next_daemon_type(&mut setup.daemon, "chat_interaction_reply")
        )
        .await
        .is_err()
    );
    let pending =
        wait_interaction_state(&setup, "permission:per_reject_msg_narrowed", "pending").await;
    let stored = pending["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("permission:per_reject_msg_narrowed"))
        .unwrap();
    assert_eq!(stored["state"], json!("pending"));
    assert!(stored["outcome"].is_null());

    let accepted = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_reject_msg_narrowed",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(accepted.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(outbound["decision"], json!("once"));
    let ack = interaction_ack(
        &setup,
        "permission:per_reject_msg_narrowed",
        "once",
        "applied",
    );
    send_daemon(&mut setup.daemon, ack).await;
    wait_interaction_state(&setup, "permission:per_reject_msg_narrowed", "applied").await;
}

#[tokio::test]
async fn server_interaction_ack_outcome_mapping_persists_and_broadcasts_each_result() {
    let mut setup = setup(&["permission"]).await;
    let mut browser = browser(&setup, &setup.cookie).await;
    for (index, outcome, expected_state) in [
        (0, "applied", "applied"),
        (1, "not_pending", "not_pending"),
        (2, "expired", "expired"),
        (3, "unsupported", "failed"),
        (4, "unauthorized", "failed"),
        (5, "conflict", "failed"),
        (6, "failed", "failed"),
    ] {
        let item = format!("per_outcome_{index}");
        let interaction_id = format!("permission:{item}");
        send_event(&mut setup, permission_event(&item)).await;
        wait_interaction_state(&setup, &interaction_id, "pending").await;
        let accepted = reply(
            &setup,
            &setup.cookie,
            &setup.csrf,
            &interaction_id,
            json!({"decision":"once"}),
        )
        .await;
        assert_eq!(accepted.status(), 202);
        let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
        assert_eq!(outbound["interaction_id"], interaction_id);
        let ack = interaction_ack(&setup, &interaction_id, "once", outcome);
        send_daemon(&mut setup.daemon, ack).await;
        let snapshot = wait_interaction_state(&setup, &interaction_id, expected_state).await;
        let stored = snapshot["interactions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["interaction_id"] == json!(interaction_id))
            .unwrap();
        assert_eq!(stored["outcome"], outcome);
        let resolved = wait_browser_event(&mut browser, "interaction_resolved").await;
        assert_eq!(resolved["event"]["item_id"], item);
        assert_eq!(resolved["event"]["state"], expected_state);
        assert_eq!(resolved["event"]["outcome"], outcome);
    }
}

#[tokio::test]
async fn server_session_detail_returns_interactions_in_single_read_transaction() {
    let mut setup = setup(&["permission", "question"]).await;
    send_event(&mut setup, permission_event("per_detail")).await;
    send_event(&mut setup, json!({
        "kind":"question","form_id":"frm_detail","title":"Choose","cancellable":true,"unsupported":false,
        "fields":[{"key":"color","kind":"string","title":"Color","required":true,"custom":false,"options":[{"value":"blue","label":"Blue"}]}]
    })).await;
    wait_interaction_state(&setup, "permission:per_detail", "pending").await;
    wait_interaction_state(&setup, "question:frm_detail", "pending").await;
    let snapshot = detail(&setup).await;
    assert_eq!(snapshot["latest_seq"], 2);
    assert_eq!(
        snapshot["target_capabilities"]["interactions"],
        json!(["permission", "question"])
    );
    assert_eq!(snapshot["interactions"].as_array().unwrap().len(), 2);
    assert_eq!(snapshot["pending_interaction_count"], 2);
    assert_eq!(snapshot["interactions"][0]["request_id"], setup.request_id);
    assert_eq!(
        snapshot["interactions"][1]["spec"]["fields"][0]["options"][0]["value"],
        "blue"
    );

    let invalid = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "question:frm_detail",
        json!({"decision":"reply","answer":{"color":"red"}}),
    )
    .await;
    assert_eq!(invalid.status(), 422);
    assert_eq!(
        invalid.json::<Value>().await.unwrap()["error"],
        "invalid_answer"
    );
    let wrong_type = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "question:frm_detail",
        json!({"decision":"reply","answer":{"color":1}}),
    )
    .await;
    assert_eq!(wrong_type.status(), 422);
    assert_eq!(
        wrong_type.json::<Value>().await.unwrap()["error"],
        "invalid_answer"
    );
    let missing = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "question:frm_detail",
        json!({"decision":"reply","answer":{}}),
    )
    .await;
    assert_eq!(missing.status(), 422);
    assert_eq!(
        missing.json::<Value>().await.unwrap()["error"],
        "missing_required_answer"
    );
    let answered = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "question:frm_detail",
        json!({"decision":"reply","answer":{"color":"blue"}}),
    )
    .await;
    assert_eq!(answered.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(outbound["kind"], "question");
    assert_eq!(outbound["decision"], "reply");
    assert_eq!(outbound["answer"]["color"], "blue");
    let mut ack = interaction_ack(&setup, "question:frm_detail", "reply", "applied");
    ack["kind"] = json!("question");
    send_daemon(&mut setup.daemon, ack).await;
    let resolved = wait_interaction_state(&setup, "question:frm_detail", "applied").await;
    let question = resolved["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("question:frm_detail"))
        .unwrap();
    assert_eq!(question["answer_summary"], "Blue");
    assert!(!resolved.to_string().contains("native_session_id"));

    send_event(
        &mut setup,
        json!({
            "kind":"question","form_id":"frm_custom","cancellable":true,"unsupported":false,
            "fields":[{"key":"note","kind":"string","required":true,"custom":true,"options":[]}]
        }),
    )
    .await;
    wait_interaction_state(&setup, "question:frm_custom", "pending").await;
    let answered = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "question:frm_custom",
        json!({"decision":"reply","answer":{"note":"自由回答_SECRET"}}),
    )
    .await;
    assert_eq!(answered.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(outbound["answer"]["note"], "自由回答_SECRET");
    let mut ack = interaction_ack(&setup, "question:frm_custom", "reply", "applied");
    ack["kind"] = json!("question");
    send_daemon(&mut setup.daemon, ack).await;
    let resolved = wait_interaction_state(&setup, "question:frm_custom", "applied").await;
    let custom = resolved["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("question:frm_custom"))
        .unwrap();
    assert_eq!(custom["answer_summary"], "已提交自定义回答（11 字符）");
    assert!(!resolved.to_string().contains("自由回答_SECRET"));
    assert!(!setup.server.logs().contains("自由回答_SECRET"));
}

#[tokio::test]
async fn server_question_multiselect_unsupported_and_not_cancellable_follow_spec() {
    let mut setup = setup(&["question"]).await;
    send_event(&mut setup, json!({
        "kind":"question","form_id":"frm_multi","cancellable":true,"unsupported":false,
        "fields":[{"key":"colors","kind":"multiselect","required":true,"custom":false,"options":[{"value":"blue","label":"Blue"},{"value":"red","label":"Red"}]}]
    }))
    .await;
    wait_interaction_state(&setup, "question:frm_multi", "pending").await;
    let answered = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "question:frm_multi",
        json!({"decision":"reply","answer":{"colors":["blue","red"]}}),
    )
    .await;
    assert_eq!(answered.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(outbound["answer"]["colors"], json!(["blue", "red"]));
    let mut ack = interaction_ack(&setup, "question:frm_multi", "reply", "applied");
    ack["kind"] = json!("question");
    send_daemon(&mut setup.daemon, ack).await;
    let snapshot = wait_interaction_state(&setup, "question:frm_multi", "applied").await;
    let stored = snapshot["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == json!("question:frm_multi"))
        .unwrap();
    assert_eq!(stored["answer_summary"], "Blue, Red");

    send_event(
        &mut setup,
        json!({
            "kind":"question","form_id":"frm_unsupported","cancellable":true,"unsupported":true,
            "fields":[{"key":"other","kind":"external","required":true,"custom":false,"options":[]}]
        }),
    )
    .await;
    wait_interaction_state(&setup, "question:frm_unsupported", "pending").await;
    let unsupported = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "question:frm_unsupported",
        json!({"decision":"reply","answer":{"other":"text"}}),
    )
    .await;
    assert_eq!(unsupported.status(), 422);
    assert_eq!(
        unsupported.json::<Value>().await.unwrap()["error"],
        "unsupported"
    );
    let cancelled = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "question:frm_unsupported",
        json!({"decision":"cancel","message":"stop this question"}),
    )
    .await;
    assert_eq!(cancelled.status(), 202);
    let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
    assert_eq!(outbound["decision"], "cancel");
    let mut ack = interaction_ack(&setup, "question:frm_unsupported", "cancel", "applied");
    ack["kind"] = json!("question");
    send_daemon(&mut setup.daemon, ack).await;
    wait_interaction_state(&setup, "question:frm_unsupported", "applied").await;

    send_event(
        &mut setup,
        json!({
            "kind":"question","form_id":"frm_locked","cancellable":false,"unsupported":false,
            "fields":[{"key":"color","kind":"string","required":false,"custom":true,"options":[]}]
        }),
    )
    .await;
    wait_interaction_state(&setup, "question:frm_locked", "pending").await;
    let locked = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "question:frm_locked",
        json!({"decision":"cancel"}),
    )
    .await;
    assert_eq!(locked.status(), 422);
    assert_eq!(
        locked.json::<Value>().await.unwrap()["error"],
        "not_cancellable"
    );
}

#[tokio::test]
async fn server_interaction_capability_missing_is_rejected_without_unknown_daemon_frame() {
    let mut setup = setup(&[]).await;
    send_event(&mut setup, permission_event("per_legacy")).await;
    wait_interaction_state(&setup, "permission:per_legacy", "pending").await;
    let response = reply(
        &setup,
        &setup.cookie,
        &setup.csrf,
        "permission:per_legacy",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        "unsupported"
    );
    assert!(
        timeout(
            Duration::from_millis(150),
            next_daemon_type(&mut setup.daemon, "chat_interaction_reply")
        )
        .await
        .is_err()
    );
    assert_eq!(
        detail(&setup).await["target_capabilities"]["interactions"],
        json!([])
    );
}

async fn session_activity(setup: &Setup) -> Value {
    let response = setup
        .client
        .get(setup.server.url("/api/session-activity"))
        .header("Cookie", &setup.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    response.json().await.unwrap()
}

#[tokio::test]
async fn session_activity_pending_only() {
    let mut setup = setup(&["permission"]).await;
    send_event(&mut setup, permission_event("per_activity")).await;
    let snapshot = wait_interaction_state(&setup, "permission:per_activity", "pending").await;
    let expected = json!({"items":[{
        "session_id":setup.session_id,
        "updated_at":snapshot["interactions"][0]["updated_at"],
        "phase":"waiting",
        "pending":[{"interaction_id":"permission:per_activity","kind":"permission"}],
        "processing_count":0,
        "needs_verification":false
    }]});
    assert_eq!(session_activity(&setup).await, expected);
    assert_archive_blocked(&setup, 0).await;
}

async fn claim_activity(setup: &mut Setup) {
    send_event(setup, permission_event("claim")).await;
    wait_interaction_state(setup, "permission:claim", "pending").await;
    let response = reply(
        setup,
        &setup.cookie,
        &setup.csrf,
        "permission:claim",
        json!({"decision":"once"}),
    )
    .await;
    assert_eq!(response.status(), 202);
    next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
}

#[tokio::test]
async fn session_activity_claimed_not_actionable() {
    let mut setup = setup(&["permission"]).await;
    claim_activity(&mut setup).await;
    let item = &session_activity(&setup).await["items"][0];
    assert_eq!(item["processing_count"], 1);
    assert_eq!(item["pending"], json!([]));
    assert_eq!(item["phase"], "running");
}

#[tokio::test]
async fn session_activity_uncertain_is_not_failed() {
    let mut setup = setup(&["permission"]).await;
    claim_activity(&mut setup).await;
    setup.daemon.close(None).await.unwrap();
    wait_interaction_state(&setup, "permission:claim", "uncertain").await;
    let item = &session_activity(&setup).await["items"][0];
    assert_eq!(item["needs_verification"], true);
    assert_eq!(item["processing_count"], 0);
    assert_eq!(item["pending"], json!([]));
    assert_eq!(item["phase"], "running");
    assert_archive_blocked(&setup, 0).await;
}

#[tokio::test]
async fn session_activity_owner_snapshot_isolated() {
    let setup = setup(&[]).await;
    let get = || setup.client.get(setup.server.url("/api/session-activity"));
    let conn = rusqlite::Connection::open(&setup.fixture.db).unwrap();
    conn.execute(
        "INSERT INTO accounts (username,password_hash,created_at)
                  SELECT 'bob',password_hash,created_at FROM accounts",
        [],
    )
    .unwrap();
    let (bob, _, _) = login_ok(&setup.server, &setup.client, "bob", &setup.fixture.password).await;
    let empty = get().header("Cookie", bob).send().await.unwrap();
    assert_eq!(empty.json::<Value>().await.unwrap(), json!({"items":[]}));
    let token = setup
        .client
        .post(setup.server.url("/api/tokens"))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"name":"summary","scopes":["read_targets","write_sessions"]}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    for (request, status) in [
        (get(), 401),
        (get().bearer_auth(token["secret"].as_str().unwrap()), 403),
        (
            get()
                .header("Cookie", &setup.cookie)
                .header("Origin", "https://other.invalid"),
            403,
        ),
        (
            get()
                .header("Cookie", &setup.cookie)
                .header("Sec-Fetch-Site", "cross-site"),
            403,
        ),
    ] {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), status);
        assert!(
            response
                .json::<Value>()
                .await
                .unwrap()
                .get("items")
                .is_none()
        );
    }
    conn.execute("ALTER TABLE chat_interactions RENAME TO unavailable", [])
        .unwrap();
    let failed = get().header("Cookie", &setup.cookie).send().await.unwrap();
    assert_eq!(failed.status(), 500);
    assert_eq!(
        failed.json::<Value>().await.unwrap(),
        json!({"error":"internal_error"})
    );
}

async fn current_activity(setup: &Setup) -> Value {
    session_activity(setup).await["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["session_id"] == setup.session_id)
        .unwrap()
        .clone()
}

#[tokio::test]
async fn session_activity_unconfirmed_permission_is_not_actionable() {
    let mut setup = setup(&[]).await;
    send_event(&mut setup, permission_event("verify")).await;
    wait_interaction_state(&setup, "permission:verify", "pending").await;
    let item = current_activity(&setup).await;
    assert_eq!(item["pending"], json!([]));
    assert_eq!(item["phase"], "running");
    assert_eq!(item["needs_verification"], true);
    assert_eq!(
        item["capability_checks"],
        json!([{
            "interaction_id":"permission:verify", "kind":"permission",
            "connection_generation":setup.generation
        }])
    );
}

#[tokio::test]
async fn session_activity_check_restores_only_the_selected_session_without_reply() {
    let mut setup = setup(&[]).await;
    send_event(&mut setup, permission_event("review")).await;
    wait_interaction_state(&setup, "permission:review", "pending").await;
    let check = |generation: u64, csrf: &str| {
        setup
            .client
            .post(setup.server.url(&format!(
                "/api/sessions/{}/interactions/permission%3Areview/check",
                setup.session_id
            )))
            .header("Cookie", &setup.cookie)
            .header("X-CSRF-Token", csrf)
            .header("Origin", setup.server.origin())
            .json(&json!({"connection_generation":generation}))
            .send()
    };
    assert_eq!(check(setup.generation, "").await.unwrap().status(), 403);
    assert_eq!(
        check(setup.generation + 1, &setup.csrf)
            .await
            .unwrap()
            .status(),
        409
    );
    let first = tokio::spawn(check(setup.generation, &setup.csrf));
    let late = ws_receive_json(&mut setup.daemon).await;
    let request = tokio::spawn(check(setup.generation, &setup.csrf));
    let probe = ws_receive_json(&mut setup.daemon).await;
    assert_eq!(probe["action"], "check_directory");
    assert_eq!(probe["directory"], "/tmp/chat-work");
    let response = |probe: &Value| {
        json!({
            "type":"target_response", "request_id":probe["request_id"],
            "environment_id":setup.env_id, "action":"check_directory", "ok":true,
            "instance_id":"opencode-work","directory":"/tmp/chat-work",
            "canonical_directory":"/tmp/chat-work","interactions":["permission"],
            "models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":[],"tools":true}],
            "capabilities":interaction_capabilities_projection(setup.generation, &["permission"], false)
        })
    };
    send_daemon(&mut setup.daemon, response(&late)).await;
    assert_eq!(first.await.unwrap().unwrap().status(), 204);
    assert_eq!(current_activity(&setup).await["pending"], json!([]));
    send_daemon(&mut setup.daemon, response(&probe)).await;
    assert_eq!(request.await.unwrap().unwrap().status(), 204);
    let item = current_activity(&setup).await;
    assert_eq!(
        item["pending"],
        json!([{"kind":"permission","interaction_id":"permission:review"}])
    );
    assert!(item.get("capability_checks").is_none());
    assert_eq!(detail(&setup).await["interactions"][0]["state"], "pending");
    setup.session_id = create_additional_session(&mut setup, "req_interaction_other").await;
    assert_eq!(
        detail(&setup).await["target_capabilities"]["interactions"],
        json!([])
    );
}

#[tokio::test]
async fn session_activity_only_current_controller_gets_child_pending() {
    let mut setup = setup(&["permission"]).await;
    let parent = create_additional_session(&mut setup, "req_activity_parent").await;
    send_event(&mut setup, permission_event("child")).await;
    wait_interaction_state(&setup, "permission:child", "pending").await;
    let conn = rusqlite::Connection::open(&setup.fixture.db).unwrap();
    conn.execute(
        "INSERT INTO delegations (
            id,account_id,parent_session_id,root_delegation_id,depth,caller_kind,caller_id,
            parent_environment_id,request_key,fingerprint,target_environment_id,
            target_instance_id,target_system_account,target_directory,target_canonical_directory,
            target_provider_id,target_model_id,target_variant,task_text,child_request_id,
            reserved_child_session_id,child_session_id,child_confirmed_at,target_connection_generation,
            state,controller_id,created_at,updated_at)
        SELECT 'delegation_activity',account_id,?1,'delegation_activity',1,'parent_session',?1,
            environment_id,'activity',lower(hex(zeroblob(32))),environment_id,
            instance_id,'alice',directory,canonical_directory,provider_id,model_id,variant,
            'activity',?2,id,id,created_at,?3,'waiting',?1,created_at,updated_at
        FROM chat_sessions WHERE id = ?4",
        rusqlite::params![parent, setup.request_id, i64::try_from(setup.generation).unwrap(), setup.session_id],
    ).unwrap();
    assert_eq!(current_activity(&setup).await["pending"], json!([]));
    let takeover = setup
        .client
        .post(
            setup
                .server
                .url("/api/delegations/delegation_activity/takeover"),
        )
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"expected_controller_epoch":1}))
        .send()
        .await
        .unwrap();
    assert_eq!(takeover.status(), 200);
    assert_eq!(
        current_activity(&setup).await["pending"],
        json!([{
            "interaction_id":"permission:child","kind":"permission",
            "delegation_id":"delegation_activity","parent_session_id":parent,"controller_epoch":2
        }])
    );
    conn.execute(
        "UPDATE delegations SET target_connection_generation=target_connection_generation+1",
        [],
    )
    .unwrap();
    assert_eq!(current_activity(&setup).await["pending"], json!([]));
    conn.execute(
        "UPDATE delegations SET target_connection_generation=target_connection_generation-1",
        [],
    )
    .unwrap();
    conn.execute("UPDATE accounts SET capabilities = '[]'", [])
        .unwrap();
    assert_eq!(current_activity(&setup).await["pending"], json!([]));
    conn.execute_batch(
        "UPDATE accounts SET capabilities = '[\"delegation\"]';
        UPDATE delegations SET target_model_id = 'other';",
    )
    .unwrap();
    assert_eq!(current_activity(&setup).await["pending"], json!([]));
}

#[tokio::test]
async fn session_activity_late_terminal_cannot_hide_current_turn() {
    let setup = setup(&[]).await;
    let conn = rusqlite::Connection::open(&setup.fixture.db).unwrap();
    conn.execute_batch(
        "UPDATE chat_sessions SET updated_at=1;
         UPDATE chat_requests SET updated_at=2;
         INSERT INTO chat_requests SELECT 'second_activity_turn',session_id,account_id,
            environment_id,instance_id,directory,canonical_directory,provider_id,model_id,variant,
            text,references_json,state,error,attempt_id,created_at,updated_at FROM chat_requests;
         INSERT INTO chat_events(session_id,request_id,seq,kind,payload,created_at)
            SELECT id,'second_activity_turn',1,'status','{\"kind\":\"status\",\"status\":\"running\"}',2000000000
            FROM chat_sessions;"
    ).unwrap();
    // Two accepted turns without a terminal: the first one has no progress.
    assert_eq!(current_activity(&setup).await["phase"], "unknown");
    conn.execute(
        "INSERT INTO chat_events(session_id,request_id,seq,kind,payload,created_at)
            SELECT id,?1,2,'terminal','{\"kind\":\"terminal\",\"status\":\"succeeded\"}',2000000001
            FROM chat_sessions",
        [&setup.request_id],
    )
    .unwrap();
    let current = current_activity(&setup).await;
    assert_eq!(current["phase"], "running");
    assert_eq!(current["updated_at"], 2000000001);
    assert_archive_blocked(&setup, 0).await;
    // Even an ended latest turn cannot hide an earlier active turn.
    conn.execute(
        "UPDATE chat_events SET request_id='second_activity_turn' WHERE seq=2",
        [],
    )
    .unwrap();
    assert_archive_blocked(&setup, 0).await;
}

#[tokio::test]
async fn session_activity_offline_pending_not_actionable() {
    let mut setup = setup(&["permission"]).await;
    send_event(&mut setup, permission_event("offline")).await;
    wait_interaction_state(&setup, "permission:offline", "pending").await;
    assert_eq!(current_activity(&setup).await["phase"], "waiting");
    setup.daemon.close(None).await.unwrap();
    timeout(Duration::from_secs(3), async {
        while !detail(&setup).await["target_capabilities"]["interactions"]
            .as_array()
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let item = current_activity(&setup).await;
    assert_eq!(item["pending"], json!([]));
    assert_eq!(item["phase"], "running");
}

#[tokio::test]
async fn session_activity_turn_outcomes() {
    let setup = setup(&[]).await;
    let conn = rusqlite::Connection::open(&setup.fixture.db).unwrap();
    for (state, phase, verify) in [
        ("submitting", "unknown", false),
        ("uncertain", "unknown", true),
        ("accepted", "unknown", false),
    ] {
        conn.execute("UPDATE chat_requests SET state=?1", [state])
            .unwrap();
        let item = current_activity(&setup).await;
        assert_eq!(item["phase"], phase);
        assert_eq!(item["needs_verification"], verify);
        assert_archive_blocked(&setup, 0).await;
    }
    let mut revision = 0;
    for (status, phase, verify) in [
        ("succeeded", "completed", false),
        ("failed", "failed", false),
        ("interrupted", "interrupted", false),
        ("incomplete", "failed", true),
        ("unexpected", "unknown", false),
    ] {
        let terminal = json!({"kind":"terminal","status":status});
        conn.execute(
            "INSERT OR REPLACE INTO chat_events(session_id,request_id,seq,kind,payload,created_at)
            SELECT session_id,request_id,1,'terminal',?1,updated_at FROM chat_requests",
            [terminal.to_string()],
        )
        .unwrap();
        let item = current_activity(&setup).await;
        assert_eq!(item["phase"], phase);
        assert_eq!(item["needs_verification"], verify);
        let result = archive(&setup, true, revision).await;
        if matches!(status, "succeeded" | "interrupted") {
            assert_eq!(result.status(), 200);
            assert_eq!(archive(&setup, false, revision + 1).await.status(), 200);
            revision += 2;
        } else {
            assert_eq!(result.status(), 409);
        }
    }
    conn.execute_batch(
        "INSERT INTO chat_session_recovery(session_id,needs_verification,updated_at)
            SELECT id,1,updated_at FROM chat_sessions;
         UPDATE chat_events SET payload='{\"kind\":\"terminal\",\"status\":\"succeeded\"}';",
    )
    .unwrap();
    assert_archive_blocked(&setup, revision).await;
    conn.execute_batch(
        "INSERT INTO chat_requests SELECT 'latest_submit_failed',session_id,account_id,
            environment_id,instance_id,directory,canonical_directory,provider_id,model_id,variant,
            text,references_json,'failed',error,attempt_id,created_at,updated_at+10 FROM chat_requests;"
    ).unwrap();
    let item = current_activity(&setup).await;
    assert_eq!(item["phase"], "failed");
    assert_eq!(item["needs_verification"], true);
    conn.execute("UPDATE chat_requests SET state='failed'", [])
        .unwrap();
    assert_eq!(session_activity(&setup).await, json!({"items":[]}));
}

#[tokio::test]
async fn session_activity_ordering_and_read_only() {
    let mut setup = setup(&["question", "permission"]).await;
    let mut others = [
        create_additional_session(&mut setup, "req_activity_other_1").await,
        create_additional_session(&mut setup, "req_activity_other_2").await,
    ];
    others.sort();
    send_event(&mut setup, permission_event("last")).await;
    send_event(&mut setup, json!({
        "kind":"question","form_id":"first","cancellable":true,
        "fields":[{"key":"color","kind":"string","title":"Color","required":true,"custom":true,"options":[]}]
    })).await;
    send_event(&mut setup, permission_event("earlier")).await;
    wait_interaction_state(&setup, "permission:earlier", "pending").await;
    let conn = rusqlite::Connection::open(&setup.fixture.db).unwrap();
    conn.execute_batch(
        "UPDATE chat_sessions SET updated_at=3;
        UPDATE chat_requests SET updated_at=4;
        UPDATE chat_events SET created_at=5;
        UPDATE chat_interactions SET created_at=CASE WHEN kind='question' THEN 1 ELSE 2 END,
            updated_at=6;",
    )
    .unwrap();
    let version = || {
        conn.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    let response = session_activity(&setup).await;
    assert_eq!(session_activity(&setup).await, response);
    assert_eq!(version(), before);
    let items = response["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["updated_at"], 6);
    assert_eq!(items[0]["session_id"], setup.session_id);
    assert_eq!(
        items[0]["pending"],
        json!([
            {"interaction_id":"question:first","kind":"question"},
            {"interaction_id":"permission:earlier","kind":"permission"},
            {"interaction_id":"permission:last","kind":"permission"}
        ])
    );
    assert_eq!(items[1]["updated_at"], 4);
    assert_eq!(items[1]["session_id"], others[0]);
    assert_eq!(items[2]["session_id"], others[1]);
}

#[tokio::test]
async fn session_activity_unavailable_interactions_are_filtered() {
    let mut setup = setup(&["question"]).await;
    send_event(&mut setup, permission_event("unsupported")).await;
    for (id, cancellable, unsupported) in [
        ("locked", false, true),
        ("cancel", true, true),
        ("stale", true, false),
    ] {
        send_event(&mut setup, json!({
            "kind":"question","form_id":id,"cancellable":cancellable,"unsupported":unsupported,
            "fields":[{"key":"color","kind":"string","title":"Color","required":true,"custom":true,"options":[]}]
        })).await;
    }
    wait_interaction_state(&setup, "question:stale", "pending").await;
    let conn = rusqlite::Connection::open(&setup.fixture.db).unwrap();
    conn.execute(
        "UPDATE chat_interactions SET connection_generation=connection_generation+1
                  WHERE interaction_id='question:stale'",
        [],
    )
    .unwrap();
    assert_eq!(
        current_activity(&setup).await["pending"],
        json!([{
            "interaction_id":"question:cancel","kind":"question"
        }])
    );
    send_event(&mut setup, json!({"kind":"terminal","status":"succeeded"})).await;
    wait_interaction_state(&setup, "question:cancel", "expired").await;
    let item = current_activity(&setup).await;
    assert_eq!(item["pending"], json!([]));
    assert_eq!(item["phase"], "completed");
}

#[tokio::test]
async fn session_activity_questions_require_a_possible_decision() {
    let mut setup = setup(&["question"]).await;
    let required = json!({"key":"color","kind":"string","required":true,"options":[]});
    let custom = json!({"key":"name","kind":"string","required":true,"custom":true});
    let multiple = json!({"key":"tags","kind":"multiselect","required":true,"custom":true});
    let blank = json!([{"value":"","label":"Blank"}]);
    let choices = json!([{"value":"red","label":"Red"}]);
    for (id, fields) in [
        ("locked", json!([required])),
        (
            "blank",
            json!([{"key":"color","kind":"string","required":true,"options":blank}]),
        ),
        ("multi", json!([multiple])),
        ("mixed", json!([custom, multiple])),
    ] {
        send_event(
            &mut setup,
            json!({
                "kind":"question","form_id":id,"cancellable":false,"fields":fields
            }),
        )
        .await;
        wait_interaction_state(&setup, &format!("question:{id}"), "pending").await;
    }
    for (body, error) in [
        (json!({"decision":"cancel"}), "not_cancellable"),
        (
            json!({"decision":"reply","answer":{}}),
            "missing_required_answer",
        ),
        (
            json!({"decision":"reply","answer":{"color":"red"}}),
            "invalid_answer",
        ),
    ] {
        let rejected = reply(&setup, &setup.cookie, &setup.csrf, "question:locked", body).await;
        assert_eq!(rejected.status(), 422);
        assert_eq!(rejected.json::<Value>().await.unwrap()["error"], error);
    }
    let item = current_activity(&setup).await;
    assert_eq!(item["pending"], json!([]));
    assert_eq!(item["phase"], "running");

    let optional = json!({"key":"color","kind":"string","required":false});
    let tags = json!({"key":"tags","kind":"multiselect","required":true,"options":choices});
    for (id, cancellable, fields, decision) in [
        (
            "cancel_only",
            true,
            json!([required]),
            json!({"decision":"cancel"}),
        ),
        (
            "optional",
            false,
            json!([optional]),
            json!({"decision":"reply","answer":{}}),
        ),
        (
            "free",
            false,
            json!([custom]),
            json!({"decision":"reply","answer":{"name":"Sky"}}),
        ),
        (
            "choice",
            false,
            json!([{"key":"color","kind":"string","required":true,"options":choices}]),
            json!({"decision":"reply","answer":{"color":"red"}}),
        ),
        (
            "mixed_ok",
            false,
            json!([custom, optional, tags]),
            json!({"decision":"reply","answer":{"name":"Sky","tags":["red"]}}),
        ),
        (
            "blank_tag",
            false,
            json!([{"key":"tags","kind":"multiselect","required":true,"options":blank}]),
            json!({"decision":"reply","answer":{"tags":[""]}}),
        ),
    ] {
        let interaction = format!("question:{id}");
        send_event(
            &mut setup,
            json!({
                "kind":"question","form_id":id,"cancellable":cancellable,"fields":fields
            }),
        )
        .await;
        wait_interaction_state(&setup, &interaction, "pending").await;
        let item = current_activity(&setup).await;
        assert_eq!(item["phase"], "waiting");
        assert_eq!(
            item["pending"],
            json!([{"kind":"question","interaction_id":interaction}])
        );
        let accepted = reply(&setup, &setup.cookie, &setup.csrf, &interaction, decision).await;
        assert_eq!(accepted.status(), 202);
        let outbound = next_daemon_type(&mut setup.daemon, "chat_interaction_reply").await;
        assert_eq!(outbound["interaction_id"], interaction);
    }
}

#[tokio::test]
async fn session_organization_validates_before_writing_and_shares_one_revision() {
    let setup = setup(&[]).await;
    let list = || async {
        let body = setup
            .client
            .get(setup.server.url("/api/sessions"))
            .header("Cookie", &setup.cookie)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        body["sessions"][0].clone()
    };
    let write = |title: &str, revision: i64| {
        setup
            .client
            .post(
                setup
                    .server
                    .url(&format!("/api/sessions/{}/title", setup.session_id)),
            )
            .header("Cookie", &setup.cookie)
            .header("Origin", setup.server.origin())
            .json(&json!({"title": title, "expected_revision": revision}))
    };
    let original = list().await;
    assert_eq!(
        original["organization"],
        json!({"title":null,"pinned":false,"archived":false,"revision":0})
    );
    assert_eq!(write("x", 0).send().await.unwrap().status(), 403);
    let save = |title: &str, revision| {
        write(title, revision)
            .header("X-CSRF-Token", &setup.csrf)
            .send()
    };
    let limit = "🐈".repeat(80);
    for invalid in [format!("{limit}a"), "a\u{0080}b".into(), "\t".into()] {
        assert_eq!(save(&invalid, 0).await.unwrap().status(), 400);
    }
    let result = save(&format!("　{limit} "), 0).await.unwrap();
    assert_eq!(result.status(), 200);
    assert_eq!(
        result.json::<Value>().await.unwrap(),
        json!({"title":limit,"revision":1})
    );
    assert_eq!(save("", 0).await.unwrap().status(), 409);
    let mut expected = original;
    expected["organization"] = json!({"title":limit,"pinned":false,"archived":false,"revision":1});
    assert_eq!(list().await, expected);
    for invisible in [
        "\u{200b}",
        " \u{200d} \u{fe0f} ",
        "\u{2066}\u{feff}",
        "\u{2800}",
    ] {
        let result = save(invisible, 1).await.unwrap();
        assert_eq!(result.status(), 400);
        assert_eq!(
            result.json::<Value>().await.unwrap()["error"],
            "invalid_title"
        );
    }
    assert_eq!(list().await, expected);
    assert_eq!(save("　", 1).await.unwrap().status(), 200);
    expected["organization"] = json!({"title":null,"pinned":false,"archived":false,"revision":2});
    assert_eq!(list().await, expected);
    let joined = "👩\u{200d}💻 می\u{200c}نویسم";
    assert_eq!(save(joined, 2).await.unwrap().status(), 200);
    assert_eq!(list().await["organization"]["title"], joined);

    let pin = |body: Value| {
        setup
            .client
            .post(
                setup
                    .server
                    .url(&format!("/api/sessions/{}/pinned", setup.session_id)),
            )
            .header("Cookie", &setup.cookie)
            .header("Origin", setup.server.origin())
            .header("X-CSRF-Token", &setup.csrf)
            .json(&body)
            .send()
    };
    for invalid in [
        json!({"expected_revision":3}),
        json!({"pinned":"false","expected_revision":3}),
        json!({"pinned":true,"title":"other","expected_revision":3}),
    ] {
        assert_eq!(pin(invalid).await.unwrap().status(), 400);
    }
    assert_eq!(
        pin(json!({"pinned":true,"expected_revision":2}))
            .await
            .unwrap()
            .status(),
        409
    );
    for (rev, pinned) in [(3, true), (4, true), (5, false), (6, true)] {
        let result = pin(json!({"pinned":pinned,"expected_revision":rev}))
            .await
            .unwrap();
        assert_eq!(result.status(), 200);
        assert_eq!(
            result.json::<Value>().await.unwrap(),
            json!({"pinned":pinned,"revision":rev+1})
        );
        assert_eq!(save("", rev).await.unwrap().status(), 409);
        expected["organization"] =
            json!({"title":joined,"pinned":pinned,"archived":false,"revision":rev+1});
        assert_eq!(list().await, expected);
    }

    let conn = rusqlite::Connection::open(&setup.fixture.db).unwrap();
    conn.execute_batch(
        "INSERT INTO chat_events(session_id,request_id,seq,kind,payload,created_at)
         SELECT session_id,request_id,1,'terminal','{\"kind\":\"terminal\",\"status\":\"succeeded\"}',updated_at FROM chat_requests",
    ).unwrap();
    let history = detail(&setup).await;
    assert_eq!(archive(&setup, true, 6).await.status(), 409);
    for (rev, archived) in [(7, true), (8, false)] {
        let result = archive(&setup, archived, rev).await;
        assert_eq!(result.status(), 200);
        assert_eq!(
            result.json::<Value>().await.unwrap(),
            json!({"archived":archived,"revision":rev+1})
        );
        expected["organization"] =
            json!({"title":joined,"pinned":true,"archived":archived,"revision":rev+1});
        assert_eq!(list().await, expected);
        assert_eq!(detail(&setup).await, history);
    }
}

async fn archive(setup: &Setup, archived: bool, revision: i64) -> reqwest::Response {
    setup
        .client
        .post(
            setup
                .server
                .url(&format!("/api/sessions/{}/archived", setup.session_id)),
        )
        .header("Cookie", &setup.cookie)
        .header("Origin", setup.server.origin())
        .header("X-CSRF-Token", &setup.csrf)
        .json(&json!({"archived":archived,"expected_revision":revision}))
        .send()
        .await
        .unwrap()
}

async fn assert_archive_blocked(setup: &Setup, revision: i64) {
    let result = archive(setup, true, revision).await;
    assert_eq!(result.status(), 409);
    assert_eq!(
        result.json::<Value>().await.unwrap()["error"],
        "session_not_ended"
    );
}
