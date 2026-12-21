mod common;

use common::*;
use futures_util::SinkExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

async fn browser_post(
    server: &TestServer,
    client: &reqwest::Client,
    path: &str,
    cookie: &str,
    csrf: &str,
    origin: &str,
    body: Value,
) -> reqwest::Response {
    client
        .post(server.url(path))
        .header("Cookie", cookie)
        .header("X-CSRF-Token", csrf)
        .header("Origin", origin)
        .json(&body)
        .send()
        .await
        .unwrap()
}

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
    let config = rustls_client_config(ca_der);
    let connector = tokio_tungstenite::Connector::Rustls(config);
    let (stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await
            .unwrap();
    stream
}

async fn try_daemon_ws_connect(
    server: &TestServer,
    ca_der: &rustls::pki_types::CertificateDer<'static>,
    credential: &str,
) -> Result<WsStream, tokio_tungstenite::tungstenite::Error> {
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
    let config = rustls_client_config(ca_der);
    let connector = tokio_tungstenite::Connector::Rustls(config);
    let (stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await?;
    Ok(stream)
}

async fn next_target_request(ws: &mut WsStream) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), ws_receive_json(ws))
            .await
            .expect("target request timeout");
        if value["type"] == json!("target_request") {
            return value;
        }
    }
}

async fn send_frame(ws: &mut WsStream, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn send_instances_response(ws: &mut WsStream, request: &Value, instances: Value) {
    send_frame(
        ws,
        json!({
            "type": "target_response",
            "request_id": request["request_id"],
            "environment_id": request["environment_id"],
            "action": "list_instances",
            "ok": true,
            "instances": instances,
        }),
    )
    .await;
}

fn spawn_get_instances(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    env_id: &str,
) -> tokio::task::JoinHandle<reqwest::Response> {
    let url = server.url(&format!("/api/environments/{env_id}/instances"));
    let client = client.clone();
    let cookie = cookie.to_owned();
    tokio::spawn(async move {
        client
            .get(url)
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap()
    })
}

fn spawn_check(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    env_id: &str,
    body: Value,
) -> tokio::task::JoinHandle<reqwest::Response> {
    let url = server.url(&format!("/api/environments/{env_id}/target/check"));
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

fn instance(id: &str, account: &str) -> Value {
    json!({
        "id": id,
        "tool": "opencode",
        "tool_label": "OpenCode",
        "system_account": account,
        "status": "available",
    })
}

#[tokio::test]
async fn target_endpoints_require_login_active_online_environment_and_csrf() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let invalid_name = client
        .post(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&json!({"name":" ","environment_id":"missing","instance_id":"opencode-work","directory":"/work","connection_generation":1,"model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_name.status(), 422);
    assert_eq!(
        invalid_name.json::<Value>().await.unwrap()["error"],
        "invalid_name"
    );
    let unknown_field = client
        .post(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&json!({"name":"unknown","environment_id":"missing","instance_id":"opencode-work","directory":"/work","connection_generation":1,"model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"},"extra":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_field.status(), 400);
    let unknown_environment = client
        .post(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&json!({"name":"unknown-env","environment_id":"missing","instance_id":"opencode-work","directory":"/work","connection_generation":1,"model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_environment.status(), 404);
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;

    // Unauthenticated browser request is rejected before touching any daemon.
    let anonymous = client
        .get(server.url(&format!("/api/environments/{env_id}/instances")))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);

    // Paired but offline environment cannot be queried.
    let offline = client
        .get(server.url(&format!("/api/environments/{env_id}/instances")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(offline.status(), 409);
    let offline: Value = offline.json().await.unwrap();
    assert_eq!(offline["error"], json!("environment_offline"));

    let mut daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    let ready = ws_receive_json(&mut daemon).await;
    assert_eq!(ready["type"], json!("daemon_ready"));
    let generation = environment_generation(&server, &client, &cookie, &env_id).await;

    let response_future = spawn_get_instances(&server, &client, &cookie, &env_id);
    let request = next_target_request(&mut daemon).await;
    assert_eq!(request["environment_id"], json!(env_id));
    assert_eq!(request["action"], json!("list_instances"));
    assert!(
        request["request_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert!(request["instance_id"].is_null());
    assert!(request["directory"].is_null());
    assert_eq!(request["expected_system_account"], json!("alice"));
    send_instances_response(
        &mut daemon,
        &request,
        json!([instance("opencode-work", "alice")]),
    )
    .await;
    let response = response_future.await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["environment"]["id"], json!(env_id));
    assert_eq!(body["environment"]["device_name"], json!("laptop"));
    assert_eq!(body["environment"]["system_account"], json!("alice"));
    assert_eq!(body["instances"][0]["id"], json!("opencode-work"));
    assert_eq!(body["instances"][0]["tool"], json!("opencode"));
    assert_eq!(body["instances"][0]["system_account"], json!("alice"));

    // Directory check requires same-origin CSRF on top of the login session.
    let no_csrf = client
        .post(server.url(&format!("/api/environments/{env_id}/target/check")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .json(&json!({"instance_id": "opencode-work", "directory": "/work", "connection_generation": generation}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), 403);
    let wrong_origin = client
        .post(server.url(&format!("/api/environments/{env_id}/target/check")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", "https://evil.example")
        .json(&json!({"instance_id": "opencode-work", "directory": "/work", "connection_generation": generation}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_origin.status(), 403);
    let malformed = browser_post(
        &server,
        &client,
        &format!("/api/environments/{env_id}/target/check"),
        &cookie,
        &csrf,
        &server.origin(),
        json!({"instance_id": "", "directory": "/work\n", "connection_generation": generation}),
    )
    .await;
    assert_eq!(malformed.status(), 400);

    let check_future = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_id,
        json!({"instance_id": "opencode-work", "directory": "/work", "connection_generation": generation}),
    );
    let request = next_target_request(&mut daemon).await;
    assert_eq!(request["environment_id"], json!(env_id));
    assert_eq!(request["action"], json!("check_directory"));
    assert_eq!(request["instance_id"], json!("opencode-work"));
    assert_eq!(request["directory"], json!("/work"));
    assert_eq!(request["expected_system_account"], json!("alice"));
    send_frame(
        &mut daemon,
        json!({
            "type": "target_response",
            "request_id": request["request_id"],
            "environment_id": request["environment_id"],
            "action": "check_directory",
            "ok": true,
            "instance_id": "opencode-work",
            "directory": "/work",
            "canonical_directory": "/real/work",
            "models": [{
                "provider_id": "litellm",
                "id": "glm--glm-5.4",
                "name": "GLM 5.4",
                "variants": ["low", "high"],
                "tools": true,
            }],
        }),
    )
    .await;
    let response = check_future.await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["target"]["environment_id"], json!(env_id));
    assert_eq!(body["target"]["instance_id"], json!("opencode-work"));
    assert_eq!(body["target"]["directory"], json!("/work"));
    assert_eq!(body["target"]["canonical_directory"], json!("/real/work"));
    assert_eq!(body["target"]["connection_generation"], json!(generation));
    assert_eq!(body["models"][0]["variants"], json!(["low", "high"]));

    // Revoked environment is denied even if another request would have been attempted.
    let revoked = client
        .post(server.url(&format!("/api/environments/{env_id}/revoke")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    let after_revoke = client
        .get(server.url(&format!("/api/environments/{env_id}/instances")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), 409);
    let after_revoke: Value = after_revoke.json().await.unwrap();
    assert_eq!(after_revoke["error"], json!("environment_revoked"));
}

#[tokio::test]
async fn bot_create_revalidates_target_and_only_persists_success() {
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
    let body = json!({"name":"ops","environment_id":env_id,"instance_id":"opencode-work","directory":"/work","connection_generation":generation,"model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"}});
    let request_client = client.clone();
    let url = server.url("/api/bots");
    let cookie_copy = cookie.clone();
    let csrf_copy = csrf.clone();
    let origin = server.origin();
    let body_copy = body.clone();
    let pending = tokio::spawn(async move {
        request_client
            .post(url)
            .header("Cookie", cookie_copy)
            .header("X-CSRF-Token", csrf_copy)
            .header("Origin", origin)
            .json(&body_copy)
            .send()
            .await
            .unwrap()
    });
    let request = next_target_request(&mut daemon).await;
    send_frame(&mut daemon, json!({"type":"target_response","request_id":request["request_id"],"environment_id":env_id,"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["low"],"tools":true}],"interactions":[],"supports_interrupt":false})).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 201);
    let created: Value = response.json().await.unwrap();
    let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["bot"]["prompt"], json!(""));
    assert_eq!(created["bot"]["status"], json!("enabled"));
    assert_eq!(created["bot"]["version"], json!(1));
    assert_eq!(created["bot"]["deleted_at"], Value::Null);
    assert_eq!(created["bot"]["canonical_directory"], json!("/real/work"));
    let detail = client
        .get(server.url(&format!("/api/bots/{bot_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), 200);
    assert_eq!(detail.json::<Value>().await.unwrap()["bot"]["id"], bot_id);
    let duplicate = client
        .post(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), 409);
    assert_eq!(
        duplicate.json::<Value>().await.unwrap()["error"],
        "name_taken"
    );
    let listed = client
        .get(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    assert_eq!(
        listed.json::<Value>().await.unwrap()["bots"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let default_body = json!({"name":"default-variant","environment_id":env_id,"instance_id":"opencode-work","directory":"/work","connection_generation":generation,"model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"}});
    let default_client = client.clone();
    let default_url = server.url("/api/bots");
    let default_cookie = cookie.clone();
    let default_csrf = csrf.clone();
    let default_origin = server.origin();
    let default_pending = tokio::spawn(async move {
        default_client
            .post(default_url)
            .header("Cookie", default_cookie)
            .header("X-CSRF-Token", default_csrf)
            .header("Origin", default_origin)
            .json(&default_body)
            .send()
            .await
            .unwrap()
    });
    let request = next_target_request(&mut daemon).await;
    send_frame(&mut daemon, json!({"type":"target_response","request_id":request["request_id"],"environment_id":env_id,"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":[],"tools":true}]})).await;
    assert_eq!(default_pending.await.unwrap().status(), 201);

    let invalid_variant = json!({"name":"invalid-variant","environment_id":env_id,"instance_id":"opencode-work","directory":"/work","connection_generation":generation,"model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"}});
    let invalid_client = client.clone();
    let invalid_url = server.url("/api/bots");
    let invalid_cookie = cookie.clone();
    let invalid_csrf = csrf.clone();
    let invalid_origin = server.origin();
    let invalid_pending = tokio::spawn(async move {
        invalid_client
            .post(invalid_url)
            .header("Cookie", invalid_cookie)
            .header("X-CSRF-Token", invalid_csrf)
            .header("Origin", invalid_origin)
            .json(&invalid_variant)
            .send()
            .await
            .unwrap()
    });
    let request = next_target_request(&mut daemon).await;
    send_frame(&mut daemon, json!({"type":"target_response","request_id":request["request_id"],"environment_id":env_id,"action":"check_directory","ok":true,"instance_id":"opencode-work","directory":"/work","canonical_directory":"/real/work","models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":[],"tools":true}]})).await;
    let invalid_response = invalid_pending.await.unwrap();
    assert_eq!(invalid_response.status(), 422);
    assert_eq!(
        invalid_response.json::<Value>().await.unwrap()["error"],
        "model_unavailable"
    );

    let bad = client.post(server.url("/api/bots")).header("Cookie", &cookie).header("X-CSRF-Token", &csrf).header("Origin", server.origin()).json(&json!({"name":"bad","environment_id":env_id,"instance_id":"opencode-work","directory":"/work","connection_generation":generation,"model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"low"}})).send();
    let bad = tokio::spawn(async move { bad.await.unwrap() });
    let request = next_target_request(&mut daemon).await;
    send_frame(&mut daemon, json!({"type":"target_response","request_id":request["request_id"],"environment_id":env_id,"action":"check_directory","ok":false,"instance_id":"opencode-work","directory":"/work","error":"invalid_directory"})).await;
    assert_eq!(bad.await.unwrap().status(), 422);
    let listed = client
        .get(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        listed.json::<Value>().await.unwrap()["bots"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let revoked = client
        .post(server.url(&format!("/api/environments/{env_id}/revoke")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    let rejected_after_revoke = client
        .post(server.url("/api/bots"))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .json(&json!({"name":"revoked-env","environment_id":env_id,"instance_id":"opencode-work","directory":"/work","connection_generation":generation,"model":{"provider_id":"litellm","id":"glm--glm-5.4","variant":"default"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected_after_revoke.status(), 409);
    assert_eq!(
        rejected_after_revoke.json::<Value>().await.unwrap()["error"],
        "environment_revoked"
    );
}

#[tokio::test]
async fn two_same_label_accounts_route_to_their_own_daemon_and_reject_mismatched_bindings() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    // Same device label and same system account label: only the stable id separates them.
    let (env_a, credential_a) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let (env_b, credential_b) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    assert_ne!(env_a, env_b);
    let mut daemon_a = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential_a).await;
    let mut daemon_b = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential_b).await;
    assert_eq!(
        ws_receive_json(&mut daemon_a).await["type"],
        json!("daemon_ready")
    );
    assert_eq!(
        ws_receive_json(&mut daemon_b).await["type"],
        json!("daemon_ready")
    );
    let generation_a = environment_generation(&server, &client, &cookie, &env_a).await;
    let generation_b = environment_generation(&server, &client, &cookie, &env_b).await;

    let response_future = spawn_get_instances(&server, &client, &cookie, &env_a);
    let request = next_target_request(&mut daemon_a).await;
    assert_eq!(request["environment_id"], json!(env_a));
    send_instances_response(
        &mut daemon_a,
        &request,
        json!([instance("work-a", "alice")]),
    )
    .await;
    let response = response_future.await.unwrap();
    assert_eq!(response.status(), 200);
    let instances_a: Value = response.json().await.unwrap();
    assert_eq!(instances_a["environment"]["id"], json!(env_a));
    assert_eq!(instances_a["instances"][0]["id"], json!("work-a"));

    // Daemon B must not have received environment A's request; it only sees its own.
    assert!(
        timeout(
            Duration::from_millis(150),
            next_target_request(&mut daemon_b)
        )
        .await
        .is_err(),
        "daemon B received a request intended for environment A"
    );
    let future = spawn_get_instances(&server, &client, &cookie, &env_b);
    let request = next_target_request(&mut daemon_b).await;
    assert_eq!(request["environment_id"], json!(env_b));
    send_instances_response(
        &mut daemon_b,
        &request,
        json!([instance("work-b", "alice")]),
    )
    .await;
    let instances_b: Value = future.await.unwrap().json().await.unwrap();
    assert_eq!(instances_b["environment"]["id"], json!(env_b));
    assert_eq!(instances_b["instances"][0]["id"], json!("work-b"));

    // Cross-environment response is rejected as a binding mismatch.
    let future = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_a,
        json!({"instance_id": "work-a", "directory": "/work/a", "connection_generation": generation_a}),
    );
    let request = next_target_request(&mut daemon_a).await;
    send_frame(
        &mut daemon_a,
        json!({
            "type": "target_response",
            "request_id": request["request_id"],
            "environment_id": env_b,
            "action": "check_directory",
            "ok": true,
            "instance_id": "work-a",
            "directory": "/work/a",
            "canonical_directory": "/real/a",
            "models": [],
        }),
    )
    .await;
    let response = future.await.unwrap();
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], json!("target_mismatch"));

    // Wrong instance echo is also rejected.
    let future = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_a,
        json!({"instance_id": "work-a", "directory": "/work/a", "connection_generation": generation_a}),
    );
    let request = next_target_request(&mut daemon_a).await;
    send_frame(
        &mut daemon_a,
        json!({
            "type": "target_response",
            "request_id": request["request_id"],
            "environment_id": request["environment_id"],
            "action": "check_directory",
            "ok": true,
            "instance_id": "work-b",
            "directory": "/work/a",
            "canonical_directory": "/real/a",
            "models": [],
        }),
    )
    .await;
    let response = future.await.unwrap();
    assert_eq!(response.status(), 502);

    // Wrong directory echo is rejected as a binding mismatch.
    let future = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_a,
        json!({"instance_id": "work-a", "directory": "/work/a", "connection_generation": generation_a}),
    );
    let request = next_target_request(&mut daemon_a).await;
    send_frame(
        &mut daemon_a,
        json!({
            "type": "target_response",
            "request_id": request["request_id"],
            "environment_id": request["environment_id"],
            "action": "check_directory",
            "ok": true,
            "instance_id": "work-a",
            "directory": "/work/other",
            "canonical_directory": "/real/a",
            "models": [],
        }),
    )
    .await;
    let response = future.await.unwrap();
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], json!("target_mismatch"));

    // Concurrent out-of-order replies are correlated by request id; each keeps its own binding.
    let first = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_a,
        json!({"instance_id": "work-a", "directory": "/work/a", "connection_generation": generation_a}),
    );
    let second = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_b,
        json!({"instance_id": "work-b", "directory": "/work/b", "connection_generation": generation_b}),
    );
    let request_a = next_target_request(&mut daemon_a).await;
    let request_b = next_target_request(&mut daemon_b).await;
    // Reply to B first, then A.
    send_frame(
        &mut daemon_b,
        json!({
            "type": "target_response",
            "request_id": request_b["request_id"],
            "environment_id": request_b["environment_id"],
            "action": "check_directory",
            "ok": true,
            "instance_id": "work-b",
            "directory": "/work/b",
            "canonical_directory": "/real/b",
            "models": [{"provider_id": "litellm", "id": "model-b", "name": "B", "variants": [], "tools": true}],
        }),
    )
    .await;
    send_frame(
        &mut daemon_a,
        json!({
            "type": "target_response",
            "request_id": request_a["request_id"],
            "environment_id": request_a["environment_id"],
            "action": "check_directory",
            "ok": true,
            "instance_id": "work-a",
            "directory": "/work/a",
            "canonical_directory": "/real/a",
            "models": [{"provider_id": "litellm", "id": "model-a", "name": "A", "variants": ["high"], "tools": false}],
        }),
    )
    .await;
    let first: Value = first.await.unwrap().json().await.unwrap();
    let second: Value = second.await.unwrap().json().await.unwrap();
    assert_eq!(first["target"]["environment_id"], json!(env_a));
    assert_eq!(first["target"]["canonical_directory"], json!("/real/a"));
    assert_eq!(first["models"][0]["id"], json!("model-a"));
    assert_eq!(second["target"]["environment_id"], json!(env_b));
    assert_eq!(second["target"]["canonical_directory"], json!("/real/b"));
    assert_eq!(second["models"][0]["id"], json!("model-b"));

    // Logs only identify opaque environment/request ids, never credentials or directories.
    let logs = server.logs();
    assert!(logs.contains("target request dispatched"));
    assert!(logs.contains("target response received"));
    assert!(!logs.contains(&credential_a));
    assert!(!logs.contains(&credential_b));
}

fn insert_unowned_environment(
    db: &std::path::Path,
    env_id: &str,
    device: &str,
    account: &str,
    credential: &str,
) {
    let hash = clowder_server::auth::hash_token(credential);
    let now = clowder_server::auth::now_unix_secs();
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO environments (id, name, created_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![env_id, device, now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO environment_identities
            (environment_id, device_name, system_account, status, credential_hash,
             credential_issued_at, created_at)
         VALUES (?1, ?2, ?3, 'active', ?4, ?5, ?6)",
        rusqlite::params![env_id, device, account, hash.as_slice(), now, now],
    )
    .unwrap();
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

async fn next_ws_type(ws: &mut WsStream, expected: &str) -> Value {
    loop {
        let value = timeout(Duration::from_secs(3), ws_receive_json(ws))
            .await
            .expect("browser websocket frame timeout");
        if value["type"] == json!(expected) {
            return value;
        }
    }
}

async fn environment_ids(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
) -> Vec<String> {
    let response = client
        .get(server.url("/api/environments"))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    body["environments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect()
}

async fn environment_generation(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    env_id: &str,
) -> u64 {
    let response = client
        .get(server.url("/api/environments"))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    body["environments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == json!(env_id))
        .and_then(|item| item["connection_generation"].as_u64())
        .expect("environment must be online with a connection generation")
}

async fn invitation_ids(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
) -> Vec<String> {
    let response = client
        .get(server.url("/api/pairing"))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    body["invitations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect()
}

fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values
}

#[tokio::test]
async fn foreign_environment_is_hidden_and_never_forwarded_to_its_daemon() {
    let fixture = Fixture::new();
    let foreign_env = "env_foreign_other_user";
    let foreign_credential = "foreign-credential-not-owned-by-alice-0123456789";
    insert_unowned_environment(
        &fixture.db,
        foreign_env,
        "other-device",
        "other-account",
        foreign_credential,
    );
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (owned_env, owned_credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    assert_ne!(owned_env, foreign_env);

    // The foreign environment is not even listed in the current user's directory.
    let listed = client
        .get(server.url("/api/environments"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    let listed: Value = listed.json().await.unwrap();
    let ids: Vec<&str> = listed["environments"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert_eq!(ids, vec![owned_env.as_str()]);

    // The foreign daemon is online and authenticated, but Alice cannot reach it.
    let mut foreign_daemon =
        daemon_ws_connect(&server, &fixture.ca.ca_der, foreign_credential).await;
    assert_eq!(
        ws_receive_json(&mut foreign_daemon).await["type"],
        json!("daemon_ready")
    );
    let _owned_daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &owned_credential).await;

    let denied_instances = client
        .get(server.url(&format!("/api/environments/{foreign_env}/instances")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_instances.status(), 404);
    let denied_check = browser_post(
        &server,
        &client,
        &format!("/api/environments/{foreign_env}/target/check"),
        &cookie,
        &csrf,
        &server.origin(),
        json!({"instance_id": "opencode-work", "directory": "/work", "connection_generation": 1}),
    )
    .await;
    assert_eq!(denied_check.status(), 404);
    let denied_schedule = client
        .get(server.url(&format!("/api/environments/{foreign_env}/schedulability")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_schedule.status(), 404);

    assert!(
        timeout(
            Duration::from_millis(250),
            next_target_request(&mut foreign_daemon)
        )
        .await
        .is_err(),
        "unauthorized environment request must not reach its daemon"
    );
}

#[tokio::test]
async fn replacing_disconnecting_or_revoking_connection_cancels_pending_requests_promptly() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;
    let origin = server.origin();
    let mut browser = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie),
        Some(&origin),
        None,
    )
    .await
    .unwrap()
    .0;
    assert_eq!(
        next_ws_type(&mut browser, "ready").await["type"],
        json!("ready")
    );
    let snapshot_offline = next_ws_type(&mut browser, "directory").await;
    assert_eq!(
        snapshot_offline["environments"][0]["status"],
        json!("offline")
    );
    assert!(snapshot_offline["environments"][0]["connection_generation"].is_null());

    // 1) Disconnect while a request is waiting: fail fast instead of 40s timeout.
    let mut first = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut first).await["type"],
        json!("daemon_ready")
    );
    let snapshot_first = next_ws_type(&mut browser, "directory").await;
    assert_eq!(snapshot_first["environments"][0]["id"], json!(env_id));
    assert_eq!(snapshot_first["environments"][0]["status"], json!("online"));
    let generation_first = snapshot_first["environments"][0]["connection_generation"]
        .as_u64()
        .expect("online environment reports connection generation");
    let pending = spawn_get_instances(&server, &client, &cookie, &env_id);
    let _request = next_target_request(&mut first).await;
    let started = std::time::Instant::now();
    first.close(None).await.unwrap();
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 503);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], json!("target_unavailable"));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "pending request was not cancelled promptly: {:?}",
        started.elapsed()
    );

    // 2) Reconnect/register a newer generation; old pending request is cancelled
    // and new requests only go to the current connection.
    let mut old = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut old).await["type"],
        json!("daemon_ready")
    );
    let pending = spawn_get_instances(&server, &client, &cookie, &env_id);
    let _old_request = next_target_request(&mut old).await;
    let mut current = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        ws_receive_json(&mut current).await["type"],
        json!("daemon_ready")
    );
    let rest_list = client
        .get(server.url("/api/environments"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let expected_generation = rest_list["environments"][0]["connection_generation"]
        .as_u64()
        .expect("current REST directory reports generation");
    assert_ne!(expected_generation, generation_first);
    let generation_replaced = loop {
        let snapshot = next_ws_type(&mut browser, "directory").await;
        let entry = &snapshot["environments"][0];
        assert_eq!(entry["id"], json!(env_id));
        if entry["status"] == json!("online")
            && entry["connection_generation"].as_u64() == Some(expected_generation)
        {
            break expected_generation;
        }
    };
    assert_eq!(generation_replaced, expected_generation);
    let started = std::time::Instant::now();
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 503);
    assert!(started.elapsed() < Duration::from_secs(2));
    ws_expect_close(&mut old, 4409).await;

    let pending = spawn_get_instances(&server, &client, &cookie, &env_id);
    let request = next_target_request(&mut current).await;
    assert_eq!(request["environment_id"], json!(env_id));
    send_instances_response(
        &mut current,
        &request,
        json!([instance("opencode-work", "alice")]),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 200);

    // 3) Revocation while a request is in flight cancels it and closes the daemon socket.
    let current_generation = environment_generation(&server, &client, &cookie, &env_id).await;
    let pending = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_id,
        json!({"instance_id": "opencode-work", "directory": "/work", "connection_generation": current_generation}),
    );
    let _request = next_target_request(&mut current).await;
    let started = std::time::Instant::now();
    let revoke = client
        .post(server.url(&format!("/api/environments/{env_id}/revoke")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoke.status(), 200);
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 503);
    assert!(started.elapsed() < Duration::from_secs(2));
    ws_expect_close(&mut current, 4403).await;
}

#[tokio::test]
async fn two_accounts_have_isolated_environments_instances_checks_schedulability_and_wss_snapshots()
{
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
    assert_ne!(env_a, env_b);
    let mut daemon_a = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_a).await;
    let mut daemon_b = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_b).await;
    assert_eq!(
        next_ws_type(&mut daemon_a, "daemon_ready").await["type"],
        json!("daemon_ready")
    );
    assert_eq!(
        next_ws_type(&mut daemon_b, "daemon_ready").await["type"],
        json!("daemon_ready")
    );

    // REST directory is isolated per login account.
    assert_eq!(
        environment_ids(&server, &client, &cookie_a).await,
        vec![env_a.clone()]
    );
    assert_eq!(
        environment_ids(&server, &client, &cookie_b).await,
        vec![env_b.clone()]
    );

    // Own schedulability works; other account's environment is 404.
    for (cookie, own_env, other_env) in [(&cookie_a, &env_a, &env_b), (&cookie_b, &env_b, &env_a)] {
        let own = client
            .get(server.url(&format!("/api/environments/{own_env}/schedulability")))
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(own.status(), 200);
        let own_body: Value = own.json().await.unwrap();
        assert_eq!(own_body["schedulable"], json!(true));
        let other = client
            .get(server.url(&format!("/api/environments/{other_env}/schedulability")))
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(other.status(), 404);
    }

    // Cross-account instance list and directory check are 404 and never forwarded.
    let denied_b = client
        .get(server.url(&format!("/api/environments/{env_b}/instances")))
        .header("Cookie", &cookie_a)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_b.status(), 404);
    let denied_check_b = browser_post(
        &server,
        &client,
        &format!("/api/environments/{env_b}/target/check"),
        &cookie_a,
        &csrf_a,
        &server.origin(),
        json!({"instance_id": "opencode-work", "directory": "/work", "connection_generation": 1}),
    )
    .await;
    assert_eq!(denied_check_b.status(), 404);
    let denied_a = client
        .get(server.url(&format!("/api/environments/{env_a}/instances")))
        .header("Cookie", &cookie_b)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_a.status(), 404);
    assert!(
        timeout(
            Duration::from_millis(200),
            next_target_request(&mut daemon_b)
        )
        .await
        .is_err(),
        "alice request must not reach bob daemon"
    );
    assert!(
        timeout(
            Duration::from_millis(200),
            next_target_request(&mut daemon_a)
        )
        .await
        .is_err(),
        "bob request must not reach alice daemon"
    );

    // Browser WSS initial snapshots isolate environments and invitations; subsequent
    // updates also must not leak the other account's new invitation.
    let origin = server.origin();
    let mut browser_a = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_a),
        Some(&origin),
        None,
    )
    .await
    .unwrap()
    .0;
    let mut browser_b = ws_connect(
        &server,
        &fixture.ca.ca_der,
        Some(&cookie_b),
        Some(&origin),
        None,
    )
    .await
    .unwrap()
    .0;
    assert_eq!(
        next_ws_type(&mut browser_a, "ready").await["type"],
        json!("ready")
    );
    assert_eq!(
        next_ws_type(&mut browser_b, "ready").await["type"],
        json!("ready")
    );
    let snapshot_a = next_ws_type(&mut browser_a, "directory").await;
    let snapshot_b = next_ws_type(&mut browser_b, "directory").await;
    let alice_inv_ids = sorted(invitation_ids(&server, &client, &cookie_a).await);
    let bob_inv_ids = sorted(invitation_ids(&server, &client, &cookie_b).await);
    assert!(!alice_inv_ids.is_empty() && !bob_inv_ids.is_empty());
    let snapshot_inv_ids = |snapshot: &Value| -> Vec<String> {
        snapshot["invitations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(snapshot_a["environments"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot_a["environments"][0]["id"], json!(env_a));
    assert_eq!(sorted(snapshot_inv_ids(&snapshot_a)), alice_inv_ids);
    assert_eq!(snapshot_b["environments"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot_b["environments"][0]["id"], json!(env_b));
    assert_eq!(sorted(snapshot_inv_ids(&snapshot_b)), bob_inv_ids);
    assert!(
        snapshot_inv_ids(&snapshot_a)
            .iter()
            .all(|id| !bob_inv_ids.contains(id))
    );
    assert!(
        snapshot_inv_ids(&snapshot_b)
            .iter()
            .all(|id| !alice_inv_ids.contains(id))
    );

    let (bob_new_inv, _code) = create_invitation(&server, &client, &cookie_b, &csrf_b).await;
    let updated_a = next_ws_type(&mut browser_a, "directory").await;
    let updated_b = next_ws_type(&mut browser_b, "directory").await;
    assert_eq!(updated_a["environments"][0]["id"], json!(env_a));
    assert!(
        !snapshot_inv_ids(&updated_a).contains(&bob_new_inv),
        "bob invitation leaked to alice directory"
    );
    assert_eq!(updated_b["environments"][0]["id"], json!(env_b));
    assert!(snapshot_inv_ids(&updated_b).contains(&bob_new_inv));
}

#[tokio::test]
async fn server_validates_instance_catalog_and_never_logs_raw_upstream_or_input_fields() {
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

    // S4: wrong system account from daemon is rejected.
    let pending = spawn_get_instances(&server, &client, &cookie, &env_id);
    let request = next_target_request(&mut daemon).await;
    send_instances_response(
        &mut daemon,
        &request,
        json!([instance("opencode-work", "SECRET_WRONG_ACCOUNT")]),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 502);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        json!("target_mismatch")
    );

    // S4: duplicate instance ids from daemon are rejected.
    let pending = spawn_get_instances(&server, &client, &cookie, &env_id);
    let request = next_target_request(&mut daemon).await;
    send_instances_response(
        &mut daemon,
        &request,
        json!([
            instance("opencode-work", "alice"),
            instance("opencode-work", "alice"),
        ]),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 502);

    // B07: raw upstream error text must not be returned/logged.
    let pending = spawn_get_instances(&server, &client, &cookie, &env_id);
    let request = next_target_request(&mut daemon).await;
    send_frame(
        &mut daemon,
        json!({
            "type": "target_response",
            "request_id": request["request_id"],
            "environment_id": request["environment_id"],
            "action": "list_instances",
            "ok": false,
            "error": "SECRET_UPSTREAM_ERROR_TEXT",
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], json!("target_query_failed"));

    // S1: instance listing maps execution account errors to explicit 409 responses.
    for code in [
        "execution_account_mismatch",
        "execution_account_unavailable",
    ] {
        let pending = spawn_get_instances(&server, &client, &cookie, &env_id);
        let request = next_target_request(&mut daemon).await;
        send_frame(
            &mut daemon,
            json!({
                "type": "target_response",
                "request_id": request["request_id"],
                "environment_id": request["environment_id"],
                "action": "list_instances",
                "ok": false,
                "error": code,
            }),
        )
        .await;
        let response = pending.await.unwrap();
        assert_eq!(response.status(), 409, "list code {code}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], json!(code));
    }

    // B07: invalid instance path-like marker is rejected before any daemon request or log.
    let invalid_marker = "../SECRET_INSTANCE_MARKER";
    let invalid = browser_post(
        &server,
        &client,
        &format!("/api/environments/{env_id}/target/check"),
        &cookie,
        &csrf,
        &server.origin(),
        json!({"instance_id": invalid_marker, "directory": "/work", "connection_generation": generation}),
    )
    .await;
    assert_eq!(invalid.status(), 400);
    assert!(
        timeout(Duration::from_millis(150), next_target_request(&mut daemon))
            .await
            .is_err(),
        "invalid instance id must not be forwarded"
    );

    // B12: directory format errors are explicit invalid_directory and never forwarded.
    let too_long = format!("/LONG_DIR_MARKER_{}", "a".repeat(4096));
    for bad_directory in [
        too_long,
        "/CONTROL_DIR_MARKER_\u{0007}".to_owned(),
        "/C1_DIR_MARKER_\u{0085}".to_owned(),
    ] {
        let response = browser_post(
            &server,
            &client,
            &format!("/api/environments/{env_id}/target/check"),
            &cookie,
            &csrf,
            &server.origin(),
            json!({"instance_id": "opencode-work", "directory": bad_directory, "connection_generation": generation}),
        )
        .await;
        assert_eq!(response.status(), 422);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], json!("invalid_directory"));
    }
    assert!(
        timeout(Duration::from_millis(150), next_target_request(&mut daemon))
            .await
            .is_err(),
        "malformed directory must not be forwarded"
    );

    // Error mapping whitelist (including S6 tool_unavailable and 429 rate limit).
    let cases = [
        ("invalid_directory", 422, "invalid_directory"),
        ("instance_not_found", 404, "instance_not_found"),
        ("account_mismatch", 404, "instance_not_found"),
        ("not_installed", 409, "tool_not_installed"),
        ("tool_unavailable", 409, "tool_unavailable"),
        ("login_unavailable", 409, "login_unavailable"),
        (
            "execution_account_mismatch",
            409,
            "execution_account_mismatch",
        ),
        (
            "execution_account_unavailable",
            409,
            "execution_account_unavailable",
        ),
        ("rate_limited", 429, "rate_limited"),
        ("SECRET_UPSTREAM_ERROR_TEXT", 502, "query_failed"),
    ];
    for (daemon_code, expected_status, expected_body) in cases {
        let pending = spawn_check(
            &server,
            &client,
            &cookie,
            &csrf,
            &env_id,
            json!({"instance_id": "opencode-work", "directory": "/secret/SECRET_DIRECTORY_MARKER", "connection_generation": generation}),
        );
        let request = next_target_request(&mut daemon).await;
        send_frame(
            &mut daemon,
            json!({
                "type": "target_response",
                "request_id": request["request_id"],
                "environment_id": request["environment_id"],
                "action": "check_directory",
                "ok": false,
                "instance_id": request["instance_id"],
                "directory": request["directory"],
                "error": daemon_code,
            }),
        )
        .await;
        let response = pending.await.unwrap();
        assert_eq!(
            response.status().as_u16(),
            expected_status,
            "daemon code {daemon_code}"
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            body["error"],
            json!(expected_body),
            "daemon code {daemon_code}"
        );
    }

    // S25: model name/variant whitespace, control, length and duplicate rules are enforced.
    for bad_models in [
        json!([{"provider_id": "litellm", "id": "m1", "name": " SECRET_BAD_MODEL_NAME", "variants": [], "tools": true}]),
        json!([{"provider_id": "litellm", "id": "m1", "name": "Bad\u{0007}Name", "variants": [], "tools": true}]),
        json!([{"provider_id": "litellm", "id": "m1", "name": "Model", "variants": ["high", "high"], "tools": true}]),
        json!([{"provider_id": "litellm", "id": "m1", "name": "Model", "variants": [" high "], "tools": true}]),
        json!([{"provider_id": "litellm", "id": "m1", "name": "Model", "variants": ["a".repeat(129)], "tools": true}]),
    ] {
        let pending = spawn_check(
            &server,
            &client,
            &cookie,
            &csrf,
            &env_id,
            json!({"instance_id": "opencode-work", "directory": "/work", "connection_generation": generation}),
        );
        let request = next_target_request(&mut daemon).await;
        send_frame(
            &mut daemon,
            json!({
                "type": "target_response",
                "request_id": request["request_id"],
                "environment_id": request["environment_id"],
                "action": "check_directory",
                "ok": true,
                "instance_id": "opencode-work",
                "directory": "/work",
                "canonical_directory": "/real/work",
                "models": bad_models,
            }),
        )
        .await;
        let response = pending.await.unwrap();
        assert_eq!(response.status(), 502, "{bad_models}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], json!("target_mismatch"));
    }

    // S23: non-absolute, empty, or control-character canonical directories are rejected.
    for bad_canonical in [
        "relative/SECRET_CANONICAL_MARKER".to_owned(),
        String::new(),
        "/tmp/CONTROL_CANONICAL_MARKER\u{0007}".to_owned(),
    ] {
        let pending = spawn_check(
            &server,
            &client,
            &cookie,
            &csrf,
            &env_id,
            json!({"instance_id": "opencode-work", "directory": "/work", "connection_generation": generation}),
        );
        let request = next_target_request(&mut daemon).await;
        send_frame(
            &mut daemon,
            json!({
                "type": "target_response",
                "request_id": request["request_id"],
                "environment_id": request["environment_id"],
                "action": "check_directory",
                "ok": true,
                "instance_id": "opencode-work",
                "directory": "/work",
                "canonical_directory": bad_canonical,
                "models": [],
            }),
        )
        .await;
        let response = pending.await.unwrap();
        assert_eq!(response.status(), 502, "{bad_canonical:?}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], json!("target_mismatch"));
    }

    // S20: duplicate (provider_id, id) model entries are rejected as target mismatch.
    let pending = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_id,
        json!({"instance_id": "opencode-work", "directory": "/work", "connection_generation": generation}),
    );
    let request = next_target_request(&mut daemon).await;
    send_frame(
        &mut daemon,
        json!({
            "type": "target_response",
            "request_id": request["request_id"],
            "environment_id": request["environment_id"],
            "action": "check_directory",
            "ok": true,
            "instance_id": "opencode-work",
            "directory": "/work",
            "canonical_directory": "/real/work",
            "models": [
                {"provider_id": "SECRET_MODEL_PROVIDER", "id": "SECRET_MODEL_ID", "name": "A", "variants": [], "tools": true},
                {"provider_id": "SECRET_MODEL_PROVIDER", "id": "SECRET_MODEL_ID", "name": "B", "variants": ["high"], "tools": false},
            ],
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], json!("target_mismatch"));

    // Successful directory check echoes the directory to the authorized browser,
    // but the server log must not include it.
    let pending = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_id,
        json!({"instance_id": "opencode-work", "directory": "/secret/SECRET_DIRECTORY_MARKER", "connection_generation": generation}),
    );
    let request = next_target_request(&mut daemon).await;
    send_frame(
        &mut daemon,
        json!({
            "type": "target_response",
            "request_id": request["request_id"],
            "environment_id": request["environment_id"],
            "action": "check_directory",
            "ok": true,
            "instance_id": "opencode-work",
            "directory": "/secret/SECRET_DIRECTORY_MARKER",
            "canonical_directory": "/real/SECRET_DIRECTORY_MARKER",
            "models": [],
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["target"]["directory"],
        json!("/secret/SECRET_DIRECTORY_MARKER")
    );
    assert_eq!(
        body["target"]["canonical_directory"],
        json!("/real/SECRET_DIRECTORY_MARKER")
    );

    let logs = server.logs();
    for marker in [
        "SECRET_WRONG_ACCOUNT",
        "SECRET_UPSTREAM_ERROR_TEXT",
        "SECRET_INSTANCE_MARKER",
        "SECRET_DIRECTORY_MARKER",
        "LONG_DIR_MARKER",
        "CONTROL_DIR_MARKER",
        "C1_DIR_MARKER",
        "SECRET_MODEL_PROVIDER",
        "SECRET_MODEL_ID",
        "SECRET_CANONICAL_MARKER",
        "CONTROL_CANONICAL_MARKER",
        "SECRET_BAD_MODEL_NAME",
    ] {
        assert!(
            !logs.contains(marker),
            "sensitive marker {marker} leaked into logs: {logs}"
        );
    }
    assert!(!logs.contains(&credential));
}

#[tokio::test]
async fn directory_check_requires_browser_selected_generation_without_forwarding_to_new_daemon() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;

    let mut old_daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        next_ws_type(&mut old_daemon, "daemon_ready").await["type"],
        json!("daemon_ready")
    );
    let old_generation = environment_generation(&server, &client, &cookie, &env_id).await;

    // Replace online with a new connection while the browser still holds old_generation.
    let mut new_daemon = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        next_ws_type(&mut new_daemon, "daemon_ready").await["type"],
        json!("daemon_ready")
    );
    let new_generation = environment_generation(&server, &client, &cookie, &env_id).await;
    assert_ne!(new_generation, old_generation);
    ws_expect_close(&mut old_daemon, 4409).await;

    // The browser's stale generation is rejected and never forwarded to the new Daemon.
    let stale = browser_post(
        &server,
        &client,
        &format!("/api/environments/{env_id}/target/check"),
        &cookie,
        &csrf,
        &server.origin(),
        json!({
            "instance_id": "opencode-work",
            "directory": "/work",
            "connection_generation": old_generation,
        }),
    )
    .await;
    assert_eq!(stale.status(), 409);
    let stale_body: Value = stale.json().await.unwrap();
    assert_eq!(stale_body["error"], json!("target_generation_mismatch"));
    assert!(
        timeout(
            Duration::from_millis(200),
            next_target_request(&mut new_daemon)
        )
        .await
        .is_err(),
        "stale generation check must not reach the new daemon"
    );

    // Missing generation is a malformed target request, also never forwarded.
    let missing = browser_post(
        &server,
        &client,
        &format!("/api/environments/{env_id}/target/check"),
        &cookie,
        &csrf,
        &server.origin(),
        json!({"instance_id": "opencode-work", "directory": "/work"}),
    )
    .await;
    assert_eq!(missing.status(), 400);
    let missing_body: Value = missing.json().await.unwrap();
    assert_eq!(missing_body["error"], json!("invalid_target"));
    assert!(
        timeout(
            Duration::from_millis(150),
            next_target_request(&mut new_daemon)
        )
        .await
        .is_err(),
        "missing generation check must not reach the new daemon"
    );

    // The generation selected by the browser is sent to the matching Daemon and echoed.
    let pending = spawn_check(
        &server,
        &client,
        &cookie,
        &csrf,
        &env_id,
        json!({
            "instance_id": "opencode-work",
            "directory": "/work",
            "connection_generation": new_generation,
        }),
    );
    let request = next_target_request(&mut new_daemon).await;
    assert_eq!(request["environment_id"], json!(env_id));
    assert_eq!(request["instance_id"], json!("opencode-work"));
    send_frame(
        &mut new_daemon,
        json!({
            "type": "target_response",
            "request_id": request["request_id"],
            "environment_id": request["environment_id"],
            "action": "check_directory",
            "ok": true,
            "instance_id": "opencode-work",
            "directory": "/work",
            "canonical_directory": "/real/work",
            "models": [],
        }),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["target"]["connection_generation"],
        json!(new_generation)
    );
}

#[tokio::test]
async fn same_environment_reconnect_changes_generation_and_revoke_blocks_rejoin() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, credential) =
        pair_with_daemon(&server, &client, &cookie, &csrf, "laptop", "alice").await;

    let mut first = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        next_ws_type(&mut first, "daemon_ready").await["type"],
        json!("daemon_ready")
    );
    let first_generation = environment_generation(&server, &client, &cookie, &env_id).await;

    // Old handler connection ends while a request is waiting; waiter fails and environment offline.
    let pending = spawn_get_instances(&server, &client, &cookie, &env_id);
    let _request = next_target_request(&mut first).await;
    first.close(None).await.unwrap();
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 503);
    wait_for_environment_status(&server, &client, &cookie, &env_id, "offline").await;

    // Reconnect same environment credential: new generation, fresh requests delivered to new handler.
    let mut second = daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert_eq!(
        next_ws_type(&mut second, "daemon_ready").await["type"],
        json!("daemon_ready")
    );
    let second_generation = environment_generation(&server, &client, &cookie, &env_id).await;
    assert_ne!(second_generation, first_generation);
    let pending = spawn_get_instances(&server, &client, &cookie, &env_id);
    let request = next_target_request(&mut second).await;
    assert_eq!(request["environment_id"], json!(env_id));
    send_instances_response(
        &mut second,
        &request,
        json!([instance("opencode-work", "alice")]),
    )
    .await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 200);

    // Revocation closes the active handler and the same credential cannot rejoin the environment.
    let revoked = client
        .post(server.url(&format!("/api/environments/{env_id}/revoke")))
        .header("Cookie", &cookie)
        .header("X-CSRF-Token", &csrf)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    ws_expect_close(&mut second, 4403).await;
    let rejoin = try_daemon_ws_connect(&server, &fixture.ca.ca_der, &credential).await;
    assert!(
        rejoin.is_err(),
        "revoked environment must not accept reconnection"
    );
    let after_revoke = client
        .get(server.url(&format!("/api/environments/{env_id}/instances")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), 409);
}

async fn wait_for_environment_status(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    env_id: &str,
    expected: &str,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let response = client
            .get(server.url("/api/environments"))
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap();
        let body: Value = response.json().await.unwrap();
        let found = body["environments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == json!(env_id))
            .map(|item| item["status"].clone());
        if found == Some(json!(expected)) {
            return;
        }
        if std::time::Instant::now() >= deadline {
            panic!("environment {env_id} did not become {expected}: {found:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn cross_account_revoke_is_denied_and_owner_revoke_cancels_requests() {
    let fixture = Fixture::new();
    insert_account(&fixture.db, "bob", "bob correct horse battery");
    let server = fixture.start();
    let client = fixture.client();
    let (cookie_a, csrf_a, _) =
        login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (cookie_b, csrf_b, _) =
        login_ok(&server, &client, "bob", "bob correct horse battery").await;
    let (_env_a, cred_a) =
        pair_with_daemon(&server, &client, &cookie_a, &csrf_a, "laptop", "alice").await;
    let (env_b, cred_b) =
        pair_with_daemon(&server, &client, &cookie_b, &csrf_b, "desktop", "bob").await;
    let mut daemon_a = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_a).await;
    let mut daemon_b = daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_b).await;
    assert_eq!(
        next_ws_type(&mut daemon_a, "daemon_ready").await["type"],
        json!("daemon_ready")
    );
    assert_eq!(
        next_ws_type(&mut daemon_b, "daemon_ready").await["type"],
        json!("daemon_ready")
    );
    let generation_b = environment_generation(&server, &client, &cookie_b, &env_b).await;

    // A pending request is queued for B's environment.
    let pending = spawn_get_instances(&server, &client, &cookie_b, &env_b);
    let request = next_target_request(&mut daemon_b).await;
    assert_eq!(request["environment_id"], json!(env_b));

    // Alice (another legitimate account) tries to revoke Bob's environment: 404, no effect.
    let denied = client
        .post(server.url(&format!("/api/environments/{env_b}/revoke")))
        .header("Cookie", &cookie_a)
        .header("X-CSRF-Token", &csrf_a)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 404);
    let denied_body: Value = denied.json().await.unwrap();
    assert_eq!(denied_body["error"], json!("not_found"));
    assert_eq!(
        environment_generation(&server, &client, &cookie_b, &env_b).await,
        generation_b,
        "cross-account revoke must not change B's connection generation"
    );

    // Existing registered request still completes successfully on B's unchanged connection.
    send_instances_response(&mut daemon_b, &request, json!([instance("work-b", "bob")])).await;
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["instances"][0]["id"], json!("work-b"));

    // Subsequent request is still delivered to B's daemon.
    let followup = spawn_get_instances(&server, &client, &cookie_b, &env_b);
    let request = next_target_request(&mut daemon_b).await;
    send_instances_response(&mut daemon_b, &request, json!([instance("work-b", "bob")])).await;
    assert_eq!(followup.await.unwrap().status(), 200);

    // Bob revoking his own environment cancels the pending waiter, closes socket and blocks rejoin.
    let pending = spawn_get_instances(&server, &client, &cookie_b, &env_b);
    let _request = next_target_request(&mut daemon_b).await;
    let started = std::time::Instant::now();
    let revoked = client
        .post(server.url(&format!("/api/environments/{env_b}/revoke")))
        .header("Cookie", &cookie_b)
        .header("X-CSRF-Token", &csrf_b)
        .header("Origin", server.origin())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    let response = pending.await.unwrap();
    assert_eq!(response.status(), 503);
    assert!(started.elapsed() < Duration::from_secs(2));
    ws_expect_close(&mut daemon_b, 4403).await;
    assert!(
        try_daemon_ws_connect(&server, &fixture.ca.ca_der, &cred_b)
            .await
            .is_err(),
        "revoked environment must not reconnect"
    );
    let after = client
        .get(server.url(&format!("/api/environments/{env_b}/instances")))
        .header("Cookie", &cookie_b)
        .send()
        .await
        .unwrap();
    assert_eq!(after.status(), 409);
    drop(daemon_a);
}
