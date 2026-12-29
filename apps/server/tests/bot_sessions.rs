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
    connect_with_prompt(server, ca_der, credential, true).await
}

async fn connect_with_prompt(
    server: &TestServer,
    ca_der: &rustls::pki_types::CertificateDer<'static>,
    credential: &str,
    supported: bool,
) -> WsStream {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("wss://{}/api/daemon/ws", server.addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {credential}").parse().unwrap(),
    );
    if supported {
        request.headers_mut().insert(
            "X-Clowder-Daemon-Capabilities",
            "bot_prompt".parse().unwrap(),
        );
    }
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

async fn answer_probe(daemon: &mut WsStream, probe: &Value, canonical: &str) {
    send(daemon, probe_response(probe, canonical)).await;
}

fn probe_response(probe: &Value, canonical: &str) -> Value {
    assert_eq!(probe["action"], "check_directory");
    assert_eq!(probe["expected_system_account"], "alice");
    json!({
            "type":"target_response","request_id":probe["request_id"],"environment_id":probe["environment_id"],"action":"check_directory","ok":true,
            "instance_id":"opencode-work","directory":"/work","canonical_directory":canonical,
            "models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_bot_prompt":true,"supports_interrupt":false
    })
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
    answer_probe(daemon, &probe, "/real/work").await;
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
    let probe = next_target(daemon).await;
    answer_probe(daemon, &probe, "/real/work").await;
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
    assert_eq!(
        accepted["session"]["organization"],
        json!({"title":null,"pinned":false,"archived":false,"revision":0})
    );
    let renamed = client
        .post(server.url(&format!("/api/sessions/{session_id}/title")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&json!({"title":"manual label","expected_revision":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(renamed.status(), 200);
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
    let probe = next_target(&mut daemon).await;
    answer_probe(&mut daemon, &probe, "/real/work").await;
    let second_submit = next_submit(&mut daemon).await;
    assert_eq!(second_submit["session_id"], session_id);
    assert!(!second_submit.to_string().contains("manual label"));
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
    let probe = next_target(&mut daemon).await;
    answer_probe(&mut daemon, &probe, "/real/work").await;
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
    assert_eq!(
        listed["sessions"][0]["organization"]["title"],
        "manual label"
    );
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
        json!({"type":"target_response","request_id":probe["request_id"],"environment_id":probe["environment_id"],"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_bot_prompt":true,"supports_interrupt":false}),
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
    let retry_probe = next_target(&mut daemon).await;
    answer_probe(&mut daemon, &retry_probe, "/real/work").await;
    let retry_submit = next_submit(&mut daemon).await;
    assert_eq!(retry_submit["bot_prompt"], "stable prompt");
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
    send(&mut daemon, json!({"type":"target_response","request_id":probe["request_id"],"environment_id":probe["environment_id"],"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_bot_prompt":true,"supports_interrupt":false})).await;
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
    send(&mut daemon, json!({"type":"target_response","request_id":transaction_probe["request_id"],"environment_id":transaction_probe["environment_id"],"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_bot_prompt":true,"supports_interrupt":false})).await;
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
        "supports_bot_prompt":true,"supports_interrupt":false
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
    send(&mut daemon, json!({"type":"target_response","request_id":probe["request_id"],"environment_id":probe["environment_id"],"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_bot_prompt":true,"supports_interrupt":false})).await;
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

struct BotFixture {
    fixture: Fixture,
    server: TestServer,
    client: reqwest::Client,
    cookie: String,
    csrf: String,
    credential: String,
    daemon: WsStream,
    bot: Value,
}

impl BotFixture {
    async fn paired() -> Self {
        let fixture = Fixture::new();
        let server = fixture.start();
        let client = fixture.client();
        let (cookie, csrf, _) =
            login_ok(&server, &client, &fixture.username, &fixture.password).await;
        let (environment, credential) = pair_with_daemon(&server, &client, &cookie, &csrf).await;
        let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
        assert_eq!(receive(&mut daemon).await["type"], "daemon_ready");
        let bot = create_bot(
            &server,
            &client,
            &cookie,
            &csrf,
            &mut daemon,
            &environment,
            1,
            "ops",
        )
        .await;
        Self {
            fixture,
            server,
            client,
            cookie,
            csrf,
            credential,
            daemon,
            bot,
        }
    }

    async fn reconnect(&mut self) -> u64 {
        self.daemon =
            daemon_ws_connect(&self.server, &self.fixture.ca.ca_der, &self.credential).await;
        let ready = receive(&mut self.daemon).await;
        assert_eq!(ready["type"], "daemon_ready");
        ready["connection_generation"].as_u64().unwrap()
    }

    async fn new_session(&mut self) -> Value {
        let (response, _) = submit_bot_new(
            &self.server,
            &self.client,
            &self.cookie,
            &self.csrf,
            &mut self.daemon,
            self.bot["id"].as_str().unwrap(),
            "req_reconnect_new_0001",
            "start",
        )
        .await;
        assert_eq!(response["request"]["state"], "accepted");
        response["session"].clone()
    }

    fn submit(&self, body: Value) -> tokio::task::JoinHandle<reqwest::Response> {
        self.submit_with_key(body, None)
    }

    fn submit_with_key(
        &self,
        body: Value,
        key: Option<&str>,
    ) -> tokio::task::JoinHandle<reqwest::Response> {
        let mut request = self
            .client
            .post(self.server.url("/api/sessions"))
            .header("Cookie", &self.cookie)
            .header("X-CSRF-Token", &self.csrf)
            .header("Origin", self.server.origin())
            .json(&body);
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        tokio::spawn(async move { request.send().await.unwrap() })
    }

    fn start_new(&self) -> tokio::task::JoinHandle<reqwest::Response> {
        self.submit(json!({"request_id":"req_reconnect_new_0001","bot_id":self.bot["id"],"choice":"new_session","text":"start"}))
    }

    fn assert_counts(&self, expected: i64) {
        let db = Connection::open(&self.fixture.db).unwrap();
        let counts: (i64, i64) = db
            .query_row(
                "SELECT (SELECT COUNT(*) FROM chat_sessions), (SELECT COUNT(*) FROM chat_requests)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (expected, expected));
    }
}

#[tokio::test]
async fn bot_new_after_daemon_reconnect() {
    let mut setup = BotFixture::paired().await;
    setup.reconnect().await;
    let session = setup.new_session().await;
    assert_eq!(session["bot_snapshot"]["connection_generation"], 2);
    assert_eq!(session["bot_snapshot"]["canonical_directory"], "/real/work");
    assert_eq!(session["bot_id"], setup.bot["id"]);
}

#[tokio::test]
async fn recent_session_after_reconnect() {
    let mut setup = BotFixture::paired().await;
    let first = setup.new_session().await;
    setup.reconnect().await;
    let (response, submit) = submit_bot_recent(
        &setup.server,
        &setup.client,
        &setup.cookie,
        &setup.csrf,
        &mut setup.daemon,
        setup.bot["id"].as_str().unwrap(),
        "req_reconnect_recent_01",
        None,
        "next",
    )
    .await;
    assert_eq!(submit["session_id"], first["id"]);
    assert_eq!(response["session"]["bot_snapshot"], first["bot_snapshot"]);
    assert_eq!(
        response["session"]["bot_snapshot"]["connection_generation"],
        1
    );
}

async fn rejection(pending: tokio::task::JoinHandle<reqwest::Response>, status: u16, error: &str) {
    let response = timeout(Duration::from_secs(3), pending)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":error, "state":"failed"})
    );
}

#[tokio::test]
async fn same_generation_changed_target_denied() {
    let mut setup = BotFixture::paired().await;
    let first = setup.new_session().await;
    setup.server.stop();
    setup.server = setup.fixture.start();
    assert_eq!(setup.reconnect().await, 1);
    for body in [
        json!({"request_id":"req_changed_new_0001","bot_id":setup.bot["id"],"choice":"new_session","text":"start"}),
        json!({"request_id":"req_changed_sid_0001","session_id":first["id"],"text":"next"}),
    ] {
        let pending = setup.submit(body);
        let probe = next_target(&mut setup.daemon).await;
        answer_probe(&mut setup.daemon, &probe, "/changed").await;
        rejection(pending, 502, "target_mismatch").await;
        setup.assert_counts(1);
    }
}

#[tokio::test]
async fn generation_changes_during_probe() {
    let mut setup = BotFixture::paired().await;
    let pending = setup.start_new();
    let _probe = next_target(&mut setup.daemon).await;
    assert_eq!(setup.reconnect().await, 2);
    rejection(pending, 409, "target_generation_mismatch").await;
    setup.assert_counts(0);
}

#[tokio::test]
async fn revoked_target_is_rejected() {
    let mut setup = BotFixture::paired().await;
    let pending = setup.start_new();
    let probe = next_target(&mut setup.daemon).await;
    let environment = probe["environment_id"].as_str().unwrap();
    let revoked = setup
        .client
        .post(
            setup
                .server
                .url(&format!("/api/environments/{environment}/revoke")),
        )
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    rejection(pending, 409, "environment_revoked").await;
    setup.assert_counts(0);
}

#[tokio::test]
async fn explicit_old_generation_denied() {
    let mut setup = BotFixture::paired().await;
    let session = setup.new_session().await;
    assert_eq!(setup.reconnect().await, 2);
    let new = setup.submit(json!({"request_id":"req_explicit_new_001","bot_id":setup.bot["id"],"choice":"new_session","connection_generation":2,"text":"start"}));
    rejection(new, 400, "invalid_request").await;
    for body in [
        json!({"bot_id":setup.bot["id"],"choice":"recent_session","connection_generation":1,"request_id":"req_explicit_old_001","text":"old"}),
        json!({"session_id":session["id"],"connection_generation":1,"request_id":"req_explicit_sid_001","text":"old"}),
    ] {
        rejection(setup.submit(body), 409, "target_generation_mismatch").await;
    }
    setup.assert_counts(1);
}

#[tokio::test]
async fn existing_request_not_redispatched() {
    let mut setup = BotFixture::paired().await;
    let first = setup.new_session().await;
    setup.reconnect().await;
    let response = timeout(Duration::from_secs(3), setup.start_new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(
        response.json::<Value>().await.unwrap()["session"]["bot_snapshot"],
        first["bot_snapshot"]
    );
    setup.assert_counts(1);
    assert!(
        timeout(Duration::from_millis(150), async {
            loop {
                let frame = receive(&mut setup.daemon).await;
                if matches!(
                    frame["type"].as_str(),
                    Some("target_request" | "chat_submit")
                ) {
                    break;
                }
            }
        })
        .await
        .is_err()
    );
}

#[tokio::test]
async fn paired_account_change_during_probe_prevents_commit() {
    let mut setup = BotFixture::paired().await;
    let pending = setup.start_new();
    let probe = next_target(&mut setup.daemon).await;
    Connection::open(&setup.fixture.db)
        .unwrap()
        .execute(
            "UPDATE environment_identities SET system_account = 'bob'",
            [],
        )
        .unwrap();
    answer_probe(&mut setup.daemon, &probe, "/real/work").await;
    rejection(pending, 409, "environment_unavailable").await;
    setup.assert_counts(0);
}

#[tokio::test]
async fn changed_snapshot_during_probe_prevents_continuation() {
    let mut setup = BotFixture::paired().await;
    let first = setup.new_session().await;
    let pending = setup.submit(
        json!({"request_id":"req_changed_snapshot_1","session_id":first["id"],"text":"next"}),
    );
    let probe = next_target(&mut setup.daemon).await;
    Connection::open(&setup.fixture.db)
        .unwrap()
        .execute(
            "UPDATE chat_sessions SET bot_snapshot = json_set(bot_snapshot, '$.version', 2)",
            [],
        )
        .unwrap();
    answer_probe(&mut setup.daemon, &probe, "/real/work").await;
    rejection(pending, 409, "bot_session_invalid").await;
    setup.assert_counts(1);
}

#[tokio::test]
async fn concurrent_bot_continuation_returns_uncertain_without_resending() {
    let mut setup = BotFixture::paired().await;
    let session = setup.new_session().await;
    assert_eq!(setup.reconnect().await, 2);
    let request_id = "req_parallel_bot_0001";
    let body = json!({"session_id":session["id"],"request_id":request_id,"text":"next"});
    let first = setup.submit(body.clone());
    let first_probe = next_target(&mut setup.daemon).await;
    let concurrent = setup.submit(body);
    let second_probe = next_target(&mut setup.daemon).await;

    answer_probe(&mut setup.daemon, &first_probe, "/real/work").await;
    assert_eq!(
        next_submit(&mut setup.daemon).await["request_id"],
        request_id
    );
    first.abort();
    let _ = first.await;
    timeout(Duration::from_secs(3), async {
        loop {
            let state: Value = setup
                .client
                .get(setup.server.url(&format!("/api/requests/{request_id}")))
                .header("Cookie", &setup.cookie)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if state["request"]["state"] == "uncertain" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("cancelled request did not become uncertain");

    answer_probe(&mut setup.daemon, &second_probe, "/real/work").await;
    let response = tokio::select! {
        response = concurrent => response.unwrap(),
        _ = next_submit(&mut setup.daemon) => panic!("concurrent Bot request dispatched twice"),
    };
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"request_uncertain","state":"uncertain"})
    );
}

#[tokio::test]
async fn bot_continuation_requires_valid_authorization_at_transaction_start() {
    let mut setup = BotFixture::paired().await;
    let session = setup.new_session().await;
    assert_eq!(setup.reconnect().await, 2);
    let issued = setup
        .client
        .post(setup.server.url("/api/tokens"))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"name":"bot submit","scopes":["write_sessions","bot"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(issued.status(), 201);
    let issued: Value = issued.json().await.unwrap();
    let request = setup
        .client
        .post(setup.server.url("/api/sessions"))
        .bearer_auth(issued["secret"].as_str().unwrap())
        .json(
            &json!({"session_id":session["id"],"request_id":"req_bot_expiry_0001","text":"next"}),
        );
    let pending = tokio::spawn(async move { request.send().await.unwrap() });
    let probe = next_target(&mut setup.daemon).await;

    // Hold the writer across the expiry boundary, below SQLite's busy timeout.
    let mut db = Connection::open(&setup.fixture.db).unwrap();
    let writer = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let token_id = issued["token"]["id"].as_str().unwrap();
    assert_eq!(
        writer
            .execute(
                "UPDATE external_tokens SET expires_at = unixepoch() + 2 WHERE id = ?1",
                [token_id]
            )
            .unwrap(),
        1
    );
    answer_probe(&mut setup.daemon, &probe, "/real/work").await;
    timeout(Duration::from_secs(3), async {
        while writer
            .query_row(
                "SELECT expires_at > unixepoch() FROM external_tokens WHERE id = ?1",
                [token_id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    writer.commit().unwrap();

    let response = tokio::select! {
        response = pending => response.unwrap(),
        _ = next_submit(&mut setup.daemon) => panic!("expired Bot request dispatched"),
    };
    assert_eq!(response.status(), 401);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        "unauthenticated"
    );
    setup.assert_counts(1);
}

#[tokio::test]
async fn bot_prompt_from_snapshot() {
    let mut setup = BotFixture::paired().await;
    let mut session_id = Value::Null;
    for (index, expected) in ["stable prompt", "stable prompt", "stable prompt", "edited"]
        .iter()
        .enumerate()
    {
        let mut body = json!({"bot_id":setup.bot["id"],"choice":"new_session","request_id":format!("req_bot_prompt_{index:03}"),"text":"hello"});
        if index == 1 {
            Connection::open(&setup.fixture.db)
                .unwrap()
                .execute("UPDATE bots SET version = 2, prompt = 'edited'", [])
                .unwrap();
            body["choice"] = json!("recent_session");
        } else if index == 2 {
            body = json!({"session_id":session_id,"request_id":body["request_id"],"text":"hello"});
        }
        let pending = setup.submit(body);
        let probe = next_target(&mut setup.daemon).await;
        answer_probe(&mut setup.daemon, &probe, "/real/work").await;
        let frame = next_submit(&mut setup.daemon).await;
        assert_eq!(frame["bot_prompt"], *expected);
        assert_eq!(frame["text"], "hello");
        session_id = frame["session_id"].clone();
        send(&mut setup.daemon,json!({"type":"chat_ack","request_id":frame["request_id"],"environment_id":frame["environment_id"],"session_id":frame["session_id"],"ok":true})).await;
        let response = pending.await.unwrap();
        assert_eq!(response.status(), 202);
        let accepted: Value = response.json().await.unwrap();
        assert_eq!(accepted["request"]["text"], "hello");
        assert!(accepted["request"].get("bot_prompt").is_none());
    }
}

#[tokio::test]
async fn legacy_daemon_refuses_prompt() {
    let mut setup = BotFixture::paired().await;
    setup.daemon = connect_with_prompt(
        &setup.server,
        &setup.fixture.ca.ca_der,
        &setup.credential,
        false,
    )
    .await;
    assert_eq!(receive(&mut setup.daemon).await["connection_generation"], 2);
    tokio::select! {
        () = rejection(setup.start_new(), 422, "capability_unsupported") => {}
        _ = next_target(&mut setup.daemon) => panic!("known legacy daemon probed"),
    }
    setup.assert_counts(0);
}

#[tokio::test]
async fn revoked_bot_scope_omits_prompt() {
    let mut setup = BotFixture::paired().await;
    let session = setup.new_session().await;
    let issued: Value = setup
        .client
        .post(setup.server.url("/api/tokens"))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"name":"temporary","scopes":["write_sessions","read_targets","bot"]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = issued["secret"].as_str().unwrap();
    let request = setup
        .client
        .post(setup.server.url("/api/sessions"))
        .bearer_auth(token)
        .json(
            &json!({"request_id":"req_bot_scope_0001","session_id":session["id"],"text":"hello"}),
        );
    let pending = tokio::spawn(async move { request.send().await.unwrap() });
    let probe = next_target(&mut setup.daemon).await;
    Connection::open(&setup.fixture.db)
        .unwrap()
        .execute(
            r#"UPDATE accounts SET capabilities = '["read_targets","write_sessions"]'"#,
            [],
        )
        .unwrap();
    answer_probe(&mut setup.daemon, &probe, "/real/work").await;
    assert_eq!(pending.await.unwrap().status(), 403);
    setup.assert_counts(1);
    let id = session["id"].as_str().unwrap();
    for path in [
        "/api/sessions",
        &format!("/api/sessions/{id}"),
        "/api/requests/req_reconnect_new_0001",
    ] {
        let body = setup
            .client
            .get(setup.server.url(path))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            !body.contains("stable prompt")
                && !body.contains("bot_snapshot")
                && !body.contains("bot_prompt")
        );
    }
    assert!(!setup.server.logs().contains("stable prompt"));
    let store = clowder_server::db::Store::open_initialized(&setup.fixture.db).unwrap();
    let saved = store.find_chat_session_for_account(id, 1).unwrap().unwrap();
    let bot = store
        .find_bot_for_account(saved.bot_id.as_ref().unwrap(), 1)
        .unwrap()
        .unwrap();
    assert!(!format!("{saved:?} {bot:?}").contains("stable prompt"));
}

#[tokio::test]
async fn empty_prompt_wire_unchanged() {
    let mut setup = BotFixture::paired().await;
    Connection::open(&setup.fixture.db)
        .unwrap()
        .execute("UPDATE bots SET prompt = ''", [])
        .unwrap();
    setup.daemon = connect_with_prompt(
        &setup.server,
        &setup.fixture.ca.ca_der,
        &setup.credential,
        false,
    )
    .await;
    assert_eq!(receive(&mut setup.daemon).await["connection_generation"], 2);
    let (result, frame) = submit_bot_new(
        &setup.server,
        &setup.client,
        &setup.cookie,
        &setup.csrf,
        &mut setup.daemon,
        setup.bot["id"].as_str().unwrap(),
        "req_bot_empty_00001",
        "hello",
    )
    .await;
    assert_eq!(result["request"]["state"], "accepted");
    assert!(frame.get("bot_prompt").is_none());
    let mut submit: clowder_protocol::ChatSubmit = serde_json::from_value(frame.clone()).unwrap();
    assert_eq!(submit.bot_prompt, None);
    submit.bot_prompt = Some(String::new());
    assert_eq!(serde_json::to_value(&submit).unwrap(), frame);
    submit.bot_prompt = Some("private prompt".into());
    assert!(!format!("{submit:?}").contains("private prompt"));
    for invalid in [Value::Null, json!(false), json!(["text"])] {
        let mut malformed = frame.clone();
        malformed["bot_prompt"] = invalid;
        assert!(serde_json::from_value::<clowder_protocol::ChatSubmit>(malformed).is_err());
    }
}

#[tokio::test]
async fn prompt_checked_when_instances_empty() {
    let mut setup = BotFixture::paired().await;
    let env = setup.bot["environment_id"].as_str().unwrap();
    for supported in [true, false] {
        let check = setup.client.post(setup.server.url(&format!("/api/environments/{env}/target/check")))
            .header("Cookie",&setup.cookie).header("X-CSRF-Token",&setup.csrf).header("Origin",setup.server.origin())
            .json(&json!({"instance_id":"opencode-work","directory":"/work","connection_generation":1}));
        let pending = tokio::spawn(async move { check.send().await.unwrap() });
        let probe = next_target(&mut setup.daemon).await;
        let mut reply = probe_response(&probe, "/real/work");
        reply["instances"] = json!([]);
        reply["supports_bot_prompt"] = json!(supported);
        send(&mut setup.daemon, reply).await;
        let body: Value = pending
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["supports_bot_prompt"], supported);
    }
    for supported in [None, Some(json!(false)), Some(json!("true"))] {
        let pending = setup.start_new();
        let probe = next_target(&mut setup.daemon).await;
        let mut reply = probe_response(&probe, "/real/work");
        reply["instances"] = json!([]);
        if let Some(value) = supported {
            reply["supports_bot_prompt"] = value;
        } else {
            reply.as_object_mut().unwrap().remove("supports_bot_prompt");
        }
        send(&mut setup.daemon, reply).await;
        tokio::select! {
            () = rejection(pending,422,"capability_unsupported") => {}
            _ = next_submit(&mut setup.daemon) => panic!("unsupported submit sent"),
        }
        setup.assert_counts(0);
    }
}

#[tokio::test]
async fn uncertain_retry_without_capability() {
    let mut setup = BotFixture::paired().await;
    setup.new_session().await;
    let db = Connection::open(&setup.fixture.db).unwrap();
    for status in ["uncertain", "submitting"] {
        db.execute(
            "UPDATE chat_requests SET state=?1,attempt_id='prior_attempt'",
            [status],
        )
        .unwrap();
        let pending = setup.start_new();
        let probe = tokio::select! {
            probe = next_target(&mut setup.daemon) => probe,
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("missing retry probe"),
        };
        let mut reply = probe_response(&probe, "/real/work");
        reply["supports_bot_prompt"] = json!(false);
        send(&mut setup.daemon, reply).await;
        let response = tokio::select! {
            result = pending => result.unwrap(),
            _ = next_submit(&mut setup.daemon) => panic!("unsupported retry sent"),
        };
        assert_eq!(response.status(), 422);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"capability_unsupported","state":"uncertain"})
        );
        let row: (String, String) = db
            .query_row("SELECT state,attempt_id FROM chat_requests", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(row, ("uncertain".into(), "prior_attempt".into()));
    }
}

#[tokio::test]
async fn malformed_bot_prompt_is_never_executed() {
    let mut setup = BotFixture::paired().await;
    let forged = setup.submit(json!({"bot_id":setup.bot["id"],"choice":"new_session","text":"user","bot_prompt":"caller","request_id":"req_bad_prompt_001"})).await.unwrap();
    assert_eq!(forged.status(), 400);
    assert_eq!(
        forged.json::<Value>().await.unwrap(),
        json!({"error":"invalid_request"})
    );
    let db = Connection::open(&setup.fixture.db).unwrap();
    for prompt in ["x\0y".to_string(), "责".repeat(1366)] {
        db.execute("UPDATE bots SET prompt=?1", [prompt]).unwrap();
        rejection(setup.start_new(), 400, "invalid_request").await;
        setup.assert_counts(0);
    }
    db.execute("UPDATE bots SET prompt='valid'", []).unwrap();
    let session = setup.new_session().await;
    db.execute(
        "UPDATE chat_sessions SET bot_snapshot=json_remove(bot_snapshot, '$.prompt')",
        [],
    )
    .unwrap();
    let body = json!({"session_id":session["id"],"request_id":"req_bad_snap_0001","text":"hello"});
    rejection(setup.submit(body), 409, "bot_session_invalid").await;
    db.execute("UPDATE chat_requests SET state='uncertain'", [])
        .unwrap();
    let retry = setup.start_new().await.unwrap();
    assert_eq!(retry.status(), 409);
    assert_eq!(
        retry.json::<Value>().await.unwrap(),
        json!({"error":"bot_session_invalid","state":"uncertain"})
    );
    setup.assert_counts(1);
}

#[tokio::test]
async fn bot_retry_cannot_send_prompt_to_changed_request_target() {
    let mut setup = BotFixture::paired().await;
    setup.new_session().await;
    let db = Connection::open(&setup.fixture.db).unwrap();
    db.execute(
        "UPDATE chat_requests SET state='uncertain',attempt_id='original'",
        [],
    )
    .unwrap();
    let retry = setup.start_new();
    let probe = next_target(&mut setup.daemon).await;
    db.execute(
        "UPDATE chat_requests SET canonical_directory='/different'",
        [],
    )
    .unwrap();
    answer_probe(&mut setup.daemon, &probe, "/real/work").await;
    let response = tokio::select! {
        response = retry => response.unwrap(),
        _ = next_submit(&mut setup.daemon) => panic!("retry escaped checked directory"),
    };
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"bot_session_invalid","state":"uncertain"})
    );
    let unchanged: bool = db
        .query_row(
            "SELECT state='uncertain' AND attempt_id='original' FROM chat_requests",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(unchanged);
}

impl BotFixture {
    async fn finish_attempt(&mut self, ok: bool) -> Value {
        let pending = self.start_new();
        self.finish_submission(pending, ok).await
    }

    async fn finish_submission(
        &mut self,
        pending: tokio::task::JoinHandle<reqwest::Response>,
        ok: bool,
    ) -> Value {
        let probe = next_target(&mut self.daemon).await;
        answer_probe(&mut self.daemon, &probe, "/real/work").await;
        let submit = next_submit(&mut self.daemon).await;
        send(
            &mut self.daemon,
            json!({
                "type":"chat_ack", "request_id":submit["request_id"],
                "session_id":submit["session_id"], "environment_id":submit["environment_id"],
                "ok":ok, "error":(!ok).then_some("request_unverified")
            }),
        )
        .await;
        let response = pending.await.unwrap();
        assert_eq!(response.status(), if ok { 202 } else { 503 });
        response.json().await.unwrap()
    }

    fn attempt(&self) -> (String, String) {
        Connection::open(&self.fixture.db)
            .unwrap()
            .query_row("SELECT state, attempt_id FROM chat_requests", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap()
    }
}

#[tokio::test]
async fn slow_bot_retry_cannot_claim_a_new_uncertain_attempt() {
    let mut setup = BotFixture::paired().await;
    assert_eq!(setup.finish_attempt(false).await["state"], "uncertain");
    let first = setup.attempt();
    let slow = setup.start_new();
    let probe = next_target(&mut setup.daemon).await;
    assert_eq!(setup.finish_attempt(false).await["state"], "uncertain");
    let newer = setup.attempt();
    assert_ne!(first.1, newer.1);
    answer_probe(&mut setup.daemon, &probe, "/real/work").await;
    let response = tokio::select! {
        result = slow => result.unwrap(),
        _ = next_submit(&mut setup.daemon) => panic!("duplicate dispatch of a newer uncertain attempt"),
    };
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":"request_uncertain","state":"uncertain"})
    );
    assert_eq!(setup.attempt(), newer);
}

#[tokio::test]
async fn bot_retry_must_preserve_text_and_canonical_references() {
    let mut setup = BotFixture::paired().await;
    setup.finish_attempt(false).await;
    let initial = setup.attempt();
    let db = Connection::open(&setup.fixture.db).unwrap();
    let session_id: String = db
        .query_row("SELECT id FROM chat_sessions", [], |row| row.get(0))
        .unwrap();
    let reference = clowder_protocol::ChatReference {
        kind: clowder_protocol::ReferenceKind::File,
        path: "notes".into(),
        digest: "0".repeat(64),
        diff_scope: None,
        baseline: None,
        binding: clowder_protocol::FileSessionBinding {
            account: "alice".into(),
            session_id,
            environment_id: setup.bot["environment_id"].as_str().unwrap().into(),
            instance_id: "opencode-work".into(),
            system_account: "alice".into(),
            connection_generation: 1,
            root: "/real/work".into(),
        },
    };
    let (_, refs) = clowder_protocol::canonical_chat_references(&[reference]).unwrap();
    for (text, references) in [("different", "[]"), ("start", refs.as_str())] {
        db.execute(
            "UPDATE chat_requests SET text='start',references_json='[]'",
            [],
        )
        .unwrap();
        let retry = setup.start_new();
        let probe = next_target(&mut setup.daemon).await;
        db.execute(
            "UPDATE chat_requests SET text=?1,references_json=?2",
            [text, references],
        )
        .unwrap();
        answer_probe(&mut setup.daemon, &probe, "/real/work").await;
        let response = tokio::select! {
            result = retry => result.unwrap(),
            _ = next_submit(&mut setup.daemon) => panic!("changed Bot request dispatched"),
        };
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"request_conflict","state":"uncertain"})
        );
        assert_eq!(setup.attempt(), initial);
    }
}

#[tokio::test]
async fn bot_retry_failed_probe_returns_concurrently_accepted_request() {
    let mut setup = BotFixture::paired().await;
    setup.finish_attempt(false).await;
    let slow = setup.start_new();
    let probe = next_target(&mut setup.daemon).await;
    let accepted = setup.finish_attempt(true).await;
    let latest = setup.attempt();
    let mut reply = probe_response(&probe, "/real/work");
    reply["supports_bot_prompt"] = json!(false);
    send(&mut setup.daemon, reply).await;
    let result = slow.await.unwrap();
    assert_eq!(result.status(), 202);
    assert_eq!(result.json::<Value>().await.unwrap(), accepted);
    assert_eq!(setup.attempt(), latest);
}

#[tokio::test]
async fn bot_retry_failed_probe_rechecks_scope_before_returning_accepted_request() {
    let mut setup = BotFixture::paired().await;
    setup.finish_attempt(false).await;
    assert_failed_bot_probe_rechecks_scope(&mut setup).await;
}

#[tokio::test]
async fn new_bot_duplicate_rechecks_scope_before_returning_accepted_request() {
    let mut setup = BotFixture::paired().await;
    assert_failed_bot_probe_rechecks_scope(&mut setup).await;
}

async fn assert_failed_bot_probe_rechecks_scope(setup: &mut BotFixture) {
    let issued: Value = setup
        .client
        .post(setup.server.url("/api/tokens"))
        .header("Cookie", &setup.cookie)
        .header("X-CSRF-Token", &setup.csrf)
        .header("Origin", setup.server.origin())
        .json(&json!({"name":"temporary","scopes":["write_sessions","bot"]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let request = setup.client.post(setup.server.url("/api/sessions"))
        .bearer_auth(issued["secret"].as_str().unwrap())
        .json(&json!({"request_id":"req_reconnect_new_0001","bot_id":setup.bot["id"],"choice":"new_session","text":"start"}));
    let slow = tokio::spawn(async move { request.send().await.unwrap() });
    let probe = next_target(&mut setup.daemon).await;
    setup.finish_attempt(true).await;
    Connection::open(&setup.fixture.db)
        .unwrap()
        .execute(
            r#"UPDATE accounts SET capabilities='["write_sessions"]'"#,
            [],
        )
        .unwrap();
    let mut reply = probe_response(&probe, "/real/work");
    reply["supports_bot_prompt"] = json!(false);
    send(&mut setup.daemon, reply).await;
    let result = slow.await.unwrap();
    assert_eq!(result.status(), 403);
    assert_eq!(
        result.json::<Value>().await.unwrap(),
        json!({"error":"forbidden"})
    );
}

#[tokio::test]
async fn new_bot_duplicate_prefers_accepted_over_rejected_probe() {
    let mut setup = BotFixture::paired().await;
    let slow = setup.start_new();
    let probe = next_target(&mut setup.daemon).await;
    let accepted = setup.finish_attempt(true).await;
    let mut reply = probe_response(&probe, "/real/work");
    reply["supports_bot_prompt"] = json!(false);
    send(&mut setup.daemon, reply).await;
    let response = tokio::select! {
        response = slow => response.unwrap(),
        _ = next_submit(&mut setup.daemon) => panic!("duplicate Bot submission"),
    };
    assert_eq!(response.status(), 202);
    assert_eq!(response.json::<Value>().await.unwrap(), accepted);
    setup.assert_counts(1);
}

#[tokio::test]
async fn new_bot_duplicate_prefers_accepted_over_changed_bot_version() {
    let mut setup = BotFixture::paired().await;
    let slow = setup.start_new();
    let probe = next_target(&mut setup.daemon).await;
    let accepted = setup.finish_attempt(true).await;
    Connection::open(&setup.fixture.db)
        .unwrap()
        .execute("UPDATE bots SET prompt='edited', version=version+1", [])
        .unwrap();
    answer_probe(&mut setup.daemon, &probe, "/real/work").await;
    let response = tokio::select! {
        response = slow => response.unwrap(),
        _ = next_submit(&mut setup.daemon) => panic!("duplicate Bot submission"),
    };
    assert_eq!(response.status(), 202);
    assert_eq!(response.json::<Value>().await.unwrap(), accepted);
    setup.assert_counts(1);
}

#[tokio::test]
async fn new_bot_duplicate_rechecks_key_and_fingerprint_on_capacity_rejection() {
    let mut setup = BotFixture::paired().await;
    let body = json!({"bot_id":setup.bot["id"],"choice":"new_session","text":"first","request_id":"req_fast_submit_0001"});
    let key = Some("concurrent-submit");
    let mut duplicate = body.clone();
    duplicate["request_id"] = json!("req_slow_submit_0001");
    let slow = setup.submit_with_key(duplicate.clone(), key);
    let first_probe = next_target(&mut setup.daemon).await;
    duplicate["text"] = json!("different");
    let conflicting_key = setup.submit_with_key(duplicate, key);
    let second_probe = next_target(&mut setup.daemon).await;
    let mut changed = body.clone();
    changed["text"] = json!("different");
    let conflicting_request = setup.submit(changed);
    let third_probe = next_target(&mut setup.daemon).await;
    let fast = setup.submit_with_key(body, key);
    let accepted = setup.finish_submission(fast, true).await;
    for probe in [first_probe, second_probe, third_probe] {
        let mut reply = probe_response(&probe, "/real/work");
        reply["ok"] = json!(false);
        reply["error"] = json!("concurrency_limit_exceeded");
        send(&mut setup.daemon, reply).await;
    }
    tokio::select! {
        () = async {
            let result = slow.await.unwrap();
            assert_eq!(result.status(), 202);
            assert_eq!(result.json::<Value>().await.unwrap(), accepted);
            rejection(conflicting_key, 409, "idempotency_conflict").await;
            rejection(conflicting_request, 409, "request_conflict").await;
        } => {}
        _ = next_submit(&mut setup.daemon) => panic!("duplicate Bot submission"),
    }
    setup.assert_counts(1);
}

#[tokio::test]
async fn bot_continuation_duplicate_keeps_accepted_after_generation_changes() {
    let mut setup = BotFixture::paired().await;
    let session = setup.new_session().await;
    let body =
        json!({"session_id":session["id"], "request_id":"req_accepted_dup_001","text":"next"});
    let slow = setup.submit(body.clone());
    let _probe = next_target(&mut setup.daemon).await;
    let fast = setup.submit(body);
    let accepted = setup.finish_submission(fast, true).await;
    assert_eq!(setup.reconnect().await, 2);
    let response = tokio::select! {
        response = slow => response.unwrap(),
        _ = next_submit(&mut setup.daemon) => panic!("duplicate Bot continuation"),
    };
    assert_eq!(response.status(), 202);
    assert_eq!(response.json::<Value>().await.unwrap(), accepted);
}

#[tokio::test]
async fn retry_without_prompt_cannot_drop_memory_on_legacy_daemon() {
    let mut setup = BotFixture::paired().await;
    setup.new_session().await;
    let db = Connection::open(&setup.fixture.db).unwrap();
    // Simulate a restored memory session on a connection without bot_memory.
    let memory = json!({"scope":"a".repeat(64),"proof":"b".repeat(64),"mode":"off"});
    db.execute(
        "UPDATE chat_sessions SET bot_snapshot=json_set(bot_snapshot,'$.prompt','','$.memory',json(?1))",
        [memory.to_string()],
    ).unwrap();
    db.execute("UPDATE chat_requests SET state='uncertain'", [])
        .unwrap();
    let pending = setup.start_new();
    tokio::select! {
        result=pending => {
            let response=result.unwrap();
            assert_eq!(response.status(),422);
            assert_eq!(response.json::<Value>().await.unwrap(),json!({"error":"capability_unsupported","state":"uncertain"}));
        },
        _=next_submit(&mut setup.daemon)=>panic!("retry sent to incompatible Daemon"),
    }
}
