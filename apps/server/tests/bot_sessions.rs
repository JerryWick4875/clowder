mod common;

use common::*;
use futures_util::SinkExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

async fn pair_with_daemon(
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
    let invitation_id = invitation["invitation"]["id"].as_str().unwrap();
    let claimed = client
        .post(server.url("/api/daemon/pairing/claim"))
        .json(&json!({
            "invite": invitation["code"],
            "device_name": "laptop",
            "system_account": "alice"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(claimed.status(), 200);
    let claimed: Value = claimed.json().await.unwrap();
    let approved = client
        .post(server.url(&format!("/api/pairing/{invitation_id}/approve")))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(approved.status(), 200);
    let completed = client
        .post(server.url("/api/daemon/pairing/complete"))
        .json(&json!({"claim_credential": claimed["claim_credential"]}))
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

async fn daemon_ws_connect(
    server: &TestServer,
    ca_der: &rustls::pki_types::CertificateDer<'static>,
    credential: &str,
) -> WsStream {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("wss://{}/api/daemon/ws", server.addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {credential}").parse().unwrap(),
    );
    let connector = tokio_tungstenite::Connector::Rustls(rustls_client_config(ca_der));
    let (stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await
            .unwrap();
    stream
}

async fn receive(ws: &mut WsStream) -> Value {
    ws_receive_json(ws).await
}

async fn send(ws: &mut WsStream, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn next_target(ws: &mut WsStream) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), receive(ws))
            .await
            .expect("target request timeout");
        if value["type"] == "target_request" {
            return value;
        }
    }
}

async fn next_submit(ws: &mut WsStream) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), receive(ws))
            .await
            .expect("chat submit timeout");
        if value["type"] == "chat_submit" {
            return value;
        }
    }
}

// This helper keeps the isolated HTTPS client, browser credentials, and WSS
// daemon explicit so each scenario remains self-contained.
#[allow(clippy::too_many_arguments)]
async fn create_bot(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    daemon: &mut WsStream,
    environment_id: &str,
    generation: u64,
    name: &str,
) -> Value {
    let body = json!({
        "name": name,
        "environment_id": environment_id,
        "instance_id": "opencode-work",
        "directory": "/work",
        "connection_generation": generation,
        "model": {"provider_id": "litellm", "id": "glm--glm-5.4", "variant": "low"},
        "prompt": "stable prompt"
    });
    let request_client = client.clone();
    let url = server.url("/api/bots");
    let origin = server.origin();
    let cookie = cookie.to_owned();
    let csrf = csrf.to_owned();
    let pending = tokio::spawn(async move {
        request_client
            .post(url)
            .header("Cookie", cookie)
            .header("X-CSRF-Token", csrf)
            .header("Origin", origin)
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    let target = next_target(daemon).await;
    assert_eq!(target["action"], "check_directory");
    send(
        daemon,
        json!({
            "type": "target_response",
            "request_id": target["request_id"],
            "environment_id": environment_id,
            "action": "check_directory",
            "ok": true,
            "instance_id": "opencode-work",
            "directory": "/work",
            "canonical_directory": "/real/work",
            "models": [{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],
            "interactions": [],
            "supports_interrupt": false
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 201);
    let response: Value = response.json().await.unwrap();
    response["bot"].clone()
}

async fn post_bot(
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

#[allow(clippy::too_many_arguments)]
async fn submit_bot_new(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    daemon: &mut WsStream,
    bot_id: &str,
    request_id: &str,
    text: &str,
) -> (Value, Value) {
    let request_client = client.clone();
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let cookie = cookie.to_owned();
    let csrf = csrf.to_owned();
    let body = json!({"request_id":request_id,"bot_id":bot_id,"choice":"new_session","text":text});
    let pending = tokio::spawn(async move {
        request_client
            .post(url)
            .header("Cookie", cookie)
            .header("X-CSRF-Token", csrf)
            .header("Origin", origin)
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    let probe = next_target(daemon).await;
    send(
        daemon,
        json!({
            "type":"target_response","request_id":probe["request_id"],"environment_id":probe["environment_id"],"action":"check_directory","ok":true,
            "instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work",
            "models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_interrupt":false
        }),
    )
    .await;
    let submit = next_submit(daemon).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    send(
        daemon,
        json!({"type":"chat_ack","request_id":request_id,"environment_id":probe["environment_id"],"session_id":session_id,"ok":true}),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    (body, submit)
}

#[allow(clippy::too_many_arguments)]
async fn submit_bot_recent(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    daemon: &mut WsStream,
    bot_id: &str,
    request_id: &str,
    session_id: Option<&str>,
    text: &str,
) -> (Value, Value) {
    let request_client = client.clone();
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let cookie = cookie.to_owned();
    let csrf = csrf.to_owned();
    let mut body =
        json!({"request_id":request_id,"bot_id":bot_id,"choice":"recent_session","text":text});
    if let Some(session_id) = session_id {
        body["session_id"] = json!(session_id);
    }
    let pending = tokio::spawn(async move {
        request_client
            .post(url)
            .header("Cookie", cookie)
            .header("X-CSRF-Token", csrf)
            .header("Origin", origin)
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    let submit = next_submit(daemon).await;
    let submit_session_id = submit["session_id"].as_str().unwrap().to_owned();
    send(
        daemon,
        json!({"type":"chat_ack","request_id":request_id,"environment_id":submit["environment_id"],"session_id":submit_session_id,"ok":true}),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    (body, submit)
}

#[tokio::test]
async fn bot_first_submit_is_atomic_and_snapshot_does_not_drift_on_continue() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(receive(&mut daemon).await["type"], "daemon_ready");
    let bot = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        1,
        "ops",
    )
    .await;
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    let (accepted, first_submit) = submit_bot_new(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &bot_id,
        "req_bot_first_000001",
        "first bot turn",
    )
    .await;
    assert_eq!(accepted["request"]["state"], "accepted");
    assert_eq!(accepted["session"]["bot_id"], bot_id);
    assert_eq!(
        accepted["session"]["bot_snapshot"]["prompt"],
        "stable prompt"
    );
    let session_id = first_submit["session_id"].as_str().unwrap().to_owned();
    let retransmit = post_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_bot_first_000001","session_id":session_id,"text":"first bot turn"}),
    )
    .await;
    assert_eq!(retransmit.status(), 202);
    assert_eq!(
        retransmit.json::<Value>().await.unwrap()["request"]["state"],
        "accepted"
    );
    let retransmit_conflict = post_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_bot_first_000001","bot_id":"bot_other","text":"first bot turn"}),
    )
    .await;
    assert_eq!(retransmit_conflict.status(), 409);
    assert_eq!(
        retransmit_conflict.json::<Value>().await.unwrap()["error"],
        "request_conflict"
    );
    let snapshot = accepted["session"]["bot_snapshot"].clone();

    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "UPDATE bots SET prompt = 'edited prompt', version = 2,
             environment_id = 'edited-environment', instance_id = 'edited-instance',
             directory = '/edited', canonical_directory = '/edited',
             provider_id = 'edited-provider', model_id = 'edited-model', variant = 'edited-variant'
         WHERE id = ?1",
        [bot_id.clone()],
    )
    .unwrap();
    drop(conn);
    let request_client = client.clone();
    let second_url = server.url("/api/sessions");
    let second_origin = server.origin();
    let second_cookie = cookie.clone();
    let second_csrf = csrf.clone();
    let second_session_id = session_id.clone();
    let second_pending = tokio::spawn(async move {
        request_client
            .post(second_url)
            .header("Cookie", second_cookie)
            .header("X-CSRF-Token", second_csrf)
            .header("Origin", second_origin)
            .json(&json!({"request_id":"req_bot_second_000001","session_id":second_session_id,"text":"continue"}))
            .send()
            .await
            .unwrap()
    });
    let second_submit = next_submit(&mut daemon).await;
    assert_eq!(second_submit["session_id"], session_id);
    assert_eq!(second_submit["directory"], snapshot["canonical_directory"]);
    assert_eq!(second_submit["provider_id"], snapshot["provider_id"]);
    assert_eq!(second_submit["model_id"], snapshot["model_id"]);
    assert_eq!(second_submit["variant"], snapshot["variant"]);
    send(&mut daemon, json!({"type":"chat_ack","request_id":"req_bot_second_000001","environment_id":environment_id,"session_id":session_id,"ok":true})).await;
    let second = second_pending.await.unwrap();
    assert_eq!(second.status(), 202);
    let second_body: Value = second.json().await.unwrap();
    assert_eq!(second_body["session"]["id"], session_id);
    assert_eq!(second_body["session"]["bot_snapshot"], snapshot);
    let request_client = client.clone();
    let idem_url = server.url("/api/sessions");
    let idem_origin = server.origin();
    let idem_cookie = cookie.clone();
    let idem_csrf = csrf.clone();
    let idem_session_id = session_id.clone();
    let idem_body = json!({"request_id":"req_bot_idempotent_1","session_id":idem_session_id,"text":"idempotent continuation"});
    let idem_body_for_task = idem_body.clone();
    let idem_pending = tokio::spawn(async move {
        request_client
            .post(idem_url)
            .header("Cookie", idem_cookie)
            .header("X-CSRF-Token", idem_csrf)
            .header("Origin", idem_origin)
            .header("Idempotency-Key", "bot-idempotency-key-1")
            .json(&idem_body_for_task)
            .send()
            .await
            .unwrap()
    });
    let idem_submit = next_submit(&mut daemon).await;
    assert_eq!(idem_submit["session_id"], session_id);
    send(&mut daemon, json!({"type":"chat_ack","request_id":"req_bot_idempotent_1","environment_id":environment_id,"session_id":session_id,"ok":true})).await;
    let idem_response = idem_pending.await.unwrap();
    assert_eq!(idem_response.status(), 202);
    let idem_repeat = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .header("Idempotency-Key", "bot-idempotency-key-1")
        .json(&idem_body)
        .send()
        .await
        .unwrap();
    assert_eq!(idem_repeat.status(), 202);
    assert_eq!(
        idem_repeat.json::<Value>().await.unwrap()["session"]["id"],
        session_id
    );
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "UPDATE bots SET status = 'disabled' WHERE id = ?1",
        [bot_id.clone()],
    )
    .unwrap();
    drop(conn);
    let disabled_continue = post_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_bot_disabled_0001","session_id":session_id,"text":"blocked"}),
    )
    .await;
    assert_eq!(disabled_continue.status(), 409);
    assert_eq!(
        disabled_continue.json::<Value>().await.unwrap(),
        json!({"error":"bot_disabled", "state":"failed"})
    );
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "UPDATE bots SET status = 'deleted', deleted_at = 1 WHERE id = ?1",
        [bot_id.clone()],
    )
    .unwrap();
    drop(conn);
    let deleted_continue = post_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_bot_deleted_0001","session_id":session_id,"text":"blocked"}),
    )
    .await;
    assert_eq!(deleted_continue.status(), 409);
    assert_eq!(
        deleted_continue.json::<Value>().await.unwrap(),
        json!({"error":"bot_deleted", "state":"failed"})
    );

    let listed = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    let listed: Value = listed.json().await.unwrap();
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["bot_snapshot"], snapshot);
    let detail = client
        .get(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), 200);
    assert_eq!(
        detail.json::<Value>().await.unwrap()["sessions"][0]["bot_snapshot"],
        snapshot
    );
}

#[tokio::test]
async fn bot_recent_session_is_explicit_and_multi_session_never_guesses() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(receive(&mut daemon).await["type"], "daemon_ready");
    let bot = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        1,
        "recent-choice",
    )
    .await;
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    let (first, first_submit) = submit_bot_new(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &bot_id,
        "req_recent_first_0001",
        "first",
    )
    .await;
    assert_eq!(first["request"]["state"], "accepted");
    assert_eq!(first["session"]["bot_id"], bot_id);
    let session_id = first_submit["session_id"].as_str().unwrap().to_owned();

    let (recent_auto, recent_submit) = submit_bot_recent(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &bot_id,
        "req_recent_auto_0001",
        None,
        "recent auto",
    )
    .await;
    assert_eq!(recent_auto["request"]["state"], "accepted");
    assert_eq!(recent_auto["session"]["id"], session_id);
    assert_eq!(recent_submit["session_id"], session_id);

    let (_second, second_submit) = submit_bot_new(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &bot_id,
        "req_recent_second_001",
        "second",
    )
    .await;
    let second_session_id = second_submit["session_id"].as_str().unwrap().to_owned();
    assert_ne!(second_session_id, session_id);

    let (recent_explicit, explicit_submit) = submit_bot_recent(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &bot_id,
        "req_recent_explicit_01",
        Some(&session_id),
        "recent explicit",
    )
    .await;
    assert_eq!(recent_explicit["request"]["state"], "accepted");
    assert_eq!(explicit_submit["session_id"], session_id);

    let sessions_response = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(sessions_response.status(), 200);
    let sessions: Value = sessions_response.json().await.unwrap();
    let session_values = sessions["sessions"].as_array().unwrap();
    assert_eq!(session_values.len(), 2);
    let ids: Vec<&str> = session_values
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&session_id.as_str()));
    assert!(ids.contains(&second_session_id.as_str()));
    assert!(session_values.iter().all(|row| row["bot_id"] == bot_id));
    assert!(
        session_values
            .iter()
            .all(|row| row["bot_snapshot"].is_object())
    );

    let before = {
        let conn = Connection::open(&fixture.db).unwrap();
        (
            conn.query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM chat_requests", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        )
    };
    let ambiguous = post_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_recent_ambiguous_1","bot_id":bot_id,"choice":"recent_session","text":"ambiguous"}),
    )
    .await;
    assert_eq!(ambiguous.status(), 409);
    assert_eq!(
        ambiguous.json::<Value>().await.unwrap(),
        json!({"error":"choice_required","state":"failed"})
    );
    let after = {
        let conn = Connection::open(&fixture.db).unwrap();
        (
            conn.query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM chat_requests", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        )
    };
    assert_eq!(after, before);
}

#[tokio::test]
async fn bot_session_only_uncertain_retry_uses_snapshot_generation() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(receive(&mut daemon).await["type"], "daemon_ready");
    let bot = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        1,
        "uncertain-retry",
    )
    .await;
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    let request_id = "req_bot_uncertain_01";
    let request_client = client.clone();
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let request_cookie = cookie.clone();
    let request_csrf = csrf.clone();
    let request_bot_id = bot_id.clone();
    let first_pending = tokio::spawn(async move {
        request_client
            .post(url)
            .header("Cookie", request_cookie)
            .header("X-CSRF-Token", request_csrf)
            .header("Origin", origin)
            .json(&json!({"request_id":request_id,"bot_id":request_bot_id,"choice":"new_session","text":"uncertain"}))
            .send()
            .await
            .unwrap()
    });
    let probe = next_target(&mut daemon).await;
    send(
        &mut daemon,
        json!({"type":"target_response","request_id":probe["request_id"],"environment_id":probe["environment_id"],"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_interrupt":false}),
    )
    .await;
    let submit = next_submit(&mut daemon).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    first_pending.abort();
    let _ = first_pending.await;
    let mut uncertain = false;
    for _ in 0..20 {
        let conn = Connection::open(&fixture.db).unwrap();
        let state: Option<String> = conn
            .query_row(
                "SELECT state FROM chat_requests WHERE request_id = ?1",
                [request_id],
                |row| row.get(0),
            )
            .ok();
        if state.as_deref() == Some("uncertain") {
            uncertain = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(uncertain, "cancelled Bot request did not become uncertain");

    let request_client = client.clone();
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let request_cookie = cookie.clone();
    let request_csrf = csrf.clone();
    let retry_session_id = session_id.clone();
    let retry_pending = tokio::spawn(async move {
        request_client
            .post(url)
            .header("Cookie", request_cookie)
            .header("X-CSRF-Token", request_csrf)
            .header("Origin", origin)
            .json(
                &json!({"request_id":request_id,"session_id":retry_session_id,"text":"uncertain"}),
            )
            .send()
            .await
            .unwrap()
    });
    let retry_submit = next_submit(&mut daemon).await;
    assert_eq!(retry_submit["session_id"], session_id);
    send(
        &mut daemon,
        json!({"type":"chat_ack","request_id":request_id,"environment_id":environment_id,"session_id":session_id,"ok":true}),
    )
    .await;
    let retry = retry_pending.await.unwrap();
    assert_eq!(retry.status(), 202);
    let retry_body: Value = retry.json().await.unwrap();
    assert_eq!(retry_body["request"]["state"], "accepted");
    assert_eq!(retry_body["session"]["id"], session_id);
}

#[tokio::test]
async fn bot_choice_scope_owner_and_no_empty_session_fail_closed() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(receive(&mut daemon).await["type"], "daemon_ready");
    let bot = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        1,
        "choice",
    )
    .await;
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    let count = || {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let before = count();
    for (body, status, error) in [
        (
            json!({"request_id":"req_choice_missing_0001","bot_id":bot_id,"text":"x"}),
            400,
            "choice_required",
        ),
        (
            json!({"request_id":"req_choice_bad_00001","bot_id":bot_id,"choice":"guess","text":"x"}),
            400,
            "invalid_choice",
        ),
        (
            json!({"request_id":"req_choice_nobot_0001","choice":"new_session","text":"x"}),
            400,
            "choice_requires_bot",
        ),
        (
            json!({"request_id":"req_choice_sid_00001","bot_id":bot_id,"choice":"new_session","session_id":"ses_other","text":"x"}),
            409,
            "choice_conflict",
        ),
        (
            json!({"request_id":"req_choice_recent_001","bot_id":bot_id,"choice":"recent_session","text":"x"}),
            409,
            "no_session",
        ),
    ] {
        let response = post_bot(&server, &client, &cookie, &csrf, body).await;
        assert_eq!(response.status(), status);
        let response: Value = response.json().await.unwrap();
        assert_eq!(response["error"], error);
        assert_eq!(response["state"], "failed");
    }
    assert_eq!(count(), before);
    let override_target = post_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_choice_override_001","bot_id":bot_id,"choice":"new_session","environment_id":"override","text":"x"}),
    )
    .await;
    assert_eq!(override_target.status(), 400);
    let override_target: Value = override_target.json().await.unwrap();
    assert_eq!(override_target["error"], "invalid_request");
    assert_eq!(override_target["state"], "failed");

    let write_only = client
        .post(server.url("/api/tokens"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&json!({"name":"write only","scopes":["write_sessions"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(write_only.status(), 201);
    let write_only = write_only.json::<Value>().await.unwrap()["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    let denied = client.post(server.url("/api/sessions")).bearer_auth(&write_only).json(&json!({"request_id":"req_scope_denied_0001","bot_id":bot_id,"choice":"new_session","text":"x"})).send().await.unwrap();
    assert_eq!(denied.status(), 403);
    let denied_list = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .bearer_auth(&write_only)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_list.status(), 403);

    let dual_response = client
        .post(server.url("/api/tokens"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&json!({"name":"bot submit","scopes":["write_sessions","bot"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(dual_response.status(), 201);
    let dual: Value = dual_response.json().await.unwrap();
    let dual_secret = dual["secret"].as_str().unwrap().to_owned();
    let request_client = client.clone();
    let dual_url = server.url("/api/sessions");
    let dual_bot_id = bot_id.clone();
    let dual_pending = tokio::spawn(async move {
        request_client
            .post(dual_url)
            .bearer_auth(dual_secret)
            .json(&json!({"request_id":"req_scope_dual_00001","bot_id":dual_bot_id,"choice":"new_session","text":"x"}))
            .send()
            .await
            .unwrap()
    });
    let probe = next_target(&mut daemon).await;
    send(&mut daemon, json!({"type":"target_response","request_id":probe["request_id"],"environment_id":probe["environment_id"],"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_interrupt":false})).await;
    let submit = next_submit(&mut daemon).await;
    let session_id = submit["session_id"].as_str().unwrap().to_owned();
    send(&mut daemon, json!({"type":"chat_ack","request_id":"req_scope_dual_00001","environment_id":environment_id,"session_id":session_id,"ok":true})).await;
    assert_eq!(dual_pending.await.unwrap().status(), 202);
    let denied_continue = client
        .post(server.url("/api/sessions"))
        .bearer_auth(&write_only)
        .json(
            &json!({"request_id":"req_scope_denied_continue_1","session_id":session_id,"text":"x"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(denied_continue.status(), 403);

    let dual_pending_token_response = client
        .post(server.url("/api/tokens"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&json!({"name":"bot transaction revoke","scopes":["write_sessions","bot"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(dual_pending_token_response.status(), 201);
    let dual_pending_token: Value = dual_pending_token_response.json().await.unwrap();
    let transaction_sessions_before = {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let transaction_requests_before = {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM chat_requests", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let request_client = client.clone();
    let transaction_url = server.url("/api/sessions");
    let transaction_secret = dual_pending_token["secret"].as_str().unwrap().to_owned();
    let transaction_bot_id = bot_id.clone();
    let transaction_pending = tokio::spawn(async move {
        request_client
            .post(transaction_url)
            .bearer_auth(transaction_secret)
            .json(&json!({"request_id":"req_scope_tx_revoke_1","bot_id":transaction_bot_id,"choice":"new_session","text":"x"}))
            .send()
            .await
            .unwrap()
    });
    let transaction_probe = next_target(&mut daemon).await;
    let revoked = client
        .post(server.url(&format!(
            "/api/tokens/{}/revoke",
            dual_pending_token["token"]["id"].as_str().unwrap()
        )))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 204);
    send(&mut daemon, json!({"type":"target_response","request_id":transaction_probe["request_id"],"environment_id":transaction_probe["environment_id"],"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_interrupt":false})).await;
    let transaction_response = transaction_pending.await.unwrap();
    assert_eq!(transaction_response.status(), 401);
    assert_eq!(transaction_sessions_before, {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    });
    assert_eq!(transaction_requests_before, {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM chat_requests", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    });
    let token_id = dual["token"]["id"].as_str().unwrap();
    let revoked = client
        .post(server.url(&format!("/api/tokens/{token_id}/revoke")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 204);
    let after_revoke = client
        .post(server.url("/api/sessions"))
        .bearer_auth(dual["secret"].as_str().unwrap())
        .json(&json!({"request_id":"req_scope_revoked_001","bot_id":bot_id,"choice":"recent_session","session_id":session_id,"text":"x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), 401);

    let read_only = client
        .post(server.url("/api/tokens"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&json!({"name":"read only","scopes":["read_targets"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(read_only.status(), 201);
    let read_only = read_only.json::<Value>().await.unwrap()["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    let sessions = client
        .get(server.url("/api/sessions"))
        .bearer_auth(read_only)
        .send()
        .await
        .unwrap();
    assert_eq!(sessions.status(), 200);
    let sessions: Value = sessions.json().await.unwrap();
    assert!(sessions["sessions"][0].get("bot_id").is_none());
    assert!(sessions["sessions"][0].get("bot_snapshot").is_none());

    let list = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), 200);
    let list: Value = list.json().await.unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["id"], session_id);
    assert_eq!(list["sessions"][0]["bot_id"], bot_id);
    assert!(list["sessions"][0]["bot_snapshot"].is_object());

    let unknown = client
        .get(server.url("/api/bots/bot_missing/sessions"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "INSERT INTO accounts (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![
            "bob",
            clowder_server::auth::hash_password("bob password").unwrap(),
            clowder_server::auth::now_unix_secs()
        ],
    )
    .unwrap();
    drop(conn);
    let (bob_cookie, _, _) = login_ok(&server, &client, "bob", "bob password").await;
    let cross_owner = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .header("Cookie", &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(cross_owner.status(), 404);
}

#[tokio::test]
async fn bot_disabled_and_deleted_reject_new_submission_without_deleting_history() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (environment_id, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(receive(&mut daemon).await["type"], "daemon_ready");
    let bot = create_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        &mut daemon,
        &environment_id,
        1,
        "lifecycle",
    )
    .await;
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    let session_count = || {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let request_count = || {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM chat_requests", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let before_probe_failure = session_count();
    let requests_before_failure = request_count();
    let request_client = client.clone();
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let request_cookie = cookie.clone();
    let request_csrf = csrf.clone();
    let request_bot_id = bot_id.clone();
    let failed_probe = tokio::spawn(async move {
        request_client
            .post(url)
            .header("Cookie", request_cookie)
            .header("X-CSRF-Token", request_csrf)
            .header("Origin", origin)
            .json(&json!({"request_id":"req_model_failure_0001","bot_id":request_bot_id,"choice":"new_session","text":"x"}))
            .send()
            .await
            .unwrap()
    });
    let failed_probe_request = next_target(&mut daemon).await;
    send(&mut daemon, json!({
        "type":"target_response",
        "request_id":failed_probe_request["request_id"],
        "environment_id":failed_probe_request["environment_id"],
        "action":"check_directory",
        "ok":true,
        "instance_id":"opencode-work",
        "directory":"/work",
        "canonical_directory":"/real/work",
        "models":[{"provider_id":"litellm","id":"other-model","name":"Other","variants":["default"],"tools":true}],
        "interactions":[],
        "supports_interrupt":false
    })).await;
    let failed_probe = failed_probe.await.unwrap();
    assert_eq!(failed_probe.status(), 422);
    let failed_probe_body: Value = failed_probe.json().await.unwrap();
    assert_eq!(failed_probe_body["error"], "model_unavailable");
    assert_eq!(failed_probe_body["state"], "failed");
    assert_eq!(session_count(), before_probe_failure);
    assert_eq!(request_count(), requests_before_failure);

    let request_client = client.clone();
    let url = server.url("/api/sessions");
    let origin = server.origin();
    let request_cookie = cookie.clone();
    let request_csrf = csrf.clone();
    let request_bot_id = bot_id.clone();
    let pending = tokio::spawn(async move {
        request_client
            .post(url)
            .header("Cookie", request_cookie)
            .header("X-CSRF-Token", request_csrf)
            .header("Origin", origin)
            .json(&json!({"request_id":"req_toctou_000001","bot_id":request_bot_id,"choice":"new_session","text":"x"}))
            .send()
            .await
            .unwrap()
    });
    let probe = next_target(&mut daemon).await;
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "UPDATE bots SET version = 2 WHERE id = ?1",
        [bot_id.clone()],
    )
    .unwrap();
    drop(conn);
    let sessions_before_toctou = session_count();
    let requests_before_toctou = request_count();
    send(&mut daemon, json!({"type":"target_response","request_id":probe["request_id"],"environment_id":probe["environment_id"],"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_interrupt":false})).await;
    let toctou = pending.await.unwrap();
    assert_eq!(toctou.status(), 409);
    let toctou_body: Value = toctou.json().await.unwrap();
    assert_eq!(toctou_body["error"], "bot_version_conflict");
    assert_eq!(toctou_body["state"], "failed");
    assert_eq!(session_count(), sessions_before_toctou);
    assert_eq!(request_count(), requests_before_toctou);

    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "UPDATE bots SET status = 'disabled' WHERE id = ?1",
        [bot_id.clone()],
    )
    .unwrap();
    drop(conn);
    let disabled = post_bot(&server, &client, &cookie, &csrf, json!({"request_id":"req_disabled_000001","bot_id":bot_id,"choice":"new_session","text":"x"})).await;
    assert_eq!(disabled.status(), 409);
    assert_eq!(
        disabled.json::<Value>().await.unwrap(),
        json!({"error":"bot_disabled", "state":"failed"})
    );
    let disabled_recent = post_bot(&server, &client, &cookie, &csrf, json!({"request_id":"req_disabled_recent_01","bot_id":bot_id,"choice":"recent_session","text":"x"})).await;
    assert_eq!(disabled_recent.status(), 409);
    assert_eq!(
        disabled_recent.json::<Value>().await.unwrap(),
        json!({"error":"bot_disabled", "state":"failed"})
    );
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "UPDATE bots SET status = 'deleted', deleted_at = 1 WHERE id = ?1",
        [bot_id.clone()],
    )
    .unwrap();
    drop(conn);
    let deleted = post_bot(&server, &client, &cookie, &csrf, json!({"request_id":"req_deleted_000001","bot_id":bot_id,"choice":"new_session","text":"x"})).await;
    assert_eq!(deleted.status(), 409);
    let deleted: Value = deleted.json().await.unwrap();
    assert_eq!(deleted, json!({"error":"bot_deleted", "state":"failed"}));
    let deleted_recent = post_bot(&server, &client, &cookie, &csrf, json!({"request_id":"req_deleted_recent_1","bot_id":bot_id,"choice":"recent_session","text":"x"})).await;
    assert_eq!(deleted_recent.status(), 409);
    assert_eq!(
        deleted_recent.json::<Value>().await.unwrap(),
        json!({"error":"bot_deleted", "state":"failed"})
    );
    let history = client
        .get(server.url(&format!("/api/bots/{bot_id}/sessions")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(history.status(), 200);
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute(
        "UPDATE bots SET status = 'enabled', deleted_at = NULL WHERE id = ?1",
        [bot_id.clone()],
    )
    .unwrap();
    conn.execute(
        "UPDATE environment_identities SET status = 'revoked' WHERE environment_id = ?1",
        [environment_id.clone()],
    )
    .unwrap();
    drop(conn);
    let environment_revoke = post_bot(
        &server,
        &client,
        &cookie,
        &csrf,
        json!({"request_id":"req_environment_revoked_1","bot_id":bot_id,"choice":"new_session","text":"x"}),
    )
    .await;
    assert_eq!(environment_revoke.status(), 409);
    assert_eq!(
        environment_revoke.json::<Value>().await.unwrap(),
        json!({"error":"environment_revoked","state":"failed"})
    );
}
