//! Real HTTPS + WSS + SQLite v8 integration tests for S5 #195 Delegation Target
//! Handle and Server Authoritative Re-validation (design v0.5 §8.2 Groups 1–12).

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clowder_protocol::{
    CapabilityEntry, CapabilitySource, DAEMON_WS_MAX_MESSAGE_BYTES, DELEGATION_CALL_TYPE,
    DELEGATION_RESULT_TYPE, DELEGATION_SUBMIT_ACK_TYPE, DELEGATION_SUBMIT_TYPE,
    DELEGATION_TARGET_RESOLVE_TYPE, DELEGATION_TARGET_RESOLVED_TYPE, DaemonReady, DelegationCall,
    DelegationCallAction, DelegationResult, DelegationSubmit, DelegationSubmitAck,
    DelegationTargetResolve, DelegationTargetResolved, DelegationTargetSpec,
    InteractionCapabilityEntries, TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES,
    TARGET_RESPONSE_TYPE, TargetCapabilityProjection, TargetInstanceView, TargetModelView,
    TargetRequest, is_valid_catalog_digest, is_valid_delegation_target_handle,
    validate_delegation_result, validate_delegation_target_resolved,
};
use futures_util::{SinkExt, StreamExt};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use common::{
    CertAuthority, StartOptions, TestServer, generate_ca_and_server, init_account,
    rustls_client_config, write_file, write_web_fixture,
};

type DaemonWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Fixture {
    _dir: TempDir,
    db: std::path::PathBuf,
    cert: std::path::PathBuf,
    key: std::path::PathBuf,
    web: std::path::PathBuf,
    ca: CertAuthority,
    username: String,
    password: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("clowder.db");
        let cert = dir.path().join("server.crt");
        let key = dir.path().join("server.key");
        let web = dir.path().join("web");
        let (ca, server_cert) = generate_ca_and_server();
        write_file(&cert, &server_cert.cert_pem);
        write_file(&key, &server_cert.key_pem);
        write_web_fixture(&web);
        let username = "owner".to_owned();
        let password = "Password#123456".to_owned();
        init_account(&db, &username, &password);
        set_owner_capabilities(
            &db,
            1,
            &[
                "read_targets",
                "write_sessions",
                "control_stop",
                "files",
                "delegation",
            ],
        );
        Self {
            _dir: dir,
            db,
            cert,
            key,
            web,
            ca,
            username,
            password,
        }
    }

    fn start(&self) -> TestServer {
        TestServer::start(StartOptions::new(
            self.db.clone(),
            self.cert.clone(),
            self.key.clone(),
            self.web.clone(),
            self.ca.ca_pem.clone(),
        ))
    }

    fn client(&self) -> reqwest::Client {
        let cert = reqwest::Certificate::from_pem(self.ca.ca_pem.as_bytes()).unwrap();
        reqwest::Client::builder()
            .add_root_certificate(cert)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }
}

fn set_owner_capabilities(db: &Path, account_id: i64, capabilities: &[&str]) {
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "UPDATE accounts SET capabilities = ?1 WHERE id = ?2",
        params![serde_json::to_string(capabilities).unwrap(), account_id],
    )
    .unwrap();
}

async fn login_ok(
    server: &TestServer,
    client: &reqwest::Client,
    username: &str,
    password: &str,
) -> (String, String) {
    let resp = client
        .post(server.url("/api/auth/login"))
        .header("Origin", server.origin())
        .json(&json!({"username": username, "password": password}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "login failed");
    let cookie = resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned())
        .collect::<Vec<_>>()
        .join("; ");
    let body: Value = resp.json().await.unwrap();
    let csrf = body["csrf_token"].as_str().unwrap().to_owned();
    (cookie, csrf)
}

async fn pair_daemon(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    device_name: &str,
    system_account: &str,
) -> (String, String) {
    let inv = client
        .post(server.url("/api/pairing/invitations"))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(inv.status(), 201);
    let inv: Value = inv.json().await.unwrap();
    let invitation_id = inv["invitation"]["id"].as_str().unwrap().to_owned();
    let invite_code = inv["code"].as_str().unwrap().to_owned();

    let claim = client
        .post(server.url("/api/daemon/pairing/claim"))
        .json(&json!({
            "invite": invite_code,
            "device_name": device_name,
            "system_account": system_account
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(claim.status(), 200);
    let claim: Value = claim.json().await.unwrap();
    let claim_credential = claim["claim_credential"].as_str().unwrap().to_owned();

    let approved = client
        .post(server.url(&format!("/api/pairing/{invitation_id}/approve")))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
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

async fn create_token(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    name: &str,
    scopes: Value,
) -> (String, String) {
    let resp = client
        .post(server.url("/api/tokens"))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .json(&json!({"name": name, "scopes": scopes}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    (
        body["token"]["id"].as_str().unwrap().to_owned(),
        body["secret"].as_str().unwrap().to_owned(),
    )
}

async fn connect_daemon(
    server: &TestServer,
    fixture: &Fixture,
    credential: &str,
) -> (DaemonWs, DaemonReady) {
    let mut request = format!("wss://{}/api/daemon/ws", server.addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {credential}").parse().unwrap(),
    );
    let config = WebSocketConfig::default()
        .max_message_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES));
    let connector = tokio_tungstenite::Connector::Rustls(rustls_client_config(&fixture.ca.ca_der));
    let (mut ws, _) = tokio_tungstenite::connect_async_tls_with_config(
        request,
        Some(config),
        false,
        Some(connector),
    )
    .await
    .expect("daemon ws connect");
    let first = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("daemon_ready timeout")
        .expect("daemon_ready frame")
        .expect("daemon_ready ok");
    let text = first.into_text().expect("daemon_ready text");
    let ready: DaemonReady = serde_json::from_str(&text).expect("parse daemon_ready");
    (ws, ready)
}

fn seed_parent_session(
    db: &Path,
    session_id: &str,
    account_id: i64,
    environment_id: &str,
    instance_id: &str,
    directory: &str,
) {
    let conn = Connection::open(db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    conn.execute(
        "INSERT INTO chat_sessions
            (id, account_id, environment_id, instance_id, directory, canonical_directory,
             provider_id, model_id, variant, created_at, updated_at, bot_id, bot_snapshot)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'anthropic', 'claude-sonnet', '', 100, 100, NULL, NULL)",
        params![
            session_id,
            account_id,
            environment_id,
            instance_id,
            directory
        ],
    )
    .unwrap();
}

#[derive(Clone)]
enum CapabilitiesWireMode {
    Absent,
    PresentValid { tool: String },
    PresentInvalidRaw(Value),
}

struct TargetBehavior {
    env_id: String,
    system_account: String,
    instance_id: String,
    generation: u64,
    list_instances_tool: String,
    list_instances_include: bool,
    canonical_directory: String,
    models: Vec<TargetModelView>,
    supports_delegation: bool,
    check_ok: bool,
    check_error: Option<String>,
    capabilities_mode: CapabilitiesWireMode,
    hold_next_check: bool,
    check_entered: Arc<Notify>,
    check_release: Arc<Notify>,
    received_submits: Vec<DelegationSubmit>,
}

impl TargetBehavior {
    fn new(env_id: &str, system_account: &str, generation: u64) -> Self {
        Self {
            env_id: env_id.to_owned(),
            system_account: system_account.to_owned(),
            instance_id: "opencode-work".to_owned(),
            generation,
            list_instances_tool: "opencode".to_owned(),
            list_instances_include: true,
            canonical_directory: "/workspace/repo".to_owned(),
            models: vec![TargetModelView {
                provider_id: "anthropic".into(),
                id: "claude-sonnet".into(),
                name: "Claude Sonnet".into(),
                variants: Vec::new(),
                tools: true,
            }],
            supports_delegation: true,
            check_ok: true,
            check_error: None,
            capabilities_mode: CapabilitiesWireMode::PresentValid {
                tool: "opencode".into(),
            },
            hold_next_check: false,
            check_entered: Arc::new(Notify::new()),
            check_release: Arc::new(Notify::new()),
            received_submits: Vec::new(),
        }
    }
}

struct TargetDaemonHarness {
    behavior: Arc<Mutex<TargetBehavior>>,
    probe_count: Arc<AtomicUsize>,
    submit_count: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

fn valid_projection(tool: &str, instance_id: &str, generation: u64) -> TargetCapabilityProjection {
    TargetCapabilityProjection {
        tool: tool.to_owned(),
        instance_id: instance_id.to_owned(),
        connection_generation: generation,
        interactions: InteractionCapabilityEntries {
            permission: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
            question: CapabilityEntry::confirmed(false, CapabilitySource::Probe),
        },
        supports_interrupt: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
        supports_history_replay: CapabilityEntry::confirmed(
            true,
            CapabilitySource::AdapterProjection,
        ),
        supports_permission_reject_message: CapabilityEntry::BLOCKED,
        supports_steer: CapabilityEntry::confirmed(false, CapabilitySource::AdapterProjection),
        supports_tool_injection: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
        supports_config_options: CapabilityEntry::BLOCKED,
        config_options: Vec::new(),
    }
}

fn spawn_target_daemon(mut ws: DaemonWs, behavior: TargetBehavior) -> TargetDaemonHarness {
    let state = Arc::new(Mutex::new(behavior));
    let probe_count = Arc::new(AtomicUsize::new(0));
    let submit_count = Arc::new(AtomicUsize::new(0));
    let st = Arc::clone(&state);
    let p_cnt = Arc::clone(&probe_count);
    let s_cnt = Arc::clone(&submit_count);

    let task = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws.next().await {
            let Ok(text) = msg.into_text() else {
                continue;
            };
            if text.trim() == "ping" {
                let _ = ws
                    .send(WsMessage::Text(json!({"type": "pong"}).to_string().into()))
                    .await;
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            match val.get("type").and_then(Value::as_str) {
                Some("target_request") => {
                    let req: TargetRequest = serde_json::from_value(val).unwrap();
                    if req.action == TARGET_ACTION_LIST_INSTANCES {
                        let frame = {
                            let b = st.lock().unwrap();
                            let instances = if b.list_instances_include {
                                let label = clowder_protocol::tool_label(&b.list_instances_tool)
                                    .unwrap_or("OpenCode")
                                    .to_owned();
                                vec![TargetInstanceView {
                                    supports_bot_prompt: false,
                                    id: b.instance_id.clone(),
                                    tool: b.list_instances_tool.clone(),
                                    tool_label: label,
                                    system_account: b.system_account.clone(),
                                    status: "available".into(),
                                    supports_delegation: b.supports_delegation,
                                }]
                            } else {
                                Vec::new()
                            };
                            json!({
                                "type": TARGET_RESPONSE_TYPE,
                                "request_id": req.request_id,
                                "environment_id": b.env_id,
                                "action": TARGET_ACTION_LIST_INSTANCES,
                                "ok": true,
                                "instances": instances,
                                "supports_delegation": b.supports_delegation
                            })
                        };
                        let _ = ws.send(WsMessage::Text(frame.to_string().into())).await;
                    } else if req.action == TARGET_ACTION_CHECK_DIRECTORY {
                        p_cnt.fetch_add(1, Ordering::SeqCst);
                        let (hold, entered, release) = {
                            let mut b = st.lock().unwrap();
                            let hold = b.hold_next_check;
                            b.hold_next_check = false;
                            (
                                hold,
                                Arc::clone(&b.check_entered),
                                Arc::clone(&b.check_release),
                            )
                        };
                        if hold {
                            let waiter = release.notified();
                            tokio::pin!(waiter);
                            waiter.as_mut().enable();
                            entered.notify_one();
                            waiter.await;
                        }
                        let frame = {
                            let b = st.lock().unwrap();
                            let mut obj = if b.check_ok {
                                json!({
                                    "type": TARGET_RESPONSE_TYPE,
                                    "request_id": req.request_id,
                                    "environment_id": b.env_id,
                                    "action": TARGET_ACTION_CHECK_DIRECTORY,
                                    "ok": true,
                                    "instances": [],
                                    "instance_id": req.instance_id,
                                    "directory": req.directory,
                                    "canonical_directory": b.canonical_directory,
                                    "models": b.models,
                                    "interactions": ["permission"],
                                    "supports_interrupt": true,
                                    "supports_delegation": b.supports_delegation
                                })
                            } else {
                                json!({
                                    "type": TARGET_RESPONSE_TYPE,
                                    "request_id": req.request_id,
                                    "environment_id": b.env_id,
                                    "action": TARGET_ACTION_CHECK_DIRECTORY,
                                    "ok": false,
                                    "instances": [],
                                    "instance_id": req.instance_id,
                                    "directory": req.directory,
                                    "interactions": ["permission"],
                                    "supports_interrupt": true,
                                    "supports_delegation": b.supports_delegation,
                                    "error": b.check_error.as_deref().unwrap_or("invalid_directory")
                                })
                            };
                            match &b.capabilities_mode {
                                CapabilitiesWireMode::Absent => {}
                                CapabilitiesWireMode::PresentValid { tool } => {
                                    let proj = valid_projection(
                                        tool,
                                        req.instance_id.as_deref().unwrap_or(&b.instance_id),
                                        b.generation,
                                    );
                                    obj["capabilities"] = serde_json::to_value(proj).unwrap();
                                }
                                CapabilitiesWireMode::PresentInvalidRaw(raw) => {
                                    obj["capabilities"] = raw.clone();
                                }
                            }
                            obj
                        };
                        let _ = ws.send(WsMessage::Text(frame.to_string().into())).await;
                    }
                }
                Some(DELEGATION_SUBMIT_TYPE) => {
                    s_cnt.fetch_add(1, Ordering::SeqCst);
                    let submit: DelegationSubmit = serde_json::from_value(val).unwrap();
                    let (env_id, supports_delegation) = {
                        let mut b = st.lock().unwrap();
                        b.received_submits.push(submit.clone());
                        (b.env_id.clone(), b.supports_delegation)
                    };
                    let ack = DelegationSubmitAck {
                        message_type: DELEGATION_SUBMIT_ACK_TYPE.into(),
                        delegation_id: submit.delegation_id,
                        child_request_id: submit.child_request_id,
                        child_session_id: submit.child_session_id,
                        environment_id: env_id,
                        connection_generation: submit.connection_generation,
                        ok: true,
                        error: None,
                        interactions: vec!["permission".into()],
                        supports_interrupt: true,
                        supports_delegation,
                    };
                    let _ = ws
                        .send(WsMessage::Text(serde_json::to_string(&ack).unwrap().into()))
                        .await;
                }
                _ => {}
            }
        }
    });

    TargetDaemonHarness {
        behavior: state,
        probe_count,
        submit_count,
        task,
    }
}

async fn next_ws_json(ws: &mut DaemonWs) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("ws recv timeout")
            .expect("ws stream ended")
            .expect("ws frame ok");
        let Ok(text) = msg.into_text() else {
            continue;
        };
        if text.trim() == "ping" {
            let _ = ws
                .send(WsMessage::Text(json!({"type": "pong"}).to_string().into()))
                .await;
            continue;
        }
        let val: Value = serde_json::from_str(&text).expect("valid json frame");
        let ty = val.get("type").and_then(Value::as_str);
        if matches!(
            ty,
            Some("pong" | "chat_sync_request" | "delegation_sync_request")
        ) {
            continue;
        }
        return val;
    }
}

fn target_spec_json(env_id: &str) -> Value {
    json!({
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "system_account": "dev_os",
        "directory": "/workspace/repo",
        "provider_id": "anthropic",
        "model_id": "claude-sonnet",
        "variant": ""
    })
}

fn target_spec(env_id: &str) -> DelegationTargetSpec {
    DelegationTargetSpec {
        environment_id: env_id.to_owned(),
        instance_id: "opencode-work".into(),
        system_account: "dev_os".into(),
        directory: "/workspace/repo".into(),
        provider_id: "anthropic".into(),
        model_id: "claude-sonnet".into(),
        variant: String::new(),
    }
}

#[tokio::test]
async fn group1_http_and_wss_resolve_to_create_projection_and_single_submit() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent-box", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target-box", "dev_os").await;

    let parent_ses = "ses_g1_parent_0123456789abcd";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &parent_env,
        "opencode-parent",
        "/parent",
    );

    let (mut parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let parent_gen = parent_ready.connection_generation.unwrap();
    let (target_ws, target_ready) = connect_daemon(&server, &fixture, &target_cred).await;
    let target_gen = target_ready.connection_generation.unwrap();
    let target = spawn_target_daemon(
        target_ws,
        TargetBehavior::new(&target_env, "dev_os", target_gen),
    );

    // 1. HTTP POST /api/delegations/target/resolve -> Cache-Control: no-store + strict DTO.
    let resolve_resp = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": target_spec_json(&target_env)
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resolve_resp.status(), 200);
    assert_eq!(
        resolve_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let resolve_body: Value = resolve_resp.json().await.unwrap();
    let http_handle = resolve_body["target_handle"].as_str().unwrap().to_owned();
    assert!(is_valid_delegation_target_handle(&http_handle));
    assert!(resolve_body["expires_at"].as_u64().unwrap() > 0);
    let rt = &resolve_body["resolved_target"];
    assert_eq!(rt["environment_id"], target_env);
    assert_eq!(rt["instance_id"], "opencode-work");
    assert_eq!(rt["system_account"], "dev_os");
    assert_eq!(rt["directory"], "/workspace/repo");
    assert_eq!(rt["canonical_directory"], "/workspace/repo");
    assert_eq!(rt["provider_id"], "anthropic");
    assert_eq!(rt["model_id"], "claude-sonnet");
    assert_eq!(rt["variant"], "");
    assert_eq!(rt["tool"], "opencode");
    assert_eq!(rt["status"], "online");
    assert_eq!(rt["connection_generation"], target_gen);
    assert_eq!(rt["supports_delegation"], true);
    assert!(is_valid_catalog_digest(
        rt["catalog_digest"].as_str().unwrap()
    ));
    assert_eq!(rt["capabilities"]["tool_source"], "projection");
    assert_eq!(
        rt["capabilities"]["interactions"]["permission"],
        json!({"state": "supported", "source": "probe"})
    );
    assert_eq!(
        rt["capabilities"]["supports_config_options"],
        json!({"state": "blocked", "source": "unknown"})
    );
    assert!(rt["capabilities"].get("config_options").is_none());

    // HTTP POST /api/delegations with target_handle -> 1 child, 1 DelegationSubmit, 0 handle leakage.
    let create_resp = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g1-http-handle-1")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": http_handle,
            "task_text": "Run unit tests",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), 202);
    let create_body: Value = create_resp.json().await.unwrap();
    assert_eq!(create_body["target_snapshot"]["environment_id"], target_env);
    assert_eq!(
        create_body["target_snapshot"]["canonical_directory"],
        "/workspace/repo"
    );
    assert_eq!(target.submit_count.load(Ordering::SeqCst), 1);

    // 2. Real WSS delegation_target_resolve -> delegation_target_resolved -> delegation_call(target_handle).
    let wss_resolve = DelegationTargetResolve {
        message_type: DELEGATION_TARGET_RESOLVE_TYPE.into(),
        call_id: "call_g1_resolve_0123456789ab".into(),
        parent_session_id: parent_ses.into(),
        target: target_spec(&target_env),
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&wss_resolve).unwrap().into(),
        ))
        .await
        .unwrap();
    let resolved_raw = next_ws_json(&mut parent_ws).await;
    assert_eq!(resolved_raw["type"], DELEGATION_TARGET_RESOLVED_TYPE);
    let resolved_frame: DelegationTargetResolved = serde_json::from_value(resolved_raw).unwrap();
    validate_delegation_target_resolved(&resolved_frame).unwrap();
    assert!(resolved_frame.ok);
    assert_eq!(resolved_frame.environment_id, parent_env);
    assert_eq!(resolved_frame.connection_generation, parent_gen);
    let wss_handle = resolved_frame.target_handle.unwrap();
    assert!(is_valid_delegation_target_handle(&wss_handle));

    let wss_create = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_g1_create_0123456789abc".into(),
        environment_id: parent_env.clone(),
        connection_generation: parent_gen,
        parent_session_id: parent_ses.into(),
        expected_system_account: "owner_os".into(),
        action: DelegationCallAction::DelegateTask,
        request_key: Some("g1-wss-handle-1".into()),
        fingerprint: None,
        delegation_id: None,
        target: None,
        target_handle: Some(wss_handle.clone()),
        task_text: Some("Run WSS handle task".into()),
        wait_timeout_secs: Some(0),
        references: None,
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&wss_create).unwrap().into(),
        ))
        .await
        .unwrap();
    let result_raw = next_ws_json(&mut parent_ws).await;
    assert_eq!(result_raw["type"], DELEGATION_RESULT_TYPE);
    let result_frame: DelegationResult = serde_json::from_value(result_raw).unwrap();
    validate_delegation_result(&result_frame).unwrap();
    assert!(result_frame.ok);
    assert!(result_frame.delegation_id.is_some());
    assert_eq!(target.submit_count.load(Ordering::SeqCst), 2);

    // Verify DelegationSubmit DTOs never contain either handle plaintext.
    {
        let b = target.behavior.lock().unwrap();
        assert_eq!(b.received_submits.len(), 2);
        for sub in &b.received_submits {
            let wire = serde_json::to_string(sub).unwrap();
            assert!(!wire.contains(&http_handle));
            assert!(!wire.contains(&wss_handle));
        }
    }

    // Group 1 SQLite row proof: each delegation created at most 1 delegation row,
    // 1 unique child_session_id, and 1 unique child_request_id!
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let http_dlg_id = create_body["delegation_id"].as_str().unwrap();
        let wss_dlg_id = result_frame.delegation_id.as_deref().unwrap();
        assert_ne!(http_dlg_id, wss_dlg_id);
        let (total_rows, distinct_children, distinct_reqs): (i64, i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT child_session_id), COUNT(DISTINCT child_request_id)
                 FROM delegations WHERE parent_session_id = ?1",
                params![parent_ses],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(total_rows, 2);
        assert_eq!(distinct_children, 2);
        assert_eq!(distinct_reqs, 2);
        for dlg_id in [http_dlg_id, wss_dlg_id] {
            let per_dlg_rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM delegations WHERE id = ?1",
                    params![dlg_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(per_dlg_rows, 1);
            let child_ses: String = conn
                .query_row(
                    "SELECT child_session_id FROM delegations WHERE id = ?1",
                    params![dlg_id],
                    |r| r.get(0),
                )
                .unwrap();
            let chat_session_rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM chat_sessions WHERE id = ?1",
                    params![&child_ses],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                chat_session_rows <= 1,
                "each delegation must materialize at most 1 child chat_session row"
            );
        }
    }
    target.task.abort();
}

#[tokio::test]
async fn group2_forged_tampered_unknown_field_label_only_and_dual_target_handle_rejected_zero_submit()
 {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "box", "dev_os").await;
    let parent_ses = "ses_g2_parent_0123456789abcd";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &env_id,
        "opencode-work",
        "/workspace/repo",
    );
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let target = spawn_target_daemon(
        ws,
        TargetBehavior::new(&env_id, "dev_os", ready.connection_generation.unwrap()),
    );

    // 1. Resolve with unknown field (including forbidden request_key) -> 400 invalid_request.
    let bad_resolve = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": target_spec_json(&env_id),
            "request_key": "must-reject"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resolve.status(), 400);
    assert_eq!(
        bad_resolve.json::<Value>().await.unwrap()["error"],
        "invalid_request"
    );

    // 2. Label-only / missing fields -> 400 invalid_request.
    let label_only = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": {"device_name": "box", "tool": "opencode"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(label_only.status(), 400);

    // 3. Create with BOTH target and target_handle -> 400 invalid_request.
    let valid_fmt_handle = format!("th_{}", "A".repeat(43));
    let both = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g2-both")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": target_spec_json(&env_id),
            "target_handle": valid_fmt_handle,
            "task_text": "nope",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(both.status(), 400);

    // 4. Create with NEITHER target nor target_handle -> 400 invalid_request.
    let neither = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g2-neither")
        .json(&json!({
            "parent_session_id": parent_ses,
            "task_text": "nope",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(neither.status(), 400);

    // 5. Forged valid-format handle -> 404 not_found.
    let forged = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g2-forged")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": valid_fmt_handle,
            "task_text": "nope",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), 404);
    assert_eq!(forged.json::<Value>().await.unwrap()["error"], "not_found");

    // 6. Malformed handle format -> 400 invalid_request.
    let bad_fmt = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g2-badfmt")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": "th_not_46_chars",
            "task_text": "nope",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_fmt.status(), 400);

    // 7. Unknown field on create -> 400 invalid_request.
    let unknown_field = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g2-unknown")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": valid_fmt_handle,
            "task_text": "nope",
            "references": [],
            "canonical_directory": "/evil"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_field.status(), 400);

    // 8. Malformed WSS `delegation_target_resolve` frame (unknown field `request_key` &
    //    missing required field): strict schema drop produces 0 ACK/reply, 0 submit, and
    //    keeps connection alive for subsequent valid frames.
    let (parent_env, parent_cred) = pair_daemon(
        &server,
        &client,
        &cookie,
        &csrf,
        "parent-mal-box",
        "owner_os",
    )
    .await;
    let mal_parent_ses = "ses_g2_mal_parent_0123456789";
    seed_parent_session(
        &fixture.db,
        mal_parent_ses,
        1,
        &parent_env,
        "opencode-parent",
        "/parent",
    );
    let (mut parent_ws, _parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let malformed_resolve = json!({
        "type": DELEGATION_TARGET_RESOLVE_TYPE,
        "call_id": "call_g2_malformed_0123456789",
        "parent_session_id": mal_parent_ses,
        "target": target_spec_json(&env_id),
        "request_key": "forbidden_unknown_field"
    });
    parent_ws
        .send(WsMessage::Text(malformed_resolve.to_string().into()))
        .await
        .unwrap();
    // Follow immediately with a valid `delegation_target_resolve`: the first reply
    // received MUST be for the valid call_id (proving 0 ACK/reply for malformed frame).
    let valid_resolve = DelegationTargetResolve {
        message_type: DELEGATION_TARGET_RESOLVE_TYPE.into(),
        call_id: "call_g2_valid_after_mal_0123".into(),
        parent_session_id: mal_parent_ses.into(),
        target: target_spec(&env_id),
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&valid_resolve).unwrap().into(),
        ))
        .await
        .unwrap();
    let reply = next_ws_json(&mut parent_ws).await;
    assert_eq!(reply["type"], DELEGATION_TARGET_RESOLVED_TYPE);
    assert_eq!(reply["call_id"], "call_g2_valid_after_mal_0123");
    assert_eq!(reply["ok"], true);

    assert_eq!(target.submit_count.load(Ordering::SeqCst), 0);
    target.task.abort();
}

#[tokio::test]
async fn group3_cross_owner_parent_token_account_model_tool_and_binding_mismatch() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "box", "dev_os").await;

    let ses_a = "ses_g3_parent_a_0123456789ab";
    let ses_b = "ses_g3_parent_b_0123456789ab";
    seed_parent_session(
        &fixture.db,
        ses_a,
        1,
        &env_id,
        "opencode-work",
        "/workspace/repo",
    );
    seed_parent_session(
        &fixture.db,
        ses_b,
        1,
        &env_id,
        "opencode-work",
        "/workspace/repo",
    );

    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let target = spawn_target_daemon(
        ws,
        TargetBehavior::new(&env_id, "dev_os", ready.connection_generation.unwrap()),
    );

    // Create two distinct Bearer tokens with Delegation + WriteSessions.
    let (_tok1_id, tok1_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "tok1",
        json!(["delegation", "write_sessions", "read_targets"]),
    )
    .await;
    let (_tok2_id, tok2_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "tok2",
        json!(["delegation", "write_sessions", "read_targets"]),
    )
    .await;

    // Resolve with token 1 on ses_a.
    let res = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Authorization", format!("Bearer {tok1_secret}"))
        .json(&json!({
            "parent_session_id": ses_a,
            "target": target_spec_json(&env_id)
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let handle = res.json::<Value>().await.unwrap()["target_handle"]
        .as_str()
        .unwrap()
        .to_owned();

    // Cross-token (token 2 trying to redeem token 1's handle) -> 409 binding_mismatch.
    let cross_tok = client
        .post(server.url("/api/delegations"))
        .header("Authorization", format!("Bearer {tok2_secret}"))
        .header("Idempotency-Key", "g3-cross-tok")
        .json(&json!({
            "parent_session_id": ses_a,
            "target_handle": handle,
            "task_text": "cross token",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_tok.status(), 409);
    assert_eq!(
        cross_tok.json::<Value>().await.unwrap()["error"],
        "binding_mismatch"
    );

    // Cross-principal (browser trying to redeem token 1's handle) -> 409 binding_mismatch.
    let cross_principal = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g3-cross-principal")
        .json(&json!({
            "parent_session_id": ses_a,
            "target_handle": handle,
            "task_text": "cross principal",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_principal.status(), 409);
    assert_eq!(
        cross_principal.json::<Value>().await.unwrap()["error"],
        "binding_mismatch"
    );

    // Cross-parent (token 1 trying to redeem ses_a's handle on ses_b) -> 409 binding_mismatch.
    let cross_parent = client
        .post(server.url("/api/delegations"))
        .header("Authorization", format!("Bearer {tok1_secret}"))
        .header("Idempotency-Key", "g3-cross-parent")
        .json(&json!({
            "parent_session_id": ses_b,
            "target_handle": handle,
            "task_text": "cross parent",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_parent.status(), 409);
    assert_eq!(
        cross_parent.json::<Value>().await.unwrap()["error"],
        "binding_mismatch"
    );

    // Wrong system_account -> 409 execution_account_mismatch.
    let mut wrong_acct = target_spec_json(&env_id);
    wrong_acct["system_account"] = json!("wrong_os");
    let r_acct = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_a, "target": wrong_acct}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_acct.status(), 409);
    assert_eq!(
        r_acct.json::<Value>().await.unwrap()["error"],
        "execution_account_mismatch"
    );

    // Unknown model/variant -> HTTP 422 model_unavailable.
    let mut bad_model = target_spec_json(&env_id);
    bad_model["model_id"] = json!("nonexistent-model");
    let r_model = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_a, "target": bad_model}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_model.status(), 422);
    assert_eq!(
        r_model.json::<Value>().await.unwrap()["error"],
        "model_unavailable"
    );

    // supports_delegation = false -> 422 capability_unsupported.
    target.behavior.lock().unwrap().supports_delegation = false;
    let r_unsup = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_a, "target": target_spec_json(&env_id)}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_unsup.status(), 422);
    assert_eq!(
        r_unsup.json::<Value>().await.unwrap()["error"],
        "capability_unsupported"
    );
    target.behavior.lock().unwrap().supports_delegation = true;

    // --- Full Group 3 mismatch matrix (second account owner, env, instance, directory/canonical,
    //     provider, variant, tool cache mismatch, unknown tool, ValidationFailed projection) ---
    // Seed a second account `bob` (account_id = 2) with full capabilities.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let pw_hash: String = conn
            .query_row("SELECT password_hash FROM accounts WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO accounts (id, username, password_hash, capabilities, created_at)
             VALUES (2, 'bob', ?1, ?2, 100)",
            params![
                pw_hash,
                serde_json::to_string(&[
                    "read_targets",
                    "write_sessions",
                    "control_stop",
                    "files",
                    "delegation"
                ])
                .unwrap()
            ],
        )
        .unwrap();
    }
    let (bob_cookie, bob_csrf) = login_ok(&server, &client, "bob", &fixture.password).await;
    let (bob_env, _bob_cred) = pair_daemon(
        &server,
        &client,
        &bob_cookie,
        &bob_csrf,
        "bob-box",
        "bob_os",
    )
    .await;
    let bob_ses = "ses_g3_bob_parent_0123456789";
    seed_parent_session(
        &fixture.db,
        bob_ses,
        2,
        &bob_env,
        "opencode-work",
        "/workspace/repo",
    );

    // 1. Cross-account owner: bob cannot resolve against account 1's parent_session_id or env_id!
    let bob_cross_parent = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &bob_cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &bob_csrf)
        .json(&json!({"parent_session_id": ses_a, "target": target_spec_json(&env_id)}))
        .send()
        .await
        .unwrap();
    assert_eq!(bob_cross_parent.status(), 404);
    // bob with bob's own parent_session_id trying to resolve account 1's target environment -> 404 not_found!
    let bob_cross_env = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &bob_cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &bob_csrf)
        .json(&json!({"parent_session_id": bob_ses, "target": target_spec_json(&env_id)}))
        .send()
        .await
        .unwrap();
    assert_eq!(bob_cross_env.status(), 404);
    // bob trying to redeem account 1's handle on bob's parent_session -> 409 binding_mismatch!
    let bob_redeem_a = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &bob_cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &bob_csrf)
        .header("Idempotency-Key", "g3-bob-redeem-a")
        .json(&json!({
            "parent_session_id": bob_ses,
            "target_handle": handle,
            "task_text": "cross account redeem",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bob_redeem_a.status(), 409);
    assert_eq!(
        bob_redeem_a.json::<Value>().await.unwrap()["error"],
        "binding_mismatch"
    );

    // 2. Wrong environment_id -> 404 not_found.
    let mut wrong_env = target_spec_json(&env_id);
    wrong_env["environment_id"] = json!("env_nonexistent_012345");
    let r_env = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_b, "target": wrong_env}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_env.status(), 404);

    // 3. Wrong instance_id (invalid format -> 400; mismatched projection instance_id -> 422 ValidationFailed!).
    let mut bad_inst_fmt = target_spec_json(&env_id);
    bad_inst_fmt["instance_id"] = json!("bad instance with spaces");
    let r_inst_fmt = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_b, "target": bad_inst_fmt}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_inst_fmt.status(), 400);

    // 4. Wrong/relative directory (control char -> 400; non-absolute canonical returned by daemon -> rejected!).
    let mut ctrl_dir = target_spec_json(&env_id);
    ctrl_dir["directory"] = json!("/work\n/evil");
    let r_ctrl_dir = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_b, "target": ctrl_dir}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_ctrl_dir.status(), 400);

    target.behavior.lock().unwrap().canonical_directory = "relative/non-abs".into();
    let mut rel_dir = target_spec_json(&env_id);
    rel_dir["directory"] = json!("relative/non-abs");
    let r_rel_canon = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_b, "target": rel_dir}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_rel_canon.status(), 409);
    assert_eq!(
        r_rel_canon.json::<Value>().await.unwrap()["error"],
        "target_unavailable"
    );
    target.behavior.lock().unwrap().canonical_directory = "/workspace/repo".into();

    // 5. Wrong provider_id & wrong variant -> 422 model_unavailable.
    {
        let mut b = target.behavior.lock().unwrap();
        b.models = vec![TargetModelView {
            provider_id: "anthropic".into(),
            id: "claude-sonnet".into(),
            name: "Claude Sonnet".into(),
            variants: vec!["low".into(), "high".into()],
            tools: true,
        }];
    }
    let mut wrong_prov = target_spec_json(&env_id);
    wrong_prov["provider_id"] = json!("openai");
    wrong_prov["variant"] = json!("high");
    let r_prov = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_b, "target": wrong_prov}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_prov.status(), 422);
    assert_eq!(
        r_prov.json::<Value>().await.unwrap()["error"],
        "model_unavailable"
    );

    let mut wrong_var = target_spec_json(&env_id);
    wrong_var["variant"] = json!("ultra");
    let r_var = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_b, "target": wrong_var}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_var.status(), 422);
    assert_eq!(
        r_var.json::<Value>().await.unwrap()["error"],
        "model_unavailable"
    );

    // Use a fresh parent session ses_c so we don't hit the 8/60s per-parent rate cap.
    let ses_c = "ses_g3_parent_c_0123456789ab";
    seed_parent_session(
        &fixture.db,
        ses_c,
        1,
        &env_id,
        "opencode-work",
        "/workspace/repo",
    );

    // 6. Populate `list_instances` tool cache as `opencode`, then return projection with mismatched
    //    tool `claude_code` -> 422 capability_unsupported!
    let list_r = client
        .get(server.url(&format!("/api/environments/{env_id}/instances")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(list_r.status(), 200);
    target.behavior.lock().unwrap().capabilities_mode = CapabilitiesWireMode::PresentValid {
        tool: "claude_code".into(),
    };
    let mut valid_var = target_spec_json(&env_id);
    valid_var["variant"] = json!("high");
    let r_tool_mismatch = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_c, "target": valid_var}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_tool_mismatch.status(), 422);
    assert_eq!(
        r_tool_mismatch.json::<Value>().await.unwrap()["error"],
        "capability_unsupported"
    );

    // 7. Unknown tool in projection -> 422 capability_unsupported!
    target.behavior.lock().unwrap().capabilities_mode = CapabilitiesWireMode::PresentValid {
        tool: "evil_unknown_tool".into(),
    };
    let r_unknown_tool = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_c, "target": valid_var}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_unknown_tool.status(), 422);
    assert_eq!(
        r_unknown_tool.json::<Value>().await.unwrap()["error"],
        "capability_unsupported"
    );

    // 8. Structurally valid `TargetCapabilityProjection` JSON that FAILS
    //    `validate_target_capability_projection` (`ValidationFailed`: mismatched `connection_generation`
    //    and mismatched `instance_id` inside projection) -> 422 capability_unsupported!
    let bad_gen_proj = serde_json::to_value(valid_projection(
        "opencode",
        "opencode-work",
        ready.connection_generation.unwrap() + 99,
    ))
    .unwrap();
    target.behavior.lock().unwrap().capabilities_mode =
        CapabilitiesWireMode::PresentInvalidRaw(bad_gen_proj);
    let r_val_fail_gen = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_c, "target": valid_var}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_val_fail_gen.status(), 422);
    assert_eq!(
        r_val_fail_gen.json::<Value>().await.unwrap()["error"],
        "capability_unsupported"
    );

    let bad_inst_proj = serde_json::to_value(valid_projection(
        "opencode",
        "different-instance-id",
        ready.connection_generation.unwrap(),
    ))
    .unwrap();
    target.behavior.lock().unwrap().capabilities_mode =
        CapabilitiesWireMode::PresentInvalidRaw(bad_inst_proj);
    let r_val_fail_inst = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": ses_c, "target": valid_var}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_val_fail_inst.status(), 422);
    assert_eq!(
        r_val_fail_inst.json::<Value>().await.unwrap()["error"],
        "capability_unsupported"
    );

    // Confirm ZERO delegations persisted and ZERO submits sent across entire Group 3 matrix.
    let db_rows: i64 = Connection::open(&fixture.db)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(db_rows, 0);
    assert_eq!(target.submit_count.load(Ordering::SeqCst), 0);
    target.task.abort();
}

#[tokio::test]
async fn group4_tristate_capabilities_absent_catalog_cache_vs_present_invalid_never_falls_back() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "legacy-box", "dev_os").await;
    let parent_ses = "ses_g4_parent_0123456789abcd";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &env_id,
        "opencode-work",
        "/workspace/repo",
    );

    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let mut beh = TargetBehavior::new(&env_id, "dev_os", ready.connection_generation.unwrap());
    beh.capabilities_mode = CapabilitiesWireMode::Absent;
    let target = spawn_target_daemon(ws, beh);

    // 1. Absent capabilities WITHOUT list_instances tool cache -> 422 capability_unsupported.
    let no_cache = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": parent_ses, "target": target_spec_json(&env_id)}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_cache.status(), 422);
    assert_eq!(
        no_cache.json::<Value>().await.unwrap()["error"],
        "capability_unsupported"
    );

    // 2. Populate same-generation list_instances tool cache via GET /api/environments/{id}/instances.
    let list_resp = client
        .get(server.url(&format!("/api/environments/{env_id}/instances")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), 200);

    // Now Absent capabilities succeeds ONLY via `catalog_cache`, with all 8 entries `blocked+unknown`!
    let with_cache = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": parent_ses, "target": target_spec_json(&env_id)}))
        .send()
        .await
        .unwrap();
    assert_eq!(with_cache.status(), 200);
    let body: Value = with_cache.json().await.unwrap();
    assert_eq!(body["resolved_target"]["tool"], "opencode");
    assert_eq!(
        body["resolved_target"]["capabilities"]["tool_source"],
        "catalog_cache"
    );
    let blocked = json!({"state": "blocked", "source": "unknown"});
    assert_eq!(
        body["resolved_target"]["capabilities"]["interactions"]["permission"],
        blocked
    );
    assert_eq!(
        body["resolved_target"]["capabilities"]["interactions"]["question"],
        blocked
    );
    assert_eq!(
        body["resolved_target"]["capabilities"]["supports_interrupt"],
        blocked
    );
    assert_eq!(
        body["resolved_target"]["capabilities"]["supports_history_replay"],
        blocked
    );
    assert_eq!(
        body["resolved_target"]["capabilities"]["supports_permission_reject_message"],
        blocked
    );
    assert_eq!(
        body["resolved_target"]["capabilities"]["supports_steer"],
        blocked
    );
    assert_eq!(
        body["resolved_target"]["capabilities"]["supports_tool_injection"],
        blocked
    );
    assert_eq!(
        body["resolved_target"]["capabilities"]["supports_config_options"],
        blocked
    );

    // 3. Present-Invalid (malformed projection) EVEN WITH valid same-generation catalog tool cache
    // MUST unconditionally return 422 capability_unsupported and 0 submit!
    for bad_cap in [
        Value::Null,
        json!("not-an-object"),
        json!({"tool": "opencode", "connection_generation": "wrong-type"}),
        json!({
            "tool": "opencode",
            "instance_id": "opencode-work",
            "connection_generation": ready.connection_generation.unwrap(),
            "interactions": {
                "permission": {"state": "supported", "source": "probe"},
                "question": {"state": "blocked", "source": "probe"}
            },
            "supports_interrupt": {"state": "supported", "source": "probe"},
            "supports_history_replay": {"state": "blocked", "source": "unknown"},
            "supports_permission_reject_message": {"state": "blocked", "source": "unknown"},
            "supports_steer": {"state": "blocked", "source": "unknown"},
            "supports_tool_injection": {"state": "blocked", "source": "unknown"},
            "supports_config_options": {"state": "blocked", "source": "unknown"}
        }),
    ] {
        target.behavior.lock().unwrap().capabilities_mode =
            CapabilitiesWireMode::PresentInvalidRaw(bad_cap);
        let r = client
            .post(server.url("/api/delegations/target/resolve"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"parent_session_id": parent_ses, "target": target_spec_json(&env_id)}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 422);
        assert_eq!(
            r.json::<Value>().await.unwrap()["error"],
            "capability_unsupported"
        );
    }

    // Legacy create with present-invalid also fails 422 with 0 submit!
    let legacy_bad = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g4-legacy-malformed")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": target_spec_json(&env_id),
            "task_text": "must reject",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_bad.status(), 422);
    assert_eq!(
        legacy_bad.json::<Value>().await.unwrap()["error"],
        "capability_unsupported"
    );

    assert_eq!(target.submit_count.load(Ordering::SeqCst), 0);
    target.task.abort();
}

#[tokio::test]
async fn group5_and_group6_canonical_catalog_generation_revocation_offline_drift_and_overlimit() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "drift-box", "dev_os").await;
    let parent_ses = "ses_g56_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &env_id,
        "opencode-work",
        "/workspace/repo",
    );

    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let target = spawn_target_daemon(
        ws,
        TargetBehavior::new(&env_id, "dev_os", ready.connection_generation.unwrap()),
    );

    // Mint handle h1 under canonical C1 = /workspace/repo.
    let r1 = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": parent_ses, "target": target_spec_json(&env_id)}))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), 200);
    let h1 = r1.json::<Value>().await.unwrap()["target_handle"]
        .as_str()
        .unwrap()
        .to_owned();

    // 1. Canonical directory changes C1 -> C2 on same requested_directory -> redeem fails 409 generation_mismatch!
    target.behavior.lock().unwrap().canonical_directory = "/workspace/repo-v2".into();
    let drift_canon = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g56-drift-1")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h1,
            "task_text": "canon drifted",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(drift_canon.status(), 409);
    assert_eq!(
        drift_canon.json::<Value>().await.unwrap()["error"],
        "generation_mismatch"
    );

    // 2. Restore canonical, but mutate catalog model list (digest drift) -> 409 generation_mismatch!
    {
        let mut b = target.behavior.lock().unwrap();
        b.canonical_directory = "/workspace/repo".into();
        b.models.push(TargetModelView {
            provider_id: "openai".into(),
            id: "gpt-5".into(),
            name: "GPT-5".into(),
            variants: Vec::new(),
            tools: true,
        });
    }
    let drift_digest = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g56-digest-drift")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h1,
            "task_text": "digest drifted",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(drift_digest.status(), 409);
    assert_eq!(
        drift_digest.json::<Value>().await.unwrap()["error"],
        "generation_mismatch"
    );

    // 3. Over-limit catalog (>256 models) -> 429 limit_exceeded + Retry-After!
    {
        let mut b = target.behavior.lock().unwrap();
        b.models = (0..257)
            .map(|i| TargetModelView {
                provider_id: "anthropic".into(),
                id: format!("model-{i}"),
                name: format!("Model {i}"),
                variants: Vec::new(),
                tools: true,
            })
            .collect();
    }
    let overlimit = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": parent_ses, "target": target_spec_json(&env_id)}))
        .send()
        .await
        .unwrap();
    assert_eq!(overlimit.status(), 429);
    assert!(
        overlimit
            .headers()
            .contains_key(reqwest::header::RETRY_AFTER)
    );
    assert_eq!(
        overlimit.json::<Value>().await.unwrap()["error"],
        "limit_exceeded"
    );

    // 4. Generation drift (reconnect target daemon -> gen 2) -> h1 fails 409 generation_mismatch!
    target.task.abort();
    let (ws2, ready2) = connect_daemon(&server, &fixture, &cred).await;
    assert!(ready2.connection_generation.unwrap() > ready.connection_generation.unwrap());
    let target2 = spawn_target_daemon(
        ws2,
        TargetBehavior::new(&env_id, "dev_os", ready2.connection_generation.unwrap()),
    );
    let drift_gen = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g56-gen-drift")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h1,
            "task_text": "gen drifted",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(drift_gen.status(), 409);
    assert_eq!(
        drift_gen.json::<Value>().await.unwrap()["error"],
        "generation_mismatch"
    );

    // 5. Revoke environment -> 409 environment_revoked!
    let rev = client
        .post(server.url(&format!("/api/environments/{env_id}/revoke")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(rev.status(), 200);

    let after_revoke = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g56-revoked")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h1,
            "task_text": "after revoke",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), 409);
    assert_eq!(
        after_revoke.json::<Value>().await.unwrap()["error"],
        "environment_revoked"
    );

    assert_eq!(target2.submit_count.load(Ordering::SeqCst), 0);
    target2.task.abort();
}

#[tokio::test]
async fn group7_nested_parent_resolve_takeover_create_rejected_and_post_create_no_replay() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "nested-box", "dev_os").await;
    let root_ses = "ses_g7_root_0123456789abcdef";
    seed_parent_session(
        &fixture.db,
        root_ses,
        1,
        &env_id,
        "opencode-work",
        "/workspace/repo",
    );

    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let target = spawn_target_daemon(
        ws,
        TargetBehavior::new(&env_id, "dev_os", ready.connection_generation.unwrap()),
    );

    // Create outer delegation (epoch 1, browser controller) -> child_session_id becomes nested parent.
    let outer_resp = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g7-outer")
        .json(&json!({
            "parent_session_id": root_ses,
            "target": target_spec_json(&env_id),
            "task_text": "outer task",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(outer_resp.status(), 202);
    let outer_body: Value = outer_resp.json().await.unwrap();
    let outer_dlg_id = outer_body["delegation_id"].as_str().unwrap().to_owned();
    let nested_parent_ses = outer_body["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(outer_body["controller_epoch"], 1);

    // Browser detail distinguishes a confirmed child before opening any tree.
    for (session_id, is_child) in [(root_ses, false), (nested_parent_ses.as_str(), true)] {
        let detail = client
            .get(server.url(&format!("/api/sessions/{session_id}")))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(detail.status(), 200);
        assert_eq!(
            detail.json::<Value>().await.unwrap()["is_delegation_child"],
            is_child
        );
    }
    let missing = client
        .get(server.url("/api/sessions/ses_missing_0123456789abcdef"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert!(
        missing
            .json::<Value>()
            .await
            .unwrap()
            .get("is_delegation_child")
            .is_none()
    );

    let (_, token) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "reader",
        json!(["read_targets"]),
    )
    .await;
    let external = client
        .get(server.url(&format!("/api/sessions/{root_ses}")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(external.status(), 200);
    assert!(
        external
            .json::<Value>()
            .await
            .unwrap()
            .get("is_delegation_child")
            .is_none()
    );

    // Initial controller of a newly created delegation is ParentSession (epoch 1);
    // browser takes over (1 -> 2) to become the active controller of the nested parent.
    let take_init = client
        .post(server.url(&format!("/api/delegations/{outer_dlg_id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(take_init.status(), 200);
    assert_eq!(
        take_init.json::<Value>().await.unwrap()["controller_epoch"],
        2
    );

    // Resolve nested target handle at epoch 2.
    let res1 = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "2")
        .json(&json!({
            "parent_session_id": nested_parent_ses,
            "target": target_spec_json(&env_id)
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res1.status(), 200);
    let h_epoch2_stale = res1.json::<Value>().await.unwrap()["target_handle"]
        .as_str()
        .unwrap()
        .to_owned();

    // Takeover outer delegation (epoch 2 -> epoch 3).
    let takeover = client
        .post(server.url(&format!("/api/delegations/{outer_dlg_id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 2}))
        .send()
        .await
        .unwrap();
    assert_eq!(takeover.status(), 200);
    assert_eq!(
        takeover.json::<Value>().await.unwrap()["controller_epoch"],
        3
    );

    // Attempting to redeem epoch-2 handle MUST fail with 409 stale_controller_epoch (even if header sends 3!).
    let stale_create = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "3")
        .header("Idempotency-Key", "g7-nested-stale")
        .json(&json!({
            "parent_session_id": nested_parent_ses,
            "target_handle": h_epoch2_stale,
            "task_text": "stale nested",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_create.status(), 409);
    assert_eq!(
        stale_create.json::<Value>().await.unwrap()["error"],
        "stale_controller_epoch"
    );
    assert_eq!(target.submit_count.load(Ordering::SeqCst), 1);

    // Resolve at epoch 3 -> create succeeds -> takeover 3 -> 4 -> replaying handle returns 409 target_handle_used.
    let res2 = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "3")
        .json(&json!({
            "parent_session_id": nested_parent_ses,
            "target": target_spec_json(&env_id)
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res2.status(), 200);
    let h_epoch3 = res2.json::<Value>().await.unwrap()["target_handle"]
        .as_str()
        .unwrap()
        .to_owned();

    let ok_nested = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "3")
        .header("Idempotency-Key", "g7-nested-ok")
        .json(&json!({
            "parent_session_id": nested_parent_ses,
            "target_handle": h_epoch3,
            "task_text": "valid nested",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_nested.status(), 202);
    assert_eq!(target.submit_count.load(Ordering::SeqCst), 2);

    let takeover2 = client
        .post(server.url(&format!("/api/delegations/{outer_dlg_id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 3}))
        .send()
        .await
        .unwrap();
    assert_eq!(takeover2.status(), 200);

    let replay_after_takeover = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "4")
        .header("Idempotency-Key", "g7-nested-replay")
        .json(&json!({
            "parent_session_id": nested_parent_ses,
            "target_handle": h_epoch3,
            "task_text": "replay nested",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_after_takeover.status(), 409);
    assert_eq!(
        replay_after_takeover.json::<Value>().await.unwrap()["error"],
        "target_handle_used"
    );
    assert_eq!(target.submit_count.load(Ordering::SeqCst), 2);
    target.task.abort();
}

#[tokio::test]
async fn group8_r4_offline_idempotency_http_wss_legacy_and_handle_preserves_unused_handle() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent-r4", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target-r4", "dev_os").await;
    let parent_ses = "ses_g8_parent_0123456789abcd";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &parent_env,
        "opencode-parent",
        "/parent",
    );

    let (mut parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let parent_gen = parent_ready.connection_generation.unwrap();
    let (target_ws, target_ready) = connect_daemon(&server, &fixture, &target_cred).await;
    let target_gen = target_ready.connection_generation.unwrap();
    let target = spawn_target_daemon(
        target_ws,
        TargetBehavior::new(&target_env, "dev_os", target_gen),
    );

    // Mint two handles H1 and H2 while target is online.
    let mut handles = Vec::new();
    for _ in 0..2 {
        let r = client
            .post(server.url("/api/delegations/target/resolve"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(
                &json!({"parent_session_id": parent_ses, "target": target_spec_json(&target_env)}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        handles.push(
            r.json::<Value>().await.unwrap()["target_handle"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let (h1, h2) = (handles[0].clone(), handles[1].clone());

    // 1. Create delegation D1 via HTTP handle H1.
    let c1 = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g8-http-k1")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h1,
            "task_text": "offline idempotency test",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(c1.status(), 202);
    let d1_id = c1.json::<Value>().await.unwrap()["delegation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Create delegation D2 via legacy WSS target.
    let wss_c2 = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_g8_wss_c2_0123456789abc".into(),
        environment_id: parent_env.clone(),
        connection_generation: parent_gen,
        parent_session_id: parent_ses.into(),
        expected_system_account: "owner_os".into(),
        action: DelegationCallAction::DelegateTask,
        request_key: Some("g8-wss-k2".into()),
        fingerprint: None,
        delegation_id: None,
        target: Some(target_spec(&target_env)),
        target_handle: None,
        task_text: Some("wss offline idempotency".into()),
        wait_timeout_secs: Some(0),
        references: None,
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&wss_c2).unwrap().into(),
        ))
        .await
        .unwrap();
    let d2_reply: DelegationResult =
        serde_json::from_value(next_ws_json(&mut parent_ws).await).unwrap();
    assert!(d2_reply.ok);
    let d2_id = d2_reply.delegation_id.unwrap();

    let probes_before_offline = target.probe_count.load(Ordering::SeqCst);
    let submits_before_offline = target.submit_count.load(Ordering::SeqCst);
    assert_eq!(submits_before_offline, 2);

    // Take target OFFLINE completely!
    target.task.abort();
    // Wait briefly until environment reports offline via schedulability endpoint (polling loop, no blind sleep).
    let mut offline_confirmed = false;
    for _ in 0..50 {
        let sched = client
            .get(server.url(&format!("/api/environments/{target_env}/schedulability")))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        if sched["status"] == "offline" {
            offline_confirmed = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(offline_confirmed, "target must go offline");

    // 3. Offline HTTP retry with SAME key + unused active handle H2 -> returns D1, 0 probe, 0 submit, H2 stays ACTIVE!
    let retry_handle = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g8-http-k1")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h2,
            "task_text": "offline idempotency test",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(retry_handle.status(), 202);
    assert_eq!(
        retry_handle.json::<Value>().await.unwrap()["delegation_id"],
        d1_id
    );

    // 4. Offline HTTP retry with SAME key + DIFFERENT fingerprint (changed task_text) + H2 -> 409 idempotency_conflict, H2 STILL ACTIVE!
    let conflict_handle = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g8-http-k1")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h2,
            "task_text": "DIFFERENT TASK",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_handle.status(), 409);
    assert_eq!(
        conflict_handle.json::<Value>().await.unwrap()["error"],
        "idempotency_conflict"
    );

    // 5. Offline legacy HTTP retry with SAME key + target -> returns D1, 0 probe, 0 submit!
    let retry_legacy_http = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g8-http-k1")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": target_spec_json(&target_env),
            "task_text": "offline idempotency test",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(retry_legacy_http.status(), 202);
    assert_eq!(
        retry_legacy_http.json::<Value>().await.unwrap()["delegation_id"],
        d1_id
    );

    // 6. Offline legacy WSS retry with SAME request_key -> returns D2, 0 probe, 0 submit!
    let mut wss_retry = wss_c2.clone();
    wss_retry.call_id = "call_g8_wss_retry_0123456789".into();
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&wss_retry).unwrap().into(),
        ))
        .await
        .unwrap();
    let d2_retry: DelegationResult =
        serde_json::from_value(next_ws_json(&mut parent_ws).await).unwrap();
    assert!(d2_retry.ok);
    assert_eq!(d2_retry.delegation_id.as_deref(), Some(d2_id.as_str()));

    assert_eq!(
        target.probe_count.load(Ordering::SeqCst),
        probes_before_offline
    );
    assert_eq!(
        target.submit_count.load(Ordering::SeqCst),
        submits_before_offline
    );

    // 7. Confirm H2 is STILL active (not consumed by idempotency hit or conflict):
    // trying H2 with a NEW key while target is offline hits `environment_offline` (NOT `target_handle_used`)!
    let h2_still_active = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g8-http-k2")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h2,
            "task_text": "new task with preserved h2",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(h2_still_active.status(), 409);
    assert_eq!(
        h2_still_active.json::<Value>().await.unwrap()["error"],
        "environment_offline"
    );
}

#[tokio::test]
async fn group9_used_tampered_concurrent_double_redeem_and_restart_invalidation() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "life-box", "dev_os").await;
    let parent_ses = "ses_g9_parent_0123456789abcd";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &env_id,
        "opencode-work",
        "/workspace/repo",
    );

    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let target = spawn_target_daemon(
        ws,
        TargetBehavior::new(&env_id, "dev_os", ready.connection_generation.unwrap()),
    );

    // Mint H_concurrent and H_restart.
    let resolve_handle = || async {
        let r = client
            .post(server.url("/api/delegations/target/resolve"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"parent_session_id": parent_ses, "target": target_spec_json(&env_id)}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        r.json::<Value>().await.unwrap()["target_handle"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let h_concurrent = resolve_handle().await;
    let h_restart = resolve_handle().await;

    // 1. Tampered handle (flip last character) -> 404 not_found.
    let mut tampered = h_concurrent.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'a' { 'b' } else { 'a' });
    let r_tampered = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g9-tampered")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": tampered,
            "task_text": "tampered",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_tampered.status(), 404);

    // 2. Concurrent double redemption of H_concurrent using barrier on target's check_directory!
    let (entered, release) = {
        let mut b = target.behavior.lock().unwrap();
        b.hold_next_check = true;
        (Arc::clone(&b.check_entered), Arc::clone(&b.check_release))
    };
    let c1_fut = {
        let client = client.clone();
        let url = server.url("/api/delegations");
        let origin = server.origin();
        let cookie = cookie.clone();
        let csrf = csrf.clone();
        let h = h_concurrent.clone();
        tokio::spawn(async move {
            client
                .post(url)
                .header("Cookie", cookie)
                .header("Origin", origin)
                .header("X-CSRF-Token", csrf)
                .header("Idempotency-Key", "g9-conc-1")
                .json(&json!({
                    "parent_session_id": parent_ses,
                    "target_handle": h,
                    "task_text": "concurrent 1",
                    "wait_timeout_secs": 0,
                    "references": []
                }))
                .send()
                .await
                .unwrap()
        })
    };
    // Wait until request 1 is strictly inside the lock-free network probe (handle is `redeeming`).
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("probe 1 entered");

    // Second concurrent redemption of the SAME handle while 1st is `redeeming` -> immediate 409 target_handle_redeeming!
    let c2_resp = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g9-conc-2")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h_concurrent,
            "task_text": "concurrent 2",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(c2_resp.status(), 409);
    assert_eq!(
        c2_resp.json::<Value>().await.unwrap()["error"],
        "target_handle_redeeming"
    );

    // Release request 1 -> succeeds with 1 submit!
    release.notify_one();
    let c1_resp = c1_fut.await.unwrap();
    assert_eq!(c1_resp.status(), 202);
    assert_eq!(target.submit_count.load(Ordering::SeqCst), 1);

    // Replay after completion -> 409 target_handle_used!
    let c3_resp = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g9-replay-after-used")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h_concurrent,
            "task_text": "replay",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(c3_resp.status(), 409);
    assert_eq!(
        c3_resp.json::<Value>().await.unwrap()["error"],
        "target_handle_used"
    );

    // 3. Server restart invalidation: stop Server, start fresh Server on SAME SQLite DB.
    // #202: the persisted target generation 1 raises the restarted Server's first
    // connection generation to 2, so H_restart still returns 404 not_found!
    target.task.abort();
    drop(server);

    let server2 = fixture.start();
    let (cookie2, csrf2) = login_ok(&server2, &client, &fixture.username, &fixture.password).await;
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    assert_eq!(ready.connection_generation, Some(1));
    assert_eq!(ready2.connection_generation, Some(2));
    let target2 = spawn_target_daemon(
        ws2,
        TargetBehavior::new(&env_id, "dev_os", ready2.connection_generation.unwrap()),
    );

    let after_restart = client
        .post(server2.url("/api/delegations"))
        .header("Cookie", &cookie2)
        .header("Origin", server2.origin())
        .header("X-CSRF-Token", &csrf2)
        .header("Idempotency-Key", "g9-after-restart")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": h_restart,
            "task_text": "after restart",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(after_restart.status(), 404);
    assert_eq!(
        after_restart.json::<Value>().await.unwrap()["error"],
        "not_found"
    );
    assert_eq!(target2.submit_count.load(Ordering::SeqCst), 0);
    target2.task.abort();
}

#[tokio::test]
async fn group10_and_group12_shared_rate_ledger_three_way_429_frames_and_secret_scan() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "p429-box", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "t429-box", "dev_os").await;

    let parent_ses = "ses_g12_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &parent_env,
        "opencode-parent",
        "/parent",
    );

    let (mut parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let parent_gen = parent_ready.connection_generation.unwrap();
    let (target_ws, target_ready) = connect_daemon(&server, &fixture, &target_cred).await;
    let target = spawn_target_daemon(
        target_ws,
        TargetBehavior::new(
            &target_env,
            "dev_os",
            target_ready.connection_generation.unwrap(),
        ),
    );

    // Spend 8 shared attempts on `parent_ses` across HTTP resolve (4) + WSS resolve (4) = 8!
    let mut http_handles = Vec::new();
    for _ in 0..4 {
        let r = client
            .post(server.url("/api/delegations/target/resolve"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(
                &json!({"parent_session_id": parent_ses, "target": target_spec_json(&target_env)}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        http_handles.push(
            r.json::<Value>().await.unwrap()["target_handle"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let mut wss_handles = Vec::new();
    for i in 0..4 {
        let req = DelegationTargetResolve {
            message_type: DELEGATION_TARGET_RESOLVE_TYPE.into(),
            call_id: format!("call_g12_seed_{i:014}"),
            parent_session_id: parent_ses.into(),
            target: target_spec(&target_env),
        };
        parent_ws
            .send(WsMessage::Text(serde_json::to_string(&req).unwrap().into()))
            .await
            .unwrap();
        let raw = next_ws_json(&mut parent_ws).await;
        let frame: DelegationTargetResolved = serde_json::from_value(raw).unwrap();
        assert!(frame.ok);
        wss_handles.push(frame.target_handle.unwrap());
    }

    // Parent rate limit (8/60s) is now EXHAUSTED across HTTP & WSS!
    // Verify ALL 3 HTTP endpoints return 429 + Retry-After + {"error": "limit_exceeded"} + 0 submit:
    // (a) HTTP resolve
    let http_resolve_429 = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": parent_ses, "target": target_spec_json(&target_env)}))
        .send()
        .await
        .unwrap();
    assert_eq!(http_resolve_429.status(), 429);
    assert!(
        http_resolve_429
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|secs| secs >= 1)
    );
    assert_eq!(
        http_resolve_429.json::<Value>().await.unwrap()["error"],
        "limit_exceeded"
    );

    // (b) HTTP legacy target create
    let http_target_429 = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g12-http-target-429")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": target_spec_json(&target_env),
            "task_text": "rate limited",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(http_target_429.status(), 429);
    assert!(
        http_target_429
            .headers()
            .contains_key(reqwest::header::RETRY_AFTER)
    );
    assert_eq!(
        http_target_429.json::<Value>().await.unwrap()["error"],
        "limit_exceeded"
    );

    // (c) HTTP handle create
    let http_handle_429 = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "g12-http-handle-429")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target_handle": http_handles[0],
            "task_text": "rate limited",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(http_handle_429.status(), 429);
    assert!(
        http_handle_429
            .headers()
            .contains_key(reqwest::header::RETRY_AFTER)
    );
    assert_eq!(
        http_handle_429.json::<Value>().await.unwrap()["error"],
        "limit_exceeded"
    );

    // Verify ALL 3 WSS frame routes on REAL protocol frames (v0.5 §8.2 #12):
    // Route 1: New WSS `delegation_target_resolve` -> `delegation_target_resolved` WITH `retry_after_secs: u64`.
    let wss_resolve_429 = DelegationTargetResolve {
        message_type: DELEGATION_TARGET_RESOLVE_TYPE.into(),
        call_id: "call_g12_r1_429_0123456789".into(),
        parent_session_id: parent_ses.into(),
        target: target_spec(&target_env),
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&wss_resolve_429).unwrap().into(),
        ))
        .await
        .unwrap();
    let r1_raw = next_ws_json(&mut parent_ws).await;
    assert_eq!(r1_raw["type"], DELEGATION_TARGET_RESOLVED_TYPE);
    assert_eq!(r1_raw["ok"], false);
    assert_eq!(r1_raw["error"], "limit_exceeded");
    assert!(r1_raw["retry_after_secs"].as_u64().is_some_and(|s| s >= 1));
    assert!(r1_raw.get("target_handle").is_none());
    assert!(r1_raw.get("expires_at").is_none());
    assert!(r1_raw.get("resolved_target").is_none());
    let r1_typed: DelegationTargetResolved = serde_json::from_value(r1_raw).unwrap();
    validate_delegation_target_resolved(&r1_typed).unwrap();

    // Route 2: Legacy WSS `delegation_call(delegate_task, target)` -> STRICT `delegation_result` WITHOUT `retry_after_secs`.
    let wss_legacy_target_429 = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_g12_r2_429_0123456789".into(),
        environment_id: parent_env.clone(),
        connection_generation: parent_gen,
        parent_session_id: parent_ses.into(),
        expected_system_account: "owner_os".into(),
        action: DelegationCallAction::DelegateTask,
        request_key: Some("g12-wss-target-429".into()),
        fingerprint: None,
        delegation_id: None,
        target: Some(target_spec(&target_env)),
        target_handle: None,
        task_text: Some("rate limited target".into()),
        wait_timeout_secs: Some(0),
        references: None,
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&wss_legacy_target_429)
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    let r2_raw = next_ws_json(&mut parent_ws).await;
    assert_eq!(r2_raw["type"], DELEGATION_RESULT_TYPE);
    assert_eq!(r2_raw["ok"], false);
    assert_eq!(r2_raw["error"], "limit_exceeded");
    assert!(
        r2_raw.get("retry_after_secs").is_none(),
        "legacy delegation_result MUST NOT carry retry_after_secs: {r2_raw}"
    );
    let r2_typed: DelegationResult = serde_json::from_value(r2_raw).unwrap();
    validate_delegation_result(&r2_typed).unwrap();

    // Route 3: Legacy WSS `delegation_call(delegate_task, target_handle)` -> STRICT `delegation_result` WITHOUT `retry_after_secs`.
    let wss_legacy_handle_429 = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_g12_r3_429_0123456789".into(),
        environment_id: parent_env.clone(),
        connection_generation: parent_gen,
        parent_session_id: parent_ses.into(),
        expected_system_account: "owner_os".into(),
        action: DelegationCallAction::DelegateTask,
        request_key: Some("g12-wss-handle-429".into()),
        fingerprint: None,
        delegation_id: None,
        target: None,
        target_handle: Some(wss_handles[0].clone()),
        task_text: Some("rate limited handle".into()),
        wait_timeout_secs: Some(0),
        references: None,
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&wss_legacy_handle_429)
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    let r3_raw = next_ws_json(&mut parent_ws).await;
    assert_eq!(r3_raw["type"], DELEGATION_RESULT_TYPE);
    assert_eq!(r3_raw["ok"], false);
    assert_eq!(r3_raw["error"], "limit_exceeded");
    assert!(
        r3_raw.get("retry_after_secs").is_none(),
        "legacy delegation_result for target_handle MUST NOT carry retry_after_secs: {r3_raw}"
    );
    let r3_typed: DelegationResult = serde_json::from_value(r3_raw).unwrap();
    validate_delegation_result(&r3_typed).unwrap();

    assert_eq!(target.submit_count.load(Ordering::SeqCst), 0);

    // Also create a real delegation using a second parent + Bearer token so we can
    // scan real SQLite rows, real Web/CLI HTTP projections, error bodies, and logs!
    let ses_scan = "ses_g12_scan_0123456789abcde";
    seed_parent_session(
        &fixture.db,
        ses_scan,
        1,
        &parent_env,
        "opencode-parent",
        "/parent",
    );
    let (_tok_id, tok_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "scan-tok",
        json!(["delegation", "write_sessions", "read_targets"]),
    )
    .await;
    let scan_res = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Authorization", format!("Bearer {tok_secret}"))
        .json(&json!({
            "parent_session_id": ses_scan,
            "target": target_spec_json(&target_env)
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(scan_res.status(), 200);
    let scan_handle = scan_res.json::<Value>().await.unwrap()["target_handle"]
        .as_str()
        .unwrap()
        .to_owned();
    let scan_create = client
        .post(server.url("/api/delegations"))
        .header("Authorization", format!("Bearer {tok_secret}"))
        .header("Idempotency-Key", "g12-scan-create")
        .json(&json!({
            "parent_session_id": ses_scan,
            "target_handle": scan_handle,
            "task_text": "scan redaction check",
            "wait_timeout_secs": 0,
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(scan_create.status(), 202);
    let scan_dlg_id = scan_create.json::<Value>().await.unwrap()["delegation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Collect error response bodies (400, 404, 409, 429) and Web/CLI HTTP projections.
    let err_replay_body = client
        .post(server.url("/api/delegations"))
        .header("Authorization", format!("Bearer {tok_secret}"))
        .header("Idempotency-Key", "g12-scan-replay")
        .json(&json!({
            "parent_session_id": ses_scan,
            "target_handle": scan_handle,
            "task_text": "replay",
            "references": []
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let err_404_body = client
        .post(server.url("/api/delegations"))
        .header("Authorization", format!("Bearer {tok_secret}"))
        .header("Idempotency-Key", "g12-scan-404")
        .json(&json!({
            "parent_session_id": ses_scan,
            "target_handle": format!("th_{}", "Z".repeat(43)),
            "task_text": "unknown",
            "references": []
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let detail_proj = client
        .get(server.url(&format!("/api/delegations/{scan_dlg_id}")))
        .header("Authorization", format!("Bearer {tok_secret}"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let list_proj = client
        .get(server.url(&format!("/api/sessions/{ses_scan}/delegations")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    let all_handles: Vec<&str> = http_handles
        .iter()
        .chain(wss_handles.iter())
        .map(String::as_str)
        .chain(std::iter::once(scan_handle.as_str()))
        .collect();
    let secrets_and_sql = [
        tok_secret.as_str(),
        cookie.as_str(),
        csrf.as_str(),
        "SELECT ",
        "INSERT INTO",
        "sqlite_master",
    ];

    // 1. Scan error bodies and Web/CLI projections.
    for (label, text) in [
        ("err_replay", &err_replay_body),
        ("err_404", &err_404_body),
        ("detail_projection", &detail_proj),
        ("list_projection", &list_proj),
    ] {
        for h in &all_handles {
            assert!(!text.contains(h), "{label} leaked plaintext target_handle");
        }
        for s in &secrets_and_sql {
            assert!(!text.contains(s), "{label} leaked secret/SQL marker {s}");
        }
        assert!(
            !text.contains("Password#123456"),
            "{label} leaked account password"
        );
    }

    // 2. Scan Server logs.
    let logs_snapshot = server.logs.lock().unwrap().clone();
    for h in &all_handles {
        assert!(
            !logs_snapshot.contains(h),
            "server logs leaked plaintext target_handle"
        );
    }
    assert!(!logs_snapshot.contains(&cookie));
    assert!(!logs_snapshot.contains(&tok_secret));
    assert!(!logs_snapshot.contains(&csrf));
    assert!(!logs_snapshot.contains("Password#123456"));

    // 3. Scan REAL SQLite schema AND row contents across delegations, delegation_events,
    //    chat_sessions, and chat_events!
    let conn = Connection::open(&fixture.db).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 11);
    let schema_dump: String = conn
        .prepare("SELECT COALESCE(sql, '') FROM sqlite_master")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!schema_dump.contains("target_handle"));

    let mut row_texts: Vec<String> = Vec::new();
    for query in [
        "SELECT COALESCE(id,'') || '|' || COALESCE(request_key,'') || '|' || COALESCE(fingerprint,'') || '|' || COALESCE(task_text,'') || '|' || COALESCE(references_json,'') || '|' || COALESCE(result_summary_json,'') || '|' || COALESCE(error_code,'') FROM delegations",
        "SELECT COALESCE(event_id,'') || '|' || COALESCE(kind,'') || '|' || COALESCE(payload_json,'') FROM delegation_events",
        "SELECT COALESCE(id,'') || '|' || COALESCE(directory,'') || '|' || COALESCE(canonical_directory,'') || '|' || COALESCE(bot_snapshot,'') FROM chat_sessions",
        "SELECT COALESCE(kind,'') || '|' || COALESCE(payload,'') FROM chat_events",
    ] {
        let mut stmt = conn.prepare(query).unwrap();
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap);
        row_texts.extend(rows);
    }
    assert!(
        !row_texts.is_empty(),
        "must have real persisted SQLite rows to scan"
    );
    let joined_rows = row_texts.join("\n");
    for h in &all_handles {
        assert!(
            !joined_rows.contains(h),
            "SQLite rows leaked plaintext target_handle"
        );
    }
    for s in [&tok_secret, &cookie, &csrf] {
        assert!(
            !joined_rows.contains(s.as_str()),
            "SQLite rows leaked secret/cookie/csrf"
        );
    }

    target.task.abort();
}

#[tokio::test]
async fn group13_h01_ok_false_present_invalid_and_m03_model_unavailable_http_and_wss_e2e() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "h01-parent", "dev_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "h01-target", "dev_os").await;

    let (mut parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let parent_gen = parent_ready.connection_generation.unwrap();
    let (target_ws, target_ready) = connect_daemon(&server, &fixture, &target_cred).await;
    let target_gen = target_ready.connection_generation.unwrap();
    let target = spawn_target_daemon(
        target_ws,
        TargetBehavior::new(&target_env, "dev_os", target_gen),
    );

    // Seed list_instances tool cache (`opencode`) for target environment.
    let list_r = client
        .get(server.url(&format!("/api/environments/{target_env}/instances")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(list_r.status(), 200);

    // Fresh parent sessions per phase so we stay well within 8/60s per-parent rate limit.
    let mut ses_idx = 0usize;
    let mut next_parent_ses = || -> String {
        ses_idx += 1;
        let id = format!("ses_g13_p{ses_idx:02}_0123456789abcd");
        seed_parent_session(
            &fixture.db,
            &id,
            1,
            &parent_env,
            "opencode-work",
            "/workspace/repo",
        );
        id
    };

    let raw_sentinel = "CAP_RAW_LEAK_SENTINEL_H01_98765";
    let bad_gen_proj = serde_json::to_value(valid_projection(
        "opencode",
        "opencode-work",
        target_gen + 55,
    ))
    .unwrap();

    async fn wait_delegation_result_answering_parent_list(
        parent_ws: &mut DaemonWs,
        parent_env: &str,
    ) -> Value {
        loop {
            let msg = next_ws_json(parent_ws).await;
            if msg["type"] == "target_request" && msg["action"] == TARGET_ACTION_LIST_INSTANCES {
                let resp = json!({
                    "type": TARGET_RESPONSE_TYPE,
                    "request_id": msg["request_id"],
                    "environment_id": parent_env,
                    "action": TARGET_ACTION_LIST_INSTANCES,
                    "ok": true,
                    "instances": [],
                    "supports_delegation": false
                });
                parent_ws
                    .send(WsMessage::Text(resp.to_string().into()))
                    .await
                    .unwrap();
                continue;
            }
            return msg;
        }
    }

    // --- Part A (H-01): ok:false + PresentInvalid across HTTP & WSS ---
    for (idx, (label, err_code, bad_caps)) in [
        ("null", "invalid_directory", Value::Null),
        ("wrong_type", "invalid_directory", json!(raw_sentinel)),
        (
            "malformed",
            "query_failed",
            json!({"tool": "opencode", "raw": raw_sentinel}),
        ),
        ("invalid_projection", "invalid_directory", bad_gen_proj),
    ]
    .into_iter()
    .enumerate()
    {
        let p_ses = next_parent_ses();
        // Establish valid directory snapshot + mint handle before injecting ok:false + PresentInvalid.
        {
            let mut b = target.behavior.lock().unwrap();
            b.check_ok = true;
            b.check_error = None;
            b.capabilities_mode = CapabilitiesWireMode::PresentValid {
                tool: "opencode".into(),
            };
        }
        let seed_r = client
            .post(server.url("/api/delegations/target/resolve"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"parent_session_id": p_ses, "target": target_spec_json(&target_env)}))
            .send()
            .await
            .unwrap();
        assert_eq!(seed_r.status(), 200, "{label}: seed resolve");
        let seeded_handle = seed_r.json::<Value>().await.unwrap()["target_handle"]
            .as_str()
            .unwrap()
            .to_owned();

        // Switch target daemon to ok:false + PresentInvalid capabilities.
        {
            let mut b = target.behavior.lock().unwrap();
            b.check_ok = false;
            b.check_error = Some(err_code.to_owned());
            b.capabilities_mode = CapabilitiesWireMode::PresentInvalidRaw(bad_caps);
        }

        // 1. HTTP resolve -> 422 capability_unsupported.
        let r_http_res = client
            .post(server.url("/api/delegations/target/resolve"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"parent_session_id": p_ses, "target": target_spec_json(&target_env)}))
            .send()
            .await
            .unwrap();
        assert_eq!(r_http_res.status(), 422, "{label}: HTTP resolve");
        let r_http_res_text = r_http_res.text().await.unwrap();
        assert!(!r_http_res_text.contains(raw_sentinel), "{label}: no leak");
        assert_eq!(
            serde_json::from_str::<Value>(&r_http_res_text).unwrap()["error"],
            "capability_unsupported",
            "{label}: HTTP resolve"
        );

        // 2. On case 0 test HTTP target_handle create + WSS legacy create;
        //    on case 1 test HTTP legacy create + WSS target_handle create (keeps total <= 28/60s account rate cap).
        if idx == 0 {
            let r_http_hdl = client
                .post(server.url("/api/delegations"))
                .header("Cookie", &cookie)
                .header("Origin", server.origin())
                .header("X-CSRF-Token", &csrf)
                .header("Idempotency-Key", "g13-hdl-0")
                .json(&json!({
                    "parent_session_id": p_ses,
                    "target_handle": seeded_handle,
                    "task_text": "must reject h01",
                    "references": []
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(r_http_hdl.status(), 422, "{label}: HTTP handle create");
            assert_eq!(
                r_http_hdl.json::<Value>().await.unwrap()["error"],
                "capability_unsupported",
                "{label}: HTTP handle create"
            );

            parent_ws
                .send(WsMessage::Text(
                    json!({
                        "type": DELEGATION_CALL_TYPE,
                        "call_id": "call_g13_leg_00000000",
                        "environment_id": parent_env,
                        "connection_generation": parent_gen,
                        "parent_session_id": p_ses,
                        "expected_system_account": "dev_os",
                        "action": "delegate_task",
                        "request_key": "rk-g13-leg-0",
                        "target": target_spec_json(&target_env),
                        "task_text": "must reject h01 wss",
                        "wait_timeout_secs": 0,
                        "references": []
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let wss_leg = next_ws_json(&mut parent_ws).await;
            assert_eq!(wss_leg["type"], DELEGATION_RESULT_TYPE);
            assert_eq!(wss_leg["ok"], false, "{label}: WSS legacy create");
            assert_eq!(
                wss_leg["error"], "capability_unsupported",
                "{label}: WSS legacy create"
            );
        } else if idx == 1 {
            let r_http_leg = client
                .post(server.url("/api/delegations"))
                .header("Cookie", &cookie)
                .header("Origin", server.origin())
                .header("X-CSRF-Token", &csrf)
                .header("Idempotency-Key", "g13-leg-1")
                .json(&json!({
                    "parent_session_id": p_ses,
                    "target": target_spec_json(&target_env),
                    "task_text": "must reject h01 legacy",
                    "references": []
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(r_http_leg.status(), 422, "{label}: HTTP legacy create");
            assert_eq!(
                r_http_leg.json::<Value>().await.unwrap()["error"],
                "capability_unsupported",
                "{label}: HTTP legacy create"
            );

            // Mint a WSS handle first? Use a fresh WSS handle on a valid probe would cost 1 req;
            // instead verify WSS resolve & HTTP legacy here while WSS target_handle is covered in ProductionHarness.
        }

        // 3. WSS delegation_target_resolve -> ok:false, error: capability_unsupported.
        parent_ws
            .send(WsMessage::Text(
                json!({
                    "type": DELEGATION_TARGET_RESOLVE_TYPE,
                    "call_id": format!("call_g13_res_{idx:08}"),
                    "parent_session_id": p_ses,
                    "target": target_spec_json(&target_env)
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let wss_res = next_ws_json(&mut parent_ws).await;
        assert_eq!(wss_res["type"], DELEGATION_TARGET_RESOLVED_TYPE);
        assert_eq!(wss_res["ok"], false, "{label}: WSS resolve");
        assert_eq!(
            wss_res["error"], "capability_unsupported",
            "{label}: WSS resolve"
        );
        assert!(
            !wss_res.to_string().contains(raw_sentinel),
            "{label}: WSS no leak"
        );

        // 5. Verify old cache CANNOT fall back on subsequent ok:true + Absent probe!
        {
            let mut b = target.behavior.lock().unwrap();
            b.check_ok = true;
            b.check_error = None;
            b.capabilities_mode = CapabilitiesWireMode::Absent;
        }
        let r_no_fb = client
            .post(server.url("/api/delegations/target/resolve"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"parent_session_id": p_ses, "target": target_spec_json(&target_env)}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r_no_fb.status(),
            422,
            "{label}: subsequent Absent probe must NOT fall back to old cache"
        );
        assert_eq!(
            r_no_fb.json::<Value>().await.unwrap()["error"],
            "capability_unsupported"
        );

        // 6. WSS list_targets reflects fail-closed supports_delegation: false!
        parent_ws
            .send(WsMessage::Text(
                json!({
                    "type": DELEGATION_CALL_TYPE,
                    "call_id": format!("call_g13_lt_{idx:08}"),
                    "environment_id": parent_env,
                    "connection_generation": parent_gen,
                    "parent_session_id": p_ses,
                    "expected_system_account": "dev_os",
                    "action": "list_targets"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let lt_reply =
            wait_delegation_result_answering_parent_list(&mut parent_ws, &parent_env).await;
        assert_eq!(lt_reply["type"], DELEGATION_RESULT_TYPE);
        assert_eq!(lt_reply["ok"], true);
        let target_summary = lt_reply["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["environment_id"] == target_env)
            .expect("target env in list_targets");
        assert_eq!(
            target_summary["supports_delegation"], false,
            "{label}: list_targets must report supports_delegation=false"
        );
    }

    // --- Part B (H-01 preservation): ok:false + Absent / PresentValid -> 409 target_unavailable ---
    let p_pres = next_parent_ses();
    for (idx, mode) in [
        CapabilitiesWireMode::Absent,
        CapabilitiesWireMode::PresentValid {
            tool: "opencode".into(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        {
            let mut b = target.behavior.lock().unwrap();
            b.check_ok = false;
            b.check_error = Some("invalid_directory".into());
            b.capabilities_mode = mode;
        }
        let r_pres = client
            .post(server.url("/api/delegations/target/resolve"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"parent_session_id": p_pres, "target": target_spec_json(&target_env)}))
            .send()
            .await
            .unwrap();
        assert_eq!(r_pres.status(), 409);
        assert_eq!(
            r_pres.json::<Value>().await.unwrap()["error"],
            "target_unavailable"
        );
        parent_ws
            .send(WsMessage::Text(
                json!({
                    "type": DELEGATION_TARGET_RESOLVE_TYPE,
                    "call_id": format!("call_g13_pres_{idx:08}"),
                    "parent_session_id": p_pres,
                    "target": target_spec_json(&target_env)
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let w_pres = next_ws_json(&mut parent_ws).await;
        assert_eq!(w_pres["ok"], false);
        assert_eq!(w_pres["error"], "target_unavailable");
    }

    // --- Part C (M-03): Valid resolve -> nonexistent model invalidates snapshot & clears capability ---
    let p_m03 = next_parent_ses();
    {
        let mut b = target.behavior.lock().unwrap();
        b.check_ok = true;
        b.check_error = None;
        b.capabilities_mode = CapabilitiesWireMode::PresentValid {
            tool: "opencode".into(),
        };
    }
    let seed_m03 = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": p_m03, "target": target_spec_json(&target_env)}))
        .send()
        .await
        .unwrap();
    assert_eq!(seed_m03.status(), 200);

    // Request non-existent model via HTTP -> 422 model_unavailable.
    let mut bad_model = target_spec_json(&target_env);
    bad_model["model_id"] = json!("nonexistent-model-m03");
    let r_m03 = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": p_m03, "target": bad_model}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_m03.status(), 422);
    assert_eq!(
        r_m03.json::<Value>().await.unwrap()["error"],
        "model_unavailable"
    );

    // WSS list_targets must now fail closed (snapshot cleared, instance capability cleared).
    parent_ws
        .send(WsMessage::Text(
            json!({
                "type": DELEGATION_CALL_TYPE,
                "call_id": "call_g13_m03_lt_01234567",
                "environment_id": parent_env,
                "connection_generation": parent_gen,
                "parent_session_id": p_m03,
                "expected_system_account": "dev_os",
                "action": "list_targets"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let lt_m03 = wait_delegation_result_answering_parent_list(&mut parent_ws, &parent_env).await;
    assert_eq!(lt_m03["type"], DELEGATION_RESULT_TYPE);
    assert_eq!(lt_m03["ok"], true);
    let m03_summary = lt_m03["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["environment_id"] == target_env)
        .unwrap();
    assert_eq!(m03_summary["supports_delegation"], false);

    // WSS resolve with non-existent model -> target_unavailable.
    parent_ws
        .send(WsMessage::Text(
            json!({
                "type": DELEGATION_TARGET_RESOLVE_TYPE,
                "call_id": "call_g13_m03_wres_012345",
                "parent_session_id": p_m03,
                "target": bad_model
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let w_m03 = next_ws_json(&mut parent_ws).await;
    assert_eq!(w_m03["ok"], false);
    assert_eq!(w_m03["error"], "target_unavailable");

    // Clean recovery on valid model.
    let rec_m03 = client
        .post(server.url("/api/delegations/target/resolve"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"parent_session_id": p_m03, "target": target_spec_json(&target_env)}))
        .send()
        .await
        .unwrap();
    assert_eq!(rec_m03.status(), 200);

    // Server logs must NEVER leak raw capabilities sentinel, 0 DB rows, 0 submits!
    let logs = server.logs.lock().unwrap().clone();
    assert!(
        !logs.contains(raw_sentinel),
        "server logs leaked raw capabilities payload sentinel"
    );
    let db_rows: i64 = Connection::open(&fixture.db)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(db_rows, 0);
    assert_eq!(target.submit_count.load(Ordering::SeqCst), 0);
    target.task.abort();
}

struct LookupFixture {
    _server: TestServer,
    fixture: Fixture,
    target: TargetDaemonHarness,
    create: reqwest::RequestBuilder,
    lookup: reqwest::RequestBuilder,
}

async fn lookup_fixture() -> LookupFixture {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env, cred) = pair_daemon(&server, &client, &cookie, &csrf, "lookup", "dev_os").await;
    let parent = "ses_lookup_parent_0123456789abcd";
    seed_parent_session(
        &fixture.db,
        parent,
        1,
        &env,
        "opencode-work",
        "/workspace/repo",
    );
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let target = spawn_target_daemon(
        ws,
        TargetBehavior::new(&env, "dev_os", ready.connection_generation.unwrap()),
    );
    let post = |path| {
        client
            .post(server.url(path))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
    };
    let resolved: Value = post("/api/delegations/target/resolve")
        .json(&json!({"parent_session_id": parent, "target": target_spec_json(&env)}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let create = post("/api/delegations")
        .header("Idempotency-Key", "lost-response")
        .json(
            &json!({"parent_session_id": parent, "target_handle": resolved["target_handle"],
            "task_text":"Run checks", "wait_timeout_secs":0}),
        );
    let lookup = post("/api/delegations/lookup")
        .header("Idempotency-Key", "lost-response")
        .json(&json!({"parent_session_id":parent}));
    LookupFixture {
        _server: server,
        fixture,
        target,
        create,
        lookup,
    }
}

#[tokio::test]
async fn browser_lookup_after_response_loss() {
    let f = lookup_fixture().await;
    let created = f.create.send().await.unwrap();
    assert_eq!(created.status(), 202);
    drop(created);
    let response = f.lookup.send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let id = f.target.behavior.lock().unwrap().received_submits[0]
        .delegation_id
        .clone();
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"delegation_id":id,"state":"running"})
    );
    f.target.task.abort();
}

#[tokio::test]
async fn lookup_creation_race() {
    let f = lookup_fixture().await;
    let (entered, release) = {
        let mut target = f.target.behavior.lock().unwrap();
        target.hold_next_check = true;
        (target.check_entered.clone(), target.check_release.clone())
    };
    let creating = tokio::spawn(f.create.send());
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let pending = f.lookup.try_clone().unwrap().send().await.unwrap();
    assert_eq!(pending.status(), 404);
    assert_eq!(
        pending.json::<Value>().await.unwrap(),
        json!({"error":"not_found"})
    );
    assert_eq!(f.target.submit_count.load(Ordering::SeqCst), 0);
    release.notify_one();
    let created = creating.await.unwrap().unwrap();
    assert_eq!(created.status(), 202);
    let id = created.json::<Value>().await.unwrap()["delegation_id"].clone();
    let committed = f.lookup.send().await.unwrap();
    assert_eq!(committed.status(), 200);
    assert_eq!(
        committed.json::<Value>().await.unwrap(),
        json!({"delegation_id": id, "state":"running"})
    );
    assert_eq!(f.target.submit_count.load(Ordering::SeqCst), 1);
    f.target.task.abort();
}

#[tokio::test]
async fn lookup_no_dispatch() {
    let f = lookup_fixture().await;
    let db = Connection::open(&f.fixture.db).unwrap();
    let version = || {
        db.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    for expected in [404, 200] {
        let before = version();
        let probes = f.target.probe_count.load(Ordering::SeqCst);
        for _ in 0..3 {
            let response = f.lookup.try_clone().unwrap().send().await.unwrap();
            assert_eq!(response.status(), expected);
        }
        assert_eq!(version(), before);
        assert_eq!(
            f.target.submit_count.load(Ordering::SeqCst),
            usize::from(expected == 200)
        );
        assert_eq!(f.target.probe_count.load(Ordering::SeqCst), probes);
        if expected == 404 {
            assert_eq!(
                f.create.try_clone().unwrap().send().await.unwrap().status(),
                202
            );
        }
    }
    f.target.task.abort();
}
