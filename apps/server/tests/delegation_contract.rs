mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use clowder_protocol::{
    CHAT_ACK_TYPE, CHAT_STOP_TYPE, CHAT_SUBMIT_TYPE, ChatAck, ChatReference,
    DAEMON_WS_MAX_MESSAGE_BYTES, DELEGATION_CALL_TYPE, DELEGATION_CANCEL_ACK_TYPE,
    DELEGATION_CANCEL_TYPE, DELEGATION_EVENT_ACK_TYPE, DELEGATION_EVENT_TYPE,
    DELEGATION_RESULT_TYPE, DELEGATION_SUBMIT_ACK_TYPE, DELEGATION_SUBMIT_TYPE,
    DELEGATION_SYNC_BATCH_TYPE, DELEGATION_SYNC_DONE_TYPE, DELEGATION_SYNC_REQUEST_TYPE,
    DELEGATION_TARGET_RESOLVE_TYPE, DELEGATION_TARGET_RESOLVED_TYPE, DaemonReady,
    DelegationAuthoritativeState, DelegationCall, DelegationCallAction, DelegationCancel,
    DelegationCancelAck, DelegationCancelAckOutcome, DelegationCancelScope,
    DelegationChatReferenceWire, DelegationDaemonStatus, DelegationEventAck, DelegationEventData,
    DelegationEventFrame, DelegationFingerprintParams, DelegationPrincipalKind, DelegationResult,
    DelegationResultDeliveryState, DelegationResultSummary, DelegationState, DelegationSubmit,
    DelegationSubmitAck, DelegationSyncBatch, DelegationSyncCursor, DelegationSyncDone,
    DelegationSyncEvent, DelegationSyncRequest, DelegationSyncState, DelegationSyncStatus,
    DelegationTargetResolve, DelegationTargetResolved, DelegationTargetSpec,
    DelegationTargetStatus, DelegationTargetSummary, DelegationTerminalState,
    DelegationVerificationReason, FILE_ACTION_READ, FILE_RESPONSE_TYPE, FileContentKind,
    FileRequest, FileResponse, FileSessionBinding, GitDiffScope, MAX_DELEGATION_HTTP_BODY_BYTES,
    MAX_DELEGATION_LIST_TARGETS, MAX_DELEGATION_REFERENCE_JSON_BYTES, MAX_DELEGATION_REFERENCES,
    MAX_DELEGATION_REFERENCES_JSON_BYTES, MAX_DELEGATION_RESULT_FRAME_BYTES,
    MAX_DELEGATION_RESULT_SUMMARY_BYTES, ReferenceKind, TARGET_ACTION_CHECK_DIRECTORY,
    TARGET_ACTION_LIST_INSTANCES, TARGET_RESPONSE_TYPE, TargetInstanceView, TargetRequest,
    TargetResponse, canonical_chat_references, canonical_delegation_fingerprint_json,
    canonical_delegation_references, compare_chat_references, compute_delegation_fingerprint,
    parse_chat_references_json, validate_delegation_call, validate_delegation_cancel,
    validate_delegation_cancel_ack, validate_delegation_event_ack, validate_delegation_event_frame,
    validate_delegation_result, validate_delegation_result_summary, validate_delegation_submit,
    validate_delegation_submit_ack, validate_delegation_sync_batch, validate_delegation_sync_done,
    validate_delegation_sync_request,
};
use clowder_server::db::{SCHEMA_VERSION, Store, StoreError};
use clowder_server::delegation_db::{
    AppendDelegationEventResult, DelegationDbError, NewDelegation, StartDelegationResult,
};
use clowder_server::presence::Presence;
use clowder_server::targets::TargetBroker;
use common::*;
use futures_util::{SinkExt, StreamExt};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpSocket;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

type DaemonWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn sha256_hex_ref(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

async fn pair_daemon(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    device_name: &str,
    system_account: &str,
) -> (String, String) {
    let created = client
        .post(server.url("/api/pairing/invitations"))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let created: Value = created.json().await.unwrap();
    let invitation_id = created["invitation"]["id"].as_str().unwrap().to_owned();
    let invite = created["code"].as_str().unwrap().to_owned();

    let claimed = client
        .post(server.url("/api/daemon/pairing/claim"))
        .json(&json!({
            "invite": invite,
            "device_name": device_name,
            "system_account": system_account,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(claimed.status(), 200);
    let claimed: Value = claimed.json().await.unwrap();
    let claim_credential = claimed["claim_credential"].as_str().unwrap().to_owned();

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
        .json(&json!({ "claim_credential": claim_credential }))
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

static LAST_CONNECTED_GEN: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, u64>>,
> = std::sync::OnceLock::new();

fn record_connected_generation(env_id: &str, generation: u64) {
    LAST_CONNECTED_GEN
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(env_id.to_owned(), generation);
}

fn last_connected_generation(env_id: &str) -> u64 {
    LAST_CONNECTED_GEN
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(env_id)
        .copied()
        .unwrap_or(1)
}

fn default_test_models() -> Vec<clowder_protocol::TargetModelView> {
    vec![
        clowder_protocol::TargetModelView {
            provider_id: "anthropic".into(),
            id: "claude-sonnet".into(),
            name: "Claude Sonnet".into(),
            variants: Vec::new(),
            tools: true,
        },
        clowder_protocol::TargetModelView {
            provider_id: "openai".into(),
            id: "gpt-5".into(),
            name: "GPT-5".into(),
            variants: vec!["default".into(), "high".into()],
            tools: true,
        },
    ]
}

fn default_test_capability_projection(
    instance_id: &str,
    generation: u64,
    supports_interrupt: bool,
) -> clowder_protocol::TargetCapabilityProjection {
    use clowder_protocol::{
        CapabilityEntry, CapabilitySource, InteractionCapabilityEntries, TargetCapabilityProjection,
    };
    TargetCapabilityProjection {
        tool: "opencode".into(),
        instance_id: instance_id.to_owned(),
        connection_generation: generation.max(1),
        interactions: InteractionCapabilityEntries {
            permission: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
            question: CapabilityEntry::confirmed(true, CapabilitySource::Probe),
        },
        supports_interrupt: CapabilityEntry::confirmed(supports_interrupt, CapabilitySource::Probe),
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
    request.headers_mut().insert(
        clowder_protocol::DAEMON_CAPABILITIES_HEADER,
        clowder_protocol::DAEMON_CAPABILITY_DELEGATION_SUPPLEMENT
            .parse()
            .unwrap(),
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
    if let Some(generation) = ready.connection_generation {
        record_connected_generation(&ready.environment_id, generation);
    }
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
    assert_eq!(resp.status(), 201, "create token {name} failed");
    let body: Value = resp.json().await.unwrap();
    (
        body["token"]["id"].as_str().unwrap().to_owned(),
        body["secret"].as_str().unwrap().to_owned(),
    )
}

fn set_owner_capabilities(db: &Path, account_id: i64, capabilities: &[&str]) {
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "UPDATE accounts SET capabilities = ?1 WHERE id = ?2",
        params![serde_json::to_string(capabilities).unwrap(), account_id],
    )
    .unwrap();
}

#[derive(Clone)]
struct FakeTargetConfig {
    env_id: String,
    system_account: String,
    instance_id: String,
    canonical_directory: String,
    supports_delegation: bool,
    accept_submit: bool,
    reject_error: Option<String>,
    emit_terminal: bool,
    terminal_summary: Option<DelegationResultSummary>,
}

/// Spawn a fake target Daemon responding to `target_request`, `delegation_submit`,
/// and `ping` frames. Returns received submit counter and join handle.
fn spawn_fake_target_daemon(
    ws: DaemonWs,
    cfg: FakeTargetConfig,
) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    spawn_fake_target_observing_ack(ws, cfg, None)
}

fn spawn_fake_target_observing_ack(
    mut ws: DaemonWs,
    cfg: FakeTargetConfig,
    mut receipt: Option<tokio::sync::oneshot::Sender<DelegationEventAck>>,
) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let submit_count = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&submit_count);
    let handle = tokio::spawn(async move {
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
            match val.get("type").and_then(|v| v.as_str()) {
                Some("target_request") => {
                    let req: TargetRequest = serde_json::from_value(val).unwrap();
                    let resp = if req.action == TARGET_ACTION_LIST_INSTANCES {
                        TargetResponse {
                            bot_memory_proof: None,
                            supports_bot_prompt: false,
                            message_type: TARGET_RESPONSE_TYPE.into(),
                            request_id: req.request_id,
                            environment_id: cfg.env_id.clone(),
                            action: req.action,
                            ok: true,
                            instances: vec![TargetInstanceView {
                                supports_bot_prompt: false,
                                id: cfg.instance_id.clone(),
                                tool: "opencode".into(),
                                tool_label: "OpenCode".into(),
                                system_account: cfg.system_account.clone(),
                                status: "available".into(),
                                supports_delegation: cfg.supports_delegation,
                            }],
                            instance_id: None,
                            directory: None,
                            canonical_directory: None,
                            models: Vec::new(),
                            interactions: Vec::new(),
                            supports_interrupt: true,
                            supports_delegation: cfg.supports_delegation,
                            capabilities: None,
                            error: None,
                        }
                    } else {
                        let account_ok = req.expected_system_account.as_deref()
                            == Some(cfg.system_account.as_str());
                        let env_ok = req.environment_id == cfg.env_id;
                        TargetResponse {
                            bot_memory_proof: None,
                            supports_bot_prompt: false,
                            message_type: TARGET_RESPONSE_TYPE.into(),
                            request_id: req.request_id,
                            environment_id: cfg.env_id.clone(),
                            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
                            ok: account_ok && env_ok,
                            instances: Vec::new(),
                            instance_id: req.instance_id,
                            directory: req.directory,
                            canonical_directory: (account_ok && env_ok)
                                .then(|| cfg.canonical_directory.clone()),
                            models: default_test_models(),
                            interactions: vec!["permission".into()],
                            supports_interrupt: true,
                            supports_delegation: cfg.supports_delegation,
                            capabilities: (account_ok && env_ok).then(|| {
                                default_test_capability_projection(
                                    &cfg.instance_id,
                                    last_connected_generation(&cfg.env_id),
                                    true,
                                )
                            }),
                            error: if !env_ok {
                                Some("environment_mismatch".into())
                            } else if !account_ok {
                                Some("execution_account_mismatch".into())
                            } else {
                                None
                            },
                        }
                    };
                    let _ = ws
                        .send(WsMessage::Text(
                            serde_json::to_string(&resp).unwrap().into(),
                        ))
                        .await;
                }
                Some(DELEGATION_SUBMIT_TYPE) => {
                    count_clone.fetch_add(1, Ordering::SeqCst);
                    let submit: DelegationSubmit = serde_json::from_value(val).unwrap();
                    let env_ok = submit.environment_id == cfg.env_id;
                    let acct_ok = submit.expected_system_account == cfg.system_account;
                    let ok = cfg.accept_submit && env_ok && acct_ok;
                    let error = if !env_ok {
                        Some("environment_mismatch".into())
                    } else if !acct_ok {
                        Some("execution_account_mismatch".into())
                    } else if !cfg.accept_submit {
                        cfg.reject_error
                            .clone()
                            .or_else(|| Some("target_unavailable".into()))
                    } else {
                        None
                    };
                    let ack = DelegationSubmitAck {
                        message_type: DELEGATION_SUBMIT_ACK_TYPE.into(),
                        delegation_id: submit.delegation_id.clone(),
                        child_request_id: submit.child_request_id.clone(),
                        child_session_id: submit.child_session_id.clone(),
                        environment_id: cfg.env_id.clone(),
                        connection_generation: submit.connection_generation,
                        ok,
                        error,
                        interactions: vec!["permission".into()],
                        supports_interrupt: true,
                        supports_delegation: cfg.supports_delegation,
                    };
                    let _ = ws
                        .send(WsMessage::Text(serde_json::to_string(&ack).unwrap().into()))
                        .await;
                    if ok && cfg.emit_terminal {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        let ev = DelegationEventFrame {
                            message_type: DELEGATION_EVENT_TYPE.into(),
                            delegation_id: submit.delegation_id.clone(),
                            child_request_id: submit.child_request_id.clone(),
                            child_session_id: submit.child_session_id.clone(),
                            environment_id: cfg.env_id.clone(),
                            connection_generation: submit.connection_generation,
                            event_id: format!("{}:1", submit.child_request_id),
                            daemon_seq: 1,
                            event: DelegationEventData::Terminal {
                                state: DelegationTerminalState::Succeeded,
                                error_code: None,
                                summary: cfg.terminal_summary.clone().or_else(|| {
                                    Some(DelegationResultSummary {
                                        text: "Child completed cleanly".into(),
                                        truncated: false,
                                        error_code: None,
                                    })
                                }),
                            },
                        };
                        let _ = ws
                            .send(WsMessage::Text(serde_json::to_string(&ev).unwrap().into()))
                            .await;
                    }
                }
                Some(DELEGATION_EVENT_ACK_TYPE) => {
                    if let Some(tx) = receipt.take() {
                        tx.send(serde_json::from_value(val).unwrap()).unwrap();
                    }
                }
                _ => {}
            }
        }
    });
    (submit_count, handle)
}

fn spawn_fake_parent_file_responder(
    mut ws: DaemonWs,
    env_id: String,
    generation: u64,
    file_path: String,
    file_content: String,
) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let read_count = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&read_count);
    let digest = sha256_hex_ref(file_content.as_bytes());
    let handle = tokio::spawn(async move {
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
            if val.get("type").and_then(|v| v.as_str()) == Some("file_request") {
                count_clone.fetch_add(1, Ordering::SeqCst);
                let req: FileRequest = serde_json::from_value(val).unwrap();
                let resp = if req.action == FILE_ACTION_READ && req.path == file_path {
                    FileResponse {
                        message_type: FILE_RESPONSE_TYPE.into(),
                        request_id: req.request_id,
                        session_id: req.session_id,
                        environment_id: env_id.clone(),
                        instance_id: req.instance_id,
                        connection_generation: generation,
                        root: req.root,
                        action: req.action,
                        path: req.path,
                        ok: true,
                        complete: true,
                        truncated: false,
                        truncation_reason: None,
                        content_kind: Some(FileContentKind::Text),
                        nodes: Vec::new(),
                        content: Some(file_content.clone()),
                        size_bytes: Some(file_content.len() as u64),
                        digest: Some(digest.clone()),
                        error: None,
                    }
                } else {
                    FileResponse {
                        message_type: FILE_RESPONSE_TYPE.into(),
                        request_id: req.request_id,
                        session_id: req.session_id,
                        environment_id: env_id.clone(),
                        instance_id: req.instance_id,
                        connection_generation: generation,
                        root: req.root,
                        action: req.action,
                        path: req.path,
                        ok: false,
                        complete: false,
                        truncated: false,
                        truncation_reason: None,
                        content_kind: None,
                        nodes: Vec::new(),
                        content: None,
                        size_bytes: None,
                        digest: None,
                        error: Some("file_not_found".into()),
                    }
                };
                let _ = ws
                    .send(WsMessage::Text(
                        serde_json::to_string(&resp).unwrap().into(),
                    ))
                    .await;
            }
        }
    });
    (read_count, handle)
}

fn target_body(env_id: &str, system_account: &str, directory: &str) -> Value {
    json!({
        "environment_id": env_id,
        "instance_id": "opencode-work",
        "system_account": system_account,
        "directory": directory,
        "provider_id": "anthropic",
        "model_id": "claude-sonnet",
        "variant": "",
    })
}

fn make_file_reference_json(binding: FileSessionBinding, path: &str, digest: &str) -> Value {
    json!({
        "kind": "file",
        "path": path,
        "digest": digest,
        "binding": binding,
        "diff_scope": null,
        "baseline": null,
    })
}

fn seed_account_and_env(
    db: &Path,
    account_id: i64,
    username: &str,
    env_id: &str,
    system_account: &str,
) {
    let conn = Connection::open(db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO accounts (id, username, password_hash, created_at)
         VALUES (?1, ?2, 'hash', 1)",
        params![account_id, username],
    )
    .unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO environments (id, name, created_at) VALUES (?1, 'devbox', 1)",
        params![env_id],
    )
    .unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO environment_identities
            (environment_id, device_name, system_account, status, created_at)
         VALUES (?1, 'devbox', ?2, 'active', 1)",
        params![env_id, system_account],
    )
    .unwrap();
    let mut hasher = sha2::Sha256::new();
    use sha2::Digest as _;
    hasher.update(format!("{account_id}:{env_id}").as_bytes());
    let tok_hash = hasher.finalize().to_vec();
    let inv_id = format!("pair_{env_id}");
    conn.execute(
        "INSERT OR IGNORE INTO pairing_invitations
            (id, token_hash, created_by_account_id, created_at, expires_at, status,
             device_name, system_account, consumed_at, environment_id)
         VALUES (?1, ?2, ?3, 1, 9999999999, 'consumed', 'devbox', ?4, 2, ?5)",
        params![inv_id, tok_hash, account_id, system_account, env_id],
    )
    .unwrap();
}

// =========================================================================
// 1. Protocol 11 frames & nested DTOs roundtrip + bounds
// =========================================================================
#[test]
fn delegation_protocol_all_11_frames_and_nested_dtos_roundtrip_and_bounds() {
    let call = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_0123456789abcdef0123456".into(),
        environment_id: "env_parent0123456789".into(),
        connection_generation: 2,
        parent_session_id: "ses_parent0123456789abcdef01".into(),
        expected_system_account: "owneruser".into(),
        action: DelegationCallAction::ListTargets,
        request_key: None,
        fingerprint: None,
        delegation_id: None,
        target: None,
        target_handle: None,
        task_text: None,
        wait_timeout_secs: None,
        references: None,
    };
    validate_delegation_call(&call).unwrap();
    assert_eq!(
        serde_json::from_str::<DelegationCall>(&serde_json::to_string(&call).unwrap()).unwrap(),
        call
    );

    let result = DelegationResult {
        message_type: DELEGATION_RESULT_TYPE.into(),
        call_id: call.call_id.clone(),
        environment_id: call.environment_id.clone(),
        connection_generation: 2,
        parent_session_id: call.parent_session_id.clone(),
        ok: true,
        delegation_id: None,
        state: None,
        result_delivery_state: None,
        summary: None,
        targets: Some(vec![DelegationTargetSummary {
            environment_id: "env_target0123456789".into(),
            device_name: "workbox".into(),
            system_account: "devuser".into(),
            instance_id: "opencode-work".into(),
            tool: "opencode".into(),
            status: DelegationTargetStatus::Online,
            supports_delegation: true,
        }]),
        next_action: None,
        error: None,
    };
    validate_delegation_result(&result).unwrap();

    let submit = DelegationSubmit {
        manual_interactions: false,
        message_type: DELEGATION_SUBMIT_TYPE.into(),
        delegation_id: "dlg_0123456789abcdef01234567".into(),
        child_request_id: "creq_0123456789abcdef0123456".into(),
        child_session_id: "ses_child0123456789abcdef012".into(),
        parent_session_id: "ses_parent0123456789abcdef01".into(),
        environment_id: "env_target0123456789".into(),
        instance_id: "opencode-work".into(),
        directory: "/workspace/repo".into(),
        expected_system_account: "devuser".into(),
        connection_generation: 3,
        allow_create_session: true,
        provider_id: "anthropic".into(),
        model_id: "claude-sonnet".into(),
        variant: "".into(),
        task_text: "Check tests".into(),
        references: Vec::new(),
    };
    validate_delegation_submit(&submit).unwrap();

    let submit_ack = DelegationSubmitAck {
        message_type: DELEGATION_SUBMIT_ACK_TYPE.into(),
        delegation_id: submit.delegation_id.clone(),
        child_request_id: submit.child_request_id.clone(),
        child_session_id: submit.child_session_id.clone(),
        environment_id: submit.environment_id.clone(),
        connection_generation: 3,
        ok: true,
        error: None,
        interactions: vec!["permission".into()],
        supports_interrupt: true,
        supports_delegation: true,
    };
    assert!(validate_delegation_submit_ack(&submit_ack));

    let event = DelegationEventFrame {
        message_type: DELEGATION_EVENT_TYPE.into(),
        delegation_id: submit.delegation_id.clone(),
        child_request_id: submit.child_request_id.clone(),
        child_session_id: submit.child_session_id.clone(),
        environment_id: submit.environment_id.clone(),
        connection_generation: 3,
        event_id: format!("{}:1", submit.child_request_id),
        daemon_seq: 1,
        event: DelegationEventData::Status {
            state: DelegationDaemonStatus::Waiting,
        },
    };
    validate_delegation_event_frame(&event).unwrap();

    let event_ack = DelegationEventAck {
        message_type: DELEGATION_EVENT_ACK_TYPE.into(),
        environment_id: submit.environment_id.clone(),
        connection_generation: 3,
        delegation_id: submit.delegation_id.clone(),
        child_request_id: submit.child_request_id.clone(),
        child_session_id: submit.child_session_id.clone(),
        event_id: event.event_id.clone(),
        through_daemon_seq: 1,
    };
    assert!(validate_delegation_event_ack(&event_ack));

    let sync_req = DelegationSyncRequest {
        receipts: false,
        message_type: DELEGATION_SYNC_REQUEST_TYPE.into(),
        environment_id: submit.environment_id.clone(),
        connection_generation: 4,
        expected_system_account: "devuser".into(),
        sync_round_id: "dsync_0123456789abcdef012345".into(),
        chunk_index: 0,
        chunk_count: 1,
        final_chunk: true,
        delegations: vec![DelegationSyncCursor {
            delegation_id: submit.delegation_id.clone(),
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            child_confirmed: true,
            last_daemon_seq: 1,
            state: DelegationState::Waiting,
            needs_verification: false,
        }],
    };
    assert!(validate_delegation_sync_request(&sync_req));

    let sync_batch = DelegationSyncBatch {
        message_type: DELEGATION_SYNC_BATCH_TYPE.into(),
        environment_id: submit.environment_id.clone(),
        connection_generation: 4,
        expected_system_account: "devuser".into(),
        verified_delegation_id: None,
        events: vec![DelegationSyncEvent {
            delegation_id: submit.delegation_id.clone(),
            child_request_id: submit.child_request_id.clone(),
            child_session_id: submit.child_session_id.clone(),
            event_id: format!("{}:2", submit.child_request_id),
            daemon_seq: 2,
            event: DelegationEventData::ResultSummary {
                summary: DelegationResultSummary {
                    text: "ok".into(),
                    truncated: false,
                    error_code: None,
                },
            },
        }],
    };
    assert!(validate_delegation_sync_batch(&sync_batch));

    let sync_done = DelegationSyncDone {
        message_type: DELEGATION_SYNC_DONE_TYPE.into(),
        environment_id: submit.environment_id.clone(),
        connection_generation: 4,
        expected_system_account: "devuser".into(),
        delegations: vec![DelegationSyncStatus {
            receipt: None,
            delegation_id: submit.delegation_id.clone(),
            sync_state: DelegationSyncState::NeedsVerification,
            reason: Some(DelegationVerificationReason::DaemonRestarted),
            authoritative_state: None,
            child_confirmed: true,
            supports_delegation: false,
        }],
    };
    assert!(validate_delegation_sync_done(&sync_done));

    let cancel = DelegationCancel {
        message_type: DELEGATION_CANCEL_TYPE.into(),
        cancel_id: "can_0123456789abcdef01234567".into(),
        delegation_id: submit.delegation_id.clone(),
        child_request_id: submit.child_request_id.clone(),
        child_session_id: submit.child_session_id.clone(),
        environment_id: submit.environment_id.clone(),
        connection_generation: 4,
        expected_system_account: "devuser".into(),
        scope: DelegationCancelScope::Child,
    };
    validate_delegation_cancel(&cancel).unwrap();

    let cancel_ack = DelegationCancelAck {
        message_type: DELEGATION_CANCEL_ACK_TYPE.into(),
        cancel_id: cancel.cancel_id.clone(),
        delegation_id: cancel.delegation_id.clone(),
        environment_id: cancel.environment_id.clone(),
        connection_generation: 4,
        ok: false,
        outcome: DelegationCancelAckOutcome::Rejected,
        error: Some("generation_mismatch".into()),
    };
    assert!(validate_delegation_cancel_ack(&cancel_ack));
}

// =========================================================================
// 2. G3: Unknown field / unknown frame / unknown enum / malformed JSON / binary matrix
// =========================================================================
#[tokio::test]
async fn delegation_unknown_field_and_frame_policy_matrix() {
    // All 11 delegation frames reject unknown fields at protocol layer.
    let bad_frames = [
        json!({"type": DELEGATION_CALL_TYPE, "call_id": "call_0123456789abcdef0123456", "environment_id": "env_1", "connection_generation": 1, "parent_session_id": "ses_parent0123456789abcdef01", "expected_system_account": "alice", "action": "list_targets", "extra": 1}),
        json!({"type": DELEGATION_RESULT_TYPE, "call_id": "call_0123456789abcdef0123456", "environment_id": "env_1", "connection_generation": 1, "parent_session_id": "ses_parent0123456789abcdef01", "ok": true, "extra": 1}),
        json!({"type": DELEGATION_SUBMIT_TYPE, "delegation_id": "dlg_0123456789abcdef01234567", "child_request_id": "creq_0123456789abcdef0123456", "child_session_id": "ses_child0123456789abcdef012", "parent_session_id": "ses_parent0123456789abcdef01", "environment_id": "env_1", "instance_id": "opencode", "directory": "/w", "expected_system_account": "alice", "connection_generation": 1, "allow_create_session": true, "provider_id": "a", "model_id": "b", "variant": "", "task_text": "hi", "extra": 1}),
        json!({"type": DELEGATION_SUBMIT_ACK_TYPE, "delegation_id": "dlg_0123456789abcdef01234567", "child_request_id": "creq_0123456789abcdef0123456", "child_session_id": "ses_child0123456789abcdef012", "environment_id": "env_1", "connection_generation": 1, "ok": true, "extra": 1}),
        json!({"type": DELEGATION_EVENT_TYPE, "delegation_id": "dlg_0123456789abcdef01234567", "child_request_id": "creq_0123456789abcdef0123456", "child_session_id": "ses_child0123456789abcdef012", "environment_id": "env_1", "connection_generation": 1, "event_id": "creq_0123456789abcdef0123456:1", "daemon_seq": 1, "event": {"kind": "status", "state": "running"}, "extra": 1}),
        json!({"type": DELEGATION_EVENT_ACK_TYPE, "environment_id": "env_1", "connection_generation": 1, "delegation_id": "dlg_0123456789abcdef01234567", "child_request_id": "creq_0123456789abcdef0123456", "child_session_id": "ses_child0123456789abcdef012", "event_id": "creq_0123456789abcdef0123456:1", "through_daemon_seq": 1, "extra": 1}),
        json!({"type": DELEGATION_SYNC_REQUEST_TYPE, "environment_id": "env_1", "connection_generation": 1, "expected_system_account": "alice", "sync_round_id": "dsync_0123456789abcdef012345", "chunk_index": 0, "chunk_count": 1, "final_chunk": true, "delegations": [], "extra": 1}),
        json!({"type": DELEGATION_SYNC_BATCH_TYPE, "environment_id": "env_1", "connection_generation": 1, "expected_system_account": "alice", "events": [], "extra": 1}),
        json!({"type": DELEGATION_SYNC_DONE_TYPE, "environment_id": "env_1", "connection_generation": 1, "expected_system_account": "alice", "delegations": [], "extra": 1}),
        json!({"type": DELEGATION_CANCEL_TYPE, "cancel_id": "can_0123456789abcdef01234567", "delegation_id": "dlg_0123456789abcdef01234567", "child_request_id": "creq_0123456789abcdef0123456", "child_session_id": "ses_child0123456789abcdef012", "environment_id": "env_1", "connection_generation": 1, "expected_system_account": "alice", "scope": "child", "extra": 1}),
        json!({"type": DELEGATION_CANCEL_ACK_TYPE, "cancel_id": "can_0123456789abcdef01234567", "delegation_id": "dlg_0123456789abcdef01234567", "environment_id": "env_1", "connection_generation": 1, "ok": true, "outcome": "cancelled", "extra": 1}),
    ];
    assert!(serde_json::from_value::<DelegationCall>(bad_frames[0].clone()).is_err());
    assert!(serde_json::from_value::<DelegationResult>(bad_frames[1].clone()).is_err());
    assert!(serde_json::from_value::<DelegationSubmit>(bad_frames[2].clone()).is_err());
    assert!(serde_json::from_value::<DelegationSubmitAck>(bad_frames[3].clone()).is_err());
    assert!(serde_json::from_value::<DelegationEventFrame>(bad_frames[4].clone()).is_err());
    assert!(serde_json::from_value::<DelegationEventAck>(bad_frames[5].clone()).is_err());
    assert!(serde_json::from_value::<DelegationSyncRequest>(bad_frames[6].clone()).is_err());
    assert!(serde_json::from_value::<DelegationSyncBatch>(bad_frames[7].clone()).is_err());
    assert!(serde_json::from_value::<DelegationSyncDone>(bad_frames[8].clone()).is_err());
    assert!(serde_json::from_value::<DelegationCancel>(bad_frames[9].clone()).is_err());
    assert!(serde_json::from_value::<DelegationCancelAck>(bad_frames[10].clone()).is_err());

    // Live WSS connection survives unknown frame type, malformed JSON, binary frame,
    // unknown enum, and recognized delegation frame with unknown field, with 0 DB writes & 0 ACKs.
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev", "alice_os").await;
    let (mut ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    assert!(ready.connection_generation.unwrap() > 0);

    // Send malformed JSON, unknown type, binary frame, unknown enum, and unknown field on delegation_call.
    ws.send(WsMessage::Text("{not json".into())).await.unwrap();
    ws.send(WsMessage::Text(
        json!({"type": "future_unknown_frame", "x": 1})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    ws.send(WsMessage::Binary(vec![0xde, 0xad, 0xbe, 0xef].into()))
        .await
        .unwrap();
    ws.send(WsMessage::Text(bad_frames[0].to_string().into()))
        .await
        .unwrap();
    ws.send(WsMessage::Text(bad_frames[4].to_string().into()))
        .await
        .unwrap();

    // Connection must stay alive on the same generation and answer ping/pong.
    ws.send(WsMessage::Text("ping".into())).await.unwrap();
    let mut got_pong = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_millis(400), ws.next()).await
            && let Ok(txt) = msg.into_text()
        {
            if txt.contains("\"pong\"") {
                got_pong = true;
                break;
            }
            assert!(
                !txt.contains("delegation_event_ack") && !txt.contains("delegation_result"),
                "malformed delegation frames must produce zero ACKs/results: {txt}"
            );
        }
    }
    assert!(
        got_pong,
        "WSS connection must stay alive after rejected frames"
    );

    let conn = Connection::open(&fixture.db).unwrap();
    let dlg_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
        .unwrap();
    let ev_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM delegation_events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(dlg_count, 0);
    assert_eq!(ev_count, 0);

    // HTTP POST /api/delegations with unknown field returns 400 invalid_request and 0 writes.
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );
    let resp = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "unk-field-test")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "hello",
            "unknown_extra": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"error": "invalid_request"})
    );
}

// =========================================================================
// 3. Scope enforces owner capability and token intersection
// =========================================================================
#[tokio::test]
async fn delegation_scope_enforces_owner_and_intersection() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, _) = pair_daemon(&server, &client, &cookie, &csrf, "dev", "alice_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );

    let (_, only_dlg) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "only-dlg",
        json!(["delegation"]),
    )
    .await;
    let (_, only_write) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "only-write",
        json!(["write_sessions"]),
    )
    .await;
    let (_, dlg_and_read) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "dlg-read",
        json!(["delegation", "read_targets"]),
    )
    .await;
    let (_, dlg_and_write) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "dlg-write",
        json!(["delegation", "write_sessions"]),
    )
    .await;

    let body = json!({
        "parent_session_id": "ses_parent0123456789abcdef01",
        "target": target_body(&env_id, "alice_os", "/workspace"),
        "task_text": "run check",
    });

    // Missing write_sessions or missing delegation -> 403 forbidden.
    for secret in [&only_dlg, &only_write, &dlg_and_read] {
        let r = client
            .post(server.url("/api/delegations"))
            .bearer_auth(secret)
            .header("Idempotency-Key", "scope-test")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403);
        assert_eq!(
            r.json::<Value>().await.unwrap(),
            json!({"error": "forbidden"})
        );
    }

    // Read without read_targets -> 403; with delegation + read_targets -> 404 (authorized).
    let r = client
        .get(server.url("/api/delegations/dlg_0123456789abcdef01234567"))
        .bearer_auth(&only_dlg)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = client
        .get(server.url("/api/delegations/dlg_0123456789abcdef01234567"))
        .bearer_auth(&dlg_and_read)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Strip delegation from owner capabilities -> both Bearer and Browser become 403 forbidden!
    set_owner_capabilities(&fixture.db, 1, &["read_targets", "write_sessions"]);
    let r = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&dlg_and_write)
        .header("Idempotency-Key", "scope-owner-revoked")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "scope-owner-browser")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
}

// =========================================================================
// 4. Capability unknown/false/blocked fails closed; true allows
// =========================================================================
#[tokio::test]
async fn delegation_capability_unknown_or_false_fails_closed() {
    // Unit-level 4-state TargetBroker gate (None, Some(false), blocked, Some(true)).
    let presence = Arc::new(Presence::new());
    let broker = TargetBroker::new(Arc::clone(&presence));
    let conn = broker.connect("env_cap").unwrap();
    let gen1 = conn.generation;
    assert_eq!(broker.delegation_capability("env_cap", gen1, "oc"), None);
    assert!(!broker.supports_delegation("env_cap", gen1, "oc"));

    broker.set_delegation_capability("env_cap", gen1, "oc", false);
    assert_eq!(
        broker.delegation_capability("env_cap", gen1, "oc"),
        Some(false)
    );
    assert!(!broker.supports_delegation("env_cap", gen1, "oc"));

    broker.set_delegation_capability("env_cap", gen1, "oc", true);
    assert!(broker.supports_delegation("env_cap", gen1, "oc"));

    // Blocked overrides true and rejects subsequent true updates.
    broker.set_instance_capabilities_blocked("env_cap", gen1, "oc");
    assert!(!broker.supports_delegation("env_cap", gen1, "oc"));
    broker.set_delegation_capability("env_cap", gen1, "oc", true);
    assert!(!broker.supports_delegation("env_cap", gen1, "oc"));

    // Clear resets back to None (fail-closed) and allows clean re-probe.
    broker.clear_instance_capabilities("env_cap", gen1, "oc");
    assert!(!broker.supports_delegation("env_cap", gen1, "oc"));
    broker.set_delegation_capability("env_cap", gen1, "oc", true);
    assert!(broker.supports_delegation("env_cap", gen1, "oc"));

    // Generation bump clears old capability fail-closed.
    let conn2 = broker.connect("env_cap").unwrap();
    assert!(!broker.supports_delegation("env_cap", conn2.generation, "oc"));
    assert!(!broker.supports_delegation("env_cap", gen1, "oc"));
    drop(conn);
    drop(conn2);

    // End-to-end HTTP: Daemon with supports_delegation=false returns 422 capability_unsupported & 0 DB rows.
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev", "alice_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );
    let (ws, _) = connect_daemon(&server, &fixture, &cred).await;
    let (submits, _h) = spawn_fake_target_daemon(
        ws,
        FakeTargetConfig {
            env_id: env_id.clone(),
            system_account: "alice_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace".into(),
            supports_delegation: false,
            accept_submit: true,
            reject_error: None,
            emit_terminal: false,
            terminal_summary: None,
        },
    );
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "cap-false")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "hello",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 422);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "capability_unsupported"})
    );
    assert_eq!(submits.load(Ordering::SeqCst), 0);
    let conn = Connection::open(&fixture.db).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

// =========================================================================
// 5. Fake Daemon rejects env and execution account mismatch
// =========================================================================
#[tokio::test]
async fn delegation_fake_daemon_rejects_env_and_account_mismatch() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev", "devuser").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );
    let (ws, _) = connect_daemon(&server, &fixture, &cred).await;
    let (_submits, _h) = spawn_fake_target_daemon(
        ws,
        FakeTargetConfig {
            env_id: env_id.clone(),
            system_account: "other_os_account".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: false,
            terminal_summary: None,
        },
    );

    // Wrong system_account in request rejected by Server -> 409 execution_account_mismatch.
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "acct-mismatch-server")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "wrong_user", "/workspace"),
            "task_text": "hello",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "execution_account_mismatch"})
    );

    // Server matches pairing ("devuser") but Daemon's effective OS account is "other_os_account"
    // -> Daemon rejects check_directory with execution_account_mismatch -> 409!
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "acct-mismatch-daemon")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "devuser", "/workspace"),
            "task_text": "hello",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "execution_account_mismatch"})
    );
}

// =========================================================================
// 6. NB-04: HTTP create succeeds WITHOUT parent WSS using target generation fencing
// =========================================================================
#[tokio::test]
async fn delegation_http_create_succeeds_without_parent_wss_using_target_generation_fencing() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    // Parent env is paired (active) but NEVER connects WSS (offline!).
    let (parent_env, _parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent-box", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target-box", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &parent_env,
        "opencode-parent",
        "/parent",
    );

    let (target_ws, target_ready) = connect_daemon(&server, &fixture, &target_cred).await;
    let target_gen = target_ready.connection_generation.unwrap();
    let (submits, _h) = spawn_fake_target_daemon(
        target_ws,
        FakeTargetConfig {
            env_id: target_env.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace/repo".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: false,
            terminal_summary: None,
        },
    );

    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "nb04-offline-parent")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&target_env, "dev_os", "/workspace/repo"),
            "task_text": "Investigate issue",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["caller_kind"], "http_browser");
    assert_eq!(body["state"], "running");
    assert!(body["child_session_id"].is_string());
    assert_eq!(submits.load(Ordering::SeqCst), 1);

    let conn = Connection::open(&fixture.db).unwrap();
    let (p_env, t_gen): (Option<String>, i64) = conn
        .query_row(
            "SELECT parent_environment_id, target_connection_generation FROM delegations WHERE id = ?1",
            params![body["delegation_id"].as_str().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        p_env.is_none(),
        "HTTP create must persist parent_environment_id = NULL"
    );
    assert_eq!(t_gen as u64, target_gen);
}

// =========================================================================
// 7. HTTP create enforces CSRF, Bearer scopes, rejects cross-account / forged parent
// =========================================================================
#[tokio::test]
async fn delegation_http_create_enforces_csrf_bearer_scopes_and_rejects_cross_account_or_forged_parent()
 {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, _) = pair_daemon(&server, &client, &cookie, &csrf, "box", "alice_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );
    // Seed a second account + its session to test cross-account 404 isolation.
    seed_account_and_env(&fixture.db, 2, "bob", "env_bob_0123456789", "bob_os");
    seed_parent_session(
        &fixture.db,
        "ses_bob0123456789abcdef01234",
        2,
        "env_bob_0123456789",
        "opencode-work",
        "/bob",
    );

    let payload = json!({
        "parent_session_id": "ses_parent0123456789abcdef01",
        "target": target_body(&env_id, "alice_os", "/workspace"),
        "task_text": "hello",
    });

    // Missing CSRF -> 403 invalid_csrf.
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("Idempotency-Key", "csrf-miss")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // Cross-origin -> 403 cross_origin.
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", "https://evil.example")
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "origin-bad")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // Bearer + Cookie conflict -> 401 bearer_cookie_conflict.
    let (_, secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "dlg-w",
        json!(["delegation", "write_sessions"]),
    )
    .await;
    let r = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&secret)
        .header("Cookie", &cookie)
        .header("Idempotency-Key", "bc-conflict")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "bearer_cookie_conflict"})
    );

    // Cross-account parent session -> 404 not_found (no cross-account enumeration).
    let r = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&secret)
        .header("Idempotency-Key", "cross-acct-parent")
        .json(&json!({
            "parent_session_id": "ses_bob0123456789abcdef01234",
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "hello",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "not_found"})
    );

    // Cross-account target environment -> 404 not_found.
    let r = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&secret)
        .header("Idempotency-Key", "cross-acct-target")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body("env_bob_0123456789", "bob_os", "/bob"),
            "task_text": "hello",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "not_found"})
    );
}

// =========================================================================
// 8. HTTP create fences target generation race & rejects revoked parent env
// =========================================================================
#[tokio::test]
async fn delegation_http_create_fences_target_generation_race_and_rejects_revoked_parent_env() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, _) = pair_daemon(&server, &client, &cookie, &csrf, "parent", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &parent_env,
        "opencode-work",
        "/workspace",
    );

    // Revoke parent environment -> 409 environment_revoked.
    let rev = client
        .post(server.url(&format!("/api/environments/{parent_env}/revoke")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(rev.status(), 200);

    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "revoked-parent")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&target_env, "dev_os", "/workspace"),
            "task_text": "hello",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "environment_revoked"})
    );

    // Active parent env + target generation swap mid-probe -> 409 generation_mismatch, 0 DB writes.
    let (parent_env2, _) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent2", "owner_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef02",
        1,
        &parent_env2,
        "opencode-work",
        "/workspace",
    );
    let (mut ws1, _) = connect_daemon(&server, &fixture, &target_cred).await;
    let client_req = client.clone();
    let url = server.url("/api/delegations");
    let origin = server.origin();
    let cookie_c = cookie.clone();
    let csrf_c = csrf.clone();
    let target_env_c = target_env.clone();
    let http_task = tokio::spawn(async move {
        client_req
            .post(url)
            .header("Cookie", cookie_c)
            .header("Origin", origin)
            .header("X-CSRF-Token", csrf_c)
            .header("Idempotency-Key", "gen-race")
            .json(&json!({
                "parent_session_id": "ses_parent0123456789abcdef02",
                "target": target_body(&target_env_c, "dev_os", "/workspace"),
                "task_text": "hello",
            }))
            .send()
            .await
            .unwrap()
    });
    // Wait for check_directory on ws1, then reconnect ws2 BEFORE answering ws1!
    let _req_msg = tokio::time::timeout(Duration::from_secs(5), ws1.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (_ws2, ready2) = connect_daemon(&server, &fixture, &target_cred).await;
    assert!(ready2.connection_generation.unwrap() >= 2);
    let resp = http_task.await.unwrap();
    assert_eq!(resp.status(), 409);
    let body: Value = resp.json().await.unwrap();
    assert!(
        matches!(
            body["error"].as_str(),
            Some("generation_mismatch" | "environment_offline")
        ),
        "unexpected race error: {body}"
    );
    let conn = Connection::open(&fixture.db).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

// =========================================================================
// 9 & 10. R4: Non-empty references require Files scope; idempotency rechecks Files
// without re-reading online; Bearer detail hides references without Files scope
// =========================================================================
#[tokio::test]
async fn delegation_http_nonempty_references_require_files_scope_and_idempotency_rechecks_files_without_reread()
 {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &parent_env,
        "opencode-parent",
        "/workspace/parent",
    );

    let (parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let parent_gen = parent_ready.connection_generation.unwrap();
    let file_content = "fn main() {}\n".to_owned();
    let digest = sha256_hex_ref(file_content.as_bytes());
    let (parent_reads, parent_handle) = spawn_fake_parent_file_responder(
        parent_ws,
        parent_env.clone(),
        parent_gen,
        "src/main.rs".into(),
        file_content,
    );
    let (target_ws, _) = connect_daemon(&server, &fixture, &target_cred).await;
    let (target_submits, _th) = spawn_fake_target_daemon(
        target_ws,
        FakeTargetConfig {
            env_id: target_env.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace/target".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: false,
            terminal_summary: None,
        },
    );

    let (_, no_files_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "no-files",
        json!(["delegation", "write_sessions"]),
    )
    .await;
    let (_, with_files_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "with-files",
        json!(["delegation", "write_sessions", "files"]),
    )
    .await;

    let ref_json = make_file_reference_json(
        FileSessionBinding {
            account: fixture.username.clone(),
            session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: parent_env.clone(),
            instance_id: "opencode-parent".into(),
            system_account: "owner_os".into(),
            connection_generation: parent_gen,
            root: "/workspace/parent".into(),
        },
        "src/main.rs",
        &digest,
    );
    let payload = json!({
        "parent_session_id": "ses_parent0123456789abcdef01",
        "target": target_body(&target_env, "dev_os", "/workspace/target"),
        "task_text": "Review src/main.rs",
        "references": [ref_json],
    });

    // External Bearer without Files scope -> 403 forbidden, 0 online reads, 0 DB writes!
    let r = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&no_files_secret)
        .header("Idempotency-Key", "r4-no-files")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "forbidden"})
    );
    assert_eq!(parent_reads.load(Ordering::SeqCst), 0);

    // External Bearer WITH delegation + write_sessions + files -> 202 and exactly 1 parent read!
    let r = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&with_files_secret)
        .header("Idempotency-Key", "r4-idem-key")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let created: Value = r.json().await.unwrap();
    assert_eq!(created["references"].as_array().unwrap().len(), 1);
    assert_eq!(parent_reads.load(Ordering::SeqCst), 1);
    assert_eq!(target_submits.load(Ordering::SeqCst), 1);

    // Disconnect parent environment now: idempotent retry must NOT re-read parent online!
    parent_handle.abort();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let retry = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&with_files_secret)
        .header("Idempotency-Key", "r4-idem-key")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), 202);
    let retry_body: Value = retry.json().await.unwrap();
    assert_eq!(retry_body["delegation_id"], created["delegation_id"]);
    assert_eq!(parent_reads.load(Ordering::SeqCst), 1);
    assert_eq!(target_submits.load(Ordering::SeqCst), 1);

    // Strip Files from owner capabilities: idempotency hit MUST recheck Files first -> 403 forbidden!
    set_owner_capabilities(
        &fixture.db,
        1,
        &["read_targets", "write_sessions", "delegation"],
    );
    let denied_retry = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&with_files_secret)
        .header("Idempotency-Key", "r4-idem-key")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_retry.status(), 403);
    assert_eq!(
        denied_retry.json::<Value>().await.unwrap(),
        json!({"error": "forbidden"})
    );
    assert_eq!(parent_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn delegation_bearer_detail_hides_references_without_files_scope() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &parent_env,
        "opencode-parent",
        "/workspace/parent",
    );
    let (parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let parent_gen = parent_ready.connection_generation.unwrap();
    let content = "hello world\n".to_owned();
    let digest = sha256_hex_ref(content.as_bytes());
    let (_pr, _ph) = spawn_fake_parent_file_responder(
        parent_ws,
        parent_env.clone(),
        parent_gen,
        "README.md".into(),
        content,
    );
    let (target_ws, _) = connect_daemon(&server, &fixture, &target_cred).await;
    let (_ts, _th) = spawn_fake_target_daemon(
        target_ws,
        FakeTargetConfig {
            env_id: target_env.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace/target".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: false,
            terminal_summary: None,
        },
    );

    let ref_json = make_file_reference_json(
        FileSessionBinding {
            account: fixture.username.clone(),
            session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: parent_env.clone(),
            instance_id: "opencode-parent".into(),
            system_account: "owner_os".into(),
            connection_generation: parent_gen,
            root: "/workspace/parent".into(),
        },
        "README.md",
        &digest,
    );
    let created = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "detail-hide-test")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&target_env, "dev_os", "/workspace/target"),
            "task_text": "Read README",
            "references": [ref_json],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 202);
    let created_body: Value = created.json().await.unwrap();
    let dlg_id = created_body["delegation_id"].as_str().unwrap();

    let (_, bearer_no_files) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "read-no-files",
        json!(["delegation", "read_targets"]),
    )
    .await;
    let (_, bearer_with_files) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "read-with-files",
        json!(["delegation", "read_targets", "files"]),
    )
    .await;

    // Bearer without Files -> 200 OK and `references` key is omitted!
    let r = client
        .get(server.url(&format!("/api/delegations/{dlg_id}")))
        .bearer_auth(&bearer_no_files)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body_no_files: Value = r.json().await.unwrap();
    assert!(
        body_no_files.get("references").is_none(),
        "Bearer without Files must omit references: {body_no_files}"
    );

    // Bearer with Files -> 200 OK and `references` array present.
    let r = client
        .get(server.url(&format!("/api/delegations/{dlg_id}")))
        .bearer_auth(&bearer_with_files)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body_with_files: Value = r.json().await.unwrap();
    assert_eq!(body_with_files["references"].as_array().unwrap().len(), 1);

    // Browser Cookie -> 200 OK and `references` array present.
    let r = client
        .get(server.url(&format!("/api/delegations/{dlg_id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body_browser: Value = r.json().await.unwrap();
    assert_eq!(body_browser["references"].as_array().unwrap().len(), 1);
}

// =========================================================================
// 11. R4: Non-empty references verify online parent & reject offline/binding mismatch
// =========================================================================
#[tokio::test]
async fn delegation_nonempty_references_verify_online_parent_and_reject_offline_or_binding_mismatch()
 {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &parent_env,
        "opencode-parent",
        "/workspace/parent",
    );
    let (target_ws, _) = connect_daemon(&server, &fixture, &target_cred).await;
    let (_ts, _th) = spawn_fake_target_daemon(
        target_ws,
        FakeTargetConfig {
            env_id: target_env.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace/target".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: false,
            terminal_summary: None,
        },
    );

    let content = "alpha\n".to_owned();
    let digest = sha256_hex_ref(content.as_bytes());
    let ref_gen1 = make_file_reference_json(
        FileSessionBinding {
            account: fixture.username.clone(),
            session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: parent_env.clone(),
            instance_id: "opencode-parent".into(),
            system_account: "owner_os".into(),
            connection_generation: 1,
            root: "/workspace/parent".into(),
        },
        "a.txt",
        &digest,
    );

    // 1. Parent offline + non-empty references -> 409 environment_offline!
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "parent-offline-ref")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&target_env, "dev_os", "/workspace/target"),
            "task_text": "Inspect a.txt",
            "references": [ref_gen1],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "environment_offline"})
    );

    // 2. Empty references still succeed with offline parent (NB-04 preserved!).
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "parent-offline-empty")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&target_env, "dev_os", "/workspace/target"),
            "task_text": "No refs needed",
            "references": [],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);

    // 3. Connect parent env; wrong generation in binding -> 409 request_conflict.
    let (parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let parent_gen = parent_ready.connection_generation.unwrap();
    let (_pr, _ph) = spawn_fake_parent_file_responder(
        parent_ws,
        parent_env.clone(),
        parent_gen,
        "a.txt".into(),
        content,
    );
    let wrong_gen_ref = make_file_reference_json(
        FileSessionBinding {
            account: fixture.username.clone(),
            session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: parent_env.clone(),
            instance_id: "opencode-parent".into(),
            system_account: "owner_os".into(),
            connection_generation: parent_gen + 99,
            root: "/workspace/parent".into(),
        },
        "a.txt",
        &digest,
    );
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "wrong-gen-ref")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&target_env, "dev_os", "/workspace/target"),
            "task_text": "Inspect a.txt",
            "references": [wrong_gen_ref],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "request_conflict"})
    );

    // 4. Stale digest mismatch -> 409 request_conflict.
    let wrong_digest_ref = make_file_reference_json(
        FileSessionBinding {
            account: fixture.username.clone(),
            session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: parent_env.clone(),
            instance_id: "opencode-parent".into(),
            system_account: "owner_os".into(),
            connection_generation: parent_gen,
            root: "/workspace/parent".into(),
        },
        "a.txt",
        &"0".repeat(64),
    );
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "stale-digest-ref")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&target_env, "dev_os", "/workspace/target"),
            "task_text": "Inspect a.txt",
            "references": [wrong_digest_ref],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "request_conflict"})
    );

    // 5. Invalid path structure -> 400 invalid_request.
    let bad_path_ref = make_file_reference_json(
        FileSessionBinding {
            account: fixture.username.clone(),
            session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: parent_env.clone(),
            instance_id: "opencode-parent".into(),
            system_account: "owner_os".into(),
            connection_generation: parent_gen,
            root: "/workspace/parent".into(),
        },
        "../secret.txt",
        &digest,
    );
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "bad-path-ref")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&target_env, "dev_os", "/workspace/target"),
            "task_text": "Inspect secret",
            "references": [bad_path_ref],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "invalid_request"})
    );
}

// =========================================================================
// 12. WSS delegation_call rejects forged parent_session_id binding
// =========================================================================
#[tokio::test]
async fn delegation_call_rejects_forged_parent_session_binding() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_a, cred_a) = pair_daemon(&server, &client, &cookie, &csrf, "box-a", "user_a").await;
    let (env_b, _) = pair_daemon(&server, &client, &cookie, &csrf, "box-b", "user_b").await;
    // Session belongs to env_b, NOT env_a!
    seed_parent_session(
        &fixture.db,
        "ses_envb0123456789abcdef0123",
        1,
        &env_b,
        "opencode-b",
        "/b",
    );

    let (mut ws_a, ready_a) = connect_daemon(&server, &fixture, &cred_a).await;
    let gen_a = ready_a.connection_generation.unwrap();
    let call = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_forged0123456789abcdef0".into(),
        environment_id: env_a.clone(),
        connection_generation: gen_a,
        parent_session_id: "ses_envb0123456789abcdef0123".into(),
        expected_system_account: "user_a".into(),
        action: DelegationCallAction::ListTargets,
        request_key: None,
        fingerprint: None,
        delegation_id: None,
        target: None,
        target_handle: None,
        task_text: None,
        wait_timeout_secs: None,
        references: None,
    };
    ws_a.send(WsMessage::Text(
        serde_json::to_string(&call).unwrap().into(),
    ))
    .await
    .unwrap();

    let mut reply: Option<DelegationResult> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(msg))) =
            tokio::time::timeout(Duration::from_millis(500), ws_a.next()).await
            && let Ok(txt) = msg.into_text()
            && txt.contains(DELEGATION_RESULT_TYPE)
        {
            reply = Some(serde_json::from_str(&txt).unwrap());
            break;
        }
    }
    let reply = reply.expect("expected delegation_result error frame");
    assert!(!reply.ok);
    assert_eq!(reply.error.as_deref(), Some("binding_mismatch"));
}

// =========================================================================
// 13. NB-01: Child session creation & continuation verify snapshot + env_identity
// =========================================================================
#[test]
fn delegation_child_session_creation_and_continuation_verify_snapshot_and_env_identity() {
    let fixture = DatabaseFixture::new();
    seed_account_and_env(&fixture.db, 1, "alice", "env_parent_012345", "owner_os");
    seed_account_and_env(&fixture.db, 1, "alice", "env_target_012345", "dev_os");
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        "env_parent_012345",
        "opencode-p",
        "/parent",
    );
    let store = Store::open_initialized(&fixture.db).unwrap();
    let fp = "a".repeat(64);
    let created = match store
        .create_delegation(
            NewDelegation {
                id: "dlg_nb01_0123456789abcdef01",
                account_id: 1,
                parent_session_id: "ses_parent0123456789abcdef01",
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key: "nb01-key",
                fingerprint: &fp,
                target_environment_id: "env_target_012345",
                target_instance_id: "opencode-work",
                target_system_account: "dev_os",
                target_directory: "/work",
                target_canonical_directory: "/work",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "Check NB-01",
                references_json: "[]",
                child_request_id: "creq_nb01_0123456789abcdef0",
                reserved_child_session_id: "ses_child_nb01_0123456789ab",
                target_connection_generation: 2,
            },
            None,
            100,
        )
        .unwrap()
    {
        StartDelegationResult::Created(d) => d,
        _ => panic!("expected created"),
    };
    assert!(created.child_session_id.is_none());
    // Before confirmation, continuation consistency check returns BindingMismatch.
    assert_eq!(
        store.verify_delegation_child_consistency(&created.id, 1),
        Err(DelegationDbError::BindingMismatch)
    );

    // Atomic confirm creates chat_sessions (7 target columns) and backfills child_session_id.
    let confirmed = store
        .confirm_delegation_child_session(
            &created.id,
            &created.child_request_id,
            &created.reserved_child_session_id,
            2,
            105,
        )
        .unwrap();
    assert_eq!(
        confirmed.child_session_id.as_deref(),
        Some("ses_child_nb01_0123456789ab")
    );
    assert!(
        store
            .verify_delegation_child_consistency(&created.id, 1)
            .is_ok()
    );

    // Tampering target directory on chat_sessions -> BindingMismatch.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE chat_sessions SET directory = '/tampered' WHERE id = 'ses_child_nb01_0123456789ab'",
            [],
        )
        .unwrap();
    }
    assert_eq!(
        store.verify_delegation_child_consistency(&created.id, 1),
        Err(DelegationDbError::BindingMismatch)
    );
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE chat_sessions SET directory = '/work' WHERE id = 'ses_child_nb01_0123456789ab'",
            [],
        )
        .unwrap();
    }

    // Mutating environment_identities.system_account -> ExecutionAccountMismatch.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE environment_identities SET system_account = 'drifted' WHERE environment_id = 'env_target_012345'",
            [],
        )
        .unwrap();
    }
    assert_eq!(
        store.verify_delegation_child_consistency(&created.id, 1),
        Err(DelegationDbError::ExecutionAccountMismatch)
    );

    // Revoking target environment -> EnvironmentRevoked.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE environment_identities SET status = 'revoked', system_account = 'dev_os' WHERE environment_id = 'env_target_012345'",
            [],
        )
        .unwrap();
    }
    assert_eq!(
        store.verify_delegation_child_consistency(&created.id, 1),
        Err(DelegationDbError::EnvironmentRevoked)
    );
    // Cross-account -> NotFound.
    assert_eq!(
        store.verify_delegation_child_consistency(&created.id, 2),
        Err(DelegationDbError::NotFound)
    );
}

// =========================================================================
// 14. Cross-table binding rejects forged account / parent / root / child
// =========================================================================
#[test]
fn delegation_cross_table_binding_rejects_forged_account_parent_root_and_child() {
    let fixture = DatabaseFixture::new();
    seed_account_and_env(&fixture.db, 1, "alice", "env_a_0123456789", "alice_os");
    seed_account_and_env(&fixture.db, 2, "bob", "env_b_0123456789", "bob_os");
    seed_parent_session(
        &fixture.db,
        "ses_a_parent_0123456789abcde",
        1,
        "env_a_0123456789",
        "opencode-work",
        "/a",
    );
    seed_parent_session(
        &fixture.db,
        "ses_b_parent_0123456789abcde",
        2,
        "env_b_0123456789",
        "opencode-work",
        "/b",
    );
    let store = Store::open_initialized(&fixture.db).unwrap();
    let fp = "b".repeat(64);
    let d1 = match store
        .create_delegation(
            NewDelegation {
                id: "dlg_tree1_0123456789abcdef0",
                account_id: 1,
                parent_session_id: "ses_a_parent_0123456789abcde",
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key: "t1",
                fingerprint: &fp,
                target_environment_id: "env_a_0123456789",
                target_instance_id: "opencode-work",
                target_system_account: "alice_os",
                target_directory: "/a",
                target_canonical_directory: "/a",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "root 1",
                references_json: "[]",
                child_request_id: "creq_tree1_0123456789abcdef",
                reserved_child_session_id: "ses_tree1_child_0123456789ab",
                target_connection_generation: 1,
            },
            None,
            100,
        )
        .unwrap()
    {
        StartDelegationResult::Created(d) => d,
        _ => panic!(),
    };
    store
        .confirm_delegation_child_session(
            &d1.id,
            &d1.child_request_id,
            &d1.reserved_child_session_id,
            1,
            101,
        )
        .unwrap();

    let d2 = match store
        .create_delegation(
            NewDelegation {
                id: "dlg_tree2_0123456789abcdef0",
                account_id: 1,
                parent_session_id: "ses_a_parent_0123456789abcde",
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key: "t2",
                fingerprint: &fp,
                target_environment_id: "env_a_0123456789",
                target_instance_id: "opencode-work",
                target_system_account: "alice_os",
                target_directory: "/a",
                target_canonical_directory: "/a",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "root 2",
                references_json: "[]",
                child_request_id: "creq_tree2_0123456789abcdef",
                reserved_child_session_id: "ses_tree2_child_0123456789ab",
                target_connection_generation: 1,
            },
            None,
            102,
        )
        .unwrap()
    {
        StartDelegationResult::Created(d) => d,
        _ => panic!(),
    };

    // Cancel targeting nodes from a different root_delegation_id -> BindingMismatch.
    assert_eq!(
        store.record_cancel_operation(
            "can_crossroot_0123456789abc",
            1,
            &d1.id,
            &[&d1.id, &d2.id],
            DelegationCancelScope::Tree,
            DelegationPrincipalKind::ParentSession,
            "ses_a_parent_0123456789abcde",
            1,
            "cancel-k1",
            110,
        ),
        Err(DelegationDbError::BindingMismatch)
    );

    // Cancel with stale controller epoch -> StaleControllerEpoch.
    assert_eq!(
        store.record_cancel_operation(
            "can_staleepoch_0123456789ab",
            1,
            &d1.id,
            &[&d1.id],
            DelegationCancelScope::Child,
            DelegationPrincipalKind::ParentSession,
            "ses_a_parent_0123456789abcde",
            99,
            "cancel-k2",
            110,
        ),
        Err(DelegationDbError::StaleControllerEpoch)
    );

    // Enqueue supplement with mismatched child_session_id -> BindingMismatch.
    assert_eq!(
        store.enqueue_delegation_supplement(
            "qsup_forged_0123456789abcde",
            1,
            &d1.id,
            "ses_a_parent_0123456789abcde",
            DelegationPrincipalKind::ParentSession,
            "ses_a_parent_0123456789abcde",
            1,
            "q-k1",
            "follow up",
            110,
        ),
        Err(DelegationDbError::BindingMismatch)
    );
}

// =========================================================================
// 15. Idempotency reuses same fingerprint across generation change; param change -> 409
// =========================================================================
#[tokio::test]
async fn delegation_idempotency_reuses_same_fingerprint_across_generation_change() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "box", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );

    let (ws1, ready1) = connect_daemon(&server, &fixture, &cred).await;
    let (submits1, h1) = spawn_fake_target_daemon(
        ws1,
        FakeTargetConfig {
            env_id: env_id.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: false,
            terminal_summary: None,
        },
    );

    let payload = json!({
        "parent_session_id": "ses_parent0123456789abcdef01",
        "target": target_body(&env_id, "dev_os", "/workspace"),
        "task_text": "Same task",
    });
    let first = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "gen-invariant-key")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 202);
    let first_body: Value = first.json().await.unwrap();
    assert_eq!(submits1.load(Ordering::SeqCst), 1);

    // Reconnect Daemon so connection_generation advances (G -> G+1).
    h1.abort();
    let (ws2, ready2) = connect_daemon(&server, &fixture, &cred).await;
    assert!(ready2.connection_generation.unwrap() > ready1.connection_generation.unwrap());
    let (submits2, _h2) = spawn_fake_target_daemon(
        ws2,
        FakeTargetConfig {
            env_id: env_id.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: false,
            terminal_summary: None,
        },
    );

    // Same key + same params after generation change -> reuses original delegation, 0 new submits!
    let second = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "gen-invariant-key")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 202);
    let second_body: Value = second.json().await.unwrap();
    assert_eq!(second_body["delegation_id"], first_body["delegation_id"]);
    assert_eq!(submits2.load(Ordering::SeqCst), 0);

    // Same key + changed task_text -> 409 idempotency_conflict!
    let conflict = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "gen-invariant-key")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "dev_os", "/workspace"),
            "task_text": "Different task",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409);
    assert_eq!(
        conflict.json::<Value>().await.unwrap(),
        json!({"error": "idempotency_conflict"})
    );
}

// =========================================================================
// 16 & 17. R1 Fingerprint covers all 8 target fields + exact golden vector
// =========================================================================
#[test]
fn delegation_fingerprint_covers_all_eight_target_fields_including_system_account() {
    let base = DelegationFingerprintParams {
        parent_session_id: "ses_parent0123456789abcdef01",
        target_environment_id: "env_0123456789abcdef",
        target_instance_id: "opencode-work",
        target_system_account: "devuser",
        target_directory: "/workspace/repo",
        target_canonical_directory: "/workspace/repo",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "Test 8 target fields",
        references: &[],
    };
    let base_fp = compute_delegation_fingerprint(base).unwrap();
    let variants = [
        DelegationFingerprintParams {
            target_environment_id: "env_other",
            ..base
        },
        DelegationFingerprintParams {
            target_instance_id: "opencode-2",
            ..base
        },
        DelegationFingerprintParams {
            target_system_account: "devuser2",
            ..base
        },
        DelegationFingerprintParams {
            target_directory: "/workspace/other",
            ..base
        },
        DelegationFingerprintParams {
            target_canonical_directory: "/real/other",
            ..base
        },
        DelegationFingerprintParams {
            target_provider_id: "openai",
            ..base
        },
        DelegationFingerprintParams {
            target_model_id: "gpt-5",
            ..base
        },
        DelegationFingerprintParams {
            target_variant: "high",
            ..base
        },
    ];
    for variant in variants {
        assert_ne!(compute_delegation_fingerprint(variant).unwrap(), base_fp);
    }
}

#[test]
fn delegation_fingerprint_golden_vector_strips_generations_and_is_order_invariant() {
    const GOLDEN: &str = "1faf4613fb6ea79951a4ecde9cd081503f341bfa1e2de3dc35e5e507bbbfd406";
    let ref_file = |connection_generation: u64| ChatReference {
        kind: ReferenceKind::File,
        path: "src/lib.rs".into(),
        digest: "a".repeat(64),
        binding: FileSessionBinding {
            account: "owner".into(),
            session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: "env_parent0123456789".into(),
            instance_id: "opencode-parent".into(),
            system_account: "owneruser".into(),
            connection_generation,
            root: "/workspace/parent".into(),
        },
        diff_scope: None,
        baseline: None,
    };
    let ref_diff = |connection_generation: u64| ChatReference {
        kind: ReferenceKind::Diff,
        path: "src/lib.rs".into(),
        digest: "b".repeat(64),
        binding: FileSessionBinding {
            account: "owner".into(),
            session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: "env_parent0123456789".into(),
            instance_id: "opencode-parent".into(),
            system_account: "owneruser".into(),
            connection_generation,
            root: "/workspace/parent".into(),
        },
        diff_scope: Some(GitDiffScope::Staged),
        baseline: Some("head_to_index".into()),
    };

    let refs_a = vec![ref_file(7), ref_diff(19)];
    let params = DelegationFingerprintParams {
        parent_session_id: "ses_parent0123456789abcdef01",
        target_environment_id: "env_0123456789abcdef",
        target_instance_id: "opencode-work",
        target_system_account: "devuser",
        target_directory: "/workspace/repo",
        target_canonical_directory: "/workspace/repo",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "Inspect the failing test",
        references: &refs_a,
    };
    let canonical_json = canonical_delegation_fingerprint_json(params).unwrap();
    // Cross-verify protocol pure-Rust SHA-256 against `sha2::Sha256`.
    assert_eq!(sha256_hex_ref(&canonical_json), GOLDEN);
    assert_eq!(compute_delegation_fingerprint(params).unwrap(), GOLDEN);

    // Order swap & generation swap preserve exact GOLDEN SHA.
    let refs_b = vec![ref_diff(7), ref_file(19)];
    assert_eq!(
        compute_delegation_fingerprint(DelegationFingerprintParams {
            references: &refs_b,
            ..params
        })
        .unwrap(),
        GOLDEN
    );
    let refs_c = vec![ref_file(999), ref_diff(1)];
    assert_eq!(
        compute_delegation_fingerprint(DelegationFingerprintParams {
            references: &refs_c,
            ..params
        })
        .unwrap(),
        GOLDEN
    );
}

// =========================================================================
// 18. HTTP requires Idempotency-Key header and rejects body request_key
// =========================================================================
#[tokio::test]
async fn delegation_http_requires_idempotency_header_and_rejects_body_request_key() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, _) = pair_daemon(&server, &client, &cookie, &csrf, "box", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );

    // Missing header -> 400 invalid_idempotency_key.
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "dev_os", "/workspace"),
            "task_text": "hello",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "invalid_idempotency_key"})
    );

    // Duplicate Idempotency-Key headers -> 400 invalid_idempotency_key.
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "k1")
        .header("Idempotency-Key", "k2")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "dev_os", "/workspace"),
            "task_text": "hello",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "invalid_idempotency_key"})
    );

    // Body carrying `request_key` or `connection_generation` -> 400 invalid_request.
    for extra_key in ["request_key", "connection_generation"] {
        let mut body = json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "dev_os", "/workspace"),
            "task_text": "hello",
        });
        body[extra_key] = if extra_key == "connection_generation" {
            json!(1)
        } else {
            json!("body-key")
        };
        let r = client
            .post(server.url("/api/delegations"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .header("Idempotency-Key", "valid-header-key")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        assert_eq!(
            r.json::<Value>().await.unwrap(),
            json!({"error": "invalid_request"})
        );
    }
}

// =========================================================================
// 19. Normal result projection writes parent chat_events strictly once
// =========================================================================
#[tokio::test]
async fn delegation_result_projection_writes_parent_once() {
    assert_single_result_projection(true).await;
}

#[tokio::test]
async fn rejected_delegation_submit_projects_failure_without_binding_a_child() {
    assert_single_result_projection(false).await;
}

async fn assert_single_result_projection(accept_submit: bool) {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "box", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );

    let (ws, _) = connect_daemon(&server, &fixture, &cred).await;
    let (tx, receipt) = tokio::sync::oneshot::channel();
    let (submits, _h) = spawn_fake_target_observing_ack(
        ws,
        FakeTargetConfig {
            env_id: env_id.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace".into(),
            supports_delegation: true,
            accept_submit,
            reject_error: None,
            emit_terminal: true,
            terminal_summary: Some(DelegationResultSummary {
                text: "Root cause fixed".into(),
                truncated: false,
                error_code: None,
            }),
        },
        accept_submit.then_some(tx),
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "proj-once")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "dev_os", "/workspace"),
            "task_text": "Fix bug",
            "wait_timeout_secs": 5,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    let dlg_id = body["delegation_id"].as_str().unwrap();
    assert_eq!(submits.load(Ordering::SeqCst), 1);
    if accept_submit {
        assert_eq!(body["state"], "succeeded");
        assert_eq!(body["result_summary"]["text"], "Root cause fixed");
        let ack = tokio::time::timeout_at(deadline, receipt)
            .await
            .expect("missing terminal ACK")
            .unwrap();
        assert!(validate_delegation_event_ack(&ack));
        assert_eq!(ack.delegation_id, dlg_id);
        assert_eq!(ack.through_daemon_seq, 1);
        assert_delivered_after_terminal_ack(&server, &client, &cookie, &body).await;
    } else {
        assert_eq!(body["result_delivery_state"], "delivered");
        assert_eq!(body["state"], "failed");
        assert_eq!(body["error_code"], "target_unavailable");
        assert_eq!(body["child_session_id"], Value::Null);
        assert_eq!(
            db_query_i64(
                &fixture.db,
                "SELECT COUNT(*) FROM chat_sessions WHERE id = (SELECT reserved_child_session_id FROM delegations WHERE id = ?1)",
                dlg_id,
            ),
            0
        );
    }

    // Re-invoking project_delegation_result_to_parent must remain strictly idempotent (1 row).
    let store = Store::open_initialized(&fixture.db).unwrap();
    let (_, second_ev) = store
        .project_delegation_result_to_parent(dlg_id, 999)
        .unwrap()
        .unwrap();
    assert!(second_ev.is_none());

    let conn = Connection::open(&fixture.db).unwrap();
    let expected_eid = format!("{dlg_id}:result");
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chat_events WHERE session_id = 'ses_parent0123456789abcdef01' AND event_id = ?1",
            params![expected_eid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

async fn assert_delivered_after_terminal_ack(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    created: &Value,
) {
    // POST waits for the child terminal. Its snapshot can precede the separate
    // parent projection transaction, which the server attempts before ACK.
    match created["result_delivery_state"].as_str() {
        Some("pending") => assert_eq!(created.get("result_delivered_at"), Some(&Value::Null)),
        Some("delivered") => assert!(created["result_delivered_at"].is_i64()),
        other => panic!("unexpected result delivery state: {other:?}"),
    }
    let id = created["delegation_id"].as_str().unwrap();
    let response = client
        .get(server.url(&format!("/api/delegations/{id}")))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let detail: Value = response.json().await.unwrap();
    assert_eq!(detail["delegation_id"], id);
    assert_eq!(detail["state"], "succeeded");
    assert_eq!(detail["result_summary"], created["result_summary"]);
    assert_eq!(detail["result_delivery_state"], "delivered");
    assert!(detail["result_delivered_at"].is_i64());
}

#[tokio::test]
async fn delegation_result_projection_is_idempotent_after_duplicate_terminal() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "box", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );
    let (mut ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let mut receipts = Vec::new();
    let mut submits = 0;
    let env_clone = env_id.clone();
    let daemon = tokio::spawn(async move {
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
                    let resp = if req.action == TARGET_ACTION_LIST_INSTANCES {
                        TargetResponse {
                            bot_memory_proof: None,
                            supports_bot_prompt: false,
                            message_type: TARGET_RESPONSE_TYPE.into(),
                            request_id: req.request_id,
                            environment_id: env_clone.clone(),
                            action: req.action,
                            ok: true,
                            instances: vec![TargetInstanceView {
                                supports_bot_prompt: false,
                                id: "opencode-work".into(),
                                tool: "opencode".into(),
                                tool_label: "OpenCode".into(),
                                system_account: "dev_os".into(),
                                status: "available".into(),
                                supports_delegation: true,
                            }],
                            instance_id: None,
                            directory: None,
                            canonical_directory: None,
                            models: Vec::new(),
                            interactions: Vec::new(),
                            supports_interrupt: true,
                            supports_delegation: true,
                            capabilities: None,
                            error: None,
                        }
                    } else {
                        TargetResponse {
                            bot_memory_proof: None,
                            supports_bot_prompt: false,
                            message_type: TARGET_RESPONSE_TYPE.into(),
                            request_id: req.request_id,
                            environment_id: env_clone.clone(),
                            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
                            ok: true,
                            instances: Vec::new(),
                            instance_id: req.instance_id,
                            directory: req.directory,
                            canonical_directory: Some("/workspace".into()),
                            models: default_test_models(),
                            interactions: vec!["permission".into()],
                            supports_interrupt: true,
                            supports_delegation: true,
                            capabilities: Some(default_test_capability_projection(
                                "opencode-work",
                                last_connected_generation(&env_clone),
                                true,
                            )),
                            error: None,
                        }
                    };
                    let _ = ws
                        .send(WsMessage::Text(
                            serde_json::to_string(&resp).unwrap().into(),
                        ))
                        .await;
                }
                Some(DELEGATION_SUBMIT_TYPE) => {
                    submits += 1;
                    let submit: DelegationSubmit = serde_json::from_value(val).unwrap();
                    let ack = DelegationSubmitAck {
                        message_type: DELEGATION_SUBMIT_ACK_TYPE.into(),
                        delegation_id: submit.delegation_id.clone(),
                        child_request_id: submit.child_request_id.clone(),
                        child_session_id: submit.child_session_id.clone(),
                        environment_id: env_clone.clone(),
                        connection_generation: submit.connection_generation,
                        ok: true,
                        error: None,
                        interactions: vec!["permission".into()],
                        supports_interrupt: true,
                        supports_delegation: true,
                    };
                    let frame = |seq, event| {
                        late_event_frame(
                            &submit.delegation_id,
                            &submit.child_request_id,
                            &submit.child_session_id,
                            &env_clone,
                            submit.connection_generation,
                            seq,
                            event,
                        )
                    };
                    let running = frame(
                        1,
                        DelegationEventData::Status {
                            state: DelegationDaemonStatus::Running,
                        },
                    );
                    let terminal = frame(
                        2,
                        DelegationEventData::Terminal {
                            state: DelegationTerminalState::Succeeded,
                            error_code: None,
                            summary: Some(DelegationResultSummary {
                                text: "Duplicate terminal proof".into(),
                                truncated: false,
                                error_code: None,
                            }),
                        },
                    );
                    // Neither a mismatched ACK nor an event can confirm the reserved child.
                    let stale = DelegationSubmitAck {
                        connection_generation: ack.connection_generation + 1,
                        ..ack.clone()
                    };
                    let wrong_child = DelegationSubmitAck {
                        child_session_id: submit.parent_session_id.clone(),
                        ..ack.clone()
                    };
                    let early = frame(
                        1,
                        DelegationEventData::Status {
                            state: DelegationDaemonStatus::Waiting,
                        },
                    );
                    for rejected in [json!(stale), json!(wrong_child), json!(early)] {
                        ws.feed(WsMessage::Text(rejected.to_string().into()))
                            .await
                            .unwrap();
                    }
                    // A fast Daemon may flush the submit ACK and its first event together.
                    ws.feed(WsMessage::Text(serde_json::to_string(&ack).unwrap().into()))
                        .await
                        .unwrap();
                    for event in [&running, &terminal, &terminal] {
                        ws.send(WsMessage::Text(
                            serde_json::to_string(event).unwrap().into(),
                        ))
                        .await
                        .unwrap();
                    }
                }
                Some(DELEGATION_EVENT_ACK_TYPE) => {
                    let receipt: DelegationEventAck = serde_json::from_value(val).unwrap();
                    assert!(validate_delegation_event_ack(&receipt));
                    receipts.push(receipt);
                    if receipts.len() == 3 {
                        break;
                    }
                }
                _ => {}
            }
        }
        (receipts, submits)
    });

    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "dup-terminal-proj")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "dev_os", "/workspace"),
            "task_text": "Fix bug twice",
            "wait_timeout_secs": 5,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    let dlg_id = body["delegation_id"].as_str().unwrap();
    assert_eq!(body["state"], "succeeded");
    assert_eq!(body["result_summary"]["text"], "Duplicate terminal proof");
    let (receipts, submits) = tokio::time::timeout(Duration::from_secs(5), daemon)
        .await
        .expect("missing event ACK")
        .unwrap();
    assert_eq!(submits, 1);
    assert_eq!(receipts.len(), 3);
    for (receipt, seq) in receipts.iter().zip([1, 2, 2]) {
        assert_eq!(receipt.through_daemon_seq, seq);
        assert_eq!(receipt.delegation_id, dlg_id);
        assert_eq!(receipt.environment_id, env_id);
        assert_eq!(
            Some(receipt.connection_generation),
            ready.connection_generation
        );
        assert_eq!(receipt.child_session_id, body["child_session_id"]);
        assert_eq!(receipt.child_request_id, body["child_request_id"]);
        assert_eq!(
            receipt.event_id,
            format!("{}:{seq}", receipt.child_request_id)
        );
    }

    assert_delivered_after_terminal_ack(&server, &client, &cookie, &body).await;
    let store = Store::open_initialized(&fixture.db).unwrap();
    let (_, again) = store
        .project_delegation_result_to_parent(dlg_id, 999)
        .unwrap()
        .unwrap();
    assert!(again.is_none());
    let conn = Connection::open(&fixture.db).unwrap();
    let expected_eid = format!("{dlg_id}:result");
    let parent_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chat_events WHERE session_id = 'ses_parent0123456789abcdef01' AND event_id = ?1",
            params![expected_eid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        parent_rows, 1,
        "duplicate terminal must project parent result once"
    );
    let persisted = store
        .find_delegation_for_account(dlg_id, 1)
        .unwrap()
        .unwrap();
    assert_eq!(persisted.last_daemon_seq, 2);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND daemon_seq = 1 AND kind = 'status'",
            dlg_id,
        ),
        1
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND daemon_seq = 2",
            dlg_id,
        ),
        1
    );
}

// =========================================================================
// 20. G4: Event 512 FIFO retention and exact K=0/1/2 410 cursor_expired matrix
// =========================================================================
#[tokio::test]
async fn delegation_events_512_fifo_retention_and_k0_k1_k2_410_cursor_expired() {
    let fixture = Fixture::new();
    seed_account_and_env(&fixture.db, 1, "alice", "env_fifo_01234567", "dev_os");
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        "env_fifo_01234567",
        "opencode-work",
        "/workspace",
    );
    // Start the Server before seeding the non-terminal delegation so startup
    // recovery does not append a verification_required event into this FIFO
    // window; this test measures the pure 512-row retention window.
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, _csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let store = Store::open_initialized(&fixture.db).unwrap();
    let fp = "c".repeat(64);
    let dlg_id = "dlg_fifo_0123456789abcdef01";
    store
        .create_delegation(
            NewDelegation {
                id: dlg_id,
                account_id: 1,
                parent_session_id: "ses_parent0123456789abcdef01",
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key: "fifo-key",
                fingerprint: &fp,
                target_environment_id: "env_fifo_01234567",
                target_instance_id: "opencode-work",
                target_system_account: "dev_os",
                target_directory: "/workspace",
                target_canonical_directory: "/workspace",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "FIFO test",
                references_json: "[]",
                child_request_id: "creq_fifo_0123456789abcdef0",
                reserved_child_session_id: "ses_child_fifo_0123456789ab",
                target_connection_generation: 1,
            },
            None,
            100,
        )
        .unwrap();

    store
        .confirm_delegation_child_session(
            dlg_id,
            "creq_fifo_0123456789abcdef0",
            "ses_child_fifo_0123456789ab",
            1,
            100,
        )
        .unwrap();

    // Write 512 events -> window is [1..=512]; K=0, 1, 2 all return 200.
    for i in 1..=512i64 {
        let payload = json!({"kind": "progress", "summary": format!("step {i}")}).to_string();
        store
            .append_server_delegation_event(dlg_id, "progress", &payload, 100 + i)
            .unwrap();
    }

    for (k, expected_first) in [(0, 1), (1, 2), (2, 3)] {
        let r = client
            .get(server.url(&format!(
                "/api/delegations/{dlg_id}/events?after_seq={k}&limit=5"
            )))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "at 512 events after_seq={k}");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["min_available_seq"], 1);
        assert_eq!(body["last_seq"], 512);
        assert_eq!(body["events"][0]["seq"], expected_first);
    }

    // Write 513th event -> FIFO evicts seq=1, window is [2..=513], row count stays 512!
    let payload513 = json!({"kind": "progress", "summary": "step 513"}).to_string();
    store
        .append_server_delegation_event(dlg_id, "progress", &payload513, 700)
        .unwrap();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
                params![dlg_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 512);
    }

    // K=0 -> 200 starting at seq=2
    let r0 = client
        .get(server.url(&format!(
            "/api/delegations/{dlg_id}/events?after_seq=0&limit=5"
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r0.status(), 200);
    let b0: Value = r0.json().await.unwrap();
    assert_eq!(b0["min_available_seq"], 2);
    assert_eq!(b0["last_seq"], 513);
    assert_eq!(b0["events"][0]["seq"], 2);

    // K=1 -> 410 cursor_expired (min=2, last=513)
    let r1 = client
        .get(server.url(&format!(
            "/api/delegations/{dlg_id}/events?after_seq=1&limit=5"
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), 410);
    assert_eq!(
        r1.json::<Value>().await.unwrap(),
        json!({"error": "cursor_expired", "min_available_seq": 2, "last_seq": 513})
    );

    // K=2 -> 200 starting at seq=3
    let r2 = client
        .get(server.url(&format!(
            "/api/delegations/{dlg_id}/events?after_seq=2&limit=5"
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), 200);
    let b2: Value = r2.json().await.unwrap();
    assert_eq!(b2["events"][0]["seq"], 3);
}

// =========================================================================
// 21. G4: Size boundaries reject without truncation/trimming & redact secrets
// =========================================================================
#[test]
fn delegation_size_boundaries_reject_without_truncation_or_trimming_and_redact_secrets() {
    // 1. result_summary: 16,384 B (including multi-byte UTF-8) passes; 16,385 B rejects!
    let base_len = serde_json::to_vec(&DelegationResultSummary {
        text: String::new(),
        truncated: false,
        error_code: None,
    })
    .unwrap()
    .len();
    let max_text_bytes = MAX_DELEGATION_RESULT_SUMMARY_BYTES - base_len;
    // Use 3-byte UTF-8 chars ('中') + ASCII filler to hit exact byte boundary.
    let multibyte_count = (max_text_bytes / 3) - 1;
    let rem = max_text_bytes - multibyte_count * 3;
    let exact_text = format!("{}{}", "中".repeat(multibyte_count), "x".repeat(rem));
    assert_eq!(exact_text.len(), max_text_bytes);
    let exact_summary = DelegationResultSummary {
        text: exact_text.clone(),
        truncated: false,
        error_code: None,
    };
    assert_eq!(
        serde_json::to_vec(&exact_summary).unwrap().len(),
        MAX_DELEGATION_RESULT_SUMMARY_BYTES
    );
    validate_delegation_result_summary(&exact_summary).unwrap();

    let over_summary = DelegationResultSummary {
        text: format!("{exact_text}y"),
        truncated: false,
        error_code: None,
    };
    assert_eq!(
        serde_json::to_vec(&over_summary).unwrap().len(),
        MAX_DELEGATION_RESULT_SUMMARY_BYTES + 1
    );
    assert_eq!(
        validate_delegation_result_summary(&over_summary).unwrap_err(),
        "limit_exceeded"
    );

    // 2. delegation_result targets: 64 compact accepted; 65 rejected limit_exceeded; 64 huge -> frame_too_large.
    let make_target = |i: usize, dev_len: usize| DelegationTargetSummary {
        environment_id: format!("env_{i:016}"),
        device_name: "d".repeat(dev_len),
        system_account: "devuser".into(),
        instance_id: format!("inst-{i:04}"),
        tool: "opencode".into(),
        status: DelegationTargetStatus::Online,
        supports_delegation: true,
    };
    let make_res = |targets: Vec<DelegationTargetSummary>| DelegationResult {
        message_type: DELEGATION_RESULT_TYPE.into(),
        call_id: "call_0123456789abcdef0123456".into(),
        environment_id: "env_parent0123456789".into(),
        connection_generation: 1,
        parent_session_id: "ses_parent0123456789abcdef01".into(),
        ok: true,
        delegation_id: None,
        state: None,
        result_delivery_state: None,
        summary: None,
        targets: Some(targets),
        next_action: None,
        error: None,
    };
    let compact_64 = make_res(
        (0..MAX_DELEGATION_LIST_TARGETS)
            .map(|i| make_target(i, 4))
            .collect(),
    );
    assert!(serde_json::to_vec(&compact_64).unwrap().len() <= MAX_DELEGATION_RESULT_FRAME_BYTES);
    validate_delegation_result(&compact_64).unwrap();

    let over_65 = make_res(
        (0..MAX_DELEGATION_LIST_TARGETS + 1)
            .map(|i| make_target(i, 4))
            .collect(),
    );
    assert_eq!(
        validate_delegation_result(&over_65).unwrap_err(),
        "limit_exceeded"
    );

    // 64 targets with long fields exceeding 32,768 B -> frame_too_large (never trimmed/paginated).
    let oversized_64 = make_res(
        (0..MAX_DELEGATION_LIST_TARGETS)
            .map(|i| DelegationTargetSummary {
                environment_id: format!("env_{i:060}"),
                device_name: "d".repeat(128),
                system_account: "s".repeat(64),
                instance_id: format!("i{:063}", i),
                tool: "t".repeat(64),
                status: DelegationTargetStatus::Online,
                supports_delegation: true,
            })
            .collect(),
    );
    assert!(serde_json::to_vec(&oversized_64).unwrap().len() > MAX_DELEGATION_RESULT_FRAME_BYTES);
    assert_eq!(
        validate_delegation_result(&oversized_64).unwrap_err(),
        "frame_too_large"
    );
}

// =========================================================================
// 22. R2-A: Reference size & HTTP body bounds + exact error mapping
// =========================================================================
#[tokio::test]
async fn delegation_reference_size_and_http_body_bounds_and_error_mapping() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, _) = pair_daemon(&server, &client, &cookie, &csrf, "box", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );

    // 1. HTTP body 81,920 B accepted by body limit; 81,921 B -> 413 frame_too_large!
    let mut base_bytes = serde_json::to_vec(&json!({
        "parent_session_id": "ses_parent0123456789abcdef01",
        "target": target_body(&env_id, "dev_os", "/workspace"),
        "task_text": "hello",
    }))
    .unwrap();
    let pad_81920 = MAX_DELEGATION_HTTP_BODY_BYTES - base_bytes.len();
    base_bytes.extend(std::iter::repeat_n(b' ', pad_81920));
    assert_eq!(base_bytes.len(), MAX_DELEGATION_HTTP_BODY_BYTES);
    let r_exact = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "body-81920")
        .header("Content-Type", "application/json")
        .body(base_bytes.clone())
        .send()
        .await
        .unwrap();
    // Passes body limit (reaches offline target check -> 409, NOT 413).
    assert_ne!(r_exact.status(), 413);

    base_bytes.push(b' ');
    assert_eq!(base_bytes.len(), MAX_DELEGATION_HTTP_BODY_BYTES + 1);
    let r_over = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "body-81921")
        .header("Content-Type", "application/json")
        .body(base_bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(r_over.status(), 413);
    assert_eq!(
        r_over.json::<Value>().await.unwrap(),
        json!({"error": "frame_too_large"})
    );

    // 2. Reference count 9 -> 422 limit_exceeded; 8 valid passes outer normalization.
    let make_ref = |idx: usize, root_len: usize, path_len: usize| ChatReference {
        kind: ReferenceKind::File,
        path: format!("f{idx}/{}", "p".repeat(path_len)),
        digest: "d".repeat(64),
        binding: FileSessionBinding {
            account: "alice".into(),
            session_id: "ses_parent0123456789abcdef01".into(),
            environment_id: env_id.clone(),
            instance_id: "opencode-work".into(),
            system_account: "dev_os".into(),
            connection_generation: 1,
            root: format!("/{}", "r".repeat(root_len)),
        },
        diff_scope: None,
        baseline: None,
    };
    let eight: Vec<ChatReference> = (0..MAX_DELEGATION_REFERENCES)
        .map(|i| make_ref(i, 10, 5))
        .collect();
    assert!(canonical_delegation_references(&eight).is_ok());
    let nine: Vec<ChatReference> = (0..MAX_DELEGATION_REFERENCES + 1)
        .map(|i| make_ref(i, 10, 5))
        .collect();
    assert_eq!(
        canonical_delegation_references(&nine).unwrap_err(),
        "limit_exceeded"
    );

    // HTTP 9 references -> 422 limit_exceeded.
    let r_nine = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "refs-nine")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "dev_os", "/workspace"),
            "task_text": "hello",
            "references": nine,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_nine.status(), 422);
    assert_eq!(
        r_nine.json::<Value>().await.unwrap(),
        json!({"error": "limit_exceeded"})
    );

    // 3. Single reference exact 8,192 B passes; 8,193 B -> limit_exceeded.
    // Note: path max is 4096 and root max is 4096, so combining both hits 8192/8193!
    let mut big_ref = make_ref(0, 4090, 3600);
    let current_len = serde_json::to_vec(&big_ref).unwrap().len();
    let delta = MAX_DELEGATION_REFERENCE_JSON_BYTES - current_len;
    big_ref.path.push_str(&"q".repeat(delta));
    assert_eq!(
        serde_json::to_vec(&big_ref).unwrap().len(),
        MAX_DELEGATION_REFERENCE_JSON_BYTES
    );
    assert!(canonical_delegation_references(&[big_ref.clone()]).is_ok());
    big_ref.path.push('z');
    assert_eq!(
        serde_json::to_vec(&big_ref).unwrap().len(),
        MAX_DELEGATION_REFERENCE_JSON_BYTES + 1
    );
    assert_eq!(
        canonical_delegation_references(&[big_ref]).unwrap_err(),
        "limit_exceeded"
    );

    // 4. Total references array > 32,768 B (each <= 8,192 B) -> 422 limit_exceeded.
    let mut total_over: Vec<ChatReference> = (0..8).map(|i| make_ref(i, 3950, 200)).collect();
    let total_json = serde_json::to_string(&total_over).unwrap();
    assert!(total_json.len() > MAX_DELEGATION_REFERENCES_JSON_BYTES);
    assert_eq!(
        canonical_delegation_references(&total_over).unwrap_err(),
        "limit_exceeded"
    );
    // Shrink to <= 32,768 B -> accepted.
    for r in &mut total_over {
        r.binding.root = format!("/{}", "r".repeat(3500));
    }
    let (_, ok_json) = canonical_delegation_references(&total_over).unwrap();
    assert!(ok_json.len() <= MAX_DELEGATION_REFERENCES_JSON_BYTES);

    // 5. Duplicate logical target (kind, path, diff_scope) -> 409 request_conflict.
    let dup = vec![make_ref(0, 10, 5), {
        let mut r = make_ref(0, 10, 5);
        r.digest = "e".repeat(64);
        r
    }];
    let r_dup = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "refs-dup")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "dev_os", "/workspace"),
            "task_text": "hello",
            "references": dup,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_dup.status(), 409);
    assert_eq!(
        r_dup.json::<Value>().await.unwrap(),
        json!({"error": "request_conflict"})
    );
}

// =========================================================================
// 23. R3: Layered wrappers (HTTP/WSS strict, raw ChatReference ADR-0028 compat)
// =========================================================================
#[tokio::test]
async fn delegation_references_layered_wrappers_and_persistence_canonicalization() {
    // 1. Raw protocol ChatReference & FileSessionBinding keep ADR-0028 forward-compat (ignore unknown fields).
    let raw_with_extra = json!({
        "kind": "file",
        "path": "src/lib.rs",
        "digest": "a".repeat(64),
        "binding": {
            "account": "alice",
            "session_id": "ses_parent0123456789abcdef01",
            "environment_id": "env_0123456789abcdef",
            "instance_id": "opencode-work",
            "system_account": "dev_os",
            "connection_generation": 2,
            "root": "/workspace",
            "future_compat_field": "ok"
        },
        "diff_scope": null,
        "baseline": null,
        "future_outer": true
    });
    let raw_parsed: ChatReference = serde_json::from_value(raw_with_extra.clone()).unwrap();
    assert_eq!(raw_parsed.path, "src/lib.rs");

    // 2. WSS DelegationChatReferenceWire rejects unknown fields on outer and binding!
    assert!(serde_json::from_value::<DelegationChatReferenceWire>(raw_with_extra).is_err());

    // 3. Persistence canonicalization uses #94 canonical_chat_references & parse_chat_references_json,
    // while fingerprint strictly strips generation (distinct from compare_chat_references).
    let mut r_gen2 = raw_parsed.clone();
    r_gen2.binding.connection_generation = 2;
    let mut r_gen10 = raw_parsed;
    r_gen10.binding.connection_generation = 10;
    assert_eq!(
        compare_chat_references(&r_gen2, &r_gen10),
        std::cmp::Ordering::Less
    );
    let (_, persisted_json) = canonical_chat_references(&[r_gen2.clone()]).unwrap();
    assert!(persisted_json.contains("\"connection_generation\":2"));
    assert!(parse_chat_references_json(&persisted_json).is_ok());

    let fp2 = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: "ses_parent0123456789abcdef01",
        target_environment_id: "env_0123456789abcdef",
        target_instance_id: "opencode-work",
        target_system_account: "dev_os",
        target_directory: "/workspace",
        target_canonical_directory: "/workspace",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "hi",
        references: &[r_gen2],
    })
    .unwrap();
    let fp10 = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: "ses_parent0123456789abcdef01",
        target_environment_id: "env_0123456789abcdef",
        target_instance_id: "opencode-work",
        target_system_account: "dev_os",
        target_directory: "/workspace",
        target_canonical_directory: "/workspace",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "hi",
        references: &[r_gen10],
    })
    .unwrap();
    assert_eq!(fp2, fp10);

    // 4. HTTP ChatReferenceHttp rejects unknown field -> 400 invalid_request.
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, _) = pair_daemon(&server, &client, &cookie, &csrf, "box", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );
    let r = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "http-ref-unknown")
        .json(&json!({
            "parent_session_id": "ses_parent0123456789abcdef01",
            "target": target_body(&env_id, "dev_os", "/workspace"),
            "task_text": "hello",
            "references": [{
                "kind": "file",
                "path": "a.rs",
                "digest": "a".repeat(64),
                "binding": {
                    "account": "alice",
                    "session_id": "ses_parent0123456789abcdef01",
                    "environment_id": env_id,
                    "instance_id": "opencode-work",
                    "system_account": "dev_os",
                    "connection_generation": 1,
                    "root": "/workspace",
                    "sneaky": true
                },
                "diff_scope": null,
                "baseline": null
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "invalid_request"})
    );
}

// =========================================================================
// 24. NB-08: DDL CHECKs & code-level validation reject bad charset / control / hex
// =========================================================================
#[test]
fn delegation_ddl_checks_and_code_validation_reject_bad_charset_control_chars_and_hex() {
    let fixture = DatabaseFixture::new();
    seed_account_and_env(&fixture.db, 1, "alice", "env_chk_0123456789", "dev_os");
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        "env_chk_0123456789",
        "opencode-work",
        "/workspace",
    );
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();

    let try_insert =
        |id: &str, fp: &str, inst: &str, req_key: &str, caller_kind: &str, caller_id: &str| {
            conn.execute(
                "INSERT INTO delegations (
                id, account_id, parent_session_id, parent_delegation_id, root_delegation_id,
                depth, caller_kind, caller_id, parent_environment_id, request_key, fingerprint,
                target_environment_id, target_instance_id, target_system_account, target_directory,
                target_canonical_directory, target_provider_id, target_model_id, target_variant,
                task_text, references_json, child_request_id, reserved_child_session_id,
                child_session_id, child_confirmed_at, target_connection_generation, state,
                uncertain_reason, needs_verification, error_code, result_delivery_state,
                result_event_id, result_summary_json, result_delivered_at, last_event_seq,
                last_daemon_seq, controller_kind, controller_id, controller_epoch,
                created_at, updated_at, terminal_at
             ) VALUES (
                ?1, 1, 'ses_parent0123456789abcdef01', NULL, ?1,
                1, ?5, ?6, NULL, ?4, ?2,
                'env_chk_0123456789', ?3, 'dev_os', '/workspace',
                '/workspace', 'anthropic', 'claude-sonnet', '',
                'check', '[]', 'creq_chk_0123456789abcdef01', 'ses_chk_child_0123456789abcd',
                NULL, NULL, 1, 'submitting',
                NULL, 0, NULL, 'none',
                NULL, NULL, NULL, 0,
                0, 'parent_session', 'ses_parent0123456789abcdef01', 1,
                1, 1, NULL
             )",
                params![id, fp, inst, req_key, caller_kind, caller_id],
            )
        };

    let good_fp = "0123456789abcdef".repeat(4);
    // Uppercase hex in fingerprint -> rejected by DDL CHECK.
    assert!(
        try_insert(
            "dlg_chk_0123456789abcdef01",
            &"A".repeat(64),
            "opencode",
            "k1",
            "http_browser",
            "account:1"
        )
        .is_err()
    );
    // Bad instance_id ".." -> rejected by DDL CHECK.
    assert!(
        try_insert(
            "dlg_chk_0123456789abcdef01",
            &good_fp,
            "..",
            "k1",
            "http_browser",
            "account:1"
        )
        .is_err()
    );
    // Control char \x07 in request_key -> rejected by DDL CHECK.
    assert!(
        try_insert(
            "dlg_chk_0123456789abcdef01",
            &good_fp,
            "opencode",
            "bad\x07key",
            "http_browser",
            "account:1"
        )
        .is_err()
    );
    // cli_user caller_kind -> rejected by DDL CHECK.
    assert!(
        try_insert(
            "dlg_chk_0123456789abcdef01",
            &good_fp,
            "opencode",
            "k1",
            "cli_user",
            "account:1"
        )
        .is_err()
    );
    // Bad charset in delegation id -> rejected by DDL CHECK.
    assert!(
        try_insert(
            "dlg_bad!0123456789abcdef01",
            &good_fp,
            "opencode",
            "k1",
            "http_browser",
            "account:1"
        )
        .is_err()
    );

    // Code-level guard rejects Unicode C1 control char (U+0085) & Unicode NBSP (\u{00A0}) trim!
    let store = Store::open_initialized(&fixture.db).unwrap();
    for bad_key in [
        "key\u{0085}c1",
        "\u{00A0}leading_nbsp",
        "trailing_ideographic\u{3000}",
    ] {
        let err = store.create_delegation(
            NewDelegation {
                id: "dlg_code_0123456789abcdef01",
                account_id: 1,
                parent_session_id: "ses_parent0123456789abcdef01",
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key: bad_key,
                fingerprint: &good_fp,
                target_environment_id: "env_chk_0123456789",
                target_instance_id: "opencode",
                target_system_account: "dev_os",
                target_directory: "/workspace",
                target_canonical_directory: "/workspace",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "hello",
                references_json: "[]",
                child_request_id: "creq_code_0123456789abcdef0",
                reserved_child_session_id: "ses_code_child_0123456789ab",
                target_connection_generation: 1,
            },
            None,
            100,
        );
        assert_eq!(err.unwrap_err(), DelegationDbError::InvalidRequest);
    }
}

// =========================================================================
// 25. R4 / G5: v8 delegations.references_json BLOB byte CHECK + NUL + tampered schema
// =========================================================================
#[test]
fn delegation_v8_references_json_check_enforces_blob_bytes_and_rejects_nul_or_tampered_schema() {
    let fixture = Fixture::new();
    seed_account_and_env(&fixture.db, 1, "alice", "env_r4_0123456789", "dev_os");
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        "env_r4_0123456789",
        "opencode-work",
        "/workspace",
    );
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    let fp = "1".repeat(64);

    let try_ref_json = |id: &str, key: &str, creq: &str, rcs: &str, refs_json: &str| {
        conn.execute(
            "INSERT INTO delegations (
                id, account_id, parent_session_id, parent_delegation_id, root_delegation_id,
                depth, caller_kind, caller_id, parent_environment_id, request_key, fingerprint,
                target_environment_id, target_instance_id, target_system_account, target_directory,
                target_canonical_directory, target_provider_id, target_model_id, target_variant,
                task_text, references_json, child_request_id, reserved_child_session_id,
                child_session_id, child_confirmed_at, target_connection_generation, state,
                uncertain_reason, needs_verification, error_code, result_delivery_state,
                result_event_id, result_summary_json, result_delivered_at, last_event_seq,
                last_daemon_seq, controller_kind, controller_id, controller_epoch,
                created_at, updated_at, terminal_at
             ) VALUES (
                ?1, 1, 'ses_parent0123456789abcdef01', NULL, ?1,
                1, 'http_browser', 'account:1', NULL, ?2, ?3,
                'env_r4_0123456789', 'opencode-work', 'dev_os', '/workspace',
                '/workspace', 'anthropic', 'claude-sonnet', '',
                'check', ?4, ?5, ?6,
                NULL, NULL, 1, 'submitting',
                NULL, 0, NULL, 'none',
                NULL, NULL, NULL, 0,
                0, 'parent_session', 'ses_parent0123456789abcdef01', 1,
                1, 1, NULL
             )",
            params![id, key, fp, refs_json, creq, rcs],
        )
    };

    // 1 B rejected (< 2)
    assert!(
        try_ref_json(
            "dlg_r4_a_0123456789abcdef0",
            "k1",
            "creq_r4_a_0123456789abcdef",
            "ses_r4_a_0123456789abcdef0",
            "["
        )
        .is_err()
    );
    // 32,768 B passes
    let exact_32k = format!("[{}]", "a".repeat(32766));
    assert_eq!(exact_32k.len(), 32768);
    assert!(
        try_ref_json(
            "dlg_r4_b_0123456789abcdef0",
            "k2",
            "creq_r4_b_0123456789abcdef",
            "ses_r4_b_0123456789abcdef0",
            &exact_32k
        )
        .is_ok()
    );
    // 32,769 B ASCII rejected
    let over_ascii = format!("[{}]", "a".repeat(32767));
    assert_eq!(over_ascii.len(), 32769);
    assert!(
        try_ref_json(
            "dlg_r4_c_0123456789abcdef0",
            "k3",
            "creq_r4_c_0123456789abcdef",
            "ses_r4_c_0123456789abcdef0",
            &over_ascii
        )
        .is_err()
    );
    // Multi-byte UTF-8: char count 10,925 <= 32,768 but UTF-8 byte len = 32,769 -> REJECTED by CAST(... AS BLOB)!
    let multibyte = format!("[{}]", "中".repeat(10922) + "x");
    assert!(multibyte.chars().count() < 32768);
    assert_eq!(multibyte.len(), 32769);
    assert!(
        try_ref_json(
            "dlg_r4_d_0123456789abcdef0",
            "k4",
            "creq_r4_d_0123456789abcdef",
            "ses_r4_d_0123456789abcdef0",
            &multibyte
        )
        .is_err()
    );
    // Embedded NUL byte rejected!
    assert!(
        try_ref_json(
            "dlg_r4_e_0123456789abcdef0",
            "k5",
            "creq_r4_e_0123456789abcdef",
            "ses_r4_e_0123456789abcdef0",
            "[\0]"
        )
        .is_err()
    );
    drop(conn);

    // Tampered v8 DB (modifying references_json CHECK) rejected untouched with identical SHA-256!
    let tampered = fixture.dir.path().join("tampered-v8-refs.db");
    std::fs::copy(&fixture.db, &tampered).unwrap();
    {
        let c = Connection::open(&tampered).unwrap();
        c.execute_batch(
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
             SET sql = replace(sql, 'BETWEEN 2 AND 32768', 'BETWEEN 0 AND 65536')
             WHERE type = 'table' AND name = 'delegations';
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
    }
    let before = std::fs::read(&tampered).unwrap();
    let hash_before = sha256_hex_ref(&before);
    assert!(matches!(
        Store::open_initialized(&tampered),
        Err(StoreError::InvalidSchema)
    ));
    assert_eq!(
        sha256_hex_ref(&std::fs::read(&tampered).unwrap()),
        hash_before
    );
}

// =========================================================================
// 26. NB-06: Unified cancel scope rejects current_turn on wire & forbids tree_node
// =========================================================================
#[test]
fn delegation_cancel_scope_unified_enum_rejects_current_turn_on_wire_and_forbids_tree_node() {
    assert!(serde_json::from_value::<DelegationCancelScope>(json!("tree_node")).is_err());
    for valid in ["current_turn", "child", "tree"] {
        assert!(serde_json::from_value::<DelegationCancelScope>(json!(valid)).is_ok());
    }
    let cancel_ct = DelegationCancel {
        message_type: DELEGATION_CANCEL_TYPE.into(),
        cancel_id: "can_0123456789abcdef01234567".into(),
        delegation_id: "dlg_0123456789abcdef01234567".into(),
        child_request_id: "creq_0123456789abcdef0123456".into(),
        child_session_id: "ses_child0123456789abcdef012".into(),
        environment_id: "env_0123456789abcdef".into(),
        connection_generation: 1,
        expected_system_account: "dev_os".into(),
        scope: DelegationCancelScope::CurrentTurn,
    };
    assert_eq!(
        validate_delegation_cancel(&cancel_ct).unwrap_err(),
        "invalid_request"
    );

    // DDL cancel_operations.scope allows current_turn|child|tree and rejects tree_node.
    let fixture = DatabaseFixture::new();
    seed_account_and_env(&fixture.db, 1, "alice", "env_c_0123456789", "dev_os");
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        "env_c_0123456789",
        "opencode-work",
        "/workspace",
    );
    let store = Store::open_initialized(&fixture.db).unwrap();
    let fp = "2".repeat(64);
    store
        .create_delegation(
            NewDelegation {
                id: "dlg_can_0123456789abcdef01",
                account_id: 1,
                parent_session_id: "ses_parent0123456789abcdef01",
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key: "can-key",
                fingerprint: &fp,
                target_environment_id: "env_c_0123456789",
                target_instance_id: "opencode-work",
                target_system_account: "dev_os",
                target_directory: "/workspace",
                target_canonical_directory: "/workspace",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "cancel check",
                references_json: "[]",
                child_request_id: "creq_can_0123456789abcdef01",
                reserved_child_session_id: "ses_can_child_0123456789abcd",
                target_connection_generation: 1,
            },
            None,
            100,
        )
        .unwrap();
    store
        .record_cancel_operation(
            "can_ct_0123456789abcdef0123",
            1,
            "dlg_can_0123456789abcdef01",
            &["dlg_can_0123456789abcdef01"],
            DelegationCancelScope::CurrentTurn,
            DelegationPrincipalKind::ParentSession,
            "ses_parent0123456789abcdef01",
            1,
            "idem-ct",
            105,
        )
        .unwrap();
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    assert!(
        conn.execute(
            "INSERT INTO cancel_operations
                (cancel_id, account_id, root_delegation_id, target_delegation_id, scope,
                 requested_by_controller_kind, requested_by_controller_id, expected_controller_epoch,
                 idempotency_key, status, created_at, updated_at)
             VALUES ('can_bad_0123456789abcdef012', 1, 'dlg_can_0123456789abcdef01',
                     'dlg_can_0123456789abcdef01', 'tree_node', 'parent_session',
                     'ses_parent0123456789abcdef01', 1, 'idem-bad', 'accepted', 1, 1)",
            [],
        )
        .is_err()
    );
}

// =========================================================================
// 27. G5: Restart converges lifecycle vs delivery uncertain distinctly without replay
// =========================================================================
#[test]
fn delegation_restart_converges_lifecycle_and_delivery_uncertain_distinctly_without_replay() {
    let fixture = DatabaseFixture::new();
    seed_account_and_env(&fixture.db, 1, "alice", "env_rec_0123456789", "dev_os");
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        "env_rec_0123456789",
        "opencode-work",
        "/workspace",
    );
    let store = Store::open_initialized(&fixture.db).unwrap();
    let fp = "3".repeat(64);

    // 1. Delegation A stays in `submitting` at crash time.
    let dlg_sub = "dlg_sub_0123456789abcdef01";
    store
        .create_delegation(
            NewDelegation {
                id: dlg_sub,
                account_id: 1,
                parent_session_id: "ses_parent0123456789abcdef01",
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key: "sub-key",
                fingerprint: &fp,
                target_environment_id: "env_rec_0123456789",
                target_instance_id: "opencode-work",
                target_system_account: "dev_os",
                target_directory: "/workspace",
                target_canonical_directory: "/workspace",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "submitting crash",
                references_json: "[]",
                child_request_id: "creq_sub_0123456789abcdef01",
                reserved_child_session_id: "ses_sub_child_0123456789abcd",
                target_connection_generation: 1,
            },
            None,
            100,
        )
        .unwrap();

    // 2. Delegation B reached terminal `succeeded`, entered `delivering`, crashed BEFORE parent chat_events write.
    let dlg_del = "dlg_del_0123456789abcdef01";
    store
        .create_delegation(
            NewDelegation {
                id: dlg_del,
                account_id: 1,
                parent_session_id: "ses_parent0123456789abcdef01",
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key: "del-key",
                fingerprint: &fp,
                target_environment_id: "env_rec_0123456789",
                target_instance_id: "opencode-work",
                target_system_account: "dev_os",
                target_directory: "/workspace",
                target_canonical_directory: "/workspace",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "delivering crash",
                references_json: "[]",
                child_request_id: "creq_del_0123456789abcdef01",
                reserved_child_session_id: "ses_del_child_0123456789abcd",
                target_connection_generation: 1,
            },
            None,
            101,
        )
        .unwrap();
    store
        .confirm_delegation_child_session(
            dlg_del,
            "creq_del_0123456789abcdef01",
            "ses_del_child_0123456789abcd",
            1,
            102,
        )
        .unwrap();
    store
        .append_daemon_delegation_event(
            &DelegationEventFrame {
                message_type: DELEGATION_EVENT_TYPE.into(),
                delegation_id: dlg_del.into(),
                child_request_id: "creq_del_0123456789abcdef01".into(),
                child_session_id: "ses_del_child_0123456789abcd".into(),
                environment_id: "env_rec_0123456789".into(),
                connection_generation: 1,
                event_id: "creq_del_0123456789abcdef01:1".into(),
                daemon_seq: 1,
                event: DelegationEventData::Terminal {
                    state: DelegationTerminalState::Succeeded,
                    error_code: None,
                    summary: Some(DelegationResultSummary {
                        text: "Done".into(),
                        truncated: false,
                        error_code: None,
                    }),
                },
            },
            103,
        )
        .unwrap();
    assert!(
        store
            .begin_delegation_result_delivery(dlg_del, 104)
            .unwrap()
    );
    // Force the independent projection helper to fail so this test keeps
    // proving lifecycle vs delivery-uncertain convergence distinctly.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_restart_chat_event_insert
             BEFORE INSERT ON chat_events
             BEGIN
                 SELECT RAISE(ABORT, 'injected_projection_failure');
             END;",
        )
        .unwrap();
    }

    // Simulate Server restart recovery.
    let report = store.recover_delegations_on_startup(200).unwrap();
    assert_eq!(report.converged_submitting, 1);
    assert_eq!(report.converged_running_waiting, 0);
    assert_eq!(report.converged_delivering_to_uncertain, 1);
    assert_eq!(report.converged_delivering_to_delivered, 0);
    assert_eq!(report.retried_uncertain_deliveries, 0);

    // Check A: lifecycle uncertain (`state = 'uncertain'`, `terminal_at IS NULL`, `result_delivery_state = 'none'`).
    let rec_a = store
        .find_delegation_for_account(dlg_sub, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_a.state, DelegationState::Uncertain);
    assert_eq!(rec_a.uncertain_reason.as_deref(), Some("server_restarted"));
    assert!(rec_a.needs_verification);
    assert!(rec_a.terminal_at.is_none());
    assert_eq!(
        rec_a.result_delivery_state,
        DelegationResultDeliveryState::None
    );

    // Check B: delivery uncertain (authoritative terminal `state = 'succeeded'` MUST NOT regress!).
    let rec_b = store
        .find_delegation_for_account(dlg_del, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_b.state, DelegationState::Succeeded);
    assert!(rec_b.terminal_at.is_some());
    assert_eq!(
        rec_b.result_delivery_state,
        DelegationResultDeliveryState::Uncertain
    );
    assert_eq!(
        rec_b.uncertain_reason.as_deref(),
        Some("result_delivery_unconfirmed")
    );
    assert!(rec_b.needs_verification);

    // A second startup retries the originally uncertain delivery exactly once;
    // failure keeps uncertain without appending a duplicate verification event.
    let second = store.recover_delegations_on_startup(201).unwrap();
    assert_eq!(second.converged_submitting, 0);
    assert_eq!(second.converged_delivering_to_uncertain, 0);
    assert_eq!(second.retried_uncertain_deliveries, 1);
    let rec_b = store
        .find_delegation_for_account(dlg_del, 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        rec_b.result_delivery_state,
        DelegationResultDeliveryState::Uncertain
    );
    let conn = Connection::open(&fixture.db).unwrap();
    let verification_events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM delegation_events
             WHERE delegation_id = ?1 AND kind = 'verification_required'",
            [dlg_del],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(verification_events, 1);
    let parent_events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
            [format!("{dlg_del}:result")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(parent_events, 0);
}

// =========================================================================
// 28. Sync wait timeout returns bounded uncertain handle with next_action
// =========================================================================
#[tokio::test]
async fn delegation_sync_wait_timeout_returns_bounded_uncertain_handle() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        &parent_env,
        "opencode-parent",
        "/parent",
    );

    let (target_ws, _) = connect_daemon(&server, &fixture, &target_cred).await;
    let (_submits, _th) = spawn_fake_target_daemon(
        target_ws,
        FakeTargetConfig {
            env_id: target_env.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: false, // Never finishes within 1s sync wait!
            terminal_summary: None,
        },
    );

    let (mut parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let call = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_wait_0123456789abcdef01".into(),
        environment_id: parent_env.clone(),
        connection_generation: parent_ready.connection_generation.unwrap(),
        parent_session_id: "ses_parent0123456789abcdef01".into(),
        expected_system_account: "owner_os".into(),
        action: DelegationCallAction::DelegateTask,
        request_key: Some("sync-timeout-key".into()),
        fingerprint: None,
        delegation_id: None,
        target: Some(DelegationTargetSpec {
            environment_id: target_env.clone(),
            instance_id: "opencode-work".into(),
            system_account: "dev_os".into(),
            directory: "/workspace".into(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            variant: "".into(),
        }),
        target_handle: None,
        task_text: Some("Long running child".into()),
        wait_timeout_secs: Some(1),
        references: None,
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&call).unwrap().into(),
        ))
        .await
        .unwrap();

    let mut reply: Option<DelegationResult> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(msg))) =
            tokio::time::timeout(Duration::from_millis(500), parent_ws.next()).await
            && let Ok(txt) = msg.into_text()
            && txt.contains(DELEGATION_RESULT_TYPE)
        {
            reply = Some(serde_json::from_str(&txt).unwrap());
            break;
        }
    }
    let reply = reply.expect("expected bounded delegation_result after sync wait timeout");
    assert!(reply.ok);
    assert!(reply.delegation_id.is_some());
    assert_eq!(reply.state, Some(DelegationState::Uncertain));
    assert_eq!(reply.next_action.as_deref(), Some("get_delegation"));
}

// =========================================================================
// 29. Stale generation & late events do not regress terminal state
// =========================================================================
#[test]
fn delegation_stale_generation_and_late_events_do_not_regress_terminal() {
    let fixture = DatabaseFixture::new();
    seed_account_and_env(&fixture.db, 1, "alice", "env_late_012345678", "dev_os");
    seed_parent_session(
        &fixture.db,
        "ses_parent0123456789abcdef01",
        1,
        "env_late_012345678",
        "opencode-work",
        "/workspace",
    );
    let store = Store::open_initialized(&fixture.db).unwrap();
    let fp = "4".repeat(64);
    let dlg_id = "dlg_late_0123456789abcdef01";
    store
        .create_delegation(
            NewDelegation {
                id: dlg_id,
                account_id: 1,
                parent_session_id: "ses_parent0123456789abcdef01",
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key: "late-key",
                fingerprint: &fp,
                target_environment_id: "env_late_012345678",
                target_instance_id: "opencode-work",
                target_system_account: "dev_os",
                target_directory: "/workspace",
                target_canonical_directory: "/workspace",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "late events",
                references_json: "[]",
                child_request_id: "creq_late_0123456789abcdef0",
                reserved_child_session_id: "ses_late_child_0123456789ab",
                target_connection_generation: 3,
            },
            None,
            100,
        )
        .unwrap();
    store
        .confirm_delegation_child_session(
            dlg_id,
            "creq_late_0123456789abcdef0",
            "ses_late_child_0123456789ab",
            3,
            101,
        )
        .unwrap();

    // Stale generation (2 != 3) event rejected with GenerationMismatch.
    let stale_ev = DelegationEventFrame {
        message_type: DELEGATION_EVENT_TYPE.into(),
        delegation_id: dlg_id.into(),
        child_request_id: "creq_late_0123456789abcdef0".into(),
        child_session_id: "ses_late_child_0123456789ab".into(),
        environment_id: "env_late_012345678".into(),
        connection_generation: 2,
        event_id: "creq_late_0123456789abcdef0:1".into(),
        daemon_seq: 1,
        event: DelegationEventData::Status {
            state: DelegationDaemonStatus::Waiting,
        },
    };
    assert_eq!(
        store
            .append_daemon_delegation_event(&stale_ev, 102)
            .unwrap_err(),
        DelegationDbError::GenerationMismatch
    );

    // Valid running <-> waiting roundtrip then terminal succeeded.
    for (seq, ev) in [
        (
            1,
            DelegationEventData::Status {
                state: DelegationDaemonStatus::Waiting,
            },
        ),
        (
            2,
            DelegationEventData::Status {
                state: DelegationDaemonStatus::Running,
            },
        ),
        (
            3,
            DelegationEventData::Terminal {
                state: DelegationTerminalState::Succeeded,
                error_code: None,
                summary: None,
            },
        ),
    ] {
        store
            .append_daemon_delegation_event(
                &DelegationEventFrame {
                    message_type: DELEGATION_EVENT_TYPE.into(),
                    delegation_id: dlg_id.into(),
                    child_request_id: "creq_late_0123456789abcdef0".into(),
                    child_session_id: "ses_late_child_0123456789ab".into(),
                    environment_id: "env_late_012345678".into(),
                    connection_generation: 3,
                    event_id: format!("creq_late_0123456789abcdef0:{seq}"),
                    daemon_seq: seq,
                    event: ev,
                },
                105 + seq as i64,
            )
            .unwrap();
    }

    // Late non-terminal and conflicting terminal events do NOT regress succeeded.
    let late = DelegationEventFrame {
        message_type: DELEGATION_EVENT_TYPE.into(),
        delegation_id: dlg_id.into(),
        child_request_id: "creq_late_0123456789abcdef0".into(),
        child_session_id: "ses_late_child_0123456789ab".into(),
        environment_id: "env_late_012345678".into(),
        connection_generation: 3,
        event_id: "creq_late_0123456789abcdef0:4".into(),
        daemon_seq: 4,
        event: DelegationEventData::Terminal {
            state: DelegationTerminalState::Failed,
            error_code: Some("internal_error".into()),
            summary: None,
        },
    };
    let _ = store.append_daemon_delegation_event(&late, 120).unwrap();
    let rec = store
        .find_delegation_for_account(dlg_id, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec.state, DelegationState::Succeeded);
    assert!(rec.error_code.is_none());

    // Conservative profile rejects done(synced) at the DB seam and never lets
    // it steal a generation advance or regress the terminal state.
    let synced_done = DelegationSyncDone {
        message_type: DELEGATION_SYNC_DONE_TYPE.into(),
        environment_id: "env_late_012345678".into(),
        connection_generation: 4,
        expected_system_account: "dev_os".into(),
        delegations: vec![DelegationSyncStatus {
            receipt: None,
            delegation_id: dlg_id.into(),
            sync_state: DelegationSyncState::Synced,
            reason: None,
            authoritative_state: Some(DelegationAuthoritativeState::Running),
            child_confirmed: true,
            supports_delegation: true,
        }],
    };
    assert_eq!(
        store
            .apply_delegation_sync_done("env_late_012345678", 4, &synced_done, 130)
            .unwrap_err(),
        DelegationDbError::InvalidRequest
    );
    // A valid needs_verification done cannot regress a terminal lifecycle either.
    let done = DelegationSyncDone {
        message_type: DELEGATION_SYNC_DONE_TYPE.into(),
        environment_id: "env_late_012345678".into(),
        connection_generation: 4,
        expected_system_account: "dev_os".into(),
        delegations: vec![DelegationSyncStatus {
            receipt: None,
            delegation_id: dlg_id.into(),
            sync_state: DelegationSyncState::NeedsVerification,
            reason: Some(DelegationVerificationReason::DaemonRestarted),
            authoritative_state: None,
            child_confirmed: true,
            supports_delegation: true,
        }],
    };
    store
        .apply_delegation_sync_done("env_late_012345678", 4, &done, 130)
        .unwrap();
    let rec = store
        .find_delegation_for_account(dlg_id, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec.state, DelegationState::Succeeded);
    assert!(rec.error_code.is_none());
}

// =========================================================================
// 30. G5: Schema v12 validates 5 delegation tables, unchanged chat_sessions,
// and rejects v7/v6 untouched with identical SHA-256 & mode
// =========================================================================
#[test]
fn server_schema_v12_validates_5_delegation_tables_unchanged_chat_sessions_and_rejects_v7_and_v6_sha256()
 {
    assert_eq!(SCHEMA_VERSION, 12);
    let fixture = Fixture::new();
    let conn = Connection::open(&fixture.db).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 12);

    // Verify chat_sessions still has exact 7 target columns and NO system_account column.
    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info('chat_sessions')")
        .unwrap()
        .query_map([], |r| r.get(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(!cols.iter().any(|c| c == "system_account"));
    assert_eq!(
        cols,
        vec![
            "id",
            "account_id",
            "environment_id",
            "instance_id",
            "directory",
            "canonical_directory",
            "provider_id",
            "model_id",
            "variant",
            "created_at",
            "updated_at",
            "bot_id",
            "bot_snapshot",
        ]
    );

    // Verify 5 delegation tables have 14 ON DELETE CASCADE FKs and 0 SET NULL FKs.
    let mut cascade_count = 0usize;
    let mut set_null_count = 0usize;
    for table in [
        "delegations",
        "delegation_events",
        "cancel_operations",
        "cancel_operation_targets",
        "queued_supplements",
    ] {
        let mut stmt = conn
            .prepare(&format!("PRAGMA foreign_key_list('{table}')"))
            .unwrap();
        let actions: Vec<String> = stmt
            .query_map([], |r| r.get(6))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for action in actions {
            if action.eq_ignore_ascii_case("CASCADE") {
                cascade_count += 1;
            } else if action.eq_ignore_ascii_case("SET NULL") {
                set_null_count += 1;
            }
        }
    }
    assert_eq!(cascade_count, 14);
    assert_eq!(set_null_count, 0);
    drop(conn);

    // Reject rehearsal, v6 through v11, and future v13 untouched with exact SHA-256 and Unix mode preserved!
    for ver in [-548i64, 6, 7, 8, 9, 10, 11, 13] {
        let copy = fixture.dir.path().join(format!("schema-v{ver}.db"));
        std::fs::copy(&fixture.db, &copy).unwrap();
        {
            let c = Connection::open(&copy).unwrap();
            c.execute_batch(&format!("PRAGMA user_version = {ver};"))
                .unwrap();
        }
        #[cfg(unix)]
        let mode_before = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777
        };
        let hash_before = sha256_hex_ref(&std::fs::read(&copy).unwrap());
        assert!(matches!(
            Store::open_initialized(&copy),
            Err(StoreError::UnsupportedSchema(found)) if found == ver
        ));
        assert_eq!(sha256_hex_ref(&std::fs::read(&copy).unwrap()), hash_before);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
                mode_before
            );
        }
    }
}

// Helper: build depth 1 -> 2 -> 3 delegation tree with events, cancels, chat_requests & materialized supplements.
fn seed_full_depth_3_topology(db: &Path) {
    seed_account_and_env(db, 1, "alice", "env_cas_0123456789", "dev_os");
    seed_parent_session(
        db,
        "ses_root_parent_0123456789ab",
        1,
        "env_cas_0123456789",
        "opencode-work",
        "/workspace",
    );
    seed_parent_session(
        db,
        "ses_unrelated_0123456789abcd",
        1,
        "env_cas_0123456789",
        "opencode-work",
        "/workspace",
    );
    let store = Store::open_initialized(db).unwrap();
    let fp = "5".repeat(64);
    let specs = [
        (
            "dlg_d1_0123456789abcdef012",
            "ses_root_parent_0123456789ab",
            "creq_d1_0123456789abcdef01",
            "ses_d1_child_0123456789abc",
            "k-d1",
        ),
        (
            "dlg_d2_0123456789abcdef012",
            "ses_d1_child_0123456789abc",
            "creq_d2_0123456789abcdef01",
            "ses_d2_child_0123456789abc",
            "k-d2",
        ),
        (
            "dlg_d3_0123456789abcdef012",
            "ses_d2_child_0123456789abc",
            "creq_d3_0123456789abcdef01",
            "ses_d3_child_0123456789abc",
            "k-d3",
        ),
    ];
    for (idx, (id, parent_ses, creq, child_ses, key)) in specs.iter().enumerate() {
        store
            .create_delegation(
                NewDelegation {
                    id,
                    account_id: 1,
                    parent_session_id: parent_ses,
                    caller_kind: DelegationPrincipalKind::HttpBrowser,
                    caller_id: "account:1",
                    parent_environment_id: None,
                    request_key: key,
                    fingerprint: &fp,
                    target_environment_id: "env_cas_0123456789",
                    target_instance_id: "opencode-work",
                    target_system_account: "dev_os",
                    target_directory: "/workspace",
                    target_canonical_directory: "/workspace",
                    target_provider_id: "anthropic",
                    target_model_id: "claude-sonnet",
                    target_variant: "",
                    task_text: "cascade tree",
                    references_json: "[]",
                    child_request_id: creq,
                    reserved_child_session_id: child_ses,
                    target_connection_generation: 1,
                },
                None,
                100 + idx as i64,
            )
            .unwrap();
        store
            .confirm_delegation_child_session(id, creq, child_ses, 1, 110 + idx as i64)
            .unwrap();
        store
            .append_server_delegation_event(
                id,
                "progress",
                r#"{"kind":"progress","summary":"running"}"#,
                120 + idx as i64,
            )
            .unwrap();
    }
    store
        .record_cancel_operation(
            "can_tree_0123456789abcdef0",
            1,
            "dlg_d1_0123456789abcdef012",
            &[
                "dlg_d1_0123456789abcdef012",
                "dlg_d2_0123456789abcdef012",
                "dlg_d3_0123456789abcdef012",
            ],
            DelegationCancelScope::Tree,
            DelegationPrincipalKind::ParentSession,
            "ses_root_parent_0123456789ab",
            1,
            "can-tree-k",
            130,
        )
        .unwrap();
    store
        .enqueue_delegation_supplement(
            "qsup_d1_q_0123456789abcdef",
            1,
            "dlg_d1_0123456789abcdef012",
            "ses_d1_child_0123456789abc",
            DelegationPrincipalKind::ParentSession,
            "ses_root_parent_0123456789ab",
            1,
            "qk-1",
            "queued follow-up",
            131,
        )
        .unwrap();
    // Insert a chat_request and a materialized queued_supplement referencing it!
    let conn = Connection::open(db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    conn.execute(
        "INSERT INTO chat_requests
            (request_id, session_id, account_id, environment_id, instance_id, directory,
             canonical_directory, provider_id, model_id, variant, text, references_json,
             state, attempt_id, created_at, updated_at)
         VALUES ('req_mat_0123456789abcdef01', 'ses_d1_child_0123456789abc', 1,
                 'env_cas_0123456789', 'opencode-work', '/workspace', '/workspace',
                 'anthropic', 'claude-sonnet', '', 'mat text', '[]', 'accepted', 'att_1', 132, 132)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO queued_supplements
            (queue_id, account_id, delegation_id, child_session_id, seq, controller_kind,
             controller_id, controller_epoch, idempotency_key, text, state,
             materialized_request_id, error_code, created_at, updated_at)
         VALUES ('qsup_d1_m_0123456789abcdef', 1, 'dlg_d1_0123456789abcdef012',
                 'ses_d1_child_0123456789abc', 2, 'parent_session', 'ses_root_parent_0123456789ab',
                 1, 'qk-2', 'mat follow-up', 'materialized', 'req_mat_0123456789abcdef01',
                 NULL, 132, 132)",
        [],
    )
    .unwrap();
}

fn assert_foreign_key_check_empty(conn: &Connection) {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check").unwrap();
    let violations: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(violations.is_empty(), "FK violations: {violations:?}");
}

// =========================================================================
// 31, 32, 33. NB-09: All 3 ON DELETE CASCADE regression tests
// =========================================================================
#[test]
fn delegation_cascade_delete_parent_delegation_removes_subtree_and_children_without_touching_chat_sessions()
 {
    let fixture = DatabaseFixture::new();
    seed_full_depth_3_topology(&fixture.db);
    let mut conn = Connection::open(&fixture.db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    let sessions_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM chat_sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sessions_before, 5);

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "DELETE FROM delegations WHERE id = 'dlg_d1_0123456789abcdef012'",
        [],
    )
    .unwrap();
    tx.commit().unwrap();

    for table in [
        "delegations",
        "delegation_events",
        "cancel_operations",
        "cancel_operation_targets",
        "queued_supplements",
    ] {
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 0,
            "{table} must be empty after parent delegation cascade"
        );
    }
    let sessions_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM chat_sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        sessions_after, sessions_before,
        "deleting delegation must NEVER reverse-cascade chat_sessions"
    );
    assert_foreign_key_check_empty(&conn);
}

#[test]
fn delegation_cascade_delete_confirmed_child_session_removes_delegation_subtree_without_reverse_session_cascade()
 {
    let fixture = DatabaseFixture::new();
    seed_full_depth_3_topology(&fixture.db);
    let mut conn = Connection::open(&fixture.db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "DELETE FROM chat_sessions WHERE id = 'ses_d1_child_0123456789abc'",
        [],
    )
    .unwrap();
    tx.commit().unwrap();

    for table in [
        "delegations",
        "delegation_events",
        "cancel_operations",
        "cancel_operation_targets",
        "queued_supplements",
    ] {
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 0,
            "{table} must be empty after child session cascade"
        );
    }
    // Root parent and unrelated sessions must remain untouched (no reverse session cascade).
    for kept in [
        "ses_root_parent_0123456789ab",
        "ses_unrelated_0123456789abcd",
        "ses_d2_child_0123456789abc",
        "ses_d3_child_0123456789abc",
    ] {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_sessions WHERE id = ?1",
                params![kept],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "session {kept} must not be reverse-cascaded");
    }
    assert_foreign_key_check_empty(&conn);
}

#[test]
fn delegation_cascade_delete_account_cleans_all_5_tables_including_nested_and_materialized_supplements()
 {
    let fixture = DatabaseFixture::new();
    seed_full_depth_3_topology(&fixture.db);
    let mut conn = Connection::open(&fixture.db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    tx.execute("DELETE FROM accounts WHERE id = 1", []).unwrap();
    tx.commit().unwrap();

    for table in [
        "accounts",
        "chat_sessions",
        "chat_requests",
        "delegations",
        "delegation_events",
        "cancel_operations",
        "cancel_operation_targets",
        "queued_supplements",
    ] {
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "{table} must be empty after account cascade");
    }
    assert_foreign_key_check_empty(&conn);
}

// =========================================================================
// 34. Non-delegation chat remains compatible without controller_epoch
// =========================================================================
#[tokio::test]
async fn non_delegation_chat_remains_compatible_without_controller_epoch() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, _) = pair_daemon(&server, &client, &cookie, &csrf, "box", "alice_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_plain_chat_0123456789abc",
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );
    let store = Store::open_initialized(&fixture.db).unwrap();
    assert!(
        store
            .find_delegation_by_child_session("ses_plain_chat_0123456789abc")
            .unwrap()
            .is_none()
    );
    // Plain chat session detail works with no controller_epoch header/field.
    let detail = client
        .get(server.url("/api/sessions/ses_plain_chat_0123456789abc"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), 200);
    // Plain chat stop without controller_epoch behaves identically to pre-v8 (409 no_active_turn, NOT stale_controller_epoch).
    let stop = client
        .post(server.url("/api/sessions/ses_plain_chat_0123456789abc/stop"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"request_id": "req_missing_0123456789abcdef"}))
        .send()
        .await
        .unwrap();
    assert_ne!(
        stop.json::<Value>().await.unwrap()["error"],
        json!("stale_controller_epoch")
    );
}

// =========================================================================
// 35a. G1: Server inbound WSS 3,149,824 B accepted; 3,149,825 B closes & reconnects G->G+1
// =========================================================================
#[tokio::test]
async fn delegation_wss_inbound_3149824_and_3149825() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (_env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "g1-box", "dev_os").await;

    let (mut ws1, ready1) = connect_daemon(&server, &fixture, &cred).await;
    let gen1 = ready1.connection_generation.unwrap();

    // Build an exact 3,149,824-byte text frame (unknown type ignored cleanly, keeps connection alive).
    let prefix = r#"{"type":"g1_probe","pad":""#;
    let suffix = r#""}"#;
    let pad_len = DAEMON_WS_MAX_MESSAGE_BYTES - prefix.len() - suffix.len();
    let exact_frame = format!("{prefix}{}{suffix}", "a".repeat(pad_len));
    assert_eq!(exact_frame.len(), DAEMON_WS_MAX_MESSAGE_BYTES);

    ws1.send(WsMessage::Text(exact_frame.into())).await.unwrap();
    ws1.send(WsMessage::Text("ping".into())).await.unwrap();
    let mut got_pong = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(msg))) =
            tokio::time::timeout(Duration::from_millis(500), ws1.next()).await
            && let Ok(txt) = msg.into_text()
            && txt.contains("\"pong\"")
        {
            got_pong = true;
            break;
        }
    }
    assert!(got_pong, "3,149,824 B inbound frame must keep WSS alive");

    // Now send 3,149,825 B -> Server must close the connection!
    let over_frame = format!("{prefix}{}{suffix}", "b".repeat(pad_len + 1));
    assert_eq!(over_frame.len(), DAEMON_WS_MAX_MESSAGE_BYTES + 1);
    let _ = ws1.send(WsMessage::Text(over_frame.into())).await;
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(item) = ws1.next().await {
            match item {
                Ok(WsMessage::Close(_)) | Err(_) => return true,
                _ => {}
            }
        }
        true
    })
    .await
    .unwrap_or(false);
    assert!(closed, "3,149,825 B inbound frame must close connection");

    // Reconnect increments generation strictly to G + 1, with 0 DB writes.
    let (_ws2, ready2) = connect_daemon(&server, &fixture, &cred).await;
    assert_eq!(ready2.connection_generation.unwrap(), gen1 + 1);
    let conn = Connection::open(&fixture.db).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

// =========================================================================
// 35b. G2: Isolated Daemon-config inbound WSS 3,149,824 B accepted / 3,149,825 B rejected
// (read-only mirrors apps/daemon/src/connection.rs WebSocketConfig without editing apps/daemon/src/**)
// =========================================================================
#[tokio::test]
async fn delegation_wss_daemon_inbound_3149824_and_3149825() {
    use std::cell::Cell;
    use std::io::ErrorKind;
    use tokio_tungstenite::tungstenite::{Error, error::CapacityError};

    assert_eq!(DAEMON_WS_MAX_MESSAGE_BYTES, 3_149_824);
    // Exercise backpressure even on loopback, where the send buffer may fit a whole frame.
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_send_buffer_size(64 * 1024).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(2).unwrap();
    let addr = listener.local_addr().unwrap();

    let server_stage = Cell::new("accept generation 1");
    let client_stage = Cell::new("handshake generation 1");
    let server = async {
        // Connection 1: send exact 3,149,824 B, expect pong, then send 3,149,825 B.
        let (stream1, _) = listener.accept().await.unwrap();
        let server_cfg = WebSocketConfig::default()
            .max_message_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES + 1024))
            .max_frame_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES + 1024));
        server_stage.set("handshake generation 1");
        let mut ws1 = tokio_tungstenite::accept_async_with_config(stream1, Some(server_cfg))
            .await
            .unwrap();
        server_stage.set("send daemon_ready generation 1");
        ws1.send(WsMessage::Text(
            json!({"type": "daemon_ready", "protocol": 1, "environment_id": "env_g2", "connection_generation": 1})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let exact = "x".repeat(DAEMON_WS_MAX_MESSAGE_BYTES);
        server_stage.set("send 3,149,824 bytes");
        ws1.send(WsMessage::Text(exact.into())).await.unwrap();
        server_stage.set("receive pong_ok");
        let pong = ws1.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(pong, "pong_ok");
        let over = "y".repeat(DAEMON_WS_MAX_MESSAGE_BYTES + 1);
        server_stage.set("send 3,149,825 bytes");
        // The peer may drop the socket before the entire payload is flushed.
        match ws1.send(WsMessage::Text(over.into())).await {
            Ok(()) => {}
            Err(Error::Io(e))
                if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) => {}
            Err(e) => panic!("unexpected error sending oversized frame: {e}"),
        }

        // Connection 2 (reconnect): send daemon_ready with generation G + 1 = 2.
        server_stage.set("accept generation 2");
        let (stream2, _) = listener.accept().await.unwrap();
        server_stage.set("handshake generation 2");
        let mut ws2 = tokio_tungstenite::accept_async_with_config(stream2, Some(server_cfg))
            .await
            .unwrap();
        server_stage.set("send daemon_ready generation 2");
        ws2.send(WsMessage::Text(
            json!({"type": "daemon_ready", "protocol": 1, "environment_id": "env_g2", "connection_generation": 2})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        server_stage.set("done");
    };

    let client = async {
        // Client mirrors apps/daemon/src/connection.rs WebSocketConfig exactly.
        let daemon_cfg = WebSocketConfig::default()
            .max_message_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES))
            .max_frame_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES));
        let url = format!("ws://{addr}");
        let (mut client1, _) =
            tokio_tungstenite::connect_async_with_config(&url, Some(daemon_cfg), false)
                .await
                .unwrap();
        client_stage.set("receive daemon_ready generation 1");
        let ready1: DaemonReady =
            serde_json::from_str(&client1.next().await.unwrap().unwrap().into_text().unwrap())
                .unwrap();
        assert_eq!(ready1.connection_generation, Some(1));

        // Exact 3,149,824 B received cleanly by Daemon config!
        client_stage.set("receive 3,149,824 bytes");
        let msg_exact = client1.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(msg_exact.len(), DAEMON_WS_MAX_MESSAGE_BYTES);
        client_stage.set("send pong_ok");
        client1
            .send(WsMessage::Text("pong_ok".into()))
            .await
            .unwrap();

        // 3,149,825 B triggers capacity error on Daemon inbound!
        client_stage.set("reject 3,149,825 bytes");
        let Some(Err(Error::Capacity(CapacityError::MessageTooLong { size, max_size }))) =
            client1.next().await
        else {
            panic!("expected a capacity error for the oversized inbound frame");
        };
        assert_eq!((size, max_size), (3_149_825, 3_149_824));
        // The frame header alone can trigger rejection. Release the unread payload
        // so the server can finish its write and accept the reconnect.
        drop(client1);

        // Reconnect receives generation G + 1 = 2.
        client_stage.set("handshake generation 2");
        let (mut client2, _) =
            tokio_tungstenite::connect_async_with_config(&url, Some(daemon_cfg), false)
                .await
                .unwrap();
        client_stage.set("receive daemon_ready generation 2");
        let ready2: DaemonReady =
            serde_json::from_str(&client2.next().await.unwrap().unwrap().into_text().unwrap())
                .unwrap();
        assert_eq!(ready2.connection_generation, Some(2));
        client_stage.set("done");
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(server, client)
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "WebSocket timeout: server: {}, client: {}",
            server_stage.get(),
            client_stage.get()
        )
    });
}

// =========================================================================
// 37. B-SEC-01: Production list_targets enforces 64 hard cap before querying #65
// =========================================================================
#[tokio::test]
async fn delegation_list_targets_enforces_64_hard_cap_without_querying_beyond_64() {
    // Case A: 65 active environments (63 offline + 1 online parent + 1 online env_65).
    // env_65 is ordered strictly last and MUST NOT be queried when cap 64 is reached.
    {
        let fixture = Fixture::new();
        let server = fixture.start();
        let client = fixture.client();
        let (cookie, csrf, _) =
            login_ok(&server, &client, &fixture.username, &fixture.password).await;
        let (parent_env, parent_cred) =
            pair_daemon(&server, &client, &cookie, &csrf, "parent-box", "owner_os").await;
        let (env65, cred65) =
            pair_daemon(&server, &client, &cookie, &csrf, "env65-box", "dev65_os").await;

        // Seed 63 offline active environments with created_at=1 (sorted before paired envs),
        // and place env65 strictly after parent_env in ORDER BY e.created_at, e.id.
        for i in 0..63 {
            let id = format!("env_cap_off_{i:04}");
            seed_account_and_env(&fixture.db, 1, &fixture.username, &id, "off_os");
        }
        {
            let conn = Connection::open(&fixture.db).unwrap();
            conn.execute(
                "UPDATE environments SET created_at = created_at + 100 WHERE id = ?1",
                params![&env65],
            )
            .unwrap();
        }
        seed_parent_session(
            &fixture.db,
            "ses_parent_cap_0123456789ab",
            1,
            &parent_env,
            "opencode-parent",
            "/workspace/parent",
        );

        let (mut parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
        let parent_gen = parent_ready.connection_generation.unwrap();
        let (mut ws65, _) = connect_daemon(&server, &fixture, &cred65).await;

        let env65_queries = Arc::new(AtomicUsize::new(0));
        let env65_queries_clone = Arc::clone(&env65_queries);
        let env65_id = env65.clone();
        let h65 = tokio::spawn(async move {
            while let Some(Ok(msg)) = ws65.next().await {
                let Ok(text) = msg.into_text() else {
                    continue;
                };
                if text.trim() == "ping" {
                    let _ = ws65
                        .send(WsMessage::Text(json!({"type": "pong"}).to_string().into()))
                        .await;
                    continue;
                }
                if let Ok(req) = serde_json::from_str::<TargetRequest>(&text)
                    && req.action == TARGET_ACTION_LIST_INSTANCES
                {
                    env65_queries_clone.fetch_add(1, Ordering::SeqCst);
                    let resp = TargetResponse {
                        bot_memory_proof: None,
                        supports_bot_prompt: false,
                        message_type: TARGET_RESPONSE_TYPE.into(),
                        request_id: req.request_id,
                        environment_id: env65_id.clone(),
                        action: req.action,
                        ok: true,
                        instances: vec![TargetInstanceView {
                            supports_bot_prompt: false,
                            id: "opencode-65".into(),
                            tool: "opencode".into(),
                            tool_label: "OpenCode".into(),
                            system_account: "dev65_os".into(),
                            status: "available".into(),
                            supports_delegation: true,
                        }],
                        instance_id: None,
                        directory: None,
                        canonical_directory: None,
                        models: Vec::new(),
                        interactions: Vec::new(),
                        supports_interrupt: true,
                        supports_delegation: true,
                        capabilities: None,
                        error: None,
                    };
                    let _ = ws65
                        .send(WsMessage::Text(
                            serde_json::to_string(&resp).unwrap().into(),
                        ))
                        .await;
                }
            }
        });

        let send_list_call = |call_id: &str| DelegationCall {
            message_type: DELEGATION_CALL_TYPE.into(),
            call_id: call_id.into(),
            environment_id: parent_env.clone(),
            connection_generation: parent_gen,
            parent_session_id: "ses_parent_cap_0123456789ab".into(),
            expected_system_account: "owner_os".into(),
            action: DelegationCallAction::ListTargets,
            request_key: None,
            fingerprint: None,
            delegation_id: None,
            target: None,
            target_handle: None,
            task_text: None,
            wait_timeout_secs: None,
            references: None,
        };

        // Call #1 (65 active targets: 63 offline + parent_env(1) + env65(1)) -> limit_exceeded,
        // and env65 MUST NOT be queried (count == 0).
        parent_ws
            .send(WsMessage::Text(
                serde_json::to_string(&send_list_call("call_cap65_0123456789abcd"))
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();

        let mut reply: Option<(DelegationResult, usize)> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(msg))) =
                tokio::time::timeout(Duration::from_millis(400), parent_ws.next()).await
                && let Ok(txt) = msg.into_text()
            {
                if txt.trim() == "ping" {
                    let _ = parent_ws
                        .send(WsMessage::Text(json!({"type": "pong"}).to_string().into()))
                        .await;
                } else if let Ok(req) = serde_json::from_str::<TargetRequest>(&txt)
                    && req.action == TARGET_ACTION_LIST_INSTANCES
                {
                    let resp = TargetResponse {
                        bot_memory_proof: None,
                        supports_bot_prompt: false,
                        message_type: TARGET_RESPONSE_TYPE.into(),
                        request_id: req.request_id,
                        environment_id: parent_env.clone(),
                        action: req.action,
                        ok: true,
                        instances: vec![TargetInstanceView {
                            supports_bot_prompt: false,
                            id: "opencode-parent".into(),
                            tool: "opencode".into(),
                            tool_label: "OpenCode".into(),
                            system_account: "owner_os".into(),
                            status: "available".into(),
                            supports_delegation: true,
                        }],
                        instance_id: None,
                        directory: None,
                        canonical_directory: None,
                        models: Vec::new(),
                        interactions: Vec::new(),
                        supports_interrupt: true,
                        supports_delegation: true,
                        capabilities: None,
                        error: None,
                    };
                    let _ = parent_ws
                        .send(WsMessage::Text(
                            serde_json::to_string(&resp).unwrap().into(),
                        ))
                        .await;
                } else if txt.contains(DELEGATION_RESULT_TYPE) {
                    let len = txt.len();
                    reply = Some((serde_json::from_str(&txt).unwrap(), len));
                    break;
                }
            }
        }
        let (res, raw_len) = reply.expect("expected delegation_result for 65-env list_targets");
        assert!(!res.ok);
        assert_eq!(res.error.as_deref(), Some("limit_exceeded"));
        assert!(res.targets.is_none());
        assert!(raw_len <= MAX_DELEGATION_RESULT_FRAME_BYTES);
        assert_eq!(
            env65_queries.load(Ordering::SeqCst),
            0,
            "65th environment must NEVER be queried once 64 hard cap is reached"
        );

        // Revoke 1 offline env -> exact 64 targets (62 offline + parent(1) + env65(1)) -> succeeds!
        {
            let conn = Connection::open(&fixture.db).unwrap();
            conn.execute(
                "UPDATE environment_identities SET status = 'revoked' WHERE environment_id = 'env_cap_off_0000'",
                [],
            )
            .unwrap();
        }
        parent_ws
            .send(WsMessage::Text(
                serde_json::to_string(&send_list_call("call_cap64_0123456789abcd"))
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();

        let mut reply64: Option<(DelegationResult, usize)> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(msg))) =
                tokio::time::timeout(Duration::from_millis(400), parent_ws.next()).await
                && let Ok(txt) = msg.into_text()
            {
                if txt.trim() == "ping" {
                    let _ = parent_ws
                        .send(WsMessage::Text(json!({"type": "pong"}).to_string().into()))
                        .await;
                } else if let Ok(req) = serde_json::from_str::<TargetRequest>(&txt)
                    && req.action == TARGET_ACTION_LIST_INSTANCES
                {
                    let resp = TargetResponse {
                        bot_memory_proof: None,
                        supports_bot_prompt: false,
                        message_type: TARGET_RESPONSE_TYPE.into(),
                        request_id: req.request_id,
                        environment_id: parent_env.clone(),
                        action: req.action,
                        ok: true,
                        instances: vec![TargetInstanceView {
                            supports_bot_prompt: false,
                            id: "opencode-parent".into(),
                            tool: "opencode".into(),
                            tool_label: "OpenCode".into(),
                            system_account: "owner_os".into(),
                            status: "available".into(),
                            supports_delegation: true,
                        }],
                        instance_id: None,
                        directory: None,
                        canonical_directory: None,
                        models: Vec::new(),
                        interactions: Vec::new(),
                        supports_interrupt: true,
                        supports_delegation: true,
                        capabilities: None,
                        error: None,
                    };
                    let _ = parent_ws
                        .send(WsMessage::Text(
                            serde_json::to_string(&resp).unwrap().into(),
                        ))
                        .await;
                } else if txt.contains(DELEGATION_RESULT_TYPE) {
                    let len = txt.len();
                    reply64 = Some((serde_json::from_str(&txt).unwrap(), len));
                    break;
                }
            }
        }
        let (res64, raw_len64) =
            reply64.expect("expected delegation_result for 64-env list_targets");
        assert!(res64.ok);
        assert_eq!(
            res64.targets.as_ref().unwrap().len(),
            MAX_DELEGATION_LIST_TARGETS
        );
        assert!(raw_len64 <= MAX_DELEGATION_RESULT_FRAME_BYTES);
        assert_eq!(env65_queries.load(Ordering::SeqCst), 1);
        h65.abort();
    }

    // Case B: Single online environment returning 65 instances -> limit_exceeded & bounded response.
    {
        let fixture = Fixture::new();
        let server = fixture.start();
        let client = fixture.client();
        let (cookie, csrf, _) =
            login_ok(&server, &client, &fixture.username, &fixture.password).await;
        let (parent_env, parent_cred) =
            pair_daemon(&server, &client, &cookie, &csrf, "parent-box", "owner_os").await;
        seed_parent_session(
            &fixture.db,
            "ses_parent_inst65_012345678",
            1,
            &parent_env,
            "opencode-00",
            "/workspace/parent",
        );

        let (mut parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
        let parent_gen = parent_ready.connection_generation.unwrap();

        let call = DelegationCall {
            message_type: DELEGATION_CALL_TYPE.into(),
            call_id: "call_inst65_0123456789abc".into(),
            environment_id: parent_env.clone(),
            connection_generation: parent_gen,
            parent_session_id: "ses_parent_inst65_012345678".into(),
            expected_system_account: "owner_os".into(),
            action: DelegationCallAction::ListTargets,
            request_key: None,
            fingerprint: None,
            delegation_id: None,
            target: None,
            target_handle: None,
            task_text: None,
            wait_timeout_secs: None,
            references: None,
        };
        parent_ws
            .send(WsMessage::Text(
                serde_json::to_string(&call).unwrap().into(),
            ))
            .await
            .unwrap();

        let mut reply: Option<(DelegationResult, usize)> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(msg))) =
                tokio::time::timeout(Duration::from_millis(400), parent_ws.next()).await
                && let Ok(txt) = msg.into_text()
            {
                if txt.trim() == "ping" {
                    let _ = parent_ws
                        .send(WsMessage::Text(json!({"type": "pong"}).to_string().into()))
                        .await;
                } else if let Ok(req) = serde_json::from_str::<TargetRequest>(&txt)
                    && req.action == TARGET_ACTION_LIST_INSTANCES
                {
                    let instances = (0..65)
                        .map(|i| TargetInstanceView {
                            supports_bot_prompt: false,
                            id: format!("opencode-{i:02}"),
                            tool: "opencode".into(),
                            tool_label: "OpenCode".into(),
                            system_account: "owner_os".into(),
                            status: "available".into(),
                            supports_delegation: true,
                        })
                        .collect();
                    let resp = TargetResponse {
                        bot_memory_proof: None,
                        supports_bot_prompt: false,
                        message_type: TARGET_RESPONSE_TYPE.into(),
                        request_id: req.request_id,
                        environment_id: parent_env.clone(),
                        action: req.action,
                        ok: true,
                        instances,
                        instance_id: None,
                        directory: None,
                        canonical_directory: None,
                        models: Vec::new(),
                        interactions: Vec::new(),
                        supports_interrupt: true,
                        supports_delegation: true,
                        capabilities: None,
                        error: None,
                    };
                    let _ = parent_ws
                        .send(WsMessage::Text(
                            serde_json::to_string(&resp).unwrap().into(),
                        ))
                        .await;
                } else if txt.contains(DELEGATION_RESULT_TYPE) {
                    let len = txt.len();
                    reply = Some((serde_json::from_str(&txt).unwrap(), len));
                    break;
                }
            }
        }
        let (res, raw_len) = reply.expect("expected delegation_result for 65-instance env");
        assert!(!res.ok);
        assert_eq!(res.error.as_deref(), Some("limit_exceeded"));
        assert!(res.targets.is_none());
        assert!(raw_len <= MAX_DELEGATION_RESULT_FRAME_BYTES);
    }
}

// =========================================================================
// 38. B-COR-02: Same-generation capability refresh true -> false/omitted clears cache fail-closed
// =========================================================================
#[tokio::test]
async fn delegation_list_targets_same_generation_true_to_false_clears_capability_cache_fail_closed()
{
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent-box", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target-box", "dev_os").await;
    seed_parent_session(
        &fixture.db,
        "ses_parent_capflip_01234567",
        1,
        &parent_env,
        "opencode-parent",
        "/workspace/parent",
    );

    let (mut parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let parent_gen = parent_ready.connection_generation.unwrap();
    let (mut target_ws, target_ready) = connect_daemon(&server, &fixture, &target_cred).await;
    let target_gen = target_ready.connection_generation.unwrap();

    // Mode: 0 = explicit supports_delegation: true; 1 = explicit false; 2 = omitted (legacy default false).
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_clone = Arc::clone(&mode);
    let target_env_clone = target_env.clone();
    let target_handle = tokio::spawn(async move {
        while let Some(Ok(msg)) = target_ws.next().await {
            let Ok(text) = msg.into_text() else {
                continue;
            };
            if text.trim() == "ping" {
                let _ = target_ws
                    .send(WsMessage::Text(json!({"type": "pong"}).to_string().into()))
                    .await;
                continue;
            }
            let Ok(req) = serde_json::from_str::<TargetRequest>(&text) else {
                continue;
            };
            let current_mode = mode_clone.load(Ordering::SeqCst);
            if req.action == TARGET_ACTION_LIST_INSTANCES {
                let mut instance_json = json!({
                    "id": "opencode-work",
                    "tool": "opencode",
                    "tool_label": "OpenCode",
                    "system_account": "dev_os",
                    "status": "available",
                });
                if current_mode == 0 {
                    instance_json["supports_delegation"] = json!(true);
                } else if current_mode == 1 {
                    instance_json["supports_delegation"] = json!(false);
                }
                // current_mode == 2 intentionally omits supports_delegation.
                let resp = json!({
                    "type": TARGET_RESPONSE_TYPE,
                    "request_id": req.request_id,
                    "environment_id": target_env_clone,
                    "action": req.action,
                    "ok": true,
                    "instances": [instance_json],
                    "supports_interrupt": true,
                });
                let _ = target_ws
                    .send(WsMessage::Text(resp.to_string().into()))
                    .await;
            } else if req.action == TARGET_ACTION_CHECK_DIRECTORY {
                let mut obj = json!({
                    "type": TARGET_RESPONSE_TYPE,
                    "request_id": req.request_id,
                    "environment_id": target_env_clone,
                    "action": TARGET_ACTION_CHECK_DIRECTORY,
                    "ok": true,
                    "instances": [],
                    "instance_id": req.instance_id,
                    "directory": req.directory,
                    "canonical_directory": "/workspace",
                    "models": [{
                        "provider_id": "anthropic",
                        "id": "claude-sonnet",
                        "name": "Claude Sonnet",
                        "variants": [],
                        "tools": true
                    }],
                    "interactions": ["permission"],
                    "supports_interrupt": true,
                });
                if current_mode == 0 {
                    obj["supports_delegation"] = json!(true);
                } else if current_mode == 1 {
                    obj["supports_delegation"] = json!(false);
                }
                // current_mode == 2 intentionally omits supports_delegation (legacy default false).
                let _ = target_ws
                    .send(WsMessage::Text(obj.to_string().into()))
                    .await;
            }
        }
    });

    async fn run_list_targets(
        ws: &mut DaemonWs,
        call_id: &str,
        p_env: &str,
        p_gen: u64,
    ) -> DelegationResult {
        let call = DelegationCall {
            message_type: DELEGATION_CALL_TYPE.into(),
            call_id: call_id.into(),
            environment_id: p_env.to_owned(),
            connection_generation: p_gen,
            parent_session_id: "ses_parent_capflip_01234567".into(),
            expected_system_account: "owner_os".into(),
            action: DelegationCallAction::ListTargets,
            request_key: None,
            fingerprint: None,
            delegation_id: None,
            target: None,
            target_handle: None,
            task_text: None,
            wait_timeout_secs: None,
            references: None,
        };
        ws.send(WsMessage::Text(
            serde_json::to_string(&call).unwrap().into(),
        ))
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(msg))) =
                tokio::time::timeout(Duration::from_millis(400), ws.next()).await
                && let Ok(txt) = msg.into_text()
            {
                if txt.trim() == "ping" {
                    let _ = ws
                        .send(WsMessage::Text(json!({"type": "pong"}).to_string().into()))
                        .await;
                } else if let Ok(req) = serde_json::from_str::<TargetRequest>(&txt)
                    && req.action == TARGET_ACTION_LIST_INSTANCES
                {
                    let resp = TargetResponse {
                        bot_memory_proof: None,
                        supports_bot_prompt: false,
                        message_type: TARGET_RESPONSE_TYPE.into(),
                        request_id: req.request_id,
                        environment_id: p_env.to_owned(),
                        action: req.action,
                        ok: true,
                        instances: vec![TargetInstanceView {
                            supports_bot_prompt: false,
                            id: "opencode-parent".into(),
                            tool: "opencode".into(),
                            tool_label: "OpenCode".into(),
                            system_account: "owner_os".into(),
                            status: "available".into(),
                            supports_delegation: false,
                        }],
                        instance_id: None,
                        directory: None,
                        canonical_directory: None,
                        models: Vec::new(),
                        interactions: Vec::new(),
                        supports_interrupt: true,
                        supports_delegation: false,
                        capabilities: None,
                        error: None,
                    };
                    let _ = ws
                        .send(WsMessage::Text(
                            serde_json::to_string(&resp).unwrap().into(),
                        ))
                        .await;
                } else if txt.contains(DELEGATION_RESULT_TYPE) {
                    return serde_json::from_str::<DelegationResult>(&txt).unwrap();
                }
            }
        }
        panic!("timed out waiting for delegation_result for {call_id}");
    }

    let resolve_workspace = || {
        client
            .post(server.url("/api/delegations/target/resolve"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({
                "parent_session_id": "ses_parent_capflip_01234567",
                "target": target_body(&target_env, "dev_os", "/workspace"),
            }))
            .send()
    };

    // 1. Before any `check_directory` snapshot exists on generation G, even when
    //    `list_instances` declares `supports_delegation: true`, `list_targets` MUST
    //    fail closed (`supports_delegation: false`). `list_instances` only updates
    //    the `(env, gen, instance)` tool cache and NEVER grants delegation capability.
    let res0 = run_list_targets(
        &mut parent_ws,
        "call_flip_pre_snap_0123456",
        &parent_env,
        parent_gen,
    )
    .await;
    assert!(res0.ok);
    let t0 = res0
        .targets
        .as_ref()
        .unwrap()
        .iter()
        .find(|t| t.environment_id == target_env && t.instance_id == "opencode-work")
        .expect("target instance present");
    assert_eq!(t0.status, DelegationTargetStatus::Online);
    assert!(
        !t0.supports_delegation,
        "list_instances alone MUST NOT grant supports_delegation without a check_directory snapshot"
    );

    // 2. Authoritative `check_directory` via resolve on generation G reports
    //    `supports_delegation: true` -> publishes valid directory snapshot ->
    //    `list_targets` now projects `supports_delegation: true`.
    let r_true1 = resolve_workspace().await.unwrap();
    assert_eq!(r_true1.status(), 200);
    let res1 = run_list_targets(
        &mut parent_ws,
        "call_flip_true_0123456789a",
        &parent_env,
        parent_gen,
    )
    .await;
    assert!(res1.ok);
    let t1 = res1
        .targets
        .as_ref()
        .unwrap()
        .iter()
        .find(|t| t.environment_id == target_env && t.instance_id == "opencode-work")
        .expect("target instance present");
    assert_eq!(t1.status, DelegationTargetStatus::Online);
    assert!(
        t1.supports_delegation,
        "valid same-generation check_directory snapshot drives supports_delegation: true"
    );

    // 3. Same generation G flips `check_directory` to explicit false -> resolve fails
    //    422 capability_unsupported AND clears directory snapshot immediately so
    //    `list_targets` projects false!
    mode.store(1, Ordering::SeqCst);
    let r_false = resolve_workspace().await.unwrap();
    assert_eq!(r_false.status(), 422);
    assert_eq!(
        r_false.json::<Value>().await.unwrap(),
        json!({"error": "capability_unsupported"})
    );
    let res2 = run_list_targets(
        &mut parent_ws,
        "call_flip_false_0123456789",
        &parent_env,
        parent_gen,
    )
    .await;
    assert!(res2.ok);
    let t2 = res2
        .targets
        .as_ref()
        .unwrap()
        .iter()
        .find(|t| t.environment_id == target_env && t.instance_id == "opencode-work")
        .expect("target instance present");
    assert_eq!(t2.status, DelegationTargetStatus::Online);
    assert!(
        !t2.supports_delegation,
        "same-generation check_directory true -> false must overwrite cached snapshot and project false"
    );

    // 4. Flip back to true via check_directory, then omit supports_delegation
    //    (legacy default false) -> MUST clear true fail-closed!
    mode.store(0, Ordering::SeqCst);
    assert_eq!(resolve_workspace().await.unwrap().status(), 200);
    let res3 = run_list_targets(
        &mut parent_ws,
        "call_flip_true2_0123456789",
        &parent_env,
        parent_gen,
    )
    .await;
    assert!(
        res3.targets
            .as_ref()
            .unwrap()
            .iter()
            .find(|t| t.environment_id == target_env && t.instance_id == "opencode-work")
            .unwrap()
            .supports_delegation
    );
    mode.store(2, Ordering::SeqCst);
    let r_omit = resolve_workspace().await.unwrap();
    assert_eq!(r_omit.status(), 422);
    assert_eq!(
        r_omit.json::<Value>().await.unwrap(),
        json!({"error": "capability_unsupported"})
    );
    let res4 = run_list_targets(
        &mut parent_ws,
        "call_flip_omit_0123456789a",
        &parent_env,
        parent_gen,
    )
    .await;
    assert!(
        !res4
            .targets
            .as_ref()
            .unwrap()
            .iter()
            .find(|t| t.environment_id == target_env && t.instance_id == "opencode-work")
            .unwrap()
            .supports_delegation,
        "same-generation check_directory true -> omitted must clear cached snapshot fail-closed"
    );

    // 4. Confirm target generation never changed (still target_gen) and POST /api/delegations fails closed.
    let envs: Value = client
        .get(server.url("/api/environments"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let live_gen = envs["environments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"].as_str() == Some(target_env.as_str()))
        .unwrap()["connection_generation"]
        .as_u64()
        .unwrap();
    assert_eq!(
        live_gen, target_gen,
        "test must stay on the exact same generation"
    );

    let create_resp = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "cap-flip-fail-closed")
        .json(&json!({
            "parent_session_id": "ses_parent_capflip_01234567",
            "target": target_body(&target_env, "dev_os", "/workspace"),
            "task_text": "Must fail closed after true->false on same gen",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), 422);
    assert_eq!(
        create_resp.json::<Value>().await.unwrap(),
        json!({"error": "capability_unsupported"})
    );
    target_handle.abort();
}

// =========================================================================
// 39. B-SEC-06 regression: WSS GetDelegation binds parent_session_id and
//     parent_environment_id across same-account environments & reconnects
// =========================================================================
#[tokio::test]
async fn delegation_wss_get_delegation_binds_parent_session_and_environment_across_reconnects() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    // Same account (account_id = 1): two parent environments A & B + one target environment.
    let (env_a, cred_a) = pair_daemon(&server, &client, &cookie, &csrf, "box-a", "user_a").await;
    let (env_b, cred_b) = pair_daemon(&server, &client, &cookie, &csrf, "box-b", "user_b").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "box-target", "dev_os").await;

    let ses_a1 = "ses_bsec06_a1_0123456789abcd";
    let ses_a2 = "ses_bsec06_a2_0123456789abcd";
    let ses_b1 = "ses_bsec06_b1_0123456789abcd";
    seed_parent_session(&fixture.db, ses_a1, 1, &env_a, "opencode-a", "/work/a1");
    seed_parent_session(&fixture.db, ses_a2, 1, &env_a, "opencode-a", "/work/a2");
    seed_parent_session(&fixture.db, ses_b1, 1, &env_b, "opencode-b", "/work/b1");

    let (target_ws, _) = connect_daemon(&server, &fixture, &target_cred).await;
    let canary_summary = "bsec06-env-b-only-summary-canary";
    let (_submits, target_handle) = spawn_fake_target_daemon(
        target_ws,
        FakeTargetConfig {
            env_id: target_env.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: true,
            terminal_summary: Some(DelegationResultSummary {
                text: canary_summary.into(),
                error_code: None,
                truncated: false,
            }),
        },
    );

    let (mut ws_a, ready_a) = connect_daemon(&server, &fixture, &cred_a).await;
    let gen_a = ready_a.connection_generation.unwrap();
    let (mut ws_b, ready_b) = connect_daemon(&server, &fixture, &cred_b).await;
    let gen_b1 = ready_b.connection_generation.unwrap();

    async fn send_delegation_call_and_read_raw(
        ws: &mut DaemonWs,
        call: &DelegationCall,
    ) -> (String, DelegationResult) {
        ws.send(WsMessage::Text(serde_json::to_string(call).unwrap().into()))
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(Ok(msg))) =
                tokio::time::timeout(Duration::from_millis(400), ws.next()).await
                && let Ok(txt) = msg.into_text()
            {
                if txt.trim() == "ping" {
                    let _ = ws
                        .send(WsMessage::Text(json!({"type": "pong"}).to_string().into()))
                        .await;
                    continue;
                }
                if txt.contains(DELEGATION_RESULT_TYPE) {
                    let parsed: DelegationResult = serde_json::from_str(&txt).unwrap();
                    if parsed.call_id == call.call_id {
                        return (txt.to_string(), parsed);
                    }
                }
            }
        }
        panic!("timed out waiting for delegation_result {}", call.call_id);
    }

    // 1. Create dlg_b_wss via env_b WSS DelegateTask (persisted parent_environment_id = Some(env_b)).
    let create_b_call = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_bsec06_create_b_0123456".into(),
        environment_id: env_b.clone(),
        connection_generation: gen_b1,
        parent_session_id: ses_b1.into(),
        expected_system_account: "user_b".into(),
        action: DelegationCallAction::DelegateTask,
        request_key: Some("bsec06-wss-b".into()),
        fingerprint: None,
        delegation_id: None,
        target: Some(DelegationTargetSpec {
            environment_id: target_env.clone(),
            instance_id: "opencode-work".into(),
            system_account: "dev_os".into(),
            directory: "/workspace".into(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            variant: "".into(),
        }),
        target_handle: None,
        task_text: Some("Run task for env B".into()),
        wait_timeout_secs: Some(5),
        references: None,
    };
    let (_, created_b) = send_delegation_call_and_read_raw(&mut ws_b, &create_b_call).await;
    assert!(created_b.ok);
    let dlg_b_wss = created_b.delegation_id.expect("dlg_b_wss id");
    assert_eq!(created_b.state, Some(DelegationState::Succeeded));

    // B stays connected while the test drives HTTP and A. Keep the original
    // socket alive, then hand it back before checking its first generation.
    let (resume_b, idle_b) = tokio::sync::oneshot::channel();
    let keep_b_alive = tokio::spawn(async move {
        let _ = common::ws_keepalive_while(&mut ws_b, idle_b).await;
        ws_b
    });

    // 2. Create dlg_b_http via HTTP POST on ses_b1 (persisted parent_environment_id = NULL).
    let http_resp = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "bsec06-http-b")
        .json(&json!({
            "parent_session_id": ses_b1,
            "target": target_body(&target_env, "dev_os", "/workspace"),
            "task_text": "Run HTTP task for env B",
            "wait_timeout_secs": 5,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(http_resp.status(), 200);
    let http_body: Value = http_resp.json().await.unwrap();
    let dlg_b_http = http_body["delegation_id"].as_str().unwrap().to_owned();

    // 3. Create dlg_a_wss via env_a WSS DelegateTask on ses_a1 (for same-env cross-session test).
    let create_a_call = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_bsec06_create_a_0123456".into(),
        environment_id: env_a.clone(),
        connection_generation: gen_a,
        parent_session_id: ses_a1.into(),
        expected_system_account: "user_a".into(),
        action: DelegationCallAction::DelegateTask,
        request_key: Some("bsec06-wss-a".into()),
        fingerprint: None,
        delegation_id: None,
        target: Some(DelegationTargetSpec {
            environment_id: target_env.clone(),
            instance_id: "opencode-work".into(),
            system_account: "dev_os".into(),
            directory: "/workspace".into(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            variant: "".into(),
        }),
        target_handle: None,
        task_text: Some("Run task for env A".into()),
        wait_timeout_secs: Some(5),
        references: None,
    };
    let (_, created_a) = send_delegation_call_and_read_raw(&mut ws_a, &create_a_call).await;
    assert!(created_a.ok);
    let dlg_a_wss = created_a.delegation_id.expect("dlg_a_wss id");

    // 4. Create dlg_b_err (failed with error_code = "target_unavailable") and
    //    dlg_b_summary_err (failed with summary.error_code = "child_tool_failed")
    //    on ses_b1 to verify neither record.error_code nor summary.error_code leaks.
    let dlg_b_err = "dlg_bsec06_err_0123456789abc";
    let dlg_b_summary_err = "dlg_bsec06_serr_0123456789ab";
    {
        let store = Store::open_initialized(&fixture.db).unwrap();
        let fp = "a".repeat(64);
        store
            .create_delegation(
                NewDelegation {
                    id: dlg_b_err,
                    account_id: 1,
                    parent_session_id: ses_b1,
                    caller_kind: DelegationPrincipalKind::ParentSession,
                    caller_id: ses_b1,
                    parent_environment_id: Some(&env_b),
                    request_key: "bsec06-err-b",
                    fingerprint: &fp,
                    target_environment_id: &target_env,
                    target_instance_id: "opencode-work",
                    target_system_account: "dev_os",
                    target_directory: "/workspace",
                    target_canonical_directory: "/workspace",
                    target_provider_id: "anthropic",
                    target_model_id: "claude-sonnet",
                    target_variant: "",
                    task_text: "Failed delegation on env B",
                    references_json: "[]",
                    child_request_id: "creq_bsec06_err_0123456789ab",
                    reserved_child_session_id: "ses_bsec06_cerr_0123456789ab",
                    target_connection_generation: 1,
                },
                None,
                1_700_000_100,
            )
            .unwrap();
        store
            .fail_delegation_submit(
                dlg_b_err,
                "creq_bsec06_err_0123456789ab",
                1,
                "target_unavailable",
                1_700_000_101,
            )
            .unwrap();

        store
            .create_delegation(
                NewDelegation {
                    id: dlg_b_summary_err,
                    account_id: 1,
                    parent_session_id: ses_b1,
                    caller_kind: DelegationPrincipalKind::ParentSession,
                    caller_id: ses_b1,
                    parent_environment_id: Some(&env_b),
                    request_key: "bsec06-serr-b",
                    fingerprint: &fp,
                    target_environment_id: &target_env,
                    target_instance_id: "opencode-work",
                    target_system_account: "dev_os",
                    target_directory: "/workspace",
                    target_canonical_directory: "/workspace",
                    target_provider_id: "anthropic",
                    target_model_id: "claude-sonnet",
                    target_variant: "",
                    task_text: "Failed delegation with summary error_code on env B",
                    references_json: "[]",
                    child_request_id: "creq_bsec06_serr_0123456789a",
                    reserved_child_session_id: "ses_bsec06_cserr_0123456789a",
                    target_connection_generation: 1,
                },
                None,
                1_700_000_102,
            )
            .unwrap();
        store
            .confirm_delegation_child_session(
                dlg_b_summary_err,
                "creq_bsec06_serr_0123456789a",
                "ses_bsec06_cserr_0123456789a",
                1,
                1_700_000_103,
            )
            .unwrap();
        store
            .append_daemon_delegation_event(
                &DelegationEventFrame {
                    message_type: DELEGATION_EVENT_TYPE.into(),
                    delegation_id: dlg_b_summary_err.into(),
                    child_request_id: "creq_bsec06_serr_0123456789a".into(),
                    child_session_id: "ses_bsec06_cserr_0123456789a".into(),
                    environment_id: target_env.clone(),
                    connection_generation: 1,
                    event_id: "creq_bsec06_serr_0123456789a:1".into(),
                    daemon_seq: 1,
                    event: DelegationEventData::Terminal {
                        state: DelegationTerminalState::Failed,
                        error_code: None,
                        summary: Some(DelegationResultSummary {
                            text: canary_summary.into(),
                            error_code: Some("query_failed".into()),
                            truncated: false,
                        }),
                    },
                },
                1_700_000_104,
            )
            .unwrap();
    }

    // Snapshot DB counts & delegation rows BEFORE unauthorized probes.
    #[derive(Debug, PartialEq, Eq)]
    struct DelegationRowSnapshot {
        id: String,
        state: String,
        result_delivery_state: String,
        error_code: Option<String>,
        result_summary_json: Option<String>,
        last_event_seq: i64,
        updated_at: i64,
    }
    let snapshot_db = || -> (i64, i64, i64, Vec<DelegationRowSnapshot>) {
        let conn = Connection::open(&fixture.db).unwrap();
        let dlg_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
            .unwrap();
        let ev_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM delegation_events", [], |r| r.get(0))
            .unwrap();
        let chat_ev_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM chat_events", [], |r| r.get(0))
            .unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, state, result_delivery_state, error_code, result_summary_json,
                        last_event_seq, updated_at
                 FROM delegations ORDER BY id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |r| {
                Ok(DelegationRowSnapshot {
                    id: r.get(0)?,
                    state: r.get(1)?,
                    result_delivery_state: r.get(2)?,
                    error_code: r.get(3)?,
                    result_summary_json: r.get(4)?,
                    last_event_seq: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        (dlg_cnt, ev_cnt, chat_ev_cnt, rows)
    };
    let db_before = snapshot_db();
    assert_eq!(db_before.0, 5);

    let assert_uniform_denied =
        |raw: &str, res: &DelegationResult, expected_err: &str, forbidden_id: &str| {
            assert!(!res.ok);
            assert_eq!(res.error.as_deref(), Some(expected_err));
            assert!(res.delegation_id.is_none());
            assert!(res.state.is_none());
            assert!(res.result_delivery_state.is_none());
            assert!(res.summary.is_none());
            assert!(res.targets.is_none());
            assert!(res.next_action.is_none());
            assert!(
                !raw.contains(forbidden_id),
                "raw leaked delegation_id: {raw}"
            );
            assert!(!raw.contains(canary_summary), "raw leaked summary: {raw}");
            assert!(
                !raw.contains("target_unavailable"),
                "raw leaked error_code: {raw}"
            );
            assert!(
                !raw.contains("query_failed"),
                "raw leaked summary error_code: {raw}"
            );
            assert!(!raw.contains("\"succeeded\""), "raw leaked state: {raw}");
            assert!(
                !raw.contains("\"failed\""),
                "raw leaked failed state: {raw}"
            );
            assert!(
                !raw.contains("\"delivered\""),
                "raw leaked delivery state: {raw}"
            );
            assert!(!raw.contains("references"), "raw leaked references: {raw}");
        };

    // 5. Cross-environment attacks from authenticated env_a (same account, valid ses_a1):
    //    (a) env_b WSS-created delegation (parent_environment_id = Some(env_b))
    //    (b) env_b HTTP-created delegation (parent_environment_id = NULL)
    //    (c) env_b failed delegation (has record.error_code = "target_unavailable")
    //    (d) env_b failed delegation (has summary.error_code = "child_tool_failed")
    //    (e) non-existent delegation ID (must match (a)-(d) verbatim: zero existence oracle)
    for (label, call_id, target_dlg_id) in [
        (
            "cross-env-wss",
            "call_bsec06_atk_wss_0123456",
            dlg_b_wss.as_str(),
        ),
        (
            "cross-env-http",
            "call_bsec06_atk_http_012345",
            dlg_b_http.as_str(),
        ),
        ("cross-env-err", "call_bsec06_atk_err_0123456", dlg_b_err),
        (
            "cross-env-serr",
            "call_bsec06_atk_serr_012345",
            dlg_b_summary_err,
        ),
        (
            "nonexistent",
            "call_bsec06_atk_none_012345",
            "dlg_nonexistent0123456789ab",
        ),
    ] {
        let call = DelegationCall {
            message_type: DELEGATION_CALL_TYPE.into(),
            call_id: call_id.into(),
            environment_id: env_a.clone(),
            connection_generation: gen_a,
            parent_session_id: ses_a1.into(),
            expected_system_account: "user_a".into(),
            action: DelegationCallAction::GetDelegation,
            request_key: None,
            fingerprint: None,
            delegation_id: Some(target_dlg_id.into()),
            target: None,
            target_handle: None,
            task_text: None,
            wait_timeout_secs: None,
            references: None,
        };
        let (raw, reply) = send_delegation_call_and_read_raw(&mut ws_a, &call).await;
        assert_uniform_denied(&raw, &reply, "not_found", target_dlg_id);
        assert_eq!(reply.parent_session_id, ses_a1, "case {label}");
    }

    // 6. Cross-environment attack spoofing env_b's parent_session_id from env_a -> binding_mismatch.
    let spoof_call = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_bsec06_atk_spoof_01234".into(),
        environment_id: env_a.clone(),
        connection_generation: gen_a,
        parent_session_id: ses_b1.into(),
        expected_system_account: "user_a".into(),
        action: DelegationCallAction::GetDelegation,
        request_key: None,
        fingerprint: None,
        delegation_id: Some(dlg_b_wss.clone()),
        target: None,
        target_handle: None,
        task_text: None,
        wait_timeout_secs: None,
        references: None,
    };
    let (spoof_raw, spoof_reply) = send_delegation_call_and_read_raw(&mut ws_a, &spoof_call).await;
    assert_uniform_denied(&spoof_raw, &spoof_reply, "binding_mismatch", &dlg_b_wss);

    // 7. Same-environment cross-session isolation: ses_a2 on env_a cannot read ses_a1's dlg_a_wss.
    let same_env_other_ses = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_bsec06_atk_ses_0123456".into(),
        environment_id: env_a.clone(),
        connection_generation: gen_a,
        parent_session_id: ses_a2.into(),
        expected_system_account: "user_a".into(),
        action: DelegationCallAction::GetDelegation,
        request_key: None,
        fingerprint: None,
        delegation_id: Some(dlg_a_wss.clone()),
        target: None,
        target_handle: None,
        task_text: None,
        wait_timeout_secs: None,
        references: None,
    };
    let (other_ses_raw, other_ses_reply) =
        send_delegation_call_and_read_raw(&mut ws_a, &same_env_other_ses).await;
    assert_uniform_denied(&other_ses_raw, &other_ses_reply, "not_found", &dlg_a_wss);

    // 8. Verify ZERO DB side effects / no accidental deletion or mutation after all denied calls.
    let db_after_attacks = snapshot_db();
    assert_eq!(
        db_after_attacks, db_before,
        "denied WSS GetDelegation calls must produce zero DB mutations or deletions"
    );

    resume_b.send(()).unwrap();
    let mut ws_b = keep_b_alive.await.unwrap();

    // 9. Legitimate reads by owning env_b + ses_b1 succeed (WSS, HTTP, and failed-with-summary rows).
    for (call_id, dlg_id, expected_state, expected_summary_err) in [
        (
            "call_bsec06_ok_wss_01234567",
            dlg_b_wss.as_str(),
            DelegationState::Succeeded,
            None,
        ),
        (
            "call_bsec06_ok_http_0123456",
            dlg_b_http.as_str(),
            DelegationState::Succeeded,
            None,
        ),
        (
            "call_bsec06_ok_serr_0123456",
            dlg_b_summary_err,
            DelegationState::Failed,
            Some("query_failed"),
        ),
    ] {
        let call = DelegationCall {
            message_type: DELEGATION_CALL_TYPE.into(),
            call_id: call_id.into(),
            environment_id: env_b.clone(),
            connection_generation: gen_b1,
            parent_session_id: ses_b1.into(),
            expected_system_account: "user_b".into(),
            action: DelegationCallAction::GetDelegation,
            request_key: None,
            fingerprint: None,
            delegation_id: Some(dlg_id.into()),
            target: None,
            target_handle: None,
            task_text: None,
            wait_timeout_secs: None,
            references: None,
        };
        let (_, reply) = send_delegation_call_and_read_raw(&mut ws_b, &call).await;
        assert!(reply.ok);
        assert_eq!(reply.delegation_id.as_deref(), Some(dlg_id));
        assert_eq!(reply.state, Some(expected_state));
        assert_eq!(
            reply.summary.as_ref().map(|s| s.text.as_str()),
            Some(canary_summary)
        );
        assert_eq!(
            reply.summary.as_ref().and_then(|s| s.error_code.as_deref()),
            expected_summary_err
        );
    }

    // 10. Legitimate reads continue to succeed after parent Daemon reconnects on same env_b (G -> G+1).
    drop(ws_b);
    let (mut ws_b2, ready_b2) = connect_daemon(&server, &fixture, &cred_b).await;
    let gen_b2 = ready_b2.connection_generation.unwrap();
    assert!(
        gen_b2 > gen_b1,
        "reconnect must advance connection_generation"
    );
    for (call_id, dlg_id) in [
        ("call_bsec06_reconn_wss_0123", dlg_b_wss.as_str()),
        ("call_bsec06_reconn_http_012", dlg_b_http.as_str()),
    ] {
        let call = DelegationCall {
            message_type: DELEGATION_CALL_TYPE.into(),
            call_id: call_id.into(),
            environment_id: env_b.clone(),
            connection_generation: gen_b2,
            parent_session_id: ses_b1.into(),
            expected_system_account: "user_b".into(),
            action: DelegationCallAction::GetDelegation,
            request_key: None,
            fingerprint: None,
            delegation_id: Some(dlg_id.into()),
            target: None,
            target_handle: None,
            task_text: None,
            wait_timeout_secs: None,
            references: None,
        };
        let (_, reply) = send_delegation_call_and_read_raw(&mut ws_b2, &call).await;
        assert!(reply.ok);
        assert_eq!(reply.delegation_id.as_deref(), Some(dlg_id));
        assert_eq!(reply.state, Some(DelegationState::Succeeded));
    }

    // 11. Persisted parent_environment_id mismatch guard: if a row's non-NULL
    //     parent_environment_id does not match the current WSS environment_id,
    //     both Store::find_delegation_for_parent_session and WSS GetDelegation deny it.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET parent_environment_id = ?1 WHERE id = ?2",
            params![env_a, dlg_b_wss],
        )
        .unwrap();
    }
    {
        let store = Store::open_initialized(&fixture.db).unwrap();
        assert!(
            store
                .find_delegation_for_parent_session(&dlg_b_wss, 1, ses_b1, &env_b)
                .unwrap()
                .is_none(),
            "persisted parent_environment_id mismatch must be rejected at DB layer"
        );
        assert!(
            store
                .find_delegation_for_parent_session(&dlg_b_wss, 1, ses_b1, &env_a)
                .unwrap()
                .is_none(),
            "chat_sessions.environment_id mismatch must also be rejected at DB layer"
        );
    }
    let mismatch_call = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_bsec06_penv_mis_012345".into(),
        environment_id: env_b.clone(),
        connection_generation: gen_b2,
        parent_session_id: ses_b1.into(),
        expected_system_account: "user_b".into(),
        action: DelegationCallAction::GetDelegation,
        request_key: None,
        fingerprint: None,
        delegation_id: Some(dlg_b_wss.clone()),
        target: None,
        target_handle: None,
        task_text: None,
        wait_timeout_secs: None,
        references: None,
    };
    let (mismatch_raw, mismatch_reply) =
        send_delegation_call_and_read_raw(&mut ws_b2, &mismatch_call).await;
    assert_uniform_denied(&mismatch_raw, &mismatch_reply, "not_found", &dlg_b_wss);

    target_handle.abort();
}

// Test fixture helper; explicit per-row identifiers keep each recovery case readable.
#[allow(clippy::too_many_arguments)]
fn create_recovery_delegation(
    store: &Store,
    id: &str,
    child_request_id: &str,
    reserved_child_session_id: &str,
    parent_session_id: &str,
    environment_id: &str,
    request_key: &str,
    generation: u64,
    now: i64,
) {
    let fingerprint = "e".repeat(64);
    store
        .create_delegation(
            NewDelegation {
                id,
                account_id: 1,
                parent_session_id,
                caller_kind: DelegationPrincipalKind::HttpBrowser,
                caller_id: "account:1",
                parent_environment_id: None,
                request_key,
                fingerprint: &fingerprint,
                target_environment_id: environment_id,
                target_instance_id: "opencode-work",
                target_system_account: "dev_os",
                target_directory: "/workspace",
                target_canonical_directory: "/workspace",
                target_provider_id: "anthropic",
                target_model_id: "claude-sonnet",
                target_variant: "",
                task_text: "recovery task body must never leave opaque ids",
                references_json: "[]",
                child_request_id,
                reserved_child_session_id,
                target_connection_generation: generation,
            },
            None,
            now,
        )
        .unwrap();
}

fn confirm_and_terminal_succeeded(
    store: &Store,
    id: &str,
    child_request_id: &str,
    child_session_id: &str,
    environment_id: &str,
    generation: u64,
    now: i64,
) {
    store
        .confirm_delegation_child_session(id, child_request_id, child_session_id, generation, now)
        .unwrap();
    store
        .append_daemon_delegation_event(
            &DelegationEventFrame {
                message_type: DELEGATION_EVENT_TYPE.into(),
                delegation_id: id.into(),
                child_request_id: child_request_id.into(),
                child_session_id: child_session_id.into(),
                environment_id: environment_id.into(),
                connection_generation: generation,
                event_id: format!("{child_request_id}:1"),
                daemon_seq: 1,
                event: DelegationEventData::Terminal {
                    state: DelegationTerminalState::Succeeded,
                    error_code: None,
                    summary: None,
                },
            },
            now,
        )
        .unwrap();
}

#[test]
fn restart_preserves_uncertain_without_replay() {
    let fixture = DatabaseFixture::new();
    let env = "env_recvp_0123456789";
    seed_account_and_env(&fixture.db, 1, "alice", env, "dev_os");
    let parent = "ses_recvp_parent_0123456789ab";
    let parent_life = "ses_recvp_lifep_0123456789ab";
    seed_parent_session(&fixture.db, parent, 1, env, "opencode-work", "/workspace");
    seed_parent_session(
        &fixture.db,
        parent_life,
        1,
        env,
        "opencode-work",
        "/workspace",
    );
    let store = Store::open_initialized(&fixture.db).unwrap();

    let dlg_sub = "dlg_recvp_sub_0123456789ab";
    let dlg_run = "dlg_recvp_run_0123456789ab";
    let dlg_wait = "dlg_recvp_wait_0123456789a";
    let dlg_pending = "dlg_recvp_pend_0123456789a";
    let dlg_delivering = "dlg_recvp_delv_0123456789a";
    let dlg_uncertain = "dlg_recvp_unc_0123456789ab";
    let dlg_parent_present = "dlg_recvp_par_0123456789ab";
    let dlg_failed = "dlg_recvp_fail_0123456789a";
    let dlg_lifecycle_unc = "dlg_recvp_lif_0123456789ab";
    for (index, (id, child_req, child_sess, key)) in [
        (
            dlg_sub,
            "creq_recvp_sub_0123456789ab",
            "ses_recvp_sub_0123456789ab",
            "key-sub",
        ),
        (
            dlg_run,
            "creq_recvp_run_0123456789ab",
            "ses_recvp_run_0123456789ab",
            "key-run",
        ),
        (
            dlg_wait,
            "creq_recvp_wait_0123456789a",
            "ses_recvp_wait_0123456789a",
            "key-wait",
        ),
    ]
    .iter()
    .enumerate()
    {
        create_recovery_delegation(
            &store,
            id,
            child_req,
            child_sess,
            parent,
            env,
            key,
            1,
            100 + index as i64,
        );
    }
    // Confirmed running / waiting (offline at restart) rows.
    store
        .confirm_delegation_child_session(
            dlg_run,
            "creq_recvp_run_0123456789ab",
            "ses_recvp_run_0123456789ab",
            1,
            110,
        )
        .unwrap();
    store
        .confirm_delegation_child_session(
            dlg_wait,
            "creq_recvp_wait_0123456789a",
            "ses_recvp_wait_0123456789a",
            1,
            111,
        )
        .unwrap();
    store
        .append_daemon_delegation_event(
            &DelegationEventFrame {
                message_type: DELEGATION_EVENT_TYPE.into(),
                delegation_id: dlg_wait.into(),
                child_request_id: "creq_recvp_wait_0123456789a".into(),
                child_session_id: "ses_recvp_wait_0123456789a".into(),
                environment_id: env.into(),
                connection_generation: 1,
                event_id: "creq_recvp_wait_0123456789a:1".into(),
                daemon_seq: 1,
                event: DelegationEventData::Status {
                    state: DelegationDaemonStatus::Waiting,
                },
            },
            112,
        )
        .unwrap();
    // Terminal delivery states: pending, delivering, uncertain and failed.
    create_recovery_delegation(
        &store,
        dlg_pending,
        "creq_recvp_pend_0123456789a",
        "ses_recvp_pend_0123456789a",
        parent,
        env,
        "key-pend",
        1,
        113,
    );
    confirm_and_terminal_succeeded(
        &store,
        dlg_pending,
        "creq_recvp_pend_0123456789a",
        "ses_recvp_pend_0123456789a",
        env,
        1,
        113,
    );
    create_recovery_delegation(
        &store,
        dlg_delivering,
        "creq_recvp_delv_0123456789a",
        "ses_recvp_delv_0123456789a",
        parent,
        env,
        "key-delv",
        1,
        114,
    );
    confirm_and_terminal_succeeded(
        &store,
        dlg_delivering,
        "creq_recvp_delv_0123456789a",
        "ses_recvp_delv_0123456789a",
        env,
        1,
        114,
    );
    assert!(
        store
            .begin_delegation_result_delivery(dlg_delivering, 115)
            .unwrap()
    );
    create_recovery_delegation(
        &store,
        dlg_uncertain,
        "creq_recvp_unc_0123456789ab",
        "ses_recvp_unc_0123456789ab",
        parent,
        env,
        "key-unc",
        1,
        116,
    );
    confirm_and_terminal_succeeded(
        &store,
        dlg_uncertain,
        "creq_recvp_unc_0123456789ab",
        "ses_recvp_unc_0123456789ab",
        env,
        1,
        116,
    );
    assert!(
        store
            .begin_delegation_result_delivery(dlg_uncertain, 117)
            .unwrap()
    );
    store
        .mark_delegation_delivery_uncertain(dlg_uncertain, 118)
        .unwrap();
    create_recovery_delegation(
        &store,
        dlg_parent_present,
        "creq_recvp_par_0123456789ab",
        "ses_recvp_par_0123456789ab",
        parent,
        env,
        "key-par",
        1,
        119,
    );
    confirm_and_terminal_succeeded(
        &store,
        dlg_parent_present,
        "creq_recvp_par_0123456789ab",
        "ses_recvp_par_0123456789ab",
        env,
        1,
        119,
    );
    assert!(
        store
            .begin_delegation_result_delivery(dlg_parent_present, 120)
            .unwrap()
    );
    create_recovery_delegation(
        &store,
        dlg_failed,
        "creq_recvp_fail_0123456789a",
        "ses_recvp_fail_0123456789a",
        parent,
        env,
        "key-fail",
        1,
        121,
    );
    confirm_and_terminal_succeeded(
        &store,
        dlg_failed,
        "creq_recvp_fail_0123456789a",
        "ses_recvp_fail_0123456789a",
        env,
        1,
        121,
    );
    assert!(
        store
            .begin_delegation_result_delivery(dlg_failed, 122)
            .unwrap()
    );
    // Pre-existing lifecycle uncertain keeps its more specific reason across
    // startup and never appends a second verification event.
    create_recovery_delegation(
        &store,
        dlg_lifecycle_unc,
        "creq_recvp_lif_0123456789ab",
        "ses_recvp_lif_0123456789ab",
        parent_life,
        env,
        "key-life",
        1,
        123,
    );
    store
        .mark_delegation_lifecycle_uncertain(dlg_lifecycle_unc, "target_disconnected", 124)
        .unwrap();
    store
        .mark_delegation_lifecycle_uncertain(dlg_lifecycle_unc, "target_disconnected", 124)
        .unwrap();

    // Seed already-present unique parent result event for dlg_parent_present.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_events
                (session_id, request_id, seq, daemon_seq, event_id, kind, payload, created_at)
             VALUES (?1, ?2, 1, NULL, ?3, 'delegation_result', '{\"kind\":\"delegation_result\"}', 122)",
            params![
                parent,
                dlg_parent_present,
                format!("{dlg_parent_present}:result")
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE delegations SET result_delivery_state = 'failed', updated_at = 123 WHERE id = ?1",
            [dlg_failed],
        )
        .unwrap();
        // Retain a dispatching queued supplement for startup convergence.
        conn.execute(
            "INSERT INTO queued_supplements
                (queue_id, account_id, delegation_id, child_session_id, seq,
                 controller_kind, controller_id, controller_epoch, idempotency_key,
                 text, state, materialized_request_id, error_code, created_at, updated_at)
             VALUES ('queue_recvp_0123456789abcdef', 1, ?1, ?2, 1,
                     'parent_session', ?3, 1, 'queue-key',
                     'supplement', 'dispatching', NULL, NULL, 123, 123)",
            params![dlg_run, "ses_recvp_run_0123456789ab", parent],
        )
        .unwrap();
    }
    let sessions_before: i64 = {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM chat_sessions", [], |r| r.get(0))
            .unwrap()
    };
    let report = store.recover_delegations_on_startup(200).unwrap();
    assert_eq!(report.converged_submitting, 1);
    assert_eq!(report.converged_running_waiting, 2);
    assert_eq!(report.converged_delivering_to_delivered, 4);
    assert_eq!(report.converged_delivering_to_uncertain, 0);
    assert_eq!(report.converged_dispatching_supplements, 1);
    assert_eq!(report.retried_uncertain_deliveries, 1);
    assert_eq!(report.retained_failed_deliveries, 1);

    for (id, reason) in [
        (dlg_sub, "server_restarted"),
        (dlg_run, "server_restarted"),
        (dlg_wait, "server_restarted"),
    ] {
        let rec = store.find_delegation_for_account(id, 1).unwrap().unwrap();
        assert_eq!(rec.state, DelegationState::Uncertain, "id={id}");
        assert_eq!(rec.uncertain_reason.as_deref(), Some(reason), "id={id}");
        assert!(rec.needs_verification);
        assert!(rec.terminal_at.is_none());
        assert_eq!(
            rec.result_delivery_state,
            DelegationResultDeliveryState::None
        );
    }
    for id in [
        dlg_pending,
        dlg_delivering,
        dlg_uncertain,
        dlg_parent_present,
    ] {
        let rec = store.find_delegation_for_account(id, 1).unwrap().unwrap();
        assert_eq!(rec.state, DelegationState::Succeeded, "id={id}");
        assert_eq!(
            rec.result_delivery_state,
            DelegationResultDeliveryState::Delivered,
            "id={id}"
        );
        assert!(rec.result_delivered_at.is_some(), "id={id}");
        assert!(!rec.needs_verification, "id={id}");
        assert!(rec.uncertain_reason.is_none(), "id={id}");
    }
    let rec_failed = store
        .find_delegation_for_account(dlg_failed, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_failed.state, DelegationState::Succeeded);
    assert_eq!(
        rec_failed.result_delivery_state,
        DelegationResultDeliveryState::Failed
    );
    let rec_life = store
        .find_delegation_for_account(dlg_lifecycle_unc, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_life.state, DelegationState::Uncertain);
    assert_eq!(
        rec_life.uncertain_reason.as_deref(),
        Some("target_disconnected"),
        "startup must not overwrite a more specific lifecycle uncertain reason"
    );
    assert!(rec_life.needs_verification);
    assert_eq!(
        rec_life.result_delivery_state,
        DelegationResultDeliveryState::None
    );
    let rec_unc = store
        .find_delegation_for_account(dlg_uncertain, 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        rec_unc.result_delivery_state,
        DelegationResultDeliveryState::Delivered
    );
    let queued_state: String = {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row(
            "SELECT state FROM queued_supplements WHERE queue_id = 'queue_recvp_0123456789abcdef'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(queued_state, "uncertain");
    let events_before_second_startup = {
        let conn = Connection::open(&fixture.db).unwrap();
        let mut stmt = conn
            .prepare("SELECT delegation_id, COUNT(*) FROM delegation_events GROUP BY delegation_id")
            .unwrap();
        let rows: Vec<(String, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        rows
    };

    {
        let conn = Connection::open(&fixture.db).unwrap();
        for id in [
            dlg_pending,
            dlg_delivering,
            dlg_uncertain,
            dlg_parent_present,
        ] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
                    [format!("{id}:result")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "unique parent event for {id}");
        }
        let failed_parent: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
                [format!("{dlg_failed}:result")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(failed_parent, 0);
        let sessions_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM chat_sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            sessions_after, sessions_before,
            "no new child session replay"
        );
        for id in [dlg_sub, dlg_run, dlg_wait] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM delegation_events
                     WHERE delegation_id = ?1 AND kind = 'verification_required'",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "one verification event for {id}");
        }
        let unc_verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [dlg_uncertain],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unc_verification, 1);
        let life_verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [dlg_lifecycle_unc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(life_verification, 1);
        let life_reason: String = conn
            .query_row(
                "SELECT json_extract(payload_json, '$.reason') FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [dlg_lifecycle_unc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(life_reason, "target_disconnected");
        // Verification payloads are sanitized to opaque ids, dimensions and
        // whitelisted reasons only (no task text, paths, tokens or native ids).
        let mut stmt = conn
            .prepare(
                "SELECT delegation_id, payload_json FROM delegation_events
                 WHERE kind = 'verification_required'",
            )
            .unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for (id, payload) in rows {
            let value: Value = serde_json::from_str(&payload).unwrap();
            let object = value.as_object().unwrap();
            assert_eq!(object.len(), 3, "id={id} payload={payload}");
            assert!(object.contains_key("kind"));
            assert!(object.contains_key("dimension"));
            assert!(object.contains_key("reason"));
            assert!(!payload.contains("recovery task body"));
            assert!(!payload.contains("/workspace"));
            assert!(!payload.contains("native"));
        }
    }

    // Second startup is idempotent: no new events, no new parent rows, no replay.
    let second = store.recover_delegations_on_startup(201).unwrap();
    assert_eq!(second.converged_submitting, 0);
    assert_eq!(second.converged_running_waiting, 0);
    assert_eq!(second.converged_delivering_to_delivered, 0);
    assert_eq!(second.converged_delivering_to_uncertain, 0);
    assert_eq!(second.converged_dispatching_supplements, 0);
    assert_eq!(second.retried_uncertain_deliveries, 0);
    assert_eq!(second.retained_failed_deliveries, 1);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let mut stmt = conn
            .prepare("SELECT delegation_id, COUNT(*) FROM delegation_events GROUP BY delegation_id")
            .unwrap();
        let rows: Vec<(String, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            rows, events_before_second_startup,
            "startup #2 must not append duplicate events"
        );
        for id in [
            dlg_pending,
            dlg_delivering,
            dlg_uncertain,
            dlg_parent_present,
        ] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
                    [format!("{id}:result")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
        }
    }

    // Helper projection failure: delivering -> uncertain(result_delivery_unconfirmed)
    // commits in its own transaction; a prior uncertain retry fails once per
    // startup without appending a duplicate verification event.
    let dlg_h = "dlg_recvp_h_0123456789abc";
    let dlg_i = "dlg_recvp_i_0123456789abc";
    create_recovery_delegation(
        &store,
        dlg_h,
        "creq_recvp_h_0123456789abc",
        "ses_recvp_h_0123456789abc",
        parent,
        env,
        "key-h",
        1,
        202,
    );
    confirm_and_terminal_succeeded(
        &store,
        dlg_h,
        "creq_recvp_h_0123456789abc",
        "ses_recvp_h_0123456789abc",
        env,
        1,
        203,
    );
    assert!(store.begin_delegation_result_delivery(dlg_h, 204).unwrap());
    create_recovery_delegation(
        &store,
        dlg_i,
        "creq_recvp_i_0123456789abc",
        "ses_recvp_i_0123456789abc",
        parent,
        env,
        "key-i",
        1,
        205,
    );
    confirm_and_terminal_succeeded(
        &store,
        dlg_i,
        "creq_recvp_i_0123456789abc",
        "ses_recvp_i_0123456789abc",
        env,
        1,
        206,
    );
    assert!(store.begin_delegation_result_delivery(dlg_i, 207).unwrap());
    store
        .mark_delegation_delivery_uncertain(dlg_i, 208)
        .unwrap();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_startup_chat_event_insert
             BEFORE INSERT ON chat_events
             BEGIN
                 SELECT RAISE(ABORT, 'injected_startup_failure');
             END;",
        )
        .unwrap();
    }
    let third = store.recover_delegations_on_startup(300).unwrap();
    assert_eq!(third.converged_delivering_to_uncertain, 1);
    assert_eq!(third.converged_delivering_to_delivered, 0);
    assert_eq!(third.retried_uncertain_deliveries, 1);
    for id in [dlg_h, dlg_i] {
        let rec = store.find_delegation_for_account(id, 1).unwrap().unwrap();
        assert_eq!(rec.state, DelegationState::Succeeded);
        assert_eq!(
            rec.result_delivery_state,
            DelegationResultDeliveryState::Uncertain
        );
        assert_eq!(
            rec.uncertain_reason.as_deref(),
            Some("result_delivery_unconfirmed")
        );
        assert!(rec.needs_verification);
    }
    {
        let conn = Connection::open(&fixture.db).unwrap();
        for id in [dlg_h, dlg_i] {
            let verification: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM delegation_events
                     WHERE delegation_id = ?1 AND kind = 'verification_required'",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(verification, 1, "id={id}");
            let parent_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
                    [format!("{id}:result")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(parent_events, 0);
        }
    }
    let fourth = store.recover_delegations_on_startup(301).unwrap();
    assert_eq!(fourth.converged_delivering_to_uncertain, 0);
    assert_eq!(fourth.converged_delivering_to_delivered, 0);
    assert_eq!(fourth.retried_uncertain_deliveries, 2);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        for id in [dlg_h, dlg_i, dlg_lifecycle_unc] {
            let verification: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM delegation_events
                     WHERE delegation_id = ?1 AND kind = 'verification_required'",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(verification, 1, "id={id} no duplicate verification");
        }
        let second_life = store
            .find_delegation_for_account(dlg_lifecycle_unc, 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            second_life.uncertain_reason.as_deref(),
            Some("target_disconnected")
        );
    }

    // Step 1: a transaction A append failure aborts startup and rolls the
    // submitting convergence back (no swallowed append error).
    let dlg_k = "dlg_recvp_k_0123456789abc";
    let dlg_sub2 = "dlg_recvp_s2_0123456789ab";
    create_recovery_delegation(
        &store,
        dlg_k,
        "creq_recvp_k_0123456789abc",
        "ses_recvp_k_0123456789abc",
        parent,
        env,
        "key-k",
        1,
        302,
    );
    confirm_and_terminal_succeeded(
        &store,
        dlg_k,
        "creq_recvp_k_0123456789abc",
        "ses_recvp_k_0123456789abc",
        env,
        1,
        303,
    );
    let rec_k_pending = store
        .find_delegation_for_account(dlg_k, 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        rec_k_pending.result_delivery_state,
        DelegationResultDeliveryState::Pending
    );
    create_recovery_delegation(
        &store,
        dlg_sub2,
        "creq_recvp_s2_0123456789ab",
        "ses_recvp_s2_0123456789ab",
        parent,
        env,
        "key-s2",
        1,
        305,
    );
    let trigger_sql = "CREATE TRIGGER fail_startup_verification_insert
         BEFORE INSERT ON delegation_events
         WHEN NEW.kind = 'verification_required'
         BEGIN
             SELECT RAISE(ABORT, 'injected_verification_failure');
         END;";
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute_batch(trigger_sql).unwrap();
    }
    let phase_a_err = store.recover_delegations_on_startup(400).unwrap_err();
    assert!(
        format!("{phase_a_err:?}").contains("injected_verification_failure"),
        "Phase A must surface the injected verification write failure: {phase_a_err:?}"
    );
    let rec_sub2 = store
        .find_delegation_for_account(dlg_sub2, 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        rec_sub2.state,
        DelegationState::Submitting,
        "transaction A failure must roll back the submitting convergence"
    );
    let rec_k = store
        .find_delegation_for_account(dlg_k, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_k.state, DelegationState::Succeeded);
    assert_eq!(
        rec_k.result_delivery_state,
        DelegationResultDeliveryState::Pending,
        "transaction A failure must roll back the pending->delivering transition"
    );

    // Step 2: converge dlg_sub2 so Phase A has no remaining lifecycle rows,
    // then prove Phase A commits pending->delivering for dlg_k while Phase B's
    // helper projection fails and mark_delegation_delivery_uncertain itself
    // hits the injected verification trigger and propagates the startup error.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute_batch("DROP TRIGGER fail_startup_verification_insert;")
            .unwrap();
    }
    let rec_sub2 = store
        .mark_delegation_lifecycle_uncertain(dlg_sub2, "server_restarted", 401)
        .unwrap()
        .unwrap();
    assert_eq!(rec_sub2.state, DelegationState::Uncertain);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute_batch(trigger_sql).unwrap();
    }
    let phase_b_err = store.recover_delegations_on_startup(402).unwrap_err();
    assert!(
        format!("{phase_b_err:?}").contains("injected_verification_failure"),
        "Phase B must execute mark_delegation_delivery_uncertain and propagate its failure: {phase_b_err:?}"
    );
    let rec_k = store
        .find_delegation_for_account(dlg_k, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_k.state, DelegationState::Succeeded);
    assert_eq!(
        rec_k.result_delivery_state,
        DelegationResultDeliveryState::Delivering,
        "Phase A committed pending->delivering, and the failed uncertain write must roll back"
    );
    assert!(rec_k.uncertain_reason.is_none());
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let k_verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [dlg_k],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            k_verification, 0,
            "failed uncertain transition must not leave a verification event"
        );
        let k_parent_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
                [format!("{dlg_k}:result")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(k_parent_events, 0);
    }
}

fn late_event_frame(
    delegation_id: &str,
    child_request_id: &str,
    child_session_id: &str,
    environment_id: &str,
    connection_generation: u64,
    daemon_seq: u64,
    event: DelegationEventData,
) -> DelegationEventFrame {
    DelegationEventFrame {
        message_type: DELEGATION_EVENT_TYPE.into(),
        delegation_id: delegation_id.into(),
        child_request_id: child_request_id.into(),
        child_session_id: child_session_id.into(),
        environment_id: environment_id.into(),
        connection_generation,
        event_id: format!("{child_request_id}:{daemon_seq}"),
        daemon_seq,
        event,
    }
}

#[test]
fn late_event_no_regression() {
    let fixture = DatabaseFixture::new();
    let env = "env_late108_0123456789";
    seed_account_and_env(&fixture.db, 1, "alice", env, "dev_os");
    let parent_late = "ses_late108_parent_0123456789";
    let parent_win = "ses_late108_win_0123456789ab";
    let parent_unc = "ses_late108_unc_0123456789ab";
    let parent_batch = "ses_late108_batch_0123456789";
    let parent_apply = "ses_late108_apply_0123456789";
    let parent_apply_fail = "ses_late108_afail_0123456789";
    for parent in [
        parent_late,
        parent_win,
        parent_unc,
        parent_batch,
        parent_apply,
        parent_apply_fail,
    ] {
        seed_parent_session(&fixture.db, parent, 1, env, "opencode-work", "/workspace");
    }
    let store = Store::open_initialized(&fixture.db).unwrap();

    // ---- Generation, binding, exact window duplicate, continuity, terminal ----
    let dlg = "dlg_late108_main_0123456789";
    let creq = "creq_late108_main_0123456789";
    let csess = "ses_late108_child_0123456789a";
    create_recovery_delegation(
        &store,
        dlg,
        creq,
        csess,
        parent_late,
        env,
        "late-main",
        3,
        100,
    );
    store
        .confirm_delegation_child_session(dlg, creq, csess, 3, 101)
        .unwrap();
    // Old generation and wrong binding have zero side effects.
    let stale = late_event_frame(
        dlg,
        creq,
        csess,
        env,
        2,
        1,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Waiting,
        },
    );
    assert_eq!(
        store
            .append_daemon_delegation_event(&stale, 102)
            .unwrap_err(),
        DelegationDbError::GenerationMismatch
    );
    let wrong_binding = late_event_frame(
        dlg,
        creq,
        "ses_late108_other_0123456789",
        env,
        3,
        1,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Waiting,
        },
    );
    assert_eq!(
        store
            .append_daemon_delegation_event(&wrong_binding, 102)
            .unwrap_err(),
        DelegationDbError::RequestKeyConflict
    );
    // Current generation seq 1 inserts; exact duplicate returns Duplicate.
    let seq1 = late_event_frame(
        dlg,
        creq,
        csess,
        env,
        3,
        1,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Waiting,
        },
    );
    assert!(matches!(
        store.append_daemon_delegation_event(&seq1, 103).unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::Inserted { .. }
    ));
    assert!(matches!(
        store.append_daemon_delegation_event(&seq1, 104).unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::Duplicate { .. }
    ));
    // Same seq with conflicting payload is rejected without mutation.
    let seq1_conflict = late_event_frame(
        dlg,
        creq,
        csess,
        env,
        3,
        1,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Running,
        },
    );
    assert_eq!(
        store
            .append_daemon_delegation_event(&seq1_conflict, 105)
            .unwrap_err(),
        DelegationDbError::EventConflict
    );
    // Cursor gap (seq 3 when last is 1) never writes or advances high-water.
    let gap = late_event_frame(
        dlg,
        creq,
        csess,
        env,
        3,
        3,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Running,
        },
    );
    assert!(matches!(
        store.append_daemon_delegation_event(&gap, 106).unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::IgnoredStaleOrTerminal { .. }
    ));
    let rec = store.find_delegation_for_account(dlg, 1).unwrap().unwrap();
    assert_eq!(rec.state, DelegationState::Waiting);
    assert_eq!(rec.last_daemon_seq, 1);
    let event_count = |id: &str| -> i64 {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND daemon_seq IS NOT NULL",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(event_count(dlg), 1);

    // Strict +1 inserts running then terminal; terminal only accepts exact window duplicates.
    let seq2 = late_event_frame(
        dlg,
        creq,
        csess,
        env,
        3,
        2,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Running,
        },
    );
    assert!(matches!(
        store.append_daemon_delegation_event(&seq2, 107).unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::Inserted { .. }
    ));
    let seq3_terminal = late_event_frame(
        dlg,
        creq,
        csess,
        env,
        3,
        3,
        DelegationEventData::Terminal {
            state: DelegationTerminalState::Succeeded,
            error_code: None,
            summary: None,
        },
    );
    assert!(matches!(
        store
            .append_daemon_delegation_event(&seq3_terminal, 108)
            .unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::Inserted {
            became_terminal: true,
            ..
        }
    ));
    assert!(matches!(
        store
            .append_daemon_delegation_event(&seq3_terminal, 109)
            .unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::Duplicate { .. }
    ));
    let late_running = late_event_frame(
        dlg,
        creq,
        csess,
        env,
        3,
        4,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Running,
        },
    );
    assert!(matches!(
        store
            .append_daemon_delegation_event(&late_running, 110)
            .unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::IgnoredStaleOrTerminal { .. }
    ));
    let late_terminal_conflict = late_event_frame(
        dlg,
        creq,
        csess,
        env,
        3,
        4,
        DelegationEventData::Terminal {
            state: DelegationTerminalState::Failed,
            error_code: Some("internal_error".into()),
            summary: None,
        },
    );
    assert!(matches!(
        store
            .append_daemon_delegation_event(&late_terminal_conflict, 111)
            .unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::IgnoredStaleOrTerminal { .. }
    ));
    let rec = store.find_delegation_for_account(dlg, 1).unwrap().unwrap();
    assert_eq!(rec.state, DelegationState::Succeeded);
    assert!(rec.error_code.is_none());
    assert_eq!(rec.last_daemon_seq, 3);
    assert_eq!(event_count(dlg), 3);
    // Observe the committed terminal and its exact replay before projecting.
    assert_eq!(
        rec.result_delivery_state,
        DelegationResultDeliveryState::Pending
    );
    assert_eq!(rec.result_delivered_at, None);
    // In-window exact duplicate of an older non-terminal event is still accepted
    // even on a terminal row; conflicting older payload remains rejected.
    assert!(matches!(
        store.append_daemon_delegation_event(&seq2, 112).unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::Duplicate { .. }
    ));
    let seq2_conflict = late_event_frame(
        dlg,
        creq,
        csess,
        env,
        3,
        2,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Waiting,
        },
    );
    assert_eq!(
        store
            .append_daemon_delegation_event(&seq2_conflict, 113)
            .unwrap_err(),
        DelegationDbError::EventConflict
    );

    let (delivered, event) = store
        .project_delegation_result_to_parent(dlg, 114)
        .unwrap()
        .unwrap();
    assert!(event.is_some());
    assert_eq!(delivered.state, DelegationState::Succeeded);
    assert_eq!(
        delivered.result_delivery_state,
        DelegationResultDeliveryState::Delivered
    );
    assert_eq!(delivered.result_delivered_at, Some(114));

    // ---- 512-row FIFO window: evicted duplicate is ignored with no write ----
    let dlg_win = "dlg_late108_win_0123456789ab";
    let creq_win = "creq_late108_win_0123456789ab";
    let csess_win = "ses_late108_cwin_0123456789ab";
    create_recovery_delegation(
        &store, dlg_win, creq_win, csess_win, parent_win, env, "late-win", 3, 120,
    );
    store
        .confirm_delegation_child_session(dlg_win, creq_win, csess_win, 3, 121)
        .unwrap();
    for seq in 1..=513u64 {
        let event = if seq % 2 == 0 {
            DelegationEventData::Status {
                state: DelegationDaemonStatus::Running,
            }
        } else {
            DelegationEventData::Status {
                state: DelegationDaemonStatus::Waiting,
            }
        };
        let frame = late_event_frame(dlg_win, creq_win, csess_win, env, 3, seq, event);
        assert!(matches!(
            store
                .append_daemon_delegation_event(&frame, 130 + seq as i64)
                .unwrap(),
            clowder_server::delegation_db::AppendDelegationEventResult::Inserted { .. }
        ));
    }
    assert_eq!(event_count(dlg_win), 512);
    let rec_win = store
        .find_delegation_for_account(dlg_win, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_win.last_daemon_seq, 513);
    let evicted_seq1 = late_event_frame(
        dlg_win,
        creq_win,
        csess_win,
        env,
        3,
        1,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Waiting,
        },
    );
    assert!(matches!(
        store
            .append_daemon_delegation_event(&evicted_seq1, 700)
            .unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::IgnoredStaleOrTerminal { .. }
    ));
    let rec_win = store
        .find_delegation_for_account(dlg_win, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_win.last_daemon_seq, 513);
    assert_eq!(event_count(dlg_win), 512);

    // ---- lifecycle uncertain: exact duplicate still ACKs, new ordinary events zero write ----
    let dlg_unc = "dlg_late108_unc_0123456789ab";
    let creq_unc = "creq_late108_unc_0123456789ab";
    let csess_unc = "ses_late108_cunc_0123456789ab";
    create_recovery_delegation(
        &store, dlg_unc, creq_unc, csess_unc, parent_unc, env, "late-unc", 3, 800,
    );
    store
        .confirm_delegation_child_session(dlg_unc, creq_unc, csess_unc, 3, 801)
        .unwrap();
    let unc_seq1 = late_event_frame(
        dlg_unc,
        creq_unc,
        csess_unc,
        env,
        3,
        1,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Running,
        },
    );
    assert!(matches!(
        store
            .append_daemon_delegation_event(&unc_seq1, 802)
            .unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::Inserted { .. }
    ));
    store
        .mark_delegation_lifecycle_uncertain(dlg_unc, "target_disconnected", 803)
        .unwrap();
    let rec_unc = store
        .find_delegation_for_account(dlg_unc, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_unc.state, DelegationState::Uncertain);
    assert_eq!(
        rec_unc.uncertain_reason.as_deref(),
        Some("target_disconnected")
    );
    assert_eq!(rec_unc.last_daemon_seq, 1);
    let unc_events = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
            [dlg_unc],
            |r| r.get(0),
        )
        .unwrap()
    };
    {
        let conn = Connection::open(&fixture.db).unwrap();
        assert_eq!(unc_events(&conn), 2);
        let verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [dlg_unc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(verification, 1);
    }
    for event in [
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Waiting,
        },
        DelegationEventData::Progress {
            summary: "late progress".into(),
        },
        DelegationEventData::ResultSummary {
            summary: DelegationResultSummary {
                text: "late summary".into(),
                truncated: false,
                error_code: None,
            },
        },
        DelegationEventData::Terminal {
            state: DelegationTerminalState::Succeeded,
            error_code: None,
            summary: None,
        },
    ] {
        let frame = late_event_frame(dlg_unc, creq_unc, csess_unc, env, 3, 2, event);
        assert!(matches!(
            store.append_daemon_delegation_event(&frame, 804).unwrap(),
            clowder_server::delegation_db::AppendDelegationEventResult::IgnoredStaleOrTerminal { .. }
        ));
    }
    // Corrupting a new ordinary event with a gap still never advances high-water.
    let unc_gap = late_event_frame(
        dlg_unc,
        creq_unc,
        csess_unc,
        env,
        3,
        9,
        DelegationEventData::Status {
            state: DelegationDaemonStatus::Waiting,
        },
    );
    assert!(matches!(
        store.append_daemon_delegation_event(&unc_gap, 805).unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::IgnoredStaleOrTerminal { .. }
    ));
    let rec_unc = store
        .find_delegation_for_account(dlg_unc, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_unc.state, DelegationState::Uncertain);
    assert_eq!(
        rec_unc.uncertain_reason.as_deref(),
        Some("target_disconnected")
    );
    assert!(rec_unc.needs_verification);
    assert_eq!(rec_unc.last_daemon_seq, 1);
    assert!(rec_unc.result_summary_json.is_none());
    assert_eq!(
        rec_unc.result_delivery_state,
        DelegationResultDeliveryState::None
    );
    {
        let conn = Connection::open(&fixture.db).unwrap();
        assert_eq!(unc_events(&conn), 2);
    }
    // Window exact duplicate under uncertain returns Duplicate and changes nothing.
    assert!(matches!(
        store
            .append_daemon_delegation_event(&unc_seq1, 806)
            .unwrap(),
        clowder_server::delegation_db::AppendDelegationEventResult::Duplicate { .. }
    ));
    let rec_unc = store
        .find_delegation_for_account(dlg_unc, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_unc.state, DelegationState::Uncertain);
    assert_eq!(rec_unc.last_daemon_seq, 1);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        assert_eq!(unc_events(&conn), 2);
    }

    // ---- Internal single-transaction batch helper: rollback and no uncertain bypass ----
    let dlg_batch = "dlg_late108_btch_0123456789a";
    let creq_batch = "creq_late108_btch_0123456789a";
    let csess_batch = "ses_late108_cbtc_0123456789a";
    create_recovery_delegation(
        &store,
        dlg_batch,
        creq_batch,
        csess_batch,
        parent_batch,
        env,
        "late-batch",
        3,
        900,
    );
    store
        .confirm_delegation_child_session(dlg_batch, creq_batch, csess_batch, 3, 901)
        .unwrap();
    let batch_item = |seq: u64, state: DelegationDaemonStatus| DelegationSyncEvent {
        delegation_id: dlg_batch.into(),
        child_request_id: creq_batch.into(),
        child_session_id: csess_batch.into(),
        event_id: format!("{creq_batch}:{seq}"),
        daemon_seq: seq,
        event: DelegationEventData::Status { state },
    };
    let rollback_batch = DelegationSyncBatch {
        message_type: DELEGATION_SYNC_BATCH_TYPE.into(),
        environment_id: env.into(),
        connection_generation: 3,
        expected_system_account: "dev_os".into(),
        verified_delegation_id: None,
        events: vec![
            batch_item(1, DelegationDaemonStatus::Waiting),
            batch_item(3, DelegationDaemonStatus::Running),
        ],
    };
    assert!(validate_delegation_sync_batch(&rollback_batch));
    assert_eq!(
        store
            .apply_delegation_sync_batch_transaction(&rollback_batch, 902)
            .unwrap_err(),
        DelegationDbError::InvalidStateTransition
    );
    let rec_batch = store
        .find_delegation_for_account(dlg_batch, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_batch.state, DelegationState::Running);
    assert_eq!(rec_batch.last_daemon_seq, 0);
    assert_eq!(event_count(dlg_batch), 0);
    let valid_batch = DelegationSyncBatch {
        message_type: DELEGATION_SYNC_BATCH_TYPE.into(),
        environment_id: env.into(),
        connection_generation: 3,
        expected_system_account: "dev_os".into(),
        verified_delegation_id: Some(dlg_batch.into()),
        events: vec![batch_item(1, DelegationDaemonStatus::Waiting)],
    };
    assert!(validate_delegation_sync_batch(&valid_batch));
    let acks = store
        .apply_delegation_sync_batch_transaction(&valid_batch, 903)
        .unwrap();
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].through_daemon_seq, 1);
    let rec_batch = store
        .find_delegation_for_account(dlg_batch, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_batch.state, DelegationState::Waiting);
    assert_eq!(rec_batch.last_daemon_seq, 1);
    assert_eq!(event_count(dlg_batch), 1);
    // verified_delegation_id must not bypass the uncertain guard or clear reason.
    let bypass_batch = DelegationSyncBatch {
        message_type: DELEGATION_SYNC_BATCH_TYPE.into(),
        environment_id: env.into(),
        connection_generation: 3,
        expected_system_account: "dev_os".into(),
        verified_delegation_id: Some(dlg_unc.into()),
        events: vec![DelegationSyncEvent {
            delegation_id: dlg_unc.into(),
            child_request_id: creq_unc.into(),
            child_session_id: csess_unc.into(),
            event_id: format!("{creq_unc}:2"),
            daemon_seq: 2,
            event: DelegationEventData::Status {
                state: DelegationDaemonStatus::Running,
            },
        }],
    };
    assert!(validate_delegation_sync_batch(&bypass_batch));
    assert!(
        store
            .apply_delegation_sync_batch_transaction(&bypass_batch, 904)
            .is_err()
    );
    let rec_unc = store
        .find_delegation_for_account(dlg_unc, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_unc.state, DelegationState::Uncertain);
    assert_eq!(
        rec_unc.uncertain_reason.as_deref(),
        Some("target_disconnected")
    );
    assert!(rec_unc.needs_verification);
    assert_eq!(rec_unc.last_daemon_seq, 1);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        assert_eq!(unc_events(&conn), 2);
    }

    // ---- done(needs_verification) generation matrix, child_confirmed single UPDATE, DB CHECK rollback ----
    let dlg_apply = "dlg_late108_apl_0123456789ab";
    let creq_apply = "creq_late108_apl_0123456789ab";
    let csess_apply = "ses_late108_capl_0123456789ab";
    create_recovery_delegation(
        &store,
        dlg_apply,
        creq_apply,
        csess_apply,
        parent_apply,
        env,
        "late-apply",
        3,
        1000,
    );
    let done_apply = |generation: u64,
                      reason: DelegationVerificationReason,
                      child_confirmed: bool,
                      supports: bool|
     -> DelegationSyncDone {
        DelegationSyncDone {
            message_type: DELEGATION_SYNC_DONE_TYPE.into(),
            environment_id: env.into(),
            connection_generation: generation,
            expected_system_account: "dev_os".into(),
            delegations: vec![DelegationSyncStatus {
                receipt: None,
                delegation_id: dlg_apply.into(),
                sync_state: DelegationSyncState::NeedsVerification,
                reason: Some(reason),
                authoritative_state: None,
                child_confirmed,
                supports_delegation: supports,
            }],
        }
    };
    let updates = store
        .apply_delegation_sync_done(
            env,
            4,
            &done_apply(4, DelegationVerificationReason::DaemonRestarted, true, true),
            1001,
        )
        .unwrap();
    assert_eq!(updates, vec![("opencode-work".to_owned(), true)]);
    let rec_apply = store
        .find_delegation_for_account(dlg_apply, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_apply.state, DelegationState::Uncertain);
    assert_eq!(
        rec_apply.uncertain_reason.as_deref(),
        Some("daemon_restarted")
    );
    assert!(rec_apply.needs_verification);
    assert_eq!(rec_apply.target_connection_generation, 4);
    assert_eq!(rec_apply.child_session_id.as_deref(), Some(csess_apply));
    assert!(rec_apply.child_confirmed_at.is_some());
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let session_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_sessions WHERE id = ?1",
                [csess_apply],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            session_count, 1,
            "materialize_child_session_tx ran before UPDATE"
        );
        let verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [dlg_apply],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(verification, 1);
        let parent_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
                [format!("{dlg_apply}:result")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            parent_events, 0,
            "done needs_verification never writes parent result"
        );
    }
    // Same-generation repeated done is idempotent: no duplicate verification event.
    let updates = store
        .apply_delegation_sync_done(
            env,
            4,
            &done_apply(
                4,
                DelegationVerificationReason::HistoryIncomplete,
                true,
                false,
            ),
            1002,
        )
        .unwrap();
    assert_eq!(updates, vec![("opencode-work".to_owned(), false)]);
    let rec_apply = store
        .find_delegation_for_account(dlg_apply, 1)
        .unwrap()
        .unwrap();
    assert_eq!(
        rec_apply.uncertain_reason.as_deref(),
        Some("daemon_restarted")
    );
    assert_eq!(rec_apply.target_connection_generation, 4);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [dlg_apply],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(verification, 1);
    }
    // Newer generation advances generation atomically but preserves more specific reason.
    let updates = store
        .apply_delegation_sync_done(
            env,
            5,
            &done_apply(
                5,
                DelegationVerificationReason::SnapshotUnavailable,
                false,
                true,
            ),
            1003,
        )
        .unwrap();
    assert_eq!(updates, vec![("opencode-work".to_owned(), true)]);
    let rec_apply = store
        .find_delegation_for_account(dlg_apply, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_apply.state, DelegationState::Uncertain);
    assert_eq!(
        rec_apply.uncertain_reason.as_deref(),
        Some("daemon_restarted")
    );
    assert_eq!(rec_apply.target_connection_generation, 5);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [dlg_apply],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(verification, 1);
    }
    // Old generation frame is rejected with zero side effects.
    let updates = store
        .apply_delegation_sync_done(
            env,
            4,
            &done_apply(
                4,
                DelegationVerificationReason::BufferTruncated,
                true,
                false,
            ),
            1004,
        )
        .unwrap();
    assert!(updates.is_empty());
    let rec_apply = store
        .find_delegation_for_account(dlg_apply, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_apply.target_connection_generation, 5);
    assert_eq!(
        rec_apply.uncertain_reason.as_deref(),
        Some("daemon_restarted")
    );
    // Synced is rejected at the conservative DB seam as well.
    let synced = DelegationSyncDone {
        message_type: DELEGATION_SYNC_DONE_TYPE.into(),
        environment_id: env.into(),
        connection_generation: 6,
        expected_system_account: "dev_os".into(),
        delegations: vec![DelegationSyncStatus {
            receipt: None,
            delegation_id: dlg_apply.into(),
            sync_state: DelegationSyncState::Synced,
            reason: None,
            authoritative_state: Some(DelegationAuthoritativeState::Running),
            child_confirmed: true,
            supports_delegation: true,
        }],
    };
    assert_eq!(
        store
            .apply_delegation_sync_done(env, 6, &synced, 1005)
            .unwrap_err(),
        DelegationDbError::InvalidRequest
    );

    // DB CHECK / materialize failure rolls the entire transaction back and does
    // not advance generation or emit verification events.
    let dlg_fail = "dlg_late108_af_0123456789abc";
    let creq_fail = "creq_late108_af_0123456789abc";
    let csess_fail = "ses_late108_caf_0123456789abc";
    create_recovery_delegation(
        &store,
        dlg_fail,
        creq_fail,
        csess_fail,
        parent_apply_fail,
        env,
        "late-afail",
        3,
        1100,
    );
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE environment_identities SET status = 'revoked' WHERE environment_id = ?1",
            [env],
        )
        .unwrap();
    }
    let fail_done = DelegationSyncDone {
        message_type: DELEGATION_SYNC_DONE_TYPE.into(),
        environment_id: env.into(),
        connection_generation: 4,
        expected_system_account: "dev_os".into(),
        delegations: vec![DelegationSyncStatus {
            receipt: None,
            delegation_id: dlg_fail.into(),
            sync_state: DelegationSyncState::NeedsVerification,
            reason: Some(DelegationVerificationReason::SessionMappingMissing),
            authoritative_state: None,
            child_confirmed: true,
            supports_delegation: true,
        }],
    };
    assert_eq!(
        store
            .apply_delegation_sync_done(env, 4, &fail_done, 1101)
            .unwrap_err(),
        DelegationDbError::EnvironmentRevoked
    );
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE environment_identities SET status = 'active' WHERE environment_id = ?1",
            [env],
        )
        .unwrap();
        let child_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_sessions WHERE id = ?1",
                [csess_fail],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(child_rows, 0);
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
                [dlg_fail],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 0);
    }
    let rec_fail = store
        .find_delegation_for_account(dlg_fail, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_fail.state, DelegationState::Submitting);
    assert!(rec_fail.child_session_id.is_none());
    assert!(rec_fail.child_confirmed_at.is_none());
    assert_eq!(rec_fail.target_connection_generation, 3);

    // Teardown SQL is fenced on target_connection_generation: an old generation
    // teardown cannot touch the current generation and is idempotent afterwards.
    assert_eq!(
        store
            .converge_delegations_on_connection_teardown(env, 2, 1200)
            .unwrap(),
        0
    );
    let rec_fail = store
        .find_delegation_for_account(dlg_fail, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_fail.state, DelegationState::Submitting);
    assert_eq!(rec_fail.target_connection_generation, 3);
    let expected_teardown_count: i64 = {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM delegations
             WHERE target_environment_id = ?1
               AND target_connection_generation = 3
               AND state IN ('submitting', 'running', 'waiting')",
            [env],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(expected_teardown_count >= 1);
    assert_eq!(
        store
            .converge_delegations_on_connection_teardown(env, 3, 1201)
            .unwrap(),
        expected_teardown_count as usize
    );
    let rec_fail = store
        .find_delegation_for_account(dlg_fail, 1)
        .unwrap()
        .unwrap();
    assert_eq!(rec_fail.state, DelegationState::Uncertain);
    assert_eq!(
        rec_fail.uncertain_reason.as_deref(),
        Some("target_disconnected")
    );
    assert!(rec_fail.needs_verification);
    assert_eq!(
        store
            .converge_delegations_on_connection_teardown(env, 3, 1202)
            .unwrap(),
        0,
        "already uncertain row must not append a second verification event"
    );
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [dlg_fail],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }
}

#[tokio::test]
async fn delegation_sync_round_ws_conservative_generation_and_empty_expected() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target-sync", "dev_os").await;
    let (parent_env, _parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent-sync", "owner_os").await;
    let parent_session = "ses_sync_parent_0123456789ab";
    seed_parent_session(
        &fixture.db,
        parent_session,
        1,
        &parent_env,
        "opencode-work",
        "/workspace",
    );

    async fn read_frame_until(ws: &mut DaemonWs, wanted: &str, wait: Duration) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(Ok(frame))) = tokio::time::timeout(remaining, ws.next()).await else {
                continue;
            };
            if let Ok(text) = frame.into_text()
                && let Ok(value) = serde_json::from_str::<Value>(&text)
                && value.get("type").and_then(Value::as_str) == Some(wanted)
            {
                return Some(value);
            }
        }
        None
    }

    // Empty expected cursors: handshake completes without sync_required,
    // delegation_sync_request or empty done.
    let (mut ws1, ready1) = connect_daemon(&server, &fixture, &target_cred).await;
    let gen1 = ready1.connection_generation.unwrap();
    assert!(!ready1.sync_required);
    assert!(
        read_frame_until(
            &mut ws1,
            DELEGATION_SYNC_REQUEST_TYPE,
            Duration::from_millis(150)
        )
        .await
        .is_none(),
        "empty expected must not send delegation_sync_request"
    );

    let dlg_id = "dlg_syncws_0123456789abcd";
    let child_req = "creq_syncws_0123456789abcd";
    let child_sess = "ses_syncws_child_0123456789a";
    {
        let store = Store::open_initialized(&fixture.db).unwrap();
        create_recovery_delegation(
            &store,
            dlg_id,
            child_req,
            child_sess,
            parent_session,
            &target_env,
            "sync-ws-key",
            gen1,
            500,
        );
    }
    drop(ws1);
    // Wait for connection teardown convergence (fenced on old generation).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let store = Store::open_initialized(&fixture.db).unwrap();
        let row = store
            .find_delegation_for_account(dlg_id, 1)
            .unwrap()
            .unwrap();
        if row.state == DelegationState::Uncertain
            && row.uncertain_reason.as_deref() == Some("target_disconnected")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "teardown did not converge delegation: state={:?} reason={:?}",
            row.state,
            row.uncertain_reason
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Reconnect: delegation cursor exists, but daemon_ready.sync_required stays
    // false because no chat cursor exists.
    let (mut ws2, ready2) = connect_daemon(&server, &fixture, &target_cred).await;
    let gen2 = ready2.connection_generation.unwrap();
    assert!(gen2 > gen1);
    assert!(!ready2.sync_required);
    let request_frame = read_frame_until(
        &mut ws2,
        DELEGATION_SYNC_REQUEST_TYPE,
        Duration::from_secs(3),
    )
    .await
    .expect("delegation_sync_request after reconnect");
    let request: DelegationSyncRequest = serde_json::from_value(request_frame.clone()).unwrap();
    assert!(validate_delegation_sync_request(&request));
    assert_eq!(request.environment_id, target_env);
    assert_eq!(request.connection_generation, gen2);
    assert_eq!(request.expected_system_account, "dev_os");
    assert!(!request.sync_round_id.starts_with("sync-"));
    assert!(clowder_protocol::is_valid_delegation_id(
        &request.sync_round_id
    ));
    assert_eq!(request.chunk_index, 0);
    assert_eq!(request.chunk_count, 1);
    assert!(request.final_chunk);
    assert_eq!(request.delegations.len(), 1);
    let cursor = &request.delegations[0];
    assert_eq!(cursor.delegation_id, dlg_id);
    assert_eq!(cursor.state, DelegationState::Uncertain);
    assert!(!cursor.child_confirmed);

    // Old generation done frame has zero side effects on the current round.
    let done_status = vec![DelegationSyncStatus {
        receipt: None,
        delegation_id: dlg_id.into(),
        sync_state: DelegationSyncState::NeedsVerification,
        reason: Some(DelegationVerificationReason::DaemonRestarted),
        authoritative_state: None,
        child_confirmed: false,
        supports_delegation: true,
    }];
    let old_done = DelegationSyncDone {
        message_type: DELEGATION_SYNC_DONE_TYPE.into(),
        environment_id: target_env.clone(),
        connection_generation: gen1,
        expected_system_account: "dev_os".into(),
        delegations: done_status.clone(),
    };
    ws2.send(WsMessage::Text(
        serde_json::to_string(&old_done).unwrap().into(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let store = Store::open_initialized(&fixture.db).unwrap();
    let row = store
        .find_delegation_for_account(dlg_id, 1)
        .unwrap()
        .unwrap();
    assert_eq!(row.target_connection_generation, gen1);
    assert_eq!(row.uncertain_reason.as_deref(), Some("target_disconnected"));

    // Valid exact current-round done advances generation but preserves the more
    // specific existing uncertain reason and does not duplicate the event.
    let done = DelegationSyncDone {
        message_type: DELEGATION_SYNC_DONE_TYPE.into(),
        environment_id: target_env.clone(),
        connection_generation: gen2,
        expected_system_account: "dev_os".into(),
        delegations: done_status.clone(),
    };
    ws2.send(WsMessage::Text(
        serde_json::to_string(&done).unwrap().into(),
    ))
    .await
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let store = Store::open_initialized(&fixture.db).unwrap();
        let row = store
            .find_delegation_for_account(dlg_id, 1)
            .unwrap()
            .unwrap();
        if row.target_connection_generation == gen2 {
            assert_eq!(row.state, DelegationState::Uncertain);
            assert_eq!(row.uncertain_reason.as_deref(), Some("target_disconnected"));
            assert!(row.needs_verification);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "done did not converge"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let verification_events = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM delegation_events
             WHERE delegation_id = ?1 AND kind = 'verification_required'",
            [dlg_id],
            |r| r.get(0),
        )
        .unwrap()
    };
    let verification_before = verification_events(&Connection::open(&fixture.db).unwrap());
    assert_eq!(verification_before, 1);
    // Duplicate done on the same connection is rejected with zero effect.
    ws2.send(WsMessage::Text(
        serde_json::to_string(&done).unwrap().into(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        verification_events(&Connection::open(&fixture.db).unwrap()),
        1
    );

    // Production batch with verified_delegation_id: zero ACK and zero write.
    let batch_dlg = "dlg_syncws_batch_0123456789";
    let batch_req = "creq_syncws_batch_0123456789";
    let batch_sess = "ses_syncws_batch_0123456789a";
    {
        let store = Store::open_initialized(&fixture.db).unwrap();
        create_recovery_delegation(
            &store,
            batch_dlg,
            batch_req,
            batch_sess,
            parent_session,
            &target_env,
            "sync-ws-batch-key",
            gen2,
            600,
        );
        store
            .confirm_delegation_child_session(batch_dlg, batch_req, batch_sess, gen2, 601)
            .unwrap();
    }
    let batch = DelegationSyncBatch {
        message_type: DELEGATION_SYNC_BATCH_TYPE.into(),
        environment_id: target_env.clone(),
        connection_generation: gen2,
        expected_system_account: "dev_os".into(),
        verified_delegation_id: Some(batch_dlg.into()),
        events: vec![DelegationSyncEvent {
            delegation_id: batch_dlg.into(),
            child_request_id: batch_req.into(),
            child_session_id: batch_sess.into(),
            event_id: format!("{batch_req}:1"),
            daemon_seq: 1,
            event: DelegationEventData::Status {
                state: DelegationDaemonStatus::Waiting,
            },
        }],
    };
    assert!(validate_delegation_sync_batch(&batch));
    ws2.send(WsMessage::Text(
        serde_json::to_string(&batch).unwrap().into(),
    ))
    .await
    .unwrap();
    assert!(
        read_frame_until(
            &mut ws2,
            DELEGATION_EVENT_ACK_TYPE,
            Duration::from_millis(150)
        )
        .await
        .is_none(),
        "production batch must emit zero ACK"
    );
    let store = Store::open_initialized(&fixture.db).unwrap();
    let batch_row = store
        .find_delegation_for_account(batch_dlg, 1)
        .unwrap()
        .unwrap();
    assert_eq!(batch_row.state, DelegationState::Running);
    assert_eq!(batch_row.last_daemon_seq, 0);
    let conn = Connection::open(&fixture.db).unwrap();
    let batch_events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
            [batch_dlg],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(batch_events, 0);
    drop(ws2);
}

#[test]
fn delegation_sync_expected_cursors_rotates_after_512_without_starvation() {
    let fixture = DatabaseFixture::new();
    let env = "env_rot_0123456789abcd";
    seed_account_and_env(&fixture.db, 1, "alice", env, "dev_os");
    let parent_count = 129usize;
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
        for index in 0..parent_count {
            let parent = format!("ses_rot_parent_{index:03}_0123456789");
            conn.execute(
                "INSERT INTO chat_sessions
                    (id, account_id, environment_id, instance_id, directory,
                     canonical_directory, provider_id, model_id, variant,
                     created_at, updated_at, bot_id, bot_snapshot)
                 VALUES (?1, 1, ?2, 'opencode-work', '/workspace', '/workspace',
                         'anthropic', 'claude-sonnet', '', 1, 1, NULL, NULL)",
                params![parent, env],
            )
            .unwrap();
        }
    }
    let store = Store::open_initialized(&fixture.db).unwrap();
    let mut ids = Vec::new();
    for index in 0..513usize {
        let parent = format!("ses_rot_parent_{:03}_0123456789", index / 4);
        let id = format!("dlg_rot_{index:03}_0123456789abc");
        let child_req = format!("creq_rot_{index:03}_0123456789abc");
        let child_sess = format!("ses_rot_child_{index:03}_0123456789ab");
        create_recovery_delegation(
            &store,
            &id,
            &child_req,
            &child_sess,
            &parent,
            env,
            &format!("key-rot-{index}"),
            1,
            100,
        );
        ids.push(id);
    }
    let first = store.delegation_sync_expected_cursors(env).unwrap();
    assert_eq!(first.len(), 512);
    assert!(first.iter().all(|cursor| cursor.delegation_id != ids[512]));
    let done = DelegationSyncDone {
        message_type: DELEGATION_SYNC_DONE_TYPE.into(),
        environment_id: env.into(),
        connection_generation: 2,
        expected_system_account: "dev_os".into(),
        delegations: first
            .iter()
            .map(|cursor| DelegationSyncStatus {
                receipt: None,
                delegation_id: cursor.delegation_id.clone(),
                sync_state: DelegationSyncState::NeedsVerification,
                reason: Some(DelegationVerificationReason::DaemonRestarted),
                authoritative_state: None,
                child_confirmed: false,
                supports_delegation: false,
            })
            .collect(),
    };
    store
        .apply_delegation_sync_done(env, 2, &done, 101)
        .unwrap();
    let second = store.delegation_sync_expected_cursors(env).unwrap();
    assert_eq!(second.len(), 512);
    assert!(
        second.iter().any(|cursor| cursor.delegation_id == ids[512]),
        "513th row must be covered by the next connection instead of starving"
    );
    assert_eq!(second[0].delegation_id, ids[512]);
    let leftover = store
        .find_delegation_for_account(&ids[512], 1)
        .unwrap()
        .unwrap();
    assert_eq!(leftover.target_connection_generation, 1);
    assert_eq!(leftover.state, DelegationState::Submitting);
    // Every selected row stayed non-terminal and moved to the newer generation.
    let moved = store
        .find_delegation_for_account(&ids[0], 1)
        .unwrap()
        .unwrap();
    assert_eq!(moved.target_connection_generation, 2);
    assert_eq!(moved.state, DelegationState::Uncertain);
}
// =========================================================================
// S5-4a (#110): read-only delegation session tree / whole-tree API
// =========================================================================

#[allow(clippy::too_many_arguments)]
fn seed_delegation_fixture(
    db: &Path,
    id: &str,
    account_id: i64,
    parent_session_id: &str,
    child_request_id: &str,
    reserved_child_session_id: &str,
    request_key: &str,
    env_id: &str,
    system_account: &str,
    task_text: &str,
    references_json: &str,
    created_at: i64,
) {
    let fingerprint = "5".repeat(64);
    let conn = Connection::open(db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    let parent_delegation: Option<(String, String, i64)> = conn
        .query_row(
            "SELECT id, root_delegation_id, depth
             FROM delegations
             WHERE child_session_id = ?1 AND account_id = ?2",
            params![parent_session_id, account_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    let (parent_delegation_id, root_delegation_id, depth) = match parent_delegation {
        Some((parent_id, root_id, parent_depth)) => {
            assert!(parent_depth < 3, "test tree must stay within depth 3");
            (Some(parent_id), root_id, parent_depth + 1)
        }
        None => (None, id.to_owned(), 1),
    };
    conn.execute(
        "INSERT INTO chat_sessions
            (id, account_id, environment_id, instance_id, directory, canonical_directory,
             provider_id, model_id, variant, created_at, updated_at, bot_id, bot_snapshot)
         VALUES (?1, ?2, ?3, 'opencode-work', '/workspace', '/workspace',
                 'anthropic', 'claude-sonnet', '', ?4, ?4, NULL, NULL)",
        params![
            reserved_child_session_id,
            account_id,
            env_id,
            created_at + 1
        ],
    )
    .unwrap();
    let controller_id = format!("account:{account_id}");
    conn.execute(
        "INSERT INTO delegations (
            id, account_id, parent_session_id, parent_delegation_id, root_delegation_id,
            depth, caller_kind, caller_id, parent_environment_id, request_key, fingerprint,
            target_environment_id, target_instance_id, target_system_account, target_directory,
            target_canonical_directory, target_provider_id, target_model_id, target_variant,
            task_text, references_json, child_request_id, reserved_child_session_id,
            child_session_id, child_confirmed_at, target_connection_generation, state,
            uncertain_reason, needs_verification, error_code, result_delivery_state,
            result_event_id, result_summary_json, result_delivered_at, last_event_seq,
            last_daemon_seq, controller_kind, controller_id, controller_epoch,
            created_at, updated_at, terminal_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, 'http_browser', ?7, NULL, ?8, ?9,
            ?10, 'opencode-work', ?11, '/workspace',
            '/workspace', 'anthropic', 'claude-sonnet', '',
            ?12, ?13, ?14, ?15,
            ?15, ?16, 1, 'running',
            NULL, 0, NULL, 'none',
            NULL, NULL, NULL, 0,
            0, 'http_browser', ?7, 1,
            ?17, ?17, NULL
         )",
        params![
            id,
            account_id,
            parent_session_id,
            parent_delegation_id,
            root_delegation_id,
            depth,
            controller_id,
            request_key,
            fingerprint,
            env_id,
            system_account,
            task_text,
            references_json,
            child_request_id,
            reserved_child_session_id,
            created_at + 1,
            created_at,
        ],
    )
    .unwrap();
}

fn seed_browser_session_for_account(db: &Path, account_id: i64, token: &str) {
    let conn = Connection::open(db).unwrap();
    let token_hash = clowder_server::auth::hash_token(token);
    let now = clowder_server::auth::now_unix_secs();
    conn.execute(
        "INSERT INTO login_sessions (token_hash, account_id, csrf_token, created_at, expires_at)
         VALUES (?1, ?2, 'test-csrf', ?3, ?4)",
        params![token_hash.as_slice(), account_id, now, now + 3600],
    )
    .unwrap();
}

fn apply_delegation_update(db: &Path, id: &str, assignments: &str) {
    let conn = Connection::open(db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    conn.execute(
        &format!("UPDATE delegations SET {assignments} WHERE id = ?1"),
        params![id],
    )
    .unwrap();
}

fn delegation_db_snapshot(db: &Path) -> String {
    let conn = Connection::open(db).unwrap();
    let mut out = String::new();
    for table in [
        "delegations",
        "delegation_events",
        "cancel_operations",
        "cancel_operation_targets",
        "queued_supplements",
        "chat_sessions",
        "chat_events",
    ] {
        out.push_str(table);
        out.push('\n');
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let column_count = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for index in 0..column_count {
                out.push_str(&format!("{:?}\t", row.get_ref(index).unwrap()));
            }
            out.push('\n');
        }
    }
    out
}

fn full_owner_capabilities() -> Vec<&'static str> {
    vec![
        "read_targets",
        "write_sessions",
        "control_interactions",
        "control_stop",
        "manage_tokens",
        "files",
        "bot",
        "delegation",
    ]
}

#[tokio::test]
async fn delegation_read_session_tree_owner_isolation_and_stable_pagination() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    let alice_env = "env_110_owner_0123456789";
    let bob_env = "env_110_bob_0123456789abc";
    let alice_parent = "ses_110_parent_0123456789ab";
    let alice_empty = "ses_110_empty_0123456789abc";
    let bob_parent = "ses_110_bob_0123456789abcd";

    seed_account_and_env(&fixture.db, 1, "alice", alice_env, "alice_os");
    seed_account_and_env(&fixture.db, 2, "bob", bob_env, "bob_os");
    seed_parent_session(
        &fixture.db,
        alice_parent,
        1,
        alice_env,
        "opencode-work",
        "/workspace",
    );
    seed_parent_session(
        &fixture.db,
        alice_empty,
        1,
        alice_env,
        "opencode-work",
        "/workspace",
    );
    seed_parent_session(
        &fixture.db,
        bob_parent,
        2,
        bob_env,
        "opencode-work",
        "/workspace",
    );

    for index in 0..25u32 {
        let id = format!("dlg_r{index:02}_0123456789abcdef");
        let child_request = format!("creq_r{index:02}_0123456789abcde");
        let child_session = format!("ses_r{index:02}_child_0123456789");
        let key = format!("root-pagination-key-{index:02}");
        seed_delegation_fixture(
            &fixture.db,
            &id,
            1,
            alice_parent,
            &child_request,
            &child_session,
            &key,
            alice_env,
            "alice_os",
            "pagination root task",
            "[]",
            100 + i64::from(index / 2),
        );
    }
    let bob_root = "dlg_bobroot_0123456789abc";
    seed_delegation_fixture(
        &fixture.db,
        bob_root,
        2,
        bob_parent,
        "creq_bobroot_0123456789abc",
        "ses_bobroot_child_0123456789",
        "bob-root-key",
        bob_env,
        "bob_os",
        "bob root task",
        "[]",
        50,
    );
    let bob_cookie_token = "bob-session-token-0123456789abcdefghijklmnop";
    seed_browser_session_for_account(&fixture.db, 2, bob_cookie_token);
    let bob_cookie = format!("clowder_session={bob_cookie_token}");

    // Anonymous and invalid/unknown/foreign session isolation.
    let r = client
        .get(server.url(&format!("/api/sessions/{alice_parent}/delegations")))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "unauthenticated"})
    );

    let r = client
        .get(server.url("/api/sessions/bad/delegations"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "invalid_session"})
    );

    let r = client
        .get(server.url("/api/sessions/ses_missing_0123456789abcdef/delegations"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let missing_text = r.text().await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&missing_text).unwrap(),
        json!({"error": "not_found"})
    );
    for leaked in ["SELECT", "FROM", "sqlite", "/home/", "delegations"] {
        assert!(
            !missing_text.contains(leaked),
            "404 error leaked internals: {missing_text}"
        );
    }

    let r = client
        .get(server.url(&format!("/api/sessions/{bob_parent}/delegations")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "not_found"})
    );
    let r = client
        .get(server.url(&format!("/api/delegations/{bob_root}/tree")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "not_found"})
    );

    // B can read own session/tree and cannot see A's resources.
    let r = client
        .get(server.url(&format!("/api/sessions/{bob_parent}/delegations")))
        .header("Cookie", &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let bob_page: Value = r.json().await.unwrap();
    let bob_roots = bob_page["roots"].as_array().unwrap();
    assert_eq!(bob_roots.len(), 1);
    assert_eq!(bob_roots[0]["delegation_id"], bob_root);
    let r = client
        .get(server.url(&format!("/api/delegations/{bob_root}/tree")))
        .header("Cookie", &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let bob_tree: Value = r.json().await.unwrap();
    assert_eq!(bob_tree["root_delegation_id"], bob_root);
    let r = client
        .get(server.url(&format!("/api/sessions/{alice_parent}/delegations")))
        .header("Cookie", &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let r = client
        .get(server.url("/api/delegations/dlg_r00_0123456789abcdef/tree"))
        .header("Cookie", &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Bearer scope policy: Delegation + ReadTargets (both endpoints), account capability.
    let (_, bearer_delegation_only) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "session-delegation-only",
        json!(["delegation"]),
    )
    .await;
    let (_, bearer_read_only) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "session-read-only",
        json!(["read_targets"]),
    )
    .await;
    let (_, bearer_good) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "session-good",
        json!(["delegation", "read_targets"]),
    )
    .await;
    for (token, endpoint) in [
        (
            &bearer_delegation_only,
            format!("/api/sessions/{alice_parent}/delegations"),
        ),
        (
            &bearer_delegation_only,
            format!("/api/delegations/{bob_root}/tree"),
        ),
    ] {
        let r = client
            .get(server.url(&endpoint))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{endpoint}");
        assert_eq!(
            r.json::<Value>().await.unwrap(),
            json!({"error": "forbidden"})
        );
    }
    for (token, endpoint) in [
        (
            &bearer_read_only,
            format!("/api/sessions/{alice_parent}/delegations"),
        ),
        (
            &bearer_read_only,
            format!("/api/delegations/{bob_root}/tree"),
        ),
    ] {
        let r = client
            .get(server.url(&endpoint))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{endpoint}");
    }
    let r = client
        .get(server.url(&format!(
            "/api/sessions/{alice_parent}/delegations?limit=100"
        )))
        .bearer_auth(&bearer_good)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let page: Value = r.json().await.unwrap();
    assert_eq!(page["roots"].as_array().unwrap().len(), 25);
    let r = client
        .get(server.url(&format!("/api/delegations/{bob_root}/tree")))
        .bearer_auth(&bearer_good)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Account capability absent -> 403 for cookie and bearer alike.
    let mut caps_without_delegation = full_owner_capabilities();
    caps_without_delegation.retain(|cap| *cap != "delegation");
    set_owner_capabilities(&fixture.db, 1, &caps_without_delegation);
    let r = client
        .get(server.url(&format!("/api/sessions/{alice_parent}/delegations")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "forbidden"})
    );
    let r = client
        .get(server.url(&format!("/api/delegations/{bob_root}/tree")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    set_owner_capabilities(&fixture.db, 1, &full_owner_capabilities());

    // Invalid / unknown delegation id for tree endpoint.
    let r = client
        .get(server.url("/api/delegations/bad/tree"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "invalid_delegation"})
    );
    let r = client
        .get(server.url("/api/delegations/dlg_missing_0123456789abc/tree"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Empty session -> empty roots / has_more=false / next_cursor=null.
    let r = client
        .get(server.url(&format!("/api/sessions/{alice_empty}/delegations")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({
            "session_id": alice_empty,
            "roots": [],
            "has_more": false,
            "next_cursor": null,
        })
    );

    // Stable keyset pagination across insertion + mid-list update.
    let r = client
        .get(server.url(&format!("/api/sessions/{alice_parent}/delegations?limit=2")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let first: Value = r.json().await.unwrap();
    let mut collected: Vec<String> = first["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|root| root["delegation_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(collected.len(), 2);
    assert_eq!(collected[0], "dlg_r00_0123456789abcdef");
    assert_eq!(collected[1], "dlg_r01_0123456789abcdef");
    assert_eq!(first["has_more"], true);
    let mut cursor = first["next_cursor"].as_str().unwrap().to_owned();
    assert!(!cursor.contains("dlg_r"));

    // Update a middle root (non-key column) and insert a new later root.
    apply_delegation_update(
        &fixture.db,
        "dlg_r12_0123456789abcdef",
        "state = 'waiting', updated_at = 777",
    );
    seed_delegation_fixture(
        &fixture.db,
        "dlg_r99_0123456789abcdef",
        1,
        alice_parent,
        "creq_r99_0123456789abcde",
        "ses_r99_child_0123456789",
        "root-pagination-key-99",
        alice_env,
        "alice_os",
        "inserted later root",
        "[]",
        400,
    );

    let mut saw_waiting_updated = false;
    for _ in 0..20 {
        let r = client
            .get(server.url(&format!(
                "/api/sessions/{alice_parent}/delegations?limit=2&cursor={cursor}"
            )))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let page: Value = r.json().await.unwrap();
        for root in page["roots"].as_array().unwrap() {
            let id = root["delegation_id"].as_str().unwrap().to_owned();
            if id == "dlg_r12_0123456789abcdef" {
                assert_eq!(root["state"], "waiting");
                saw_waiting_updated = true;
            }
            collected.push(id);
        }
        if page["has_more"] == true {
            let next = page["next_cursor"].as_str().unwrap();
            assert_ne!(next, cursor);
            cursor = next.to_owned();
        } else {
            assert!(page["next_cursor"].is_null());
            break;
        }
    }
    assert!(saw_waiting_updated, "updated middle root must appear once");
    assert_eq!(collected.len(), 26);
    let mut deduped = collected.clone();
    deduped.sort();
    deduped.dedup();
    assert_eq!(deduped.len(), 26, "cursor pages must not duplicate roots");
    let mut expected: Vec<String> = (0..25)
        .map(|index| format!("dlg_r{index:02}_0123456789abcdef"))
        .collect();
    expected.push("dlg_r99_0123456789abcdef".to_owned());
    assert_eq!(collected, expected, "cursor pages must not skip roots");

    // Default limit 20 -> 20 + 6, then limit=100 returns all, limit=1 first page.
    let r = client
        .get(server.url(&format!("/api/sessions/{alice_parent}/delegations")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let default_page: Value = r.json().await.unwrap();
    assert_eq!(default_page["roots"].as_array().unwrap().len(), 20);
    assert_eq!(default_page["has_more"], true);
    let default_cursor = default_page["next_cursor"].as_str().unwrap();
    let r = client
        .get(server.url(&format!(
            "/api/sessions/{alice_parent}/delegations?cursor={default_cursor}"
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let rest_page: Value = r.json().await.unwrap();
    assert_eq!(rest_page["roots"].as_array().unwrap().len(), 6);
    assert_eq!(rest_page["has_more"], false);
    assert!(rest_page["next_cursor"].is_null());

    let r = client
        .get(server.url(&format!(
            "/api/sessions/{alice_parent}/delegations?limit=100"
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let max_page: Value = r.json().await.unwrap();
    assert_eq!(max_page["roots"].as_array().unwrap().len(), 26);
    assert_eq!(max_page["has_more"], false);
    assert!(max_page["next_cursor"].is_null());

    let r = client
        .get(server.url(&format!("/api/sessions/{alice_parent}/delegations?limit=1")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let one_page: Value = r.json().await.unwrap();
    assert_eq!(one_page["roots"].as_array().unwrap().len(), 1);
    assert_eq!(one_page["has_more"], true);
    assert!(one_page["next_cursor"].is_string());
}

#[tokio::test]
async fn delegation_read_session_delegations_query_validation_rejects_bad_limit_cursor_and_unknown_params()
 {
    use base64::Engine as _;

    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, _, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let env = "env_110_query_0123456789ab";
    let parent = "ses_110_query_parent_012345678";
    seed_account_and_env(&fixture.db, 1, "alice", env, "alice_os");
    seed_parent_session(&fixture.db, parent, 1, env, "opencode-work", "/workspace");

    let bad_timestamp = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(b"not-a-number:dlg_ok_0123456789abcdef");
    let bad_id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"123:bad!");
    let bad_shape = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"no-colon");
    for (query, expected) in [
        ("limit=0", "invalid_limit"),
        ("limit=101", "invalid_limit"),
        ("limit=abc", "invalid_limit"),
        ("limit=-1", "invalid_limit"),
        ("cursor=not-base64!!", "invalid_cursor"),
        ("cursor=", "invalid_cursor"),
        ("cursor=abc", "invalid_cursor"),
        ("after_seq=0", "invalid_query"),
        ("foo=bar", "invalid_query"),
        ("limit=1&limit=2", "invalid_query"),
        ("limit=1&after_seq=0", "invalid_query"),
        ("limit", "invalid_query"),
    ] {
        let r = client
            .get(server.url(&format!("/api/sessions/{parent}/delegations?{query}")))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "query {query}");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body, json!({"error": expected}), "query {query}");
    }
    for encoded in [&bad_timestamp, &bad_id, &bad_shape] {
        let r = client
            .get(server.url(&format!(
                "/api/sessions/{parent}/delegations?cursor={encoded}"
            )))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        assert_eq!(
            r.json::<Value>().await.unwrap(),
            json!({"error": "invalid_cursor"})
        );
    }
    // Duplicate cursor is invalid_query.
    let r = client
        .get(server.url(&format!(
            "/api/sessions/{parent}/delegations?cursor=abc&cursor=def"
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "invalid_query"})
    );
    // Valid boundaries accepted.
    for limit in ["1", "100"] {
        let r = client
            .get(server.url(&format!("/api/sessions/{parent}/delegations?limit={limit}")))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "limit {limit}");
    }
    // Anonymous requests are rejected before query validation.
    let r = client
        .get(server.url(&format!("/api/sessions/{parent}/delegations?limit=0")))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn delegation_read_tree_projection_contains_controller_epoch_queue_and_cancel() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, _, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let env = "env_110_proj_0123456789abc";
    let parent = "ses_110_proj_parent_0123456789";
    seed_account_and_env(&fixture.db, 1, "alice", env, "alice_os");
    seed_parent_session(&fixture.db, parent, 1, env, "opencode-work", "/workspace");

    let root = "dlg_proj_root_0123456789abc";
    let child = "dlg_proj_child_0123456789ab";
    let root_child_session = "ses_proj_root_child_0123456789";
    let child_child_session = "ses_proj_child_child_012345678";
    seed_delegation_fixture(
        &fixture.db,
        root,
        1,
        parent,
        "creq_proj_root_0123456789abc",
        root_child_session,
        "proj-root-key",
        env,
        "alice_os",
        "projection task body that stays private",
        "[]",
        100,
    );
    seed_delegation_fixture(
        &fixture.db,
        child,
        1,
        root_child_session,
        "creq_proj_child_0123456789ab",
        child_child_session,
        "proj-child-key",
        env,
        "alice_os",
        "child projection task body",
        "[]",
        101,
    );
    let controller_id = format!("{}:{}{}", "token", "tok_proj", "0123456789abcdef");
    apply_delegation_update(
        &fixture.db,
        root,
        &format!(
            "controller_kind = 'http_token', controller_id = '{controller_id}', controller_epoch = 3, updated_at = 103"
        ),
    );

    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    conn.execute(
        "INSERT INTO chat_requests
            (request_id, session_id, account_id, environment_id, instance_id, directory,
             canonical_directory, provider_id, model_id, variant, text, references_json,
             state, attempt_id, created_at, updated_at)
         VALUES ('req_proj_mat_0123456789abc', ?1, 1, ?2, 'opencode-work', '/workspace',
                 '/workspace', 'anthropic', 'claude-sonnet', '', 'mat text', '[]',
                 'accepted', 'att_proj_1', 120, 120)",
        params![root_child_session, env],
    )
    .unwrap();
    let queue_states = [
        "queued",
        "dispatching",
        "materialized",
        "cancelled",
        "epoch_invalidated",
        "uncertain",
        "failed",
    ];
    for (index, state) in queue_states.iter().enumerate() {
        let seq = index + 1;
        let queue_id = format!("qsup_proj_{seq:02}_0123456789abcdef");
        let materialized = if *state == "materialized" {
            Some("req_proj_mat_0123456789abc")
        } else {
            None
        };
        let error_code = if matches!(*state, "uncertain" | "failed") {
            Some("target_unavailable")
        } else {
            None
        };
        conn.execute(
            "INSERT INTO queued_supplements
                (queue_id, account_id, delegation_id, child_session_id, seq, controller_kind,
                 controller_id, controller_epoch, idempotency_key, text, state,
                 materialized_request_id, error_code, created_at, updated_at)
             VALUES (?1, 1, ?2, ?3, ?4, 'http_token', ?5, 3, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
            params![
                queue_id,
                root,
                root_child_session,
                seq as i64,
                controller_id,
                format!("idem-secret-queue-{seq:02}"),
                format!("queued supplement text {seq}"),
                state,
                materialized,
                error_code,
                120 + seq as i64,
            ],
        )
        .unwrap();
    }
    // Child-specific cancel operation at created_at 450.
    conn.execute(
        "INSERT INTO cancel_operations
            (cancel_id, account_id, root_delegation_id, target_delegation_id, scope,
             requested_by_controller_kind, requested_by_controller_id,
             expected_controller_epoch, idempotency_key, status, created_at, updated_at)
         VALUES ('can_child_0123456789abcdef0', 1, ?1, ?2, 'child', 'http_token', ?3, 3,
                 'idem-secret-cancel-child', 'confirmed', 450, 451)",
        params![root, child, controller_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO cancel_operation_targets
            (cancel_id, delegation_id, outcome, error_code, updated_at)
         VALUES ('can_child_0123456789abcdef0', ?1, 'cancelled', NULL, 451)",
        params![child],
    )
    .unwrap();
    // Tree-scoped cancel operation spanning root + child, newest at created_at 500.
    conn.execute(
        "INSERT INTO cancel_operations
            (cancel_id, account_id, root_delegation_id, target_delegation_id, scope,
             requested_by_controller_kind, requested_by_controller_id,
             expected_controller_epoch, idempotency_key, status, created_at, updated_at)
         VALUES ('can_tree_0123456789abcdef01', 1, ?1, ?1, 'tree', 'http_token', ?2, 3,
                 'idem-secret-cancel-tree', 'accepted', 500, 501)",
        params![root, controller_id],
    )
    .unwrap();
    for (delegation_id, outcome) in [(root, "cancelling"), (child, "cancelled")] {
        conn.execute(
            "INSERT INTO cancel_operation_targets
                (cancel_id, delegation_id, outcome, error_code, updated_at)
             VALUES ('can_tree_0123456789abcdef01', ?1, ?2, 'stale_controller_epoch', 501)",
            params![delegation_id, outcome],
        )
        .unwrap();
    }
    let cancel_statuses = [
        "accepted",
        "partially_confirmed",
        "confirmed",
        "unconfirmed",
        "failed",
    ];
    let cancel_outcomes = [
        "pending",
        "cancelled",
        "cancelling",
        "epoch_fenced",
        "unconfirmed",
        "already_terminal",
        "failed",
    ];
    for index in 0..21u64 {
        let cancel_id = format!("can_proj_{index:02}_0123456789abcdef");
        let created_at = 400 + index;
        conn.execute(
            "INSERT INTO cancel_operations
                (cancel_id, account_id, root_delegation_id, target_delegation_id, scope,
                 requested_by_controller_kind, requested_by_controller_id,
                 expected_controller_epoch, idempotency_key, status, created_at, updated_at)
             VALUES (?1, 1, ?2, ?2, 'current_turn', 'http_token', ?3, 3, ?4, ?5, ?6, ?6)",
            params![
                cancel_id,
                root,
                controller_id,
                format!("idem-secret-cancel-{index:02}"),
                cancel_statuses[(index as usize) % cancel_statuses.len()],
                created_at as i64,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cancel_operation_targets
                (cancel_id, delegation_id, outcome, error_code, updated_at)
             VALUES (?1, ?2, ?3, NULL, ?4)",
            params![
                cancel_id,
                root,
                cancel_outcomes[(index as usize) % cancel_outcomes.len()],
                created_at as i64,
            ],
        )
        .unwrap();
    }
    // Another root with no queue/cancel shows empty arrays.
    seed_delegation_fixture(
        &fixture.db,
        "dlg_proj_empty_0123456789ab",
        1,
        parent,
        "creq_proj_empty_0123456789a",
        "ses_proj_empty_child_012345678",
        "proj-empty-key",
        env,
        "alice_os",
        "empty leaf root",
        "[]",
        600,
    );

    let before = delegation_db_snapshot(&fixture.db);
    let r = client
        .get(server.url(&format!("/api/delegations/{root}/tree")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let raw = r.text().await.unwrap();
    for secret in [
        "idem-secret-queue-",
        "idem-secret-cancel-",
        "\"idempotency_key\"",
        "\"fingerprint\"",
        "\"request_key\"",
        "\"task_text\"",
        "5555555555555555555555555555555555555555555555555555555555555555",
    ] {
        assert!(!raw.contains(secret), "response leaked {secret}: {raw}");
    }
    let tree_body: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(tree_body["root_delegation_id"], root);
    let tree = &tree_body["tree"];
    assert_eq!(tree["delegation_id"], root);
    assert_eq!(tree["controller_kind"], "http_token");
    assert_eq!(tree["controller_id"], controller_id);
    assert_eq!(tree["controller_epoch"], 3);
    assert_eq!(tree["state"], "running");
    assert_eq!(tree["next_action"], Value::Null);
    assert_eq!(
        tree["target_snapshot"],
        json!({
            "environment_id": env,
            "instance_id": "opencode-work",
            "system_account": "alice_os",
            "directory": "/workspace",
            "canonical_directory": "/workspace",
            "provider_id": "anthropic",
            "model_id": "claude-sonnet",
            "variant": "",
        })
    );
    let queued = tree["queued_supplements"].as_array().unwrap();
    assert_eq!(queued.len(), 7);
    let seqs: Vec<i64> = queued
        .iter()
        .map(|row| row["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![1, 2, 3, 4, 5, 6, 7]);
    for (row, state) in queued.iter().zip(queue_states) {
        assert_eq!(row["state"], state);
        assert_eq!(row["controller_epoch"], 3);
        assert!(row["queue_id"].is_string());
        assert!(row["text"].is_string());
        assert!(row["created_at"].is_i64());
        assert!(row["updated_at"].is_i64());
    }
    assert_eq!(
        queued[2]["materialized_request_id"],
        "req_proj_mat_0123456789abc"
    );
    assert!(queued[0]["materialized_request_id"].is_null());
    assert_eq!(queued[5]["error_code"], "target_unavailable");
    assert!(queued[0]["error_code"].is_null());

    let cancels = tree["cancel_operations"].as_array().unwrap();
    assert_eq!(cancels.len(), 20, "cancel operations cap at newest 20");
    assert_eq!(cancels[0]["cancel_id"], "can_tree_0123456789abcdef01");
    assert_eq!(cancels[0]["scope"], "tree");
    assert_eq!(cancels[0]["status"], "accepted");
    assert_eq!(cancels[0]["expected_controller_epoch"], 3);
    assert!(cancels[0]["error_code"].is_null());
    assert_eq!(cancels[0]["created_at"], 500);
    let targets = cancels[0]["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["delegation_id"], child);
    assert_eq!(targets[0]["outcome"], "cancelled");
    assert_eq!(targets[1]["delegation_id"], root);
    assert_eq!(targets[1]["outcome"], "cancelling");
    for pair in cancels.windows(2) {
        let left = (
            pair[0]["created_at"].as_i64().unwrap(),
            pair[0]["cancel_id"].as_str().unwrap(),
        );
        let right = (
            pair[1]["created_at"].as_i64().unwrap(),
            pair[1]["cancel_id"].as_str().unwrap(),
        );
        assert!(
            left > right,
            "cancel operations must sort created_at DESC, cancel_id DESC"
        );
    }
    assert_eq!(cancels.last().unwrap()["created_at"], 402);
    assert!(
        !cancels
            .iter()
            .any(|row| row["cancel_id"] == "can_proj_00_0123456789abcdef")
    );

    let children = tree["children"].as_array().unwrap();
    assert_eq!(children.len(), 1);
    let child_node = &children[0];
    assert_eq!(child_node["delegation_id"], child);
    assert_eq!(child_node["queued_supplements"], json!([]));
    let child_cancels = child_node["cancel_operations"].as_array().unwrap();
    assert_eq!(child_cancels.len(), 2);
    assert_eq!(child_cancels[0]["cancel_id"], "can_tree_0123456789abcdef01");
    assert_eq!(child_cancels[1]["cancel_id"], "can_child_0123456789abcdef0");
    assert_eq!(child_node["children"], json!([]));

    // Session list endpoint returns the same projection shape and respects pagination.
    let r = client
        .get(server.url(&format!("/api/sessions/{parent}/delegations?limit=5")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let session_raw = r.text().await.unwrap();
    for secret in [
        "idem-secret-queue-",
        "idem-secret-cancel-",
        "\"idempotency_key\"",
    ] {
        assert!(
            !session_raw.contains(secret),
            "session projection leaked {secret}"
        );
    }
    let session_body: Value = serde_json::from_str(&session_raw).unwrap();
    let roots = session_body["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 2);
    assert_eq!(roots[0]["delegation_id"], root);
    assert_eq!(roots[0]["queued_supplements"].as_array().unwrap().len(), 7);
    assert_eq!(roots[0]["cancel_operations"], tree["cancel_operations"],);
    assert_eq!(roots[0]["children"], tree["children"]);
    assert_eq!(roots[1]["delegation_id"], "dlg_proj_empty_0123456789ab");
    assert_eq!(roots[1]["queued_supplements"], json!([]));
    assert_eq!(roots[1]["cancel_operations"], json!([]));
    assert_eq!(roots[1]["children"], json!([]));
    assert_eq!(session_body["has_more"], false);
    assert!(session_body["next_cursor"].is_null());

    let after = delegation_db_snapshot(&fixture.db);
    assert_eq!(
        before, after,
        "read-only endpoints must not mutate DB/events"
    );
    let event_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM delegation_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(event_count, 0);
}

#[tokio::test]
async fn delegation_read_tree_projection_covers_lifecycle_and_result_delivery_states() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, _, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let env = "env_110_life_0123456789abc";
    let parent = "ses_110_life_parent_0123456789";
    seed_account_and_env(&fixture.db, 1, "alice", env, "alice_os");
    seed_parent_session(&fixture.db, parent, 1, env, "opencode-work", "/workspace");

    let cases: [(&str, i64); 8] = [
        ("dlg_life_wait_0123456789abc", 100),
        ("dlg_life_run_0123456789abcd", 101),
        ("dlg_life_unc_0123456789abce", 102),
        ("dlg_life_succp_0123456789a", 103),
        ("dlg_life_succd_0123456789a", 104),
        ("dlg_life_failu_0123456789a", 105),
        ("dlg_life_incf_0123456789ab", 106),
        ("dlg_life_canl_0123456789ab", 107),
    ];
    for (index, (id, created_at)) in cases.iter().enumerate() {
        let suffix = &id[id.len() - 3..];
        let child_request = format!("creq_life_{index}_0123456789{suffix}");
        let child_session = format!("ses_life_{index}_child_0123456789");
        seed_delegation_fixture(
            &fixture.db,
            id,
            1,
            parent,
            &child_request,
            &child_session,
            &format!("life-key-{index}"),
            env,
            "alice_os",
            "lifecycle projection task",
            "[]",
            *created_at,
        );
    }
    let summary = |text: &str, truncated: bool, error_code: Option<&str>| {
        serde_json::to_string(&json!({
            "text": text,
            "truncated": truncated,
            "error_code": error_code,
        }))
        .unwrap()
    };
    apply_delegation_update(
        &fixture.db,
        cases[0].0,
        "state = 'waiting', updated_at = 111",
    );
    apply_delegation_update(
        &fixture.db,
        cases[1].0,
        &format!(
            "result_summary_json = '{}', updated_at = 112",
            summary("progress summary", false, None)
        ),
    );
    apply_delegation_update(
        &fixture.db,
        cases[2].0,
        "state = 'uncertain', needs_verification = 1, uncertain_reason = 'server_restarted', updated_at = 113",
    );
    apply_delegation_update(
        &fixture.db,
        cases[3].0,
        &format!(
            "state = 'succeeded', terminal_at = 140, result_delivery_state = 'pending', result_event_id = id || ':result', result_summary_json = '{}', error_code = NULL, updated_at = 140",
            summary("done ok", false, None)
        ),
    );
    apply_delegation_update(
        &fixture.db,
        cases[4].0,
        &format!(
            "state = 'succeeded', terminal_at = 141, result_delivery_state = 'delivering', result_event_id = id || ':result', result_summary_json = '{}', updated_at = 141",
            summary("delivering summary", false, Some("rate_limited"))
        ),
    );
    apply_delegation_update(
        &fixture.db,
        cases[5].0,
        &format!(
            "state = 'failed', error_code = 'tool_unavailable', terminal_at = 142, result_delivery_state = 'uncertain', needs_verification = 1, uncertain_reason = 'result_delivery_unconfirmed', result_event_id = id || ':result', result_summary_json = '{}', updated_at = 142",
            summary("partial", true, Some("tool_unavailable"))
        ),
    );
    apply_delegation_update(
        &fixture.db,
        cases[6].0,
        "state = 'incomplete', error_code = 'execution_failed', terminal_at = 143, result_delivery_state = 'failed', result_event_id = id || ':result', needs_verification = 0, uncertain_reason = NULL, updated_at = 143",
    );
    apply_delegation_update(
        &fixture.db,
        cases[7].0,
        &format!(
            "state = 'cancelled', terminal_at = 144, result_delivery_state = 'delivered', result_event_id = id || ':result', result_delivered_at = 145, result_summary_json = '{}', updated_at = 145",
            summary("cancelled summary", false, None)
        ),
    );

    let before = delegation_db_snapshot(&fixture.db);
    let r = client
        .get(server.url(&format!("/api/sessions/{parent}/delegations?limit=100")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    let roots = body["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 8);

    let waiting = &roots[0];
    assert_eq!(waiting["state"], "waiting");
    assert_eq!(waiting["result_delivery_state"], "none");
    assert_eq!(waiting["next_action"], Value::Null);

    let running = &roots[1];
    assert_eq!(running["state"], "running");
    assert_eq!(running["result_delivery_state"], "none");
    assert_eq!(
        running["result_summary"],
        json!({"text": "progress summary", "truncated": false, "error_code": null})
    );
    assert_eq!(running["next_action"], Value::Null);

    let uncertain = &roots[2];
    assert_eq!(uncertain["state"], "uncertain");
    assert_eq!(uncertain["uncertain_reason"], "server_restarted");
    assert_eq!(uncertain["needs_verification"], true);
    assert_eq!(uncertain["next_action"], "get_delegation");
    assert!(uncertain["terminal_at"].is_null());

    let pending = &roots[3];
    assert_eq!(pending["state"], "succeeded");
    assert_eq!(pending["result_delivery_state"], "pending");
    assert_eq!(pending["next_action"], Value::Null);
    assert!(pending["result_delivered_at"].is_null());
    assert_eq!(
        pending["result_summary"],
        json!({"text": "done ok", "truncated": false, "error_code": null})
    );

    let delivering = &roots[4];
    assert_eq!(delivering["state"], "succeeded");
    assert_eq!(delivering["state"], "succeeded");
    assert_eq!(delivering["result_delivery_state"], "delivering");
    assert_eq!(delivering["next_action"], Value::Null);

    let delivery_uncertain = &roots[5];
    assert_eq!(delivery_uncertain["state"], "failed");
    assert_eq!(delivery_uncertain["error_code"], "tool_unavailable");
    assert_eq!(delivery_uncertain["result_delivery_state"], "uncertain");
    assert_eq!(
        delivery_uncertain["uncertain_reason"],
        "result_delivery_unconfirmed"
    );
    assert_eq!(delivery_uncertain["needs_verification"], true);
    assert_eq!(delivery_uncertain["next_action"], "get_delegation");
    assert_eq!(
        delivery_uncertain["result_summary"],
        json!({
            "text": "partial",
            "truncated": true,
            "error_code": "tool_unavailable",
        })
    );

    let delivery_failed = &roots[6];
    assert_eq!(delivery_failed["state"], "incomplete");
    assert_eq!(delivery_failed["error_code"], "execution_failed");
    assert_eq!(delivery_failed["result_delivery_state"], "failed");
    assert_eq!(delivery_failed["next_action"], Value::Null);
    assert_eq!(delivery_failed["terminal_at"], 143);

    let delivered = &roots[7];
    assert_eq!(delivered["state"], "cancelled");
    assert_eq!(delivered["result_delivery_state"], "delivered");
    assert_eq!(delivered["result_delivered_at"], 145);
    assert_eq!(delivered["next_action"], Value::Null);
    assert_eq!(
        delivered["result_summary"],
        json!({"text": "cancelled summary", "truncated": false, "error_code": null})
    );

    // Tree endpoint returns the same projection for a single node.
    let r = client
        .get(server.url(&format!("/api/delegations/{}/tree", cases[5].0)))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let tree_body: Value = r.json().await.unwrap();
    assert_eq!(tree_body["root_delegation_id"], cases[5].0);
    assert_eq!(tree_body["tree"]["state"], "failed");
    assert_eq!(tree_body["tree"]["result_delivery_state"], "uncertain");
    assert_eq!(tree_body["tree"]["next_action"], "get_delegation");

    let after = delegation_db_snapshot(&fixture.db);
    assert_eq!(before, after, "read endpoints must not mutate DB/events");
    let conn = Connection::open(&fixture.db).unwrap();
    let event_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM delegation_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(event_count, 0);
}

#[tokio::test]
async fn delegation_read_tree_returns_whole_root_subtree_depth_3_and_rejects_invalid_or_foreign() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, _, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let env = "env_110_tree_0123456789abc";
    let bob_env = "env_110_treebob_0123456789ab";
    let parent = "ses_110_tree_parent_0123456789";
    let bob_parent = "ses_110_treebob_0123456789a";
    seed_account_and_env(&fixture.db, 1, "alice", env, "alice_os");
    seed_account_and_env(&fixture.db, 2, "bob", bob_env, "bob_os");
    seed_parent_session(&fixture.db, parent, 1, env, "opencode-work", "/workspace");
    seed_parent_session(
        &fixture.db,
        bob_parent,
        2,
        bob_env,
        "opencode-work",
        "/workspace",
    );

    let root = "dlg_tree_root_0123456789abc";
    let child_first = "dlg_tree_ch102_0123456789ab";
    let child_tie_a = "dlg_tree_ch1a_0123456789abc";
    let child_tie_b = "dlg_tree_ch1b_0123456789abc";
    let grand_first = "dlg_tree_g1_108_0123456789";
    let grand_tie = "dlg_tree_g2_110_0123456789";
    let root_leaf = "dlg_tree_leaf_0123456789abc";
    let root_b = "dlg_tree_rootb_0123456789ab";
    let bob_root = "dlg_tree_bob_0123456789abcd";

    seed_delegation_fixture(
        &fixture.db,
        root,
        1,
        parent,
        "creq_tree_root_0123456789abc",
        "ses_tree_root_child_0123456789",
        "tree-root-key",
        env,
        "alice_os",
        "tree root",
        "[]",
        100,
    );
    // Depth 2 child created earlier (sort first).
    seed_delegation_fixture(
        &fixture.db,
        child_first,
        1,
        "ses_tree_root_child_0123456789",
        "creq_tree_ch102_0123456789ab",
        "ses_tree_ch102_child_0123456789",
        "tree-child-first-key",
        env,
        "alice_os",
        "child first",
        "[]",
        102,
    );
    // Two depth 2 children sharing created_at 105 -> id ASC tie-break.
    seed_delegation_fixture(
        &fixture.db,
        child_tie_a,
        1,
        "ses_tree_root_child_0123456789",
        "creq_tree_ch1a_0123456789ab",
        "ses_tree_ch1a_child_0123456789a",
        "tree-child-tie-a-key",
        env,
        "alice_os",
        "child tie a",
        "[]",
        105,
    );
    seed_delegation_fixture(
        &fixture.db,
        child_tie_b,
        1,
        "ses_tree_root_child_0123456789",
        "creq_tree_ch1b_0123456789ab",
        "ses_tree_ch1b_child_0123456789b",
        "tree-child-tie-b-key",
        env,
        "alice_os",
        "child tie b",
        "[]",
        105,
    );
    // Depth 3 grandchildren under two different depth 2 children.
    seed_delegation_fixture(
        &fixture.db,
        grand_first,
        1,
        "ses_tree_ch102_child_0123456789",
        "creq_tree_g1_0123456789abc",
        "ses_tree_g1_child_0123456789abc",
        "tree-grand-first-key",
        env,
        "alice_os",
        "grand first",
        "[]",
        108,
    );
    seed_delegation_fixture(
        &fixture.db,
        grand_tie,
        1,
        "ses_tree_ch1a_child_0123456789a",
        "creq_tree_g2_0123456789abc",
        "ses_tree_g2_child_0123456789abc",
        "tree-grand-tie-key",
        env,
        "alice_os",
        "grand tie",
        "[]",
        110,
    );
    seed_delegation_fixture(
        &fixture.db,
        root_leaf,
        1,
        parent,
        "creq_tree_leaf_0123456789ab",
        "ses_tree_leaf_child_0123456789",
        "tree-leaf-key",
        env,
        "alice_os",
        "leaf root",
        "[]",
        120,
    );
    seed_delegation_fixture(
        &fixture.db,
        root_b,
        1,
        parent,
        "creq_tree_rootb_0123456789a",
        "ses_tree_rootb_child_012345678",
        "tree-rootb-key",
        env,
        "alice_os",
        "root b",
        "[]",
        130,
    );
    seed_delegation_fixture(
        &fixture.db,
        bob_root,
        2,
        bob_parent,
        "creq_tree_bob_0123456789abc",
        "ses_tree_bob_child_0123456789",
        "tree-bob-key",
        bob_env,
        "bob_os",
        "bob root",
        "[]",
        90,
    );
    let bob_child = "dlg_tree_bobch_0123456789ab";
    seed_delegation_fixture(
        &fixture.db,
        bob_child,
        2,
        "ses_tree_bob_child_0123456789",
        "creq_tree_bobch_0123456789a",
        "ses_tree_bobch_child_012345678",
        "tree-bob-child-key",
        bob_env,
        "bob_os",
        "bob child",
        "[]",
        91,
    );

    let r = client
        .get(server.url(&format!("/api/delegations/{root}/tree")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["root_delegation_id"], root);
    let tree = &body["tree"];
    assert_eq!(tree["delegation_id"], root);
    assert_eq!(tree["depth"], 1);
    let child_ids: Vec<&str> = tree["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|child| child["delegation_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        child_ids,
        vec![child_first, child_tie_a, child_tie_b],
        "children sort by created_at ASC, id ASC"
    );
    let children = tree["children"].as_array().unwrap();
    assert_eq!(children[0]["depth"], 2);
    assert_eq!(
        children[0]["children"].as_array().unwrap().len(),
        1,
        "depth 3 grandchild present"
    );
    assert_eq!(children[0]["children"][0]["delegation_id"], grand_first);
    assert_eq!(children[0]["children"][0]["depth"], 3);
    assert_eq!(children[0]["children"][0]["children"], json!([]));
    assert_eq!(children[1]["children"][0]["delegation_id"], grand_tie);
    assert_eq!(children[1]["children"][0]["children"], json!([]));
    assert_eq!(children[2]["children"], json!([]));

    // Querying any node returns the complete tree of its root.
    for node_id in [child_tie_a, grand_first] {
        let r = client
            .get(server.url(&format!("/api/delegations/{node_id}/tree")))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let node_body: Value = r.json().await.unwrap();
        assert_eq!(node_body["root_delegation_id"], root);
        assert_eq!(node_body["tree"], *tree);
    }
    // Another root / leaf root.
    let r = client
        .get(server.url(&format!("/api/delegations/{root_leaf}/tree")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let leaf_body: Value = r.json().await.unwrap();
    assert_eq!(leaf_body["root_delegation_id"], root_leaf);
    assert_eq!(leaf_body["tree"]["children"], json!([]));
    let r = client
        .get(server.url(&format!("/api/delegations/{root_b}/tree")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let root_b_body: Value = r.json().await.unwrap();
    assert_eq!(root_b_body["root_delegation_id"], root_b);
    assert_eq!(root_b_body["tree"]["children"], json!([]));

    // Invalid / foreign / unknown tree queries.
    let r = client
        .get(server.url("/api/delegations/not-valid-id/tree"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"error": "invalid_delegation"})
    );
    for foreign in [bob_root, bob_child, "dlg_tree_unknown_0123456789"] {
        let r = client
            .get(server.url(&format!("/api/delegations/{foreign}/tree")))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
        assert_eq!(
            r.json::<Value>().await.unwrap(),
            json!({"error": "not_found"})
        );
    }
}

#[tokio::test]
async fn delegation_read_projection_hides_references_without_files_scope_and_is_read_only() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let env = "env_110_refs_0123456789abc";
    let parent = "ses_110_refs_parent_0123456789";
    seed_account_and_env(&fixture.db, 1, "alice", env, "alice_os");
    seed_parent_session(&fixture.db, parent, 1, env, "opencode-work", "/workspace");
    let reference = ChatReference {
        kind: ReferenceKind::File,
        path: "README.md".into(),
        digest: "a".repeat(64),
        binding: FileSessionBinding {
            account: fixture.username.clone(),
            session_id: parent.into(),
            environment_id: env.into(),
            instance_id: "opencode-work".into(),
            system_account: "alice_os".into(),
            connection_generation: 1,
            root: "/workspace".into(),
        },
        diff_scope: None,
        baseline: None,
    };
    let (_, references_json) = canonical_delegation_references(&[reference]).unwrap();
    let root = "dlg_refs_root_0123456789abc";
    seed_delegation_fixture(
        &fixture.db,
        root,
        1,
        parent,
        "creq_refs_root_0123456789ab",
        "ses_refs_root_child_0123456789",
        "refs-root-key",
        env,
        "alice_os",
        "references projection task",
        &references_json,
        100,
    );

    let (_, bearer_no_files) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "refs-no-files",
        json!(["delegation", "read_targets"]),
    )
    .await;
    let (_, bearer_with_files) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "refs-with-files",
        json!(["delegation", "read_targets", "files"]),
    )
    .await;

    let before = delegation_db_snapshot(&fixture.db);
    let session_url = format!("/api/sessions/{parent}/delegations");
    let tree_url = format!("/api/delegations/{root}/tree");
    for (client_kind, headers) in [
        ("browser", vec![("Cookie", cookie.clone())]),
        (
            "bearer-no-files",
            vec![("Authorization", format!("Bearer {bearer_no_files}"))],
        ),
        (
            "bearer-with-files",
            vec![("Authorization", format!("Bearer {bearer_with_files}"))],
        ),
    ] {
        let expect_refs = client_kind != "bearer-no-files";
        for url in [&session_url, &tree_url] {
            let mut req = client.get(server.url(url));
            for (name, value) in &headers {
                req = req.header(*name, value);
            }
            let response = req.send().await.unwrap();
            assert_eq!(response.status(), 200, "{client_kind} {url}");
            let raw = response.text().await.unwrap();
            assert!(
                !raw.contains(&bearer_no_files) && !raw.contains(&bearer_with_files),
                "projection leaked bearer secret for {url}"
            );
            if !expect_refs {
                assert!(
                    !raw.contains("\"references\""),
                    "{client_kind} must omit references for {url}: {raw}"
                );
            }
            let body: Value = serde_json::from_str(&raw).unwrap();
            let node = if url == &session_url {
                &body["roots"][0]
            } else {
                &body["tree"]
            };
            assert_eq!(node["delegation_id"], root);
            if expect_refs {
                assert_eq!(node["references"].as_array().unwrap().len(), 1);
            } else {
                assert!(node.get("references").is_none());
            }
        }
    }
    // Existing detail GET keeps the same conditional references behavior.
    let r = client
        .get(server.url(&format!("/api/delegations/{root}")))
        .bearer_auth(&bearer_no_files)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert!(body.get("references").is_none());
    let r = client
        .get(server.url(&format!("/api/delegations/{root}")))
        .bearer_auth(&bearer_with_files)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["references"].as_array().unwrap().len(), 1);

    let after = delegation_db_snapshot(&fixture.db);
    assert_eq!(before, after, "read endpoints must not mutate DB/events");
}

// =========================================================================
// #112 v0.4 controller epoch contract tests
// (Deterministic hook-based race & failure-path unit proofs live in:
//  #7a delegation_db::tests::db_takeover_before_commit_all_control_writes_and_create_delegation,
//  #7b db::control_sync_tests::{hook_timeout_does_not_leak_worker,
//      hook_guard_drop_cancels_and_reclaims_worker_on_panic},
//  #8  server::daemon_connection_tests::takeover_before_commit_handlers_send_stop_reply_and_nested_delegate_zero_side_effects,
//  #9  server::daemon_connection_tests::takeover_after_commit_allows_existing_operation_settlement_and_fences_followup.)
// =========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct DelegationEightFieldSnapshot {
    controller_kind: String,
    controller_id: String,
    controller_epoch: i64,
    state: String,
    updated_at: i64,
    last_event_seq: i64,
    last_daemon_seq: i64,
    event_count: i64,
    full_db: String,
}

fn capture_delegation_snapshot(db: &Path, delegation_id: &str) -> DelegationEightFieldSnapshot {
    let conn = Connection::open(db).unwrap();
    let (
        controller_kind,
        controller_id,
        controller_epoch,
        state,
        updated_at,
        last_event_seq,
        last_daemon_seq,
    ): (String, String, i64, String, i64, i64, i64) = conn
        .query_row(
            "SELECT controller_kind, controller_id, controller_epoch, state, updated_at, last_event_seq, last_daemon_seq
             FROM delegations WHERE id = ?1",
            params![delegation_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .unwrap();
    let event_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
            params![delegation_id],
            |r| r.get(0),
        )
        .unwrap();
    DelegationEightFieldSnapshot {
        controller_kind,
        controller_id,
        controller_epoch,
        state,
        updated_at,
        last_event_seq,
        last_daemon_seq,
        event_count,
        full_db: delegation_db_snapshot(db),
    }
}

fn assert_delegation_snapshot_unchanged(
    before: &DelegationEightFieldSnapshot,
    db: &Path,
    delegation_id: &str,
) {
    let after = capture_delegation_snapshot(db, delegation_id);
    assert_eq!(
        before, &after,
        "rejected controller write changed persistent delegation state"
    );
}

fn assert_no_cors_headers(resp: &reqwest::Response) {
    for (name, _) in resp.headers() {
        assert!(
            !name
                .as_str()
                .to_ascii_lowercase()
                .starts_with("access-control-allow-"),
            "unexpected CORS header {name} on response"
        );
    }
}

struct InteractiveDaemonCounters {
    probe_count: Arc<AtomicUsize>,
    submit_count: Arc<AtomicUsize>,
    chat_submit_count: Arc<AtomicUsize>,
    stop_count: Arc<AtomicUsize>,
    interaction_count: Arc<AtomicUsize>,
    hold_chat_ack: Arc<tokio::sync::Notify>,
    hold_next_chat: Arc<std::sync::atomic::AtomicBool>,
    chat_received: Arc<tokio::sync::Notify>,
}

struct InteractiveDaemonHandle {
    counters: InteractiveDaemonCounters,
    call_tx: tokio::sync::mpsc::UnboundedSender<Value>,
    result_rx: tokio::sync::mpsc::UnboundedReceiver<DelegationResult>,
    task: tokio::task::JoinHandle<()>,
}

fn spawn_interactive_daemon(
    ws: DaemonWs,
    env_id: &str,
    system_account: &str,
    instance_id: &str,
    canonical_directory: &str,
) -> InteractiveDaemonHandle {
    let probe_count = Arc::new(AtomicUsize::new(0));
    let submit_count = Arc::new(AtomicUsize::new(0));
    let chat_submit_count = Arc::new(AtomicUsize::new(0));
    let stop_count = Arc::new(AtomicUsize::new(0));
    let interaction_count = Arc::new(AtomicUsize::new(0));
    let hold_chat_ack = Arc::new(tokio::sync::Notify::new());
    let hold_next_chat = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let chat_received = Arc::new(tokio::sync::Notify::new());

    let p_cnt = Arc::clone(&probe_count);
    let s_cnt = Arc::clone(&submit_count);
    let c_cnt = Arc::clone(&chat_submit_count);
    let st_cnt = Arc::clone(&stop_count);
    let i_cnt = Arc::clone(&interaction_count);
    let hold_ack = Arc::clone(&hold_chat_ack);
    let hold_flag = Arc::clone(&hold_next_chat);
    let chat_rx_notify = Arc::clone(&chat_received);

    let (call_tx, mut call_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let (result_tx, result_rx) = tokio::sync::mpsc::unbounded_channel::<DelegationResult>();

    let env_id = env_id.to_owned();
    let system_account = system_account.to_owned();
    let instance_id = instance_id.to_owned();
    let canonical_directory = canonical_directory.to_owned();

    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let out_tx_calls = out_tx.clone();

    let task = tokio::spawn(async move {
        let writer = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if sink.send(WsMessage::Text(text.into())).await.is_err() {
                    break;
                }
            }
        });
        let call_forwarder = tokio::spawn(async move {
            while let Some(val) = call_rx.recv().await {
                let _ = out_tx_calls.send(val.to_string());
            }
        });
        while let Some(Ok(msg)) = stream.next().await {
            let Ok(text) = msg.into_text() else {
                continue;
            };
            if text.trim() == "ping" {
                let _ = out_tx.send(json!({"type": "pong"}).to_string());
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            match val.get("type").and_then(|v| v.as_str()) {
                Some("target_request") => {
                    p_cnt.fetch_add(1, Ordering::SeqCst);
                    let req: TargetRequest = serde_json::from_value(val).unwrap();
                    let resp = if req.action == TARGET_ACTION_LIST_INSTANCES {
                        TargetResponse {
                            bot_memory_proof: None,
                            supports_bot_prompt: false,
                            message_type: TARGET_RESPONSE_TYPE.into(),
                            request_id: req.request_id,
                            environment_id: env_id.clone(),
                            action: req.action,
                            ok: true,
                            instances: vec![TargetInstanceView {
                                supports_bot_prompt: false,
                                id: instance_id.clone(),
                                tool: "opencode".into(),
                                tool_label: "OpenCode".into(),
                                system_account: system_account.clone(),
                                status: "available".into(),
                                supports_delegation: true,
                            }],
                            instance_id: None,
                            directory: None,
                            canonical_directory: None,
                            models: Vec::new(),
                            interactions: vec!["permission".into(), "question".into()],
                            supports_interrupt: true,
                            supports_delegation: true,
                            capabilities: None,
                            error: None,
                        }
                    } else {
                        TargetResponse {
                            bot_memory_proof: None,
                            supports_bot_prompt: false,
                            message_type: TARGET_RESPONSE_TYPE.into(),
                            request_id: req.request_id,
                            environment_id: env_id.clone(),
                            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
                            ok: true,
                            instances: Vec::new(),
                            instance_id: req.instance_id,
                            directory: req.directory,
                            canonical_directory: Some(canonical_directory.clone()),
                            models: vec![clowder_protocol::TargetModelView {
                                provider_id: "anthropic".into(),
                                id: "claude-sonnet".into(),
                                name: "Claude Sonnet".into(),
                                variants: Vec::new(),
                                tools: true,
                            }],
                            interactions: vec!["permission".into(), "question".into()],
                            supports_interrupt: true,
                            supports_delegation: true,
                            capabilities: Some(default_test_capability_projection(
                                &instance_id,
                                last_connected_generation(&env_id),
                                true,
                            )),
                            error: None,
                        }
                    };
                    let _ = out_tx.send(serde_json::to_string(&resp).unwrap());
                }
                Some(DELEGATION_SUBMIT_TYPE) => {
                    s_cnt.fetch_add(1, Ordering::SeqCst);
                    let submit: DelegationSubmit = serde_json::from_value(val).unwrap();
                    let ack = DelegationSubmitAck {
                        message_type: DELEGATION_SUBMIT_ACK_TYPE.into(),
                        delegation_id: submit.delegation_id,
                        child_request_id: submit.child_request_id,
                        child_session_id: submit.child_session_id,
                        environment_id: env_id.clone(),
                        connection_generation: submit.connection_generation,
                        ok: true,
                        error: None,
                        interactions: vec!["permission".into(), "question".into()],
                        supports_interrupt: true,
                        supports_delegation: true,
                    };
                    let _ = out_tx.send(serde_json::to_string(&ack).unwrap());
                }
                Some(DELEGATION_RESULT_TYPE) => {
                    if let Ok(res) = serde_json::from_value::<DelegationResult>(val) {
                        let _ = result_tx.send(res);
                    }
                }
                Some(CHAT_SUBMIT_TYPE) => {
                    c_cnt.fetch_add(1, Ordering::SeqCst);
                    chat_rx_notify.notify_waiters();
                    let request_id = val["request_id"].as_str().unwrap().to_owned();
                    let session_id = val["session_id"].as_str().unwrap().to_owned();
                    let out_tx_chat = out_tx.clone();
                    let env_chat = env_id.clone();
                    let should_hold = hold_flag.swap(false, Ordering::SeqCst);
                    let hold_ack_task = Arc::clone(&hold_ack);
                    tokio::spawn(async move {
                        if should_hold {
                            hold_ack_task.notified().await;
                        }
                        let ack = ChatAck {
                            message_type: CHAT_ACK_TYPE.into(),
                            request_id,
                            environment_id: env_chat,
                            session_id,
                            ok: true,
                            error: None,
                            interactions: vec!["permission".into(), "question".into()],
                            supports_interrupt: true,
                            capabilities: None,
                        };
                        let _ = out_tx_chat.send(serde_json::to_string(&ack).unwrap());
                    });
                }
                Some(CHAT_STOP_TYPE) => {
                    st_cnt.fetch_add(1, Ordering::SeqCst);
                    let ack = clowder_protocol::ChatStopAck {
                        message_type: clowder_protocol::CHAT_STOP_ACK_TYPE.into(),
                        request_id: val["request_id"].as_str().unwrap().to_owned(),
                        session_id: val["session_id"].as_str().unwrap().to_owned(),
                        environment_id: env_id.clone(),
                        connection_generation: val["connection_generation"].as_u64().unwrap(),
                        expected_system_account: system_account.clone(),
                        ok: true,
                        outcome: clowder_protocol::StopOutcome::Accepted,
                    };
                    let _ = out_tx.send(serde_json::to_string(&ack).unwrap());
                }
                Some(clowder_protocol::CHAT_INTERACTION_REPLY_TYPE) => {
                    i_cnt.fetch_add(1, Ordering::SeqCst);
                    let reply: clowder_protocol::ChatInteractionReply =
                        serde_json::from_value(val).unwrap();
                    let ack = clowder_protocol::ChatInteractionAck {
                        message_type: clowder_protocol::CHAT_INTERACTION_ACK_TYPE.into(),
                        interaction_id: reply.interaction_id,
                        request_id: reply.request_id,
                        session_id: reply.session_id,
                        environment_id: env_id.clone(),
                        expected_system_account: system_account.clone(),
                        kind: reply.kind,
                        decision: reply.decision,
                        ok: true,
                        outcome: clowder_protocol::InteractionOutcome::Applied,
                    };
                    let _ = out_tx.send(serde_json::to_string(&ack).unwrap());
                }
                _ => {}
            }
        }
        writer.abort();
        call_forwarder.abort();
    });

    InteractiveDaemonHandle {
        counters: InteractiveDaemonCounters {
            probe_count,
            submit_count,
            chat_submit_count,
            stop_count,
            interaction_count,
            hold_chat_ack,
            hold_next_chat,
            chat_received,
        },
        call_tx,
        result_rx,
        task,
    }
}

async fn seeded_epoch_fixture() -> (Fixture, TestServer, reqwest::Client, String, String, String) {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let session = "ses_epoch_parent_0123456789ab";
    seed_account_and_env(&fixture.db, 1, "alice", "env_epoch", "alice_os");
    seed_parent_session(
        &fixture.db,
        session,
        1,
        "env_epoch",
        "opencode-work",
        "/workspace",
    );
    seed_delegation_fixture(
        &fixture.db,
        "dlg_epoch_root_0123456789abc",
        1,
        session,
        "creq_epoch_0123456789abc",
        "ses_epoch_child_0123456789",
        "epoch-request-key",
        "env_epoch",
        "alice_os",
        "epoch task",
        "[]",
        100,
    );
    apply_delegation_update(
        &fixture.db,
        "dlg_epoch_root_0123456789abc",
        &format!(
            "controller_kind = 'parent_session', controller_id = '{session}', controller_epoch = 1"
        ),
    );
    (
        fixture,
        server,
        client,
        cookie,
        csrf,
        "dlg_epoch_root_0123456789abc".into(),
    )
}

#[tokio::test]
async fn epoch_cas_takeover_requires_expected_epoch_and_rejects_stale() {
    let (fixture, server, client, cookie, csrf, id) = seeded_epoch_fixture().await;
    let before = capture_delegation_snapshot(&fixture.db, &id);

    // Invalid delegation id -> 400 invalid_delegation.
    let bad_id = client
        .post(server.url("/api/delegations/bad!id/takeover"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id.status(), 400);
    assert_eq!(
        bad_id.json::<Value>().await.unwrap()["error"],
        "invalid_delegation"
    );
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // Query parameters forbidden -> 400 invalid_query.
    for query in ["?expected_controller_epoch=1", "?extra=1"] {
        let resp = client
            .post(server.url(&format!("/api/delegations/{id}/takeover{query}")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"expected_controller_epoch": 1}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "invalid_query"
        );
        assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);
    }

    // Body > 4 KiB -> 413 frame_too_large.
    let oversized = format!(
        "{{\"expected_controller_epoch\":1,\"pad\":\"{}\"}}",
        "a".repeat(4100)
    );
    let too_big = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Content-Type", "application/json")
        .body(oversized)
        .send()
        .await
        .unwrap();
    assert_eq!(too_big.status(), 413);
    assert_eq!(
        too_big.json::<Value>().await.unwrap()["error"],
        "frame_too_large"
    );
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // Empty / malformed / duplicate / unknown / non-positive-int bodies -> 400 invalid_request.
    let bad_bodies = [
        "",
        "{",
        "{}",
        r#"{"expected_controller_epoch":1,"expected_controller_epoch":1}"#,
        r#"{"expected_controller_epoch":1,"reason":"manual"}"#,
        r#"{"expected_controller_epoch":1,"controller_id":"account:1"}"#,
        r#"{"expected_controller_epoch":1,"controller_kind":"http_browser"}"#,
        r#"{"expected_controller_epoch":0}"#,
        r#"{"expected_controller_epoch":-1}"#,
        r#"{"expected_controller_epoch":"1"}"#,
        r#"{"expected_controller_epoch":1.5}"#,
        r#"{"expected_controller_epoch":null}"#,
    ];
    for raw in bad_bodies {
        let resp = client
            .post(server.url(&format!("/api/delegations/{id}/takeover")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .header("Content-Type", "application/json")
            .body(raw)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "body={raw}");
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "invalid_request",
            "body={raw}"
        );
        assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);
    }

    // Multi-principal chain: parent_session(1) -> Browser(2) -> Token A(3) -> Token B(4) -> Browser(5) -> Browser(6).
    let (tok_a_id, tok_a_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "tok-a",
        json!(["delegation"]),
    )
    .await;
    let (tok_b_id, tok_b_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "tok-b",
        json!(["delegation"]),
    )
    .await;

    let first = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let body1: Value = first.json().await.unwrap();
    assert_eq!(body1["controller_kind"], "http_browser");
    assert_eq!(body1["controller_id"], "account:1");
    assert_eq!(body1["controller_epoch"], 2);
    assert_eq!(body1["previous_controller_kind"], "parent_session");
    assert_eq!(body1["previous_epoch"], 1);
    assert_eq!(body1["changed"], true);

    // Replaying stale epoch=1 -> 409 stale_controller_epoch + snapshot unchanged.
    let before_stale = capture_delegation_snapshot(&fixture.db, &id);
    let stale = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.json::<Value>().await.unwrap()["error"],
        "stale_controller_epoch"
    );
    assert_delegation_snapshot_unchanged(&before_stale, &fixture.db, &id);

    // Browser(2) -> Token A(3)
    let to_a = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .bearer_auth(&tok_a_secret)
        .json(&json!({"expected_controller_epoch": 2}))
        .send()
        .await
        .unwrap();
    assert_eq!(to_a.status(), 200);
    let raw_a = to_a.text().await.unwrap();
    assert!(!raw_a.contains(&tok_a_secret));
    let body_a: Value = serde_json::from_str(&raw_a).unwrap();
    assert_eq!(body_a["controller_kind"], "http_token");
    assert_eq!(body_a["controller_id"], format!("token:{tok_a_id}"));
    assert_eq!(body_a["controller_epoch"], 3);
    assert_eq!(body_a["previous_epoch"], 2);

    // Token A(3) -> Token B(4)
    let to_b = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .bearer_auth(&tok_b_secret)
        .json(&json!({"expected_controller_epoch": 3}))
        .send()
        .await
        .unwrap();
    assert_eq!(to_b.status(), 200);
    let body_b: Value = to_b.json().await.unwrap();
    assert_eq!(body_b["controller_kind"], "http_token");
    assert_eq!(body_b["controller_id"], format!("token:{tok_b_id}"));
    assert_eq!(body_b["controller_epoch"], 4);

    // Token B(4) -> Browser(5) -> Browser(6) (same principal takeover increments epoch)
    for (expected, next) in [(4, 5), (5, 6)] {
        let resp = client
            .post(server.url(&format!("/api/delegations/{id}/takeover")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"expected_controller_epoch": expected}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["controller_kind"], "http_browser");
        assert_eq!(body["controller_epoch"], next);
        assert_eq!(body["changed"], true);
    }

    // i64::MAX overflow -> 500 internal_error, no wraparound, snapshot unchanged.
    apply_delegation_update(
        &fixture.db,
        &id,
        &format!("controller_epoch = {}", i64::MAX),
    );
    let before_max = capture_delegation_snapshot(&fixture.db, &id);
    let overflow = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": i64::MAX}))
        .send()
        .await
        .unwrap();
    assert_eq!(overflow.status(), 500);
    assert_eq!(
        overflow.json::<Value>().await.unwrap()["error"],
        "internal_error"
    );
    assert_delegation_snapshot_unchanged(&before_max, &fixture.db, &id);
}

#[tokio::test]
async fn takeover_controller_changed_event_once_and_monotonic_epoch() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    seed_account_and_env(&fixture.db, 1, "alice", "env_ev2", "alice_os");
    let parent_ses = "ses_ev2_parent_0123456789abcd";
    let child_ses = "ses_ev2_child_0123456789abcde";
    let child_req = "creq_ev2_child_0123456789abcd";
    let id = "dlg_ev2_root_0123456789abcdef";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        "env_ev2",
        "opencode-work",
        "/workspace",
    );

    // Seed a submitting delegation (child_session_id = NULL) so we can also test
    // all 3 Daemon exemption entries after takeover.
    let store = Store::open_initialized(&fixture.db).unwrap();
    let fp = "1".repeat(64);
    assert!(matches!(
        store
            .create_delegation(
                NewDelegation {
                    id,
                    account_id: 1,
                    parent_session_id: parent_ses,
                    caller_kind: DelegationPrincipalKind::HttpBrowser,
                    caller_id: "account:1",
                    parent_environment_id: None,
                    request_key: "rk-ev2",
                    fingerprint: &fp,
                    target_environment_id: "env_ev2",
                    target_instance_id: "opencode-work",
                    target_system_account: "alice_os",
                    target_directory: "/workspace",
                    target_canonical_directory: "/workspace",
                    target_provider_id: "anthropic",
                    target_model_id: "claude-sonnet",
                    target_variant: "",
                    task_text: "ev2 task",
                    references_json: "[]",
                    child_request_id: child_req,
                    reserved_child_session_id: child_ses,
                    target_connection_generation: 1,
                },
                None,
                100,
            )
            .unwrap(),
        StartDelegationResult::Created(_)
    ));

    let before_snap = capture_delegation_snapshot(&fixture.db, id);
    let (tok_id, tok_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "tok-ev2",
        json!(["delegation", "read_targets"]),
    )
    .await;

    // 1 -> 2 Browser takeover while submitting.
    let r1 = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), 200);
    let b1: Value = r1.json().await.unwrap();
    assert_eq!(b1["controller_epoch"], 2);
    assert_eq!(b1["event_seq"], before_snap.last_event_seq + 1);

    // Verify exact 5-field payload, daemon_seq IS NULL, event_id IS NULL, last_daemon_seq unchanged.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let (daemon_seq, event_id, payload_str): (Option<i64>, Option<String>, String) = conn
            .query_row(
                "SELECT daemon_seq, event_id, payload_json FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'controller_changed' ORDER BY seq DESC LIMIT 1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(daemon_seq, None);
        assert_eq!(event_id, None);
        let parsed: Value = serde_json::from_str(&payload_str).unwrap();
        let obj = parsed.as_object().unwrap();
        assert_eq!(
            obj.len(),
            5,
            "controller_changed payload must have exactly 5 fields"
        );
        assert_eq!(obj["kind"], "controller_changed");
        assert_eq!(obj["controller_kind"], "http_browser");
        assert_eq!(obj["controller_id"], "account:1");
        assert_eq!(obj["controller_epoch"], 2);
        assert_eq!(obj["previous_epoch"], 1);
        let after1 = capture_delegation_snapshot(&fixture.db, id);
        assert_eq!(after1.last_event_seq, before_snap.last_event_seq + 1);
        assert_eq!(after1.last_daemon_seq, before_snap.last_daemon_seq);
    }

    // 2 -> 3 Token takeover; verify #100 detail and #110 tree/list endpoints immediately reflect epoch=3 & no secret leak.
    let r2 = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .bearer_auth(&tok_secret)
        .json(&json!({"expected_controller_epoch": 2}))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), 200);

    let detail: Value = client
        .get(server.url(&format!("/api/delegations/{id}")))
        .bearer_auth(&tok_secret)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["controller_epoch"], 3);
    assert_eq!(detail["controller_kind"], "http_token");
    assert_eq!(detail["controller_id"], format!("token:{tok_id}"));
    assert!(!detail.to_string().contains(&tok_secret));

    let tree: Value = client
        .get(server.url(&format!("/api/delegations/{id}/tree")))
        .bearer_auth(&tok_secret)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tree["tree"]["controller_epoch"], 3);
    assert_eq!(tree["tree"]["controller_id"], format!("token:{tok_id}"));

    let list: Value = client
        .get(server.url(&format!("/api/sessions/{parent_ses}/delegations")))
        .bearer_auth(&tok_secret)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["roots"][0]["controller_epoch"], 3);

    // 3 Daemon exemption entries after takeover:
    // (1) confirm_delegation_child_session
    let confirmed = store
        .confirm_delegation_child_session(id, child_req, child_ses, 1, 120)
        .unwrap();
    assert_eq!(confirmed.child_session_id.as_deref(), Some(child_ses));
    assert_eq!(confirmed.controller_epoch, 3);

    // (2) append_daemon_delegation_event (terminal)
    let terminal_frame = DelegationEventFrame {
        message_type: DELEGATION_EVENT_TYPE.into(),
        delegation_id: id.into(),
        child_request_id: child_req.into(),
        child_session_id: child_ses.into(),
        environment_id: "env_ev2".into(),
        connection_generation: 1,
        event_id: format!("{child_req}:1"),
        daemon_seq: 1,
        event: DelegationEventData::Terminal {
            state: DelegationTerminalState::Succeeded,
            error_code: None,
            summary: Some(DelegationResultSummary {
                text: "Done after takeover".into(),
                truncated: false,
                error_code: None,
            }),
        },
    };
    assert!(matches!(
        store
            .append_daemon_delegation_event(&terminal_frame, 125)
            .unwrap(),
        AppendDelegationEventResult::Inserted { .. }
    ));

    // (3) project_delegation_result_to_parent (single <delegation_id>:result, idempotent on replay)
    let (_, proj1_event) = store
        .project_delegation_result_to_parent(id, 130)
        .unwrap()
        .unwrap();
    assert!(proj1_event.is_some());
    let (_, proj2_event) = store
        .project_delegation_result_to_parent(id, 131)
        .unwrap()
        .unwrap();
    assert!(proj2_event.is_none());
    let conn = Connection::open(&fixture.db).unwrap();
    let result_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1 AND event_id = ?2",
            params![parent_ses, format!("{id}:result")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(result_count, 1);
    let final_snap = capture_delegation_snapshot(&fixture.db, id);
    assert_eq!(final_snap.controller_epoch, 3);
    assert_eq!(final_snap.last_daemon_seq, 1);
}

#[tokio::test]
async fn stale_controller_interaction_reply_rejected_before_arbitration() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-r3", "alice_os").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = spawn_interactive_daemon(ws, &env_id, "alice_os", "opencode-work", "/workspace");

    let parent_ses = "ses_r3_parent_0123456789abcde";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );

    // Create real delegation via HTTP so target capabilities (permission + question) are populated.
    let created = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "idem-r3-create")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "wait for interaction",
            "references": [],
            "wait_timeout_secs": 1
        }))
        .send()
        .await
        .unwrap();
    assert!(matches!(created.status().as_u16(), 200..=202));
    let dlg: Value = created.json().await.unwrap();
    let id = dlg["delegation_id"].as_str().unwrap().to_owned();
    let child_ses = dlg["child_session_id"].as_str().unwrap().to_owned();
    let child_req = dlg["child_request_id"].as_str().unwrap().to_owned();

    // Seed accepted chat_request + pending permission & question interactions on child_ses.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_requests (
                request_id, session_id, account_id, environment_id, instance_id,
                directory, canonical_directory, provider_id, model_id, variant,
                text, references_json, state, attempt_id, created_at, updated_at
             ) VALUES (
                ?1, ?2, 1, ?3, 'opencode-work', '/workspace', '/workspace',
                'anthropic', 'claude-sonnet', '', 'hello', '[]', 'accepted',
                'att_r3_0123456789abcdef', 100, 100
             )",
            params![&child_req, &child_ses, &env_id],
        )
        .unwrap();
        let perm_spec = json!({
            "kind":"permission",
            "permission_id":"per_r3_1",
            "action":"write",
            "resources":[{"raw":"a.txt","resolved":"/workspace/a.txt","outside_workspace":false}],
            "message":"Allow write?",
            "source_tool":"call_1",
            "working_directory":"/workspace",
            "options":["once","reject"]
        })
        .to_string();
        let q_spec = json!({
            "kind":"question",
            "form_id":"q_r3_1",
            "title":"Pick",
            "description":"Choose one",
            "cancellable":true,
            "unsupported":false,
            "fields":[{
                "key":"opt",
                "title":"Option",
                "kind":"string",
                "required":true,
                "custom":false,
                "options":[{"value":"yes","label":"Yes"}]
            }]
        })
        .to_string();
        conn.execute(
            "INSERT INTO chat_interactions (
                session_id, interaction_id, request_id, environment_id,
                connection_generation, kind, item_id, state, spec_json, created_at, updated_at
             ) VALUES
                (?1, 'permission:per_r3_1', ?2, ?3, ?4, 'permission', 'per_r3_1', 'pending', ?5, 100, 100),
                (?1, 'question:q_r3_1', ?2, ?3, ?4, 'question', 'q_r3_1', 'pending', ?6, 100, 100)",
            params![&child_ses, &child_req, &env_id, ready.connection_generation.unwrap() as i64, perm_spec, q_spec],
        )
        .unwrap();
    }

    let (_, tok_a_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "tok-r3-a",
        json!(["delegation", "control_interactions"]),
    )
    .await;

    // (a) Before any takeover (controller = parent_session, epoch 1): Browser & Token rejected 409,
    // interactions remain pending, 0 interaction_claimed events, 0 Daemon frames.
    let before = capture_delegation_snapshot(&fixture.db, &id);
    for hdr in [None, Some("1")] {
        let mut req = client
            .post(server.url(&format!(
                "/api/sessions/{child_ses}/interactions/permission:per_r3_1/reply"
            )))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"decision": "once"}));
        if let Some(v) = hdr {
            req = req.header("X-Controller-Epoch", v);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status(), 409);
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "stale_controller_epoch"
        );
    }
    let untaken_tok = client
        .post(server.url(&format!(
            "/api/sessions/{child_ses}/interactions/question:q_r3_1/reply"
        )))
        .bearer_auth(&tok_a_secret)
        .header("X-Controller-Epoch", "1")
        .json(&json!({"decision": "cancel"}))
        .send()
        .await
        .unwrap();
    assert_eq!(untaken_tok.status(), 409);
    assert_eq!(
        untaken_tok.json::<Value>().await.unwrap()["error"],
        "stale_controller_epoch"
    );
    assert_eq!(daemon.counters.interaction_count.load(Ordering::SeqCst), 0);
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_interactions WHERE session_id = ?1 AND state = 'pending'",
                params![&child_ses],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            pending, 2,
            "rejected replies must leave both interactions pending"
        );
        let claimed_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1 AND kind = 'interaction_claimed'",
                params![&child_ses],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(claimed_events, 0);
    }

    // BLOCKER-1 regression: malformed JSON body WITHOUT X-Controller-Epoch -> 400 invalid_request (NOT 409).
    let malformed = client
        .post(server.url(&format!(
            "/api/sessions/{child_ses}/interactions/permission:per_r3_1/reply"
        )))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Content-Type", "application/json")
        .body("{not-json")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    assert_eq!(
        malformed.json::<Value>().await.unwrap()["error"],
        "invalid_request"
    );

    // (b) Token A takes over (1 -> 2), Browser takes over (2 -> 3).
    assert_eq!(
        client
            .post(server.url(&format!("/api/delegations/{id}/takeover")))
            .bearer_auth(&tok_a_secret)
            .json(&json!({"expected_controller_epoch": 1}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .post(server.url(&format!("/api/delegations/{id}/takeover")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"expected_controller_epoch": 2}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Token A with stale epoch 2 rejected 409; pending untouched; 0 frames.
    let before_stale = capture_delegation_snapshot(&fixture.db, &id);
    for (iid, payload) in [
        ("permission:per_r3_1", json!({"decision": "once"})),
        ("question:q_r3_1", json!({"decision": "cancel"})),
    ] {
        let resp = client
            .post(server.url(&format!(
                "/api/sessions/{child_ses}/interactions/{iid}/reply"
            )))
            .bearer_auth(&tok_a_secret)
            .header("X-Controller-Epoch", "2")
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "stale_controller_epoch"
        );
    }
    assert_eq!(daemon.counters.interaction_count.load(Ordering::SeqCst), 0);
    assert_delegation_snapshot_unchanged(&before_stale, &fixture.db, &id);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_interactions WHERE session_id = ?1 AND state = 'pending'",
                params![&child_ses],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            pending, 2,
            "stale controller replies must not claim interactions"
        );
        let claimed_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1 AND kind = 'interaction_claimed'",
                params![&child_ses],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(claimed_events, 0);
    }

    // (c) Current controller Browser with epoch 3 succeeds 202 for both permission & question.
    let perm_ok = client
        .post(server.url(&format!(
            "/api/sessions/{child_ses}/interactions/permission:per_r3_1/reply"
        )))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "3")
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(perm_ok.status(), 202);
    assert_eq!(perm_ok.json::<Value>().await.unwrap()["state"], "claimed");

    let q_ok = client
        .post(server.url(&format!(
            "/api/sessions/{child_ses}/interactions/question:q_r3_1/reply"
        )))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "3")
        .json(&json!({"decision": "cancel"}))
        .send()
        .await
        .unwrap();
    assert_eq!(q_ok.status(), 202);
    assert_eq!(q_ok.json::<Value>().await.unwrap()["state"], "claimed");

    // (d) Even after permission is already claimed/applied, old controller Token A (epoch 2)
    // still gets 409 stale_controller_epoch (strictly before interaction.state != pending!).
    let post_claim_stale = client
        .post(server.url(&format!(
            "/api/sessions/{child_ses}/interactions/permission:per_r3_1/reply"
        )))
        .bearer_auth(&tok_a_secret)
        .header("X-Controller-Epoch", "2")
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(post_claim_stale.status(), 409);
    assert_eq!(
        post_claim_stale.json::<Value>().await.unwrap()["error"],
        "stale_controller_epoch"
    );

    daemon.task.abort();
}

// Keep the interactive Daemon answering pings even when the test thread stalls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_delegation_chat_and_reply_remain_epoch_free() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-p4", "alice_os").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = spawn_interactive_daemon(ws, &env_id, "alice_os", "opencode-work", "/workspace");

    let plain_ses = "ses_plain_epoch_0123456789ab";
    seed_parent_session(
        &fixture.db,
        plain_ses,
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );

    // Plain non-delegation chat: send, stop, reply, depth-1 delegate ALL succeed WITHOUT X-Controller-Epoch.
    let send_ok = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({
            "request_id": "req_plain_send_0123456789abc",
            "session_id": plain_ses,
            "connection_generation": ready.connection_generation.unwrap(),
            "text": "plain message"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(send_ok.status(), 202);

    let stop_ok = client
        .post(server.url(&format!("/api/sessions/{plain_ses}/stop")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"connection_generation": ready.connection_generation.unwrap()}))
        .send()
        .await
        .unwrap();
    assert_eq!(stop_ok.status(), 202);

    // Seed pending interaction on plain_ses and reply without header -> 202.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let spec = json!({
            "kind":"permission",
            "permission_id":"per_plain_1",
            "action":"write",
            "resources":[{"raw":"a.txt","resolved":"/workspace/a.txt","outside_workspace":false}],
            "message":"Allow?",
            "source_tool":"call_1",
            "working_directory":"/workspace",
            "options":["once","reject"]
        })
        .to_string();
        conn.execute(
            "INSERT INTO chat_interactions (
                session_id, interaction_id, request_id, environment_id,
                connection_generation, kind, item_id, state, spec_json, created_at, updated_at
             ) VALUES (?1, 'permission:per_plain_1', 'req_plain_send_0123456789abc', ?2, ?3, 'permission', 'per_plain_1', 'pending', ?4, 100, 100)",
            params![plain_ses, &env_id, ready.connection_generation.unwrap() as i64, spec],
        )
        .unwrap();
    }
    let reply_ok = client
        .post(server.url(&format!(
            "/api/sessions/{plain_ses}/interactions/permission:per_plain_1/reply"
        )))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply_ok.status(), 202);

    let dlg_ok = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "idem-plain-d1")
        .json(&json!({
            "parent_session_id": plain_ses,
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "depth-1 from plain root",
            "references": [],
            "wait_timeout_secs": 1
        }))
        .send()
        .await
        .unwrap();
    assert!(matches!(dlg_ok.status().as_u16(), 200..=202));
    let dlg_id = dlg_ok.json::<Value>().await.unwrap()["delegation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Complete X-Controller-Epoch header boundary matrix.
    let invalid_headers = [
        "",
        "  ",
        " 2",
        "2 ",
        "\t2",
        "+1",
        "-1",
        "0",
        "00",
        "01",
        "1a",
        "1.0",
        "9223372036854775808",
    ];
    for bad in invalid_headers {
        let resp = client
            .post(server.url(&format!("/api/sessions/{plain_ses}/stop")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .header("X-Controller-Epoch", bad)
            .json(&json!({"connection_generation": ready.connection_generation.unwrap()}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "header={bad:?}");
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "invalid_request",
            "header={bad:?}"
        );
    }
    // Duplicate headers (both identical "2","2" and distinct "2","3") -> 400 invalid_request.
    for (v1, v2) in [("2", "2"), ("2", "3")] {
        let mut hdrs = reqwest::header::HeaderMap::new();
        hdrs.insert("Cookie", cookie.parse().unwrap());
        hdrs.insert("Origin", server.origin().parse().unwrap());
        hdrs.insert("X-CSRF-Token", csrf.parse().unwrap());
        hdrs.append("x-controller-epoch", v1.parse().unwrap());
        hdrs.append("X-Controller-Epoch", v2.parse().unwrap());
        let resp = client
            .post(server.url(&format!("/api/sessions/{plain_ses}/stop")))
            .headers(hdrs)
            .json(&json!({"connection_generation": ready.connection_generation.unwrap()}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "invalid_request"
        );
    }
    // Non-UTF8 header bytes -> 400 invalid_request.
    {
        let mut hdrs = reqwest::header::HeaderMap::new();
        hdrs.insert("Cookie", cookie.parse().unwrap());
        hdrs.insert("Origin", server.origin().parse().unwrap());
        hdrs.insert("X-CSRF-Token", csrf.parse().unwrap());
        hdrs.insert(
            "X-Controller-Epoch",
            reqwest::header::HeaderValue::from_bytes(&[0xff]).unwrap(),
        );
        let resp = client
            .post(server.url(&format!("/api/sessions/{plain_ses}/stop")))
            .headers(hdrs)
            .json(&json!({"connection_generation": ready.connection_generation.unwrap()}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "invalid_request"
        );
    }
    // Case-insensitive valid i64::MAX on plain session passes header parser (202).
    let max_ok = client
        .post(server.url(&format!("/api/sessions/{plain_ses}/stop")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-CONTROLLER-EPOCH", i64::MAX.to_string())
        .json(&json!({"connection_generation": ready.connection_generation.unwrap()}))
        .send()
        .await
        .unwrap();
    assert_eq!(max_ok.status(), 202);

    // D2 Priority: cross-origin / bad CSRF -> 403 strictly BEFORE malformed X-Controller-Epoch (400).
    let cross_origin = client
        .post(server.url(&format!("/api/sessions/{plain_ses}/stop")))
        .header("Cookie", &cookie)
        .header("Origin", "https://evil.example")
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "not-a-number")
        .json(&json!({"connection_generation": ready.connection_generation.unwrap()}))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), 403);
    assert_eq!(
        cross_origin.json::<Value>().await.unwrap()["error"],
        "cross_origin"
    );

    let bad_csrf = client
        .post(server.url(&format!("/api/sessions/{plain_ses}/stop")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", "wrong-csrf")
        .header("X-Controller-Epoch", "not-a-number")
        .json(&json!({"connection_generation": ready.connection_generation.unwrap()}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_csrf.status(), 403);
    assert_eq!(
        bad_csrf.json::<Value>().await.unwrap()["error"],
        "invalid_csrf"
    );

    // After CSRF, malformed header is rejected 400 strictly before body/idempotency/target probe.
    let probe_before = daemon.counters.probe_count.load(Ordering::SeqCst);
    let hdr_before_body = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "+1")
        .header("Content-Type", "application/json")
        .body("{{{broken-json")
        .send()
        .await
        .unwrap();
    assert_eq!(hdr_before_body.status(), 400);
    assert_eq!(
        hdr_before_body.json::<Value>().await.unwrap()["error"],
        "invalid_request"
    );
    assert_eq!(
        daemon.counters.probe_count.load(Ordering::SeqCst),
        probe_before
    );

    // All 5 write endpoints OPTIONS negative matrix: anonymous 401, Bearer 403, Browser 405, ZERO CORS headers.
    let (_, bearer_all) =
        create_token(&server, &client, &cookie, &csrf, "opt-all", json!("all")).await;
    let endpoints = [
        "/api/sessions".to_owned(),
        format!("/api/sessions/{plain_ses}/stop"),
        format!("/api/sessions/{plain_ses}/interactions/permission:per_plain_1/reply"),
        "/api/delegations".to_owned(),
        format!("/api/delegations/{dlg_id}/takeover"),
    ];
    for ep in &endpoints {
        let anon = client
            .request(reqwest::Method::OPTIONS, server.url(ep))
            .header("Origin", "https://evil.example")
            .header("Access-Control-Request-Method", "POST")
            .header("Access-Control-Request-Headers", "X-Controller-Epoch")
            .send()
            .await
            .unwrap();
        assert_eq!(anon.status(), 401, "anon OPTIONS {ep}");
        assert_no_cors_headers(&anon);

        let br = client
            .request(reqwest::Method::OPTIONS, server.url(ep))
            .bearer_auth(&bearer_all)
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(br.status(), 403, "bearer OPTIONS {ep}");
        assert_no_cors_headers(&br);

        let browser = client
            .request(reqwest::Method::OPTIONS, server.url(ep))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .send()
            .await
            .unwrap();
        assert_eq!(browser.status(), 405, "browser OPTIONS {ep}");
        assert_no_cors_headers(&browser);
    }

    daemon.task.abort();
}

#[tokio::test]
async fn owner_isolation_and_takeover_auth_matrix() {
    let (fixture, server, client, cookie_a, csrf_a, id) = seeded_epoch_fixture().await;
    let child_a = "ses_epoch_child_0123456789";

    // Seed an interaction on child_a so we can test cross-account /reply (BLOCKER-1 Oracle check).
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_requests (
                request_id, session_id, account_id, environment_id, instance_id,
                directory, canonical_directory, provider_id, model_id, variant,
                text, references_json, state, attempt_id, created_at, updated_at
             ) VALUES (
                'req_auth_m5_0123456789abcdef', ?1, 1, 'env_epoch', 'opencode-work',
                '/workspace', '/workspace', 'anthropic', 'claude-sonnet', '',
                'hi', '[]', 'accepted', 'att_auth_m5_0123456789', 100, 100
             )",
            params![child_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chat_interactions (
                session_id, interaction_id, request_id, environment_id,
                connection_generation, kind, item_id, state, spec_json, created_at, updated_at
             ) VALUES (?1, 'permission:per_m5', 'req_auth_m5_0123456789abcdef', 'env_epoch', 1, 'permission', 'per_m5', 'pending', '{}', 100, 100)",
            params![child_a],
        )
        .unwrap();
    }

    // Create real Account B with password hash so B logs in via real /api/auth/login & /api/tokens.
    {
        let hash_b = clowder_server::auth::hash_password("bob-secret-pass-123!").unwrap();
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, username, password_hash, capabilities, created_at)
             VALUES (2, 'bob_m5', ?1, ?2, 1)",
            params![
                hash_b,
                serde_json::to_string(&full_owner_capabilities()).unwrap()
            ],
        )
        .unwrap();
    }
    let (cookie_b, csrf_b, _) = login_ok(&server, &client, "bob_m5", "bob-secret-pass-123!").await;
    let (_, bearer_b) = create_token(
        &server,
        &client,
        &cookie_b,
        &csrf_b,
        "bob-all",
        json!("all"),
    )
    .await;

    let (tok_read_id, tok_read_secret) = create_token(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        "a-read",
        json!(["read_targets"]),
    )
    .await;
    let _ = tok_read_id;
    let (_, tok_dlg_only) = create_token(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        "a-dlg-only",
        json!(["delegation"]),
    )
    .await;
    let (tok_rev_id, tok_rev_secret) = create_token(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        "a-rev",
        json!(["delegation", "control_stop", "control_interactions"]),
    )
    .await;
    let (tok_exp_id, tok_exp_secret) = create_token(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        "a-exp",
        json!(["delegation"]),
    )
    .await;
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE external_tokens SET expires_at = 1 WHERE id = ?1",
            params![&tok_exp_id],
        )
        .unwrap();
    }

    let before = capture_delegation_snapshot(&fixture.db, &id);

    // 1. Anonymous -> 401 unauthenticated.
    let anon = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(anon.status(), 401);
    assert_eq!(
        anon.json::<Value>().await.unwrap()["error"],
        "unauthenticated"
    );
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // 2. Bearer + Cookie -> 401 bearer_cookie_conflict.
    let conflict = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .bearer_auth(&tok_dlg_only)
        .header("Cookie", &cookie_a)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 401);
    assert_eq!(
        conflict.json::<Value>().await.unwrap()["error"],
        "bearer_cookie_conflict"
    );
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // 3. Cross-origin / bad CSRF -> 403.
    let xorig = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie_a)
        .header("Origin", "https://evil.example")
        .header("X-CSRF-Token", &csrf_a)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(xorig.status(), 403);
    assert_eq!(
        xorig.json::<Value>().await.unwrap()["error"],
        "cross_origin"
    );

    let bad_csrf = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_csrf.status(), 403);
    assert_eq!(
        bad_csrf.json::<Value>().await.unwrap()["error"],
        "invalid_csrf"
    );
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // 4. Bearer missing `delegation` scope -> 403 forbidden.
    let no_scope = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .bearer_auth(&tok_read_secret)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_scope.status(), 403);
    assert_eq!(
        no_scope.json::<Value>().await.unwrap()["error"],
        "forbidden"
    );
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // 5. Expired Bearer -> 401 unauthenticated.
    let exp_resp = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .bearer_auth(&tok_exp_secret)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), 401);
    let exp_text = exp_resp.text().await.unwrap();
    assert!(!exp_text.contains(&tok_exp_secret));
    assert_eq!(
        serde_json::from_str::<Value>(&exp_text).unwrap()["error"],
        "unauthenticated"
    );
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // 6. Revoked Bearer -> 401 unauthenticated on takeover AND on child session write WITHOUT X-Controller-Epoch!
    let revoke = client
        .post(server.url(&format!("/api/tokens/{tok_rev_id}/revoke")))
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .send()
        .await
        .unwrap();
    assert_eq!(revoke.status(), 204);
    for (url, body) in [
        (
            server.url(&format!("/api/delegations/{id}/takeover")),
            json!({"expected_controller_epoch": 1}),
        ),
        (
            server.url(&format!("/api/sessions/{child_a}/stop")),
            json!({"connection_generation": 1}),
        ),
        (
            server.url(&format!(
                "/api/sessions/{child_a}/interactions/permission:per_m5/reply"
            )),
            json!({"decision": "once"}),
        ),
    ] {
        let resp = client
            .post(url)
            .bearer_auth(&tok_rev_secret)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "unauthenticated"
        );
    }
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // 7. Remove owner `delegation` capability -> Cookie AND Bearer both get 403 forbidden
    // (including missing X-Controller-Epoch on /stop & /reply: BLOCKER-1 regression!).
    set_owner_capabilities(
        &fixture.db,
        1,
        &[
            "read_targets",
            "write_sessions",
            "control_stop",
            "control_interactions",
        ],
    );
    let cap_cookie_tk = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(cap_cookie_tk.status(), 403);
    assert_eq!(
        cap_cookie_tk.json::<Value>().await.unwrap()["error"],
        "forbidden"
    );

    let cap_bearer_tk = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .bearer_auth(&tok_dlg_only)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(cap_bearer_tk.status(), 403);
    assert_eq!(
        cap_bearer_tk.json::<Value>().await.unwrap()["error"],
        "forbidden"
    );

    // Missing X-Controller-Epoch on child session /stop & /reply still returns 403 forbidden when owner lacks delegation cap!
    let cap_cookie_stop = client
        .post(server.url(&format!("/api/sessions/{child_a}/stop")))
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .json(&json!({"connection_generation": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(cap_cookie_stop.status(), 403);
    assert_eq!(
        cap_cookie_stop.json::<Value>().await.unwrap()["error"],
        "forbidden"
    );

    let cap_cookie_reply = client
        .post(server.url(&format!(
            "/api/sessions/{child_a}/interactions/permission:per_m5/reply"
        )))
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .json(&json!({"decision": "once"}))
        .send()
        .await
        .unwrap();
    assert_eq!(cap_cookie_reply.status(), 403);
    assert_eq!(
        cap_cookie_reply.json::<Value>().await.unwrap()["error"],
        "forbidden"
    );
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // Restore account A capabilities.
    set_owner_capabilities(&fixture.db, 1, &full_owner_capabilities());

    // 8. Cross-account B isolation (Cookie & Bearer, WITH and WITHOUT X-Controller-Epoch -> ALWAYS 404 not_found, NEVER 409!).
    for use_bearer in [false, true] {
        for epoch_hdr in [None, Some("1")] {
            let apply_auth = |mut req: reqwest::RequestBuilder| {
                if use_bearer {
                    req = req.bearer_auth(&bearer_b);
                } else {
                    req = req
                        .header("Cookie", &cookie_b)
                        .header("Origin", server.origin())
                        .header("X-CSRF-Token", &csrf_b);
                }
                if let Some(v) = epoch_hdr {
                    req = req.header("X-Controller-Epoch", v);
                }
                req
            };

            let r_tk =
                apply_auth(client.post(server.url(&format!("/api/delegations/{id}/takeover"))))
                    .json(&json!({"expected_controller_epoch": 1}))
                    .send()
                    .await
                    .unwrap();
            assert_eq!(r_tk.status(), 404);
            assert_eq!(r_tk.json::<Value>().await.unwrap()["error"], "not_found");

            let r_stop =
                apply_auth(client.post(server.url(&format!("/api/sessions/{child_a}/stop"))))
                    .json(&json!({"connection_generation": 1}))
                    .send()
                    .await
                    .unwrap();
            assert_eq!(r_stop.status(), 404);
            assert_eq!(r_stop.json::<Value>().await.unwrap()["error"], "not_found");

            let r_reply = apply_auth(client.post(server.url(&format!(
                "/api/sessions/{child_a}/interactions/permission:per_m5/reply"
            ))))
            .json(&json!({"decision": "once"}))
            .send()
            .await
            .unwrap();
            assert_eq!(r_reply.status(), 404);
            assert_eq!(r_reply.json::<Value>().await.unwrap()["error"], "not_found");

            let r_send = apply_auth(client.post(server.url("/api/sessions")))
                .json(&json!({
                    "request_id": "req_bob_cross_0123456789abcd",
                    "session_id": child_a,
                    "connection_generation": 1,
                    "text": "cross account"
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(r_send.status(), 404);
            assert_eq!(r_send.json::<Value>().await.unwrap()["error"], "not_found");

            let r_dlg = apply_auth(client.post(server.url("/api/delegations")))
                .header("Idempotency-Key", "idem-bob-cross")
                .json(&json!({
                    "parent_session_id": child_a,
                    "target": target_body("env_epoch", "alice_os", "/workspace"),
                    "task_text": "cross nested",
                    "references": []
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(r_dlg.status(), 404);
            assert_eq!(r_dlg.json::<Value>().await.unwrap()["error"], "not_found");
        }
    }
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // 9. Bearer holding ONLY `delegation` scope succeeds 200 on takeover.
    let dlg_only_ok = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .bearer_auth(&tok_dlg_only)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(dlg_only_ok.status(), 200);
    assert_eq!(
        dlg_only_ok.json::<Value>().await.unwrap()["controller_epoch"],
        2
    );
}

#[tokio::test]
async fn stale_controller_fenced_across_http_send_stop_and_nested_delegate() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-6a", "alice_os").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = spawn_interactive_daemon(ws, &env_id, "alice_os", "opencode-work", "/workspace");

    let parent_ses = "ses_6a_parent_0123456789abcde";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );

    // Create depth-1 delegation P1 -> S1 via real HTTP.
    let created = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "idem-6a-p1")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "depth-1 6a",
            "references": [],
            "wait_timeout_secs": 1
        }))
        .send()
        .await
        .unwrap();
    assert!(matches!(created.status().as_u16(), 200..=202));
    let p1_body: Value = created.json().await.unwrap();
    let p1_id = p1_body["delegation_id"].as_str().unwrap().to_owned();
    let s1_id = p1_body["child_session_id"].as_str().unwrap().to_owned();

    let (_, tok_a_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "tok-6a-a",
        json!(["delegation", "write_sessions", "control_stop"]),
    )
    .await;

    // Browser takes over P1 (1 -> 2) and seeds an accepted request (with Idempotency-Key),
    // an uncertain request, and a stale submitting request on S1.
    assert_eq!(
        client
            .post(server.url(&format!("/api/delegations/{p1_id}/takeover")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"expected_controller_epoch": 1}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let seed_send = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "2")
        .header("Idempotency-Key", "idem-6a-chat-ok")
        .json(&json!({
            "request_id": "req_6a_ok_0123456789abcdef01",
            "session_id": &s1_id,
            "connection_generation": ready.connection_generation.unwrap(),
            "text": "initial turn"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(seed_send.status(), 202);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_requests (
                request_id, session_id, account_id, environment_id, instance_id,
                directory, canonical_directory, provider_id, model_id, variant,
                text, references_json, state, attempt_id, created_at, updated_at
             ) VALUES
                ('req_6a_unc_0123456789abcdef0', ?1, 1, ?2, 'opencode-work', '/workspace', '/workspace', 'anthropic', 'claude-sonnet', '', 'retry me', '[]', 'uncertain', 'att_6a_unc', 100, 100),
                ('req_6a_sub_0123456789abcdef0', ?1, 1, ?2, 'opencode-work', '/workspace', '/workspace', 'anthropic', 'claude-sonnet', '', 'recover me', '[]', 'submitting', 'att_6a_dead_sub', 100, 100)",
            params![&s1_id, &env_id],
        )
        .unwrap();
    }

    // Token A takes over P1 (2 -> 3); Browser (epoch 2) & missing header are now STALE.
    assert_eq!(
        client
            .post(server.url(&format!("/api/delegations/{p1_id}/takeover")))
            .bearer_auth(&tok_a_secret)
            .json(&json!({"expected_controller_epoch": 2}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Capture snapshots & counters BEFORE sending stale requests (NO self-comparison!).
    let before = capture_delegation_snapshot(&fixture.db, &p1_id);
    let chat_before = daemon.counters.chat_submit_count.load(Ordering::SeqCst);
    let stop_before = daemon.counters.stop_count.load(Ordering::SeqCst);
    let probe_before = daemon.counters.probe_count.load(Ordering::SeqCst);
    let submit_before = daemon.counters.submit_count.load(Ordering::SeqCst);
    let (reqs_before, idem_before, events_before): (i64, i64, i64) = {
        let conn = Connection::open(&fixture.db).unwrap();
        (
            conn.query_row("SELECT COUNT(*) FROM chat_requests", [], |r| r.get(0))
                .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM chat_idempotency", [], |r| r.get(0))
                .unwrap(),
            conn.query_row("SELECT COUNT(*) FROM chat_events", [], |r| r.get(0))
                .unwrap(),
        )
    };

    // (a) send: continuation (stale epoch & missing header), Idempotency-Key hit (same & conflicting payload,
    //     and omitting session_id!), request_id hit (same & conflicting payload, and omitting session_id!),
    //     uncertain retry, stale submitting recovery -> ALL 409 stale_controller_epoch, 0 outbound!
    let send_cases: Vec<(Option<&str>, Option<&str>, Value)> = vec![
        // Continuation with stale epoch 2
        (
            Some("2"),
            None,
            json!({"request_id":"req_6a_stale_cont_0123456789","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"stale cont"}),
        ),
        // Continuation without X-Controller-Epoch header
        (
            None,
            None,
            json!({"request_id":"req_6a_nohdr_cont_0123456789","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"no hdr"}),
        ),
        // Idempotency-Key hit (same payload)
        (
            Some("2"),
            Some("idem-6a-chat-ok"),
            json!({"request_id":"req_6a_ok_0123456789abcdef01","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"initial turn"}),
        ),
        // Idempotency-Key hit (conflicting payload + omitted session_id -> STILL 409 stale_controller_epoch, NOT idempotency_conflict!)
        (
            Some("2"),
            Some("idem-6a-chat-ok"),
            json!({"request_id":"req_6a_other_id_0123456789ab","environment_id":&env_id,"instance_id":"opencode-work","directory":"/workspace","canonical_directory":"/workspace","connection_generation":ready.connection_generation.unwrap(),"model":{"provider_id":"anthropic","id":"claude-sonnet","variant":""},"text":"different payload"}),
        ),
        // request_id hit (same payload)
        (
            Some("2"),
            None,
            json!({"request_id":"req_6a_ok_0123456789abcdef01","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"initial turn"}),
        ),
        // request_id hit (conflicting payload + omitted session_id -> STILL 409 stale_controller_epoch, NOT request_conflict!)
        (
            Some("2"),
            None,
            json!({"request_id":"req_6a_ok_0123456789abcdef01","text":"tampered text"}),
        ),
        // uncertain retry
        (
            Some("2"),
            None,
            json!({"request_id":"req_6a_unc_0123456789abcdef0","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"retry me"}),
        ),
        // stale submitting recovery
        (
            Some("2"),
            None,
            json!({"request_id":"req_6a_sub_0123456789abcdef0","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"recover me"}),
        ),
    ];
    for (idx, (epoch_hdr, idem_hdr, body)) in send_cases.into_iter().enumerate() {
        let mut req = client
            .post(server.url("/api/sessions"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&body);
        if let Some(ep) = epoch_hdr {
            req = req.header("X-Controller-Epoch", ep);
        }
        if let Some(ik) = idem_hdr {
            req = req.header("Idempotency-Key", ik);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status(), 409, "send_case #{idx}");
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "stale_controller_epoch",
            "send_case #{idx}"
        );
    }

    // (b) stop with stale epoch 2 -> 409 stale_controller_epoch.
    let stale_stop = client
        .post(server.url(&format!("/api/sessions/{s1_id}/stop")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "2")
        .json(&json!({"connection_generation": ready.connection_generation.unwrap()}))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_stop.status(), 409);
    assert_eq!(
        stale_stop.json::<Value>().await.unwrap()["error"],
        "stale_controller_epoch"
    );

    // (c) HTTP nested POST /api/delegations (depth-2 from S1) with stale epoch 2 -> 409 + 4 zero side effects.
    let stale_nested = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "2")
        .header("Idempotency-Key", "idem-6a-nested-stale")
        .json(&json!({
            "parent_session_id": &s1_id,
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "stale nested http",
            "references": [],
            "wait_timeout_secs": 1
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_nested.status(), 409);
    assert_eq!(
        stale_nested.json::<Value>().await.unwrap()["error"],
        "stale_controller_epoch"
    );

    // Verify ZERO side effects across all stale send/stop/nested-delegate attempts!
    assert_eq!(
        daemon.counters.chat_submit_count.load(Ordering::SeqCst),
        chat_before
    );
    assert_eq!(
        daemon.counters.stop_count.load(Ordering::SeqCst),
        stop_before
    );
    assert_eq!(
        daemon.counters.probe_count.load(Ordering::SeqCst),
        probe_before
    );
    assert_eq!(
        daemon.counters.submit_count.load(Ordering::SeqCst),
        submit_before
    );
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &p1_id);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM chat_requests", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            reqs_before,
            "stale send requests must not insert chat_requests rows"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM chat_idempotency", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            idem_before,
            "stale send requests must not insert chat_idempotency rows"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM chat_events", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            events_before,
            "stale stop must not append chat_events"
        );
        let (unc_state, sub_state, ok_state): (String, String, String) = (
            conn.query_row(
                "SELECT state FROM chat_requests WHERE request_id = 'req_6a_unc_0123456789abcdef0'",
                [],
                |r| r.get(0),
            )
            .unwrap(),
            conn.query_row(
                "SELECT state FROM chat_requests WHERE request_id = 'req_6a_sub_0123456789abcdef0'",
                [],
                |r| r.get(0),
            )
            .unwrap(),
            conn.query_row(
                "SELECT state FROM chat_requests WHERE request_id = 'req_6a_ok_0123456789abcdef01'",
                [],
                |r| r.get(0),
            )
            .unwrap(),
        );
        assert_eq!(unc_state, "uncertain");
        assert_eq!(sub_state, "submitting");
        assert_eq!(ok_state, "accepted");
    }

    // Current controller Token A (epoch 3) succeeds on send (continuation, idem hit, uncertain retry, stale submitting),
    // stop, and HTTP nested delegate depth-2 -> depth-3!
    let ok_cont = client
        .post(server.url("/api/sessions"))
        .bearer_auth(&tok_a_secret)
        .header("X-Controller-Epoch", "3")
        .json(&json!({"request_id":"req_6a_tok_cont_0123456789ab","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"new ctrl cont"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_cont.status(), 202);

    let ok_idem = client
        .post(server.url("/api/sessions"))
        .bearer_auth(&tok_a_secret)
        .header("X-Controller-Epoch", "3")
        .header("Idempotency-Key", "idem-6a-chat-ok")
        .json(&json!({"request_id":"req_6a_ok_0123456789abcdef01","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"initial turn"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_idem.status(), 202);

    let ok_unc = client
        .post(server.url("/api/sessions"))
        .bearer_auth(&tok_a_secret)
        .header("X-Controller-Epoch", "3")
        .json(&json!({"request_id":"req_6a_unc_0123456789abcdef0","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"retry me"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_unc.status(), 202);

    let ok_sub = client
        .post(server.url("/api/sessions"))
        .bearer_auth(&tok_a_secret)
        .header("X-Controller-Epoch", "3")
        .json(&json!({"request_id":"req_6a_sub_0123456789abcdef0","session_id":&s1_id,"connection_generation":ready.connection_generation.unwrap(),"text":"recover me"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_sub.status(), 202);

    let ok_stop = client
        .post(server.url(&format!("/api/sessions/{s1_id}/stop")))
        .bearer_auth(&tok_a_secret)
        .header("X-Controller-Epoch", "3")
        .json(&json!({"connection_generation": ready.connection_generation.unwrap()}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_stop.status(), 202);

    // Depth-2 HTTP nested delegate by current controller Token A (epoch 3) -> succeeds!
    let ok_d2 = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&tok_a_secret)
        .header("X-Controller-Epoch", "3")
        .header("Idempotency-Key", "idem-6a-d2-ok")
        .json(&json!({
            "parent_session_id": &s1_id,
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "depth-2 http ok",
            "references": [],
            "wait_timeout_secs": 1
        }))
        .send()
        .await
        .unwrap();
    assert!(matches!(ok_d2.status().as_u16(), 200..=202));
    let p2_body: Value = ok_d2.json().await.unwrap();
    let p2_id = p2_body["delegation_id"].as_str().unwrap().to_owned();
    let s2_id = p2_body["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(p2_body["depth"], 2);

    // Takeover P2 (1 -> 2 Token A), verify Browser (stale/no-hdr) blocked 409, Token A (epoch 2) creates depth-3!
    assert_eq!(
        client
            .post(server.url(&format!("/api/delegations/{p2_id}/takeover")))
            .bearer_auth(&tok_a_secret)
            .json(&json!({"expected_controller_epoch": 1}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let stale_d3 = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "2")
        .header("Idempotency-Key", "idem-6a-d3-stale")
        .json(&json!({
            "parent_session_id": &s2_id,
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "stale d3",
            "references": [],
            "wait_timeout_secs": 1
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_d3.status(), 409);
    assert_eq!(
        stale_d3.json::<Value>().await.unwrap()["error"],
        "stale_controller_epoch"
    );

    let ok_d3 = client
        .post(server.url("/api/delegations"))
        .bearer_auth(&tok_a_secret)
        .header("X-Controller-Epoch", "2")
        .header("Idempotency-Key", "idem-6a-d3-ok")
        .json(&json!({
            "parent_session_id": &s2_id,
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "depth-3 http ok",
            "references": [],
            "wait_timeout_secs": 1
        }))
        .send()
        .await
        .unwrap();
    assert!(matches!(ok_d3.status().as_u16(), 200..=202));
    assert_eq!(ok_d3.json::<Value>().await.unwrap()["depth"], 3);

    daemon.task.abort();
}

// Let all three Daemons answer pings while the test thread reads SQLite between calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_wss_depth2_and_depth3_legacy_auth_and_takeover_fencing() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;

    // Pair & connect 3 real Daemons: E0 (root S0), E1 (depth-1 child S1), E2 (depth-2 child S2).
    let (e0_id, c0) = pair_daemon(&server, &client, &cookie, &csrf, "dev-e0", "alice_os").await;
    let (e1_id, c1) = pair_daemon(&server, &client, &cookie, &csrf, "dev-e1", "alice_os").await;
    let (e2_id, c2) = pair_daemon(&server, &client, &cookie, &csrf, "dev-e2", "alice_os").await;
    let (ws0, r0) = connect_daemon(&server, &fixture, &c0).await;
    let (ws1, r1) = connect_daemon(&server, &fixture, &c1).await;
    let (ws2, r2) = connect_daemon(&server, &fixture, &c2).await;

    let mut d0 = spawn_interactive_daemon(ws0, &e0_id, "alice_os", "opencode-work", "/workspace");
    let mut d1 = spawn_interactive_daemon(ws1, &e1_id, "alice_os", "opencode-work", "/workspace");
    let mut d2 = spawn_interactive_daemon(ws2, &e2_id, "alice_os", "opencode-work", "/workspace");

    let s0_id = "ses_wss_s0_0123456789abcdef0";
    seed_parent_session(&fixture.db, s0_id, 1, &e0_id, "opencode-work", "/workspace");

    let make_wss_delegate = |call_id: &str,
                             env_id: &str,
                             gen_num: u64,
                             sys_acct: &str,
                             parent_ses: &str,
                             req_key: &str,
                             target_env: &str| {
        json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": call_id,
            "environment_id": env_id,
            "connection_generation": gen_num,
            "expected_system_account": sys_acct,
            "parent_session_id": parent_ses,
            "action": "delegate_task",
            "request_key": req_key,
            "target": target_body(target_env, "alice_os", "/workspace"),
            "task_text": format!("wss task {call_id}"),
            "references": [],
            "wait_timeout_secs": 1
        })
    };

    // ① S0 on E0 -> WSS delegate_task -> creates depth-1 P1 (confirms S1 on E1).
    d0.call_tx
        .send(make_wss_delegate(
            "call_wss_d1_0123456789abcdef",
            &e0_id,
            r0.connection_generation.unwrap(),
            "alice_os",
            s0_id,
            "rk-wss-d1",
            &e1_id,
        ))
        .unwrap();
    let res1 = tokio::time::timeout(Duration::from_secs(5), d0.result_rx.recv())
        .await
        .expect("d1 result timeout")
        .unwrap();
    assert!(res1.ok, "depth-1 WSS create failed: {:?}", res1.error);
    let p1_id = res1.delegation_id.unwrap();
    let (s1_id, p1_ctrl_id, p1_epoch): (String, String, i64) = Connection::open(&fixture.db)
        .unwrap()
        .query_row(
            "SELECT child_session_id, controller_id, controller_epoch FROM delegations WHERE id = ?1",
            params![&p1_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(p1_ctrl_id, s0_id);
    assert_eq!(p1_epoch, 1);

    // ② S1 on E1 -> WSS delegate_task -> creates depth-2 P2 (confirms S2 on E2).
    d1.call_tx
        .send(make_wss_delegate(
            "call_wss_d2_0123456789abcdef",
            &e1_id,
            r1.connection_generation.unwrap(),
            "alice_os",
            &s1_id,
            "rk-wss-d2",
            &e2_id,
        ))
        .unwrap();
    let res2 = tokio::time::timeout(Duration::from_secs(5), d1.result_rx.recv())
        .await
        .expect("d2 result timeout")
        .unwrap();
    assert!(res2.ok, "depth-2 WSS create failed: {:?}", res2.error);
    let p2_id = res2.delegation_id.unwrap();
    let (s2_id, p2_depth, p2_ctrl_id, p2_epoch, p2_parent_dlg): (String, i64, String, i64, String) =
        Connection::open(&fixture.db)
            .unwrap()
            .query_row(
                "SELECT child_session_id, depth, controller_id, controller_epoch, parent_delegation_id FROM delegations WHERE id = ?1",
                params![&p2_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
    assert_eq!(p2_depth, 2);
    assert_eq!(p2_ctrl_id, s1_id);
    assert_eq!(p2_epoch, 1);
    assert_eq!(p2_parent_dlg, p1_id);

    // ③ S2 on E2 -> WSS delegate_task -> creates depth-3 P3 targeting E0.
    d2.call_tx
        .send(make_wss_delegate(
            "call_wss_d3_0123456789abcdef",
            &e2_id,
            r2.connection_generation.unwrap(),
            "alice_os",
            &s2_id,
            "rk-wss-d3",
            &e0_id,
        ))
        .unwrap();
    let res3 = tokio::time::timeout(Duration::from_secs(5), d2.result_rx.recv())
        .await
        .expect("d3 result timeout")
        .unwrap();
    assert!(res3.ok, "depth-3 WSS create failed: {:?}", res3.error);
    let p3_id = res3.delegation_id.unwrap();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let (p3_depth, p3_ctrl_id, p3_parent, p3_root): (i64, String, String, String) = conn
            .query_row(
                "SELECT depth, controller_id, parent_delegation_id, root_delegation_id FROM delegations WHERE id = ?1",
                params![&p3_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(p3_depth, 3);
        assert_eq!(p3_ctrl_id, s2_id);
        assert_eq!(p3_parent, p2_id);
        assert_eq!(p3_root, p1_id);
    }

    // ④ HTTP takeover depth-2 P2 (1 -> 2): S2 on E2 sending depth-3 (BOTH old & new request_key)
    //    must fail with `stale_controller_epoch` and 4 zero-side-effect invariants!
    assert_eq!(
        client
            .post(server.url(&format!("/api/delegations/{p2_id}/takeover")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"expected_controller_epoch": 1}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let snap_p2 = capture_delegation_snapshot(&fixture.db, &p2_id);
    let e0_probe_before = d0.counters.probe_count.load(Ordering::SeqCst);
    let e0_submit_before = d0.counters.submit_count.load(Ordering::SeqCst);
    for (cid, rk) in [
        ("call_wss_d3_oldrk_01234567", "rk-wss-d3"),
        ("call_wss_d3_newrk_01234567", "rk-wss-d3-after-tk"),
    ] {
        d2.call_tx
            .send(make_wss_delegate(
                cid,
                &e2_id,
                r2.connection_generation.unwrap(),
                "alice_os",
                &s2_id,
                rk,
                &e0_id,
            ))
            .unwrap();
        let r = tokio::time::timeout(Duration::from_secs(3), d2.result_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!r.ok);
        assert_eq!(r.error.as_deref(), Some("stale_controller_epoch"));
    }
    assert_eq!(
        d0.counters.probe_count.load(Ordering::SeqCst),
        e0_probe_before
    );
    assert_eq!(
        d0.counters.submit_count.load(Ordering::SeqCst),
        e0_submit_before
    );
    assert_delegation_snapshot_unchanged(&snap_p2, &fixture.db, &p2_id);

    // ⑤ HTTP takeover depth-1 P1 (1 -> 2): S1 on E1 sending depth-2 (old & new rk) fails
    //    `stale_controller_epoch` with 4 zero side effects; new HTTP controller (epoch 2) succeeds!
    assert_eq!(
        client
            .post(server.url(&format!("/api/delegations/{p1_id}/takeover")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"expected_controller_epoch": 1}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let snap_p1 = capture_delegation_snapshot(&fixture.db, &p1_id);
    let e2_probe_before = d2.counters.probe_count.load(Ordering::SeqCst);
    let e2_submit_before = d2.counters.submit_count.load(Ordering::SeqCst);
    for (cid, rk) in [
        ("call_wss_d2_oldrk_01234567", "rk-wss-d2"),
        ("call_wss_d2_newrk_01234567", "rk-wss-d2-after-tk"),
    ] {
        d1.call_tx
            .send(make_wss_delegate(
                cid,
                &e1_id,
                r1.connection_generation.unwrap(),
                "alice_os",
                &s1_id,
                rk,
                &e2_id,
            ))
            .unwrap();
        let r = tokio::time::timeout(Duration::from_secs(3), d1.result_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!r.ok);
        assert_eq!(r.error.as_deref(), Some("stale_controller_epoch"));
    }
    assert_eq!(
        d2.counters.probe_count.load(Ordering::SeqCst),
        e2_probe_before
    );
    assert_eq!(
        d2.counters.submit_count.load(Ordering::SeqCst),
        e2_submit_before
    );
    assert_delegation_snapshot_unchanged(&snap_p1, &fixture.db, &p1_id);

    // New HTTP controller (Browser with X-Controller-Epoch: 2) succeeds creating depth-2 under S1!
    let http_after_tk = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "2")
        .header("Idempotency-Key", "idem-wss-http-d2-ok")
        .json(&json!({
            "parent_session_id": &s1_id,
            "target": target_body(&e2_id, "alice_os", "/workspace"),
            "task_text": "http after wss takeover",
            "references": [],
            "wait_timeout_secs": 1
        }))
        .send()
        .await
        .unwrap();
    assert!(matches!(http_after_tk.status().as_u16(), 200..=202));

    // ⑥ Verify ALL 7 WSS rejection classes separately with 4 zero-side-effect invariants each!
    // Seed auxiliary records: foreign account B session, unconfirmed child delegation,
    // taken-over sibling on E1, and untaken-over terminal delegation on E1.
    let foreign_ses = "ses_wss_foreign_0123456789ab";
    seed_account_and_env(&fixture.db, 2, "bob_wss", "env_bob_wss", "bob_os");
    seed_parent_session(
        &fixture.db,
        foreign_ses,
        2,
        "env_bob_wss",
        "opencode-work",
        "/workspace",
    );

    let unconfirmed_reserved = "ses_wss_unconf_0123456789abc";
    let term_dlg_id = "dlg_wss_term_0123456789abcde";
    let term_child_ses = "ses_wss_term_c_0123456789abc";
    let sib_dlg_id = "dlg_wss_sib_0123456789abcdef";
    let sib_child_ses = "ses_wss_sib_c_0123456789abcd";
    seed_delegation_fixture(
        &fixture.db,
        term_dlg_id,
        1,
        s0_id,
        "creq_wss_term_0123456789abcd",
        term_child_ses,
        "rk-wss-term-outer",
        &e1_id,
        "alice_os",
        "terminal outer",
        "[]",
        100,
    );
    apply_delegation_update(
        &fixture.db,
        term_dlg_id,
        &format!(
            "controller_kind = 'parent_session', controller_id = '{s0_id}', controller_epoch = 1, state = 'succeeded', terminal_at = 110, result_delivery_state = 'pending', result_event_id = id || ':result'"
        ),
    );
    seed_delegation_fixture(
        &fixture.db,
        sib_dlg_id,
        1,
        s0_id,
        "creq_wss_sib_0123456789abcde",
        sib_child_ses,
        "rk-wss-sib-outer",
        &e1_id,
        "alice_os",
        "sibling outer",
        "[]",
        100,
    );
    assert_eq!(
        client
            .post(server.url(&format!("/api/delegations/{sib_dlg_id}/takeover")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .json(&json!({"expected_controller_epoch": 1}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let full_before_7 = delegation_db_snapshot(&fixture.db);
    let p_sum = || {
        d0.counters.probe_count.load(Ordering::SeqCst)
            + d1.counters.probe_count.load(Ordering::SeqCst)
            + d2.counters.probe_count.load(Ordering::SeqCst)
    };
    let s_sum = || {
        d0.counters.submit_count.load(Ordering::SeqCst)
            + d1.counters.submit_count.load(Ordering::SeqCst)
            + d2.counters.submit_count.load(Ordering::SeqCst)
    };
    let probes_before_7 = p_sum();
    let submits_before_7 = s_sum();

    // (1) Stale/wrong connection_generation -> silently dropped (no frame!).
    d1.call_tx
        .send(make_wss_delegate(
            "call_wss_badgen_0123456789ab",
            &e1_id,
            r1.connection_generation.unwrap() + 999,
            "alice_os",
            &s1_id,
            "rk-wss-badgen",
            &e2_id,
        ))
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(250), d1.result_rx.recv())
            .await
            .is_err(),
        "stale connection_generation must be silently dropped"
    );

    // (2) call.environment_id != conn_environment_id -> environment_mismatch.
    d1.call_tx
        .send(make_wss_delegate(
            "call_wss_badenv_0123456789ab",
            &e0_id,
            r1.connection_generation.unwrap(),
            "alice_os",
            &s1_id,
            "rk-wss-badenv",
            &e2_id,
        ))
        .unwrap();
    let err_env = tokio::time::timeout(Duration::from_secs(3), d1.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!err_env.ok);
    assert_eq!(err_env.error.as_deref(), Some("environment_mismatch"));

    // (3) expected_system_account mismatch -> execution_account_mismatch.
    d1.call_tx
        .send(make_wss_delegate(
            "call_wss_badacct_0123456789a",
            &e1_id,
            r1.connection_generation.unwrap(),
            "wrong_os_user",
            &s1_id,
            "rk-wss-badacct",
            &e2_id,
        ))
        .unwrap();
    let err_acct = tokio::time::timeout(Duration::from_secs(3), d1.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!err_acct.ok);
    assert_eq!(
        err_acct.error.as_deref(),
        Some("execution_account_mismatch")
    );

    // (4) Cross-environment forged parent_session_id (E0 spoofing S1 on E1) -> binding_mismatch.
    d0.call_tx
        .send(make_wss_delegate(
            "call_wss_spoof_0123456789abc",
            &e0_id,
            r0.connection_generation.unwrap(),
            "alice_os",
            &s1_id,
            "rk-wss-spoof",
            &e2_id,
        ))
        .unwrap();
    let err_bind = tokio::time::timeout(Duration::from_secs(3), d0.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!err_bind.ok);
    assert_eq!(err_bind.error.as_deref(), Some("binding_mismatch"));

    // (5a) Cross-account parent_session_id -> not_found.
    d1.call_tx
        .send(make_wss_delegate(
            "call_wss_xacct_0123456789abc",
            &e1_id,
            r1.connection_generation.unwrap(),
            "alice_os",
            foreign_ses,
            "rk-wss-xacct",
            &e2_id,
        ))
        .unwrap();
    let err_xacct = tokio::time::timeout(Duration::from_secs(3), d1.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!err_xacct.ok);
    assert_eq!(err_xacct.error.as_deref(), Some("not_found"));

    // (5b) Unconfirmed reserved_child_session_id -> not_found.
    d1.call_tx
        .send(make_wss_delegate(
            "call_wss_unconf_0123456789ab",
            &e1_id,
            r1.connection_generation.unwrap(),
            "alice_os",
            unconfirmed_reserved,
            "rk-wss-unconf",
            &e2_id,
        ))
        .unwrap();
    let err_unconf = tokio::time::timeout(Duration::from_secs(3), d1.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!err_unconf.ok);
    assert_eq!(err_unconf.error.as_deref(), Some("not_found"));

    // (6) Taken-over sibling on E1 -> stale_controller_epoch.
    d1.call_tx
        .send(make_wss_delegate(
            "call_wss_sib_0123456789abcde",
            &e1_id,
            r1.connection_generation.unwrap(),
            "alice_os",
            sib_child_ses,
            "rk-wss-sib-nested",
            &e2_id,
        ))
        .unwrap();
    let err_sib = tokio::time::timeout(Duration::from_secs(3), d1.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!err_sib.ok);
    assert_eq!(err_sib.error.as_deref(), Some("stale_controller_epoch"));

    // (7) Untaken-over terminal outer delegation -> already_terminal.
    d1.call_tx
        .send(make_wss_delegate(
            "call_wss_term_0123456789abcd",
            &e1_id,
            r1.connection_generation.unwrap(),
            "alice_os",
            term_child_ses,
            "rk-wss-term-nested",
            &e2_id,
        ))
        .unwrap();
    let err_term = tokio::time::timeout(Duration::from_secs(3), d1.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!err_term.ok);
    assert_eq!(err_term.error.as_deref(), Some("already_terminal"));

    // Assert ALL 4 zero-side-effect invariants across all 7 WSS rejection classes!
    assert_eq!(delegation_db_snapshot(&fixture.db), full_before_7);
    assert_eq!(p_sum(), probes_before_7);
    assert_eq!(s_sum(), submits_before_7);

    // ⑦ Read-only WSS GetDelegation and ListTargets remain ok: true after takeover!
    d1.call_tx
        .send(json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": "call_wss_get_0123456789abcde",
            "environment_id": &e1_id,
            "connection_generation": r1.connection_generation.unwrap(),
            "expected_system_account": "alice_os",
            "parent_session_id": &s1_id,
            "action": "get_delegation",
            "delegation_id": &p2_id
        }))
        .unwrap();
    let get_res = tokio::time::timeout(Duration::from_secs(3), d1.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(get_res.ok, "GetDelegation must stay ok after takeover");

    d1.call_tx
        .send(json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": "call_wss_list_0123456789abcd",
            "environment_id": &e1_id,
            "connection_generation": r1.connection_generation.unwrap(),
            "expected_system_account": "alice_os",
            "parent_session_id": &s1_id,
            "action": "list_targets"
        }))
        .unwrap();
    let list_res = tokio::time::timeout(Duration::from_secs(3), d1.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(list_res.ok, "ListTargets must stay ok after takeover");

    d0.task.abort();
    d1.task.abort();
    d2.task.abort();
}

#[tokio::test]
async fn concurrent_takeover_single_winner_and_post_commit_settlement_e2e() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = fixture.client();
    let (cookie, csrf, _) = login_ok(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-c10", "alice_os").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = spawn_interactive_daemon(ws, &env_id, "alice_os", "opencode-work", "/workspace");

    let parent_ses = "ses_c10_parent_0123456789abcd";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &env_id,
        "opencode-work",
        "/workspace",
    );

    let created = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "idem-c10-p1")
        .json(&json!({
            "parent_session_id": parent_ses,
            "target": target_body(&env_id, "alice_os", "/workspace"),
            "task_text": "c10 task",
            "references": [],
            "wait_timeout_secs": 1
        }))
        .send()
        .await
        .unwrap();
    assert!(matches!(created.status().as_u16(), 200..=202));
    let dlg: Value = created.json().await.unwrap();
    let id = dlg["delegation_id"].as_str().unwrap().to_owned();
    let child_ses = dlg["child_session_id"].as_str().unwrap().to_owned();
    let child_req = dlg["child_request_id"].as_str().unwrap().to_owned();

    // (a) 6 concurrent takeover requests competing for epoch=1 -> strictly 1x 200, 5x 409,
    //     epoch == 2, and strictly 1 controller_changed event.
    let url = server.url(&format!("/api/delegations/{id}/takeover"));
    let mut futs = Vec::new();
    for _ in 0..6 {
        let c = client.clone();
        let u = url.clone();
        let ck = cookie.clone();
        let or = server.origin();
        let cs = csrf.clone();
        futs.push(async move {
            c.post(u)
                .header("Cookie", ck)
                .header("Origin", or)
                .header("X-CSRF-Token", cs)
                .json(&json!({"expected_controller_epoch": 1}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        });
    }
    let statuses = futures_util::future::join_all(futs).await;
    assert_eq!(statuses.iter().filter(|&&s| s == 200).count(), 1);
    assert_eq!(statuses.iter().filter(|&&s| s == 409).count(), 5);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let epoch: i64 = conn
            .query_row(
                "SELECT controller_epoch FROM delegations WHERE id = ?1",
                params![&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(epoch, 2);
        let ev_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'controller_changed'",
                params![&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ev_count, 1);
    }

    // (b) Concurrent takeover(2 -> 3) vs old-controller reply(epoch=2) on pending interaction:
    //     never double-win or half-write.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_requests (
                request_id, session_id, account_id, environment_id, instance_id,
                directory, canonical_directory, provider_id, model_id, variant,
                text, references_json, state, attempt_id, created_at, updated_at
             ) VALUES (?1, ?2, 1, ?3, 'opencode-work', '/workspace', '/workspace', 'anthropic', 'claude-sonnet', '', 'hi', '[]', 'accepted', 'att_c10_1', 100, 100)",
            params![&child_req, &child_ses, &env_id],
        )
        .unwrap();
        let spec = json!({
            "kind":"permission",
            "permission_id":"per_c10_race",
            "action":"write",
            "resources":[{"raw":"a.txt","resolved":"/workspace/a.txt","outside_workspace":false}],
            "message":"Allow?",
            "source_tool":"call_1",
            "working_directory":"/workspace",
            "options":["once","reject"]
        })
        .to_string();
        conn.execute(
            "INSERT INTO chat_interactions (
                session_id, interaction_id, request_id, environment_id,
                connection_generation, kind, item_id, state, spec_json, created_at, updated_at
             ) VALUES (?1, 'permission:per_c10_race', ?2, ?3, ?4, 'permission', 'per_c10_race', 'pending', ?5, 100, 100)",
            params![&child_ses, &child_req, &env_id, ready.connection_generation.unwrap() as i64, spec],
        )
        .unwrap();
    }
    let (_, tok_new) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "tok-c10",
        json!(["delegation", "write_sessions", "control_interactions"]),
    )
    .await;
    let tk_fut = client
        .post(&url)
        .bearer_auth(&tok_new)
        .json(&json!({"expected_controller_epoch": 2}))
        .send();
    let reply_fut = client
        .post(server.url(&format!(
            "/api/sessions/{child_ses}/interactions/permission:per_c10_race/reply"
        )))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "2")
        .json(&json!({"decision": "once"}))
        .send();
    let (tk_r, reply_r) = tokio::join!(tk_fut, reply_fut);
    let tk_r = tk_r.unwrap();
    let reply_r = reply_r.unwrap();
    assert_eq!(tk_r.status(), 200);
    let reply_status = reply_r.status().as_u16();
    assert!(
        matches!(reply_status, 202 | 409),
        "unexpected concurrent reply status {reply_status}"
    );
    if reply_status == 409 {
        assert_eq!(
            reply_r.json::<Value>().await.unwrap()["error"],
            "stale_controller_epoch"
        );
        // Since old reply was fenced, new controller at epoch 3 cleanly claims it!
        let new_claim = client
            .post(server.url(&format!(
                "/api/sessions/{child_ses}/interactions/permission:per_c10_race/reply"
            )))
            .bearer_auth(&tok_new)
            .header("X-Controller-Epoch", "3")
            .json(&json!({"decision": "once"}))
            .send()
            .await
            .unwrap();
        assert_eq!(new_claim.status(), 202);
    } else {
        // Old reply won before takeover -> subsequent old reply at epoch 2 is fenced 409.
        let followup = client
            .post(server.url(&format!(
                "/api/sessions/{child_ses}/interactions/permission:per_c10_race/reply"
            )))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .header("X-Controller-Epoch", "2")
            .json(&json!({"decision": "once"}))
            .send()
            .await
            .unwrap();
        assert_eq!(followup.status(), 409);
        assert_eq!(
            followup.json::<Value>().await.unwrap()["error"],
            "stale_controller_epoch"
        );
    }

    // (c) E2E post-commit settlement convergence: hold Daemon ChatAck while HTTP takeover(3 -> 4) commits,
    //     then release ChatAck -> in-flight send converges to 202/accepted, follow-up by old controller gets 409!
    daemon.counters.hold_next_chat.store(true, Ordering::SeqCst);
    let inflight_send = tokio::spawn({
        let c = client.clone();
        let u = server.url("/api/sessions");
        let tk = tok_new.clone();
        let cs = child_ses.clone();
        let gen_num = ready.connection_generation.unwrap();
        async move {
            c.post(u)
                .bearer_auth(&tk)
                .header("X-Controller-Epoch", "3")
                .json(&json!({
                    "request_id": "req_c10_inflight_0123456789a",
                    "session_id": cs,
                    "connection_generation": gen_num,
                    "text": "inflight before takeover"
                }))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    });
    tokio::time::timeout(
        Duration::from_secs(3),
        daemon.counters.chat_received.notified(),
    )
    .await
    .expect("daemon must receive committed chat_submit");

    // Takeover 3 -> 4 to Browser while chat_submit is in flight.
    let tk_inflight = client
        .post(&url)
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 3}))
        .send()
        .await
        .unwrap();
    assert_eq!(tk_inflight.status(), 200);

    // Release Daemon ACK -> already-committed send settles cleanly!
    daemon.counters.hold_chat_ack.notify_one();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), inflight_send)
            .await
            .unwrap()
            .unwrap(),
        202
    );
    let settled_state: String = Connection::open(&fixture.db)
        .unwrap()
        .query_row(
            "SELECT state FROM chat_requests WHERE request_id = 'req_c10_inflight_0123456789a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(settled_state, "accepted");

    // Old controller (Token, epoch 3) follow-up send -> 409 stale_controller_epoch; new controller Browser (epoch 4) -> 202!
    let stale_after = client
        .post(server.url("/api/sessions"))
        .bearer_auth(&tok_new)
        .header("X-Controller-Epoch", "3")
        .json(&json!({
            "request_id": "req_c10_stale_after_01234567",
            "session_id": &child_ses,
            "connection_generation": ready.connection_generation.unwrap(),
            "text": "stale after"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_after.status(), 409);
    assert_eq!(
        stale_after.json::<Value>().await.unwrap()["error"],
        "stale_controller_epoch"
    );

    let new_after = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "4")
        .json(&json!({
            "request_id": "req_c10_new_after_0123456789",
            "session_id": &child_ses,
            "connection_generation": ready.connection_generation.unwrap(),
            "text": "new ctrl ok"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(new_after.status(), 202);

    daemon.task.abort();
}

#[tokio::test]
async fn takeover_state_matrix_submitting_uncertain_terminal_and_512_fifo_retention() {
    let (fixture, server, client, cookie, csrf, id) = seeded_epoch_fixture().await;
    let store = Store::open_initialized(&fixture.db).unwrap();

    // 1. `submitting` (child_session_id = NULL) allows takeover (1 -> 2) without forging child_session_id.
    apply_delegation_update(
        &fixture.db,
        &id,
        "state = 'submitting', child_session_id = NULL, child_confirmed_at = NULL, error_code = NULL",
    );
    let tk_sub = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(tk_sub.status(), 200);
    assert_eq!(tk_sub.json::<Value>().await.unwrap()["controller_epoch"], 2);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let (st, child): (String, Option<String>) = conn
            .query_row(
                "SELECT state, child_session_id FROM delegations WHERE id = ?1",
                params![&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st, "submitting");
        assert_eq!(child, None);
    }

    // 2. `uncertain` allows takeover (2 -> 3) and strictly preserves state, needs_verification=1, uncertain_reason.
    apply_delegation_update(
        &fixture.db,
        &id,
        "state = 'uncertain', needs_verification = 1, uncertain_reason = 'submit_timeout', error_code = 'delivery_uncertain'",
    );
    let tk_unc = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 2}))
        .send()
        .await
        .unwrap();
    assert_eq!(tk_unc.status(), 200);
    assert_eq!(tk_unc.json::<Value>().await.unwrap()["controller_epoch"], 3);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let (st, nv, reason): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT state, needs_verification, uncertain_reason FROM delegations WHERE id = ?1",
                params![&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(st, "uncertain");
        assert_eq!(nv, 1);
        assert_eq!(reason.as_deref(), Some("submit_timeout"));
    }

    // 3. All 4 terminal states reject takeover with 409 `already_terminal` (BOTH matching epoch 3 AND stale epoch 1!)
    //    and preserve all 8 snapshot fields unchanged (D4: terminal strictly before stale!).
    for (term_state, err_sql) in [
        ("succeeded", "NULL"),
        ("failed", "'execution_failed'"),
        ("cancelled", "NULL"),
        ("incomplete", "'delivery_uncertain'"),
    ] {
        apply_delegation_update(
            &fixture.db,
            &id,
            &format!(
                "state = '{term_state}', needs_verification = 0, uncertain_reason = NULL, terminal_at = 200, error_code = {err_sql}, result_delivery_state = 'pending', result_event_id = id || ':result', result_delivered_at = NULL"
            ),
        );
        let before_term = capture_delegation_snapshot(&fixture.db, &id);
        for expected_ep in [3, 1] {
            let resp = client
                .post(server.url(&format!("/api/delegations/{id}/takeover")))
                .header("Cookie", &cookie)
                .header("Origin", server.origin())
                .header("X-CSRF-Token", &csrf)
                .json(&json!({"expected_controller_epoch": expected_ep}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 409, "state={term_state} ep={expected_ep}");
            assert_eq!(
                resp.json::<Value>().await.unwrap()["error"],
                "already_terminal",
                "state={term_state} ep={expected_ep}"
            );
            assert_delegation_snapshot_unchanged(&before_term, &fixture.db, &id);
        }
    }

    // 4. 512 FIFO retention: reset to running, fill to exactly seq=512 (window 1..=512),
    //    then real POST /takeover (3 -> 4) lands `controller_changed` at seq=513,
    //    evicting seq=1 (window 2..=513), after_seq=1 -> 410 cursor_expired, epoch=4 retained!
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "DELETE FROM delegation_events WHERE delegation_id = ?1",
            params![&id],
        )
        .unwrap();
        conn.execute(
            "UPDATE delegations SET state = 'running', terminal_at = NULL, error_code = NULL, result_delivery_state = 'none', result_event_id = NULL, result_delivered_at = NULL, last_event_seq = 0, child_session_id = 'ses_epoch_child_0123456789', child_confirmed_at = 101 WHERE id = ?1",
            params![&id],
        )
        .unwrap();
    }
    for n in 1..=512 {
        store
            .append_server_delegation_event(&id, "progress", &format!("{{\"n\":{n}}}"), 1000 + n)
            .unwrap();
    }
    let tk_513 = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 3}))
        .send()
        .await
        .unwrap();
    assert_eq!(tk_513.status(), 200);
    let b513: Value = tk_513.json().await.unwrap();
    assert_eq!(b513["controller_epoch"], 4);
    assert_eq!(b513["event_seq"], 513);

    {
        let conn = Connection::open(&fixture.db).unwrap();
        let (count, min_seq, max_seq): (i64, i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), MIN(seq), MAX(seq) FROM delegation_events WHERE delegation_id = ?1",
                params![&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 512);
        assert_eq!(min_seq, 2);
        assert_eq!(max_seq, 513);
    }

    let expired = client
        .get(server.url(&format!("/api/delegations/{id}/events?after_seq=1")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), 410);
    assert_eq!(
        expired.json::<Value>().await.unwrap()["error"],
        "cursor_expired"
    );

    let detail: Value = client
        .get(server.url(&format!("/api/delegations/{id}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["controller_epoch"], 4);
}

#[tokio::test]
async fn delegation_guard_primitives_fence_cancel_and_queue_helpers() {
    let (fixture, server, client, cookie, csrf, id) = seeded_epoch_fixture().await;
    let store = Store::open_initialized(&fixture.db).unwrap();
    let child_ses = "ses_epoch_child_0123456789";

    // Takeover via real HTTP 1 -> 2 to HttpBrowser ("account:1").
    let tk = client
        .post(server.url(&format!("/api/delegations/{id}/takeover")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(tk.status(), 200);

    // 1. Old controller (ParentSession, epoch 1) and stale Browser (epoch 1) rejected with STRICT StaleControllerEpoch.
    let before = capture_delegation_snapshot(&fixture.db, &id);
    for (kind, cid, ep) in [
        (
            DelegationPrincipalKind::ParentSession,
            "ses_epoch_parent_0123456789ab",
            1,
        ),
        (DelegationPrincipalKind::HttpBrowser, "account:1", 1),
    ] {
        assert_eq!(
            store.record_cancel_operation(
                "can_stale_12_0123456789abc",
                1,
                &id,
                &[&id],
                DelegationCancelScope::Tree,
                kind,
                cid,
                ep,
                "cancel-key-stale",
                110,
            ),
            Err(DelegationDbError::StaleControllerEpoch)
        );
        assert_eq!(
            store.enqueue_delegation_supplement(
                "qsup_stale_12_0123456789ab",
                1,
                &id,
                child_ses,
                kind,
                cid,
                ep,
                "queue-key-stale",
                "next",
                110,
            ),
            Err(DelegationDbError::StaleControllerEpoch)
        );
    }
    assert_delegation_snapshot_unchanged(&before, &fixture.db, &id);

    // 2. Current controller (HttpBrowser, "account:1", epoch 2) succeeds for both helpers!
    store
        .record_cancel_operation(
            "can_ok_12_0123456789abcdef",
            1,
            &id,
            &[&id],
            DelegationCancelScope::Child,
            DelegationPrincipalKind::HttpBrowser,
            "account:1",
            2,
            "cancel-key-ok",
            115,
        )
        .unwrap();
    let seq = store
        .enqueue_delegation_supplement(
            "qsup_ok_12_0123456789abcde",
            1,
            &id,
            child_ses,
            DelegationPrincipalKind::HttpBrowser,
            "account:1",
            2,
            "queue-key-ok",
            "follow-up turn",
            116,
        )
        .unwrap();
    assert_eq!(seq, 1);

    // 3. Revoke owner `delegation` capability -> STRICT Forbidden for both helpers!
    set_owner_capabilities(&fixture.db, 1, &["read_targets", "write_sessions"]);
    let before_cap = capture_delegation_snapshot(&fixture.db, &id);
    assert_eq!(
        store.record_cancel_operation(
            "can_forb_12_0123456789abcd",
            1,
            &id,
            &[&id],
            DelegationCancelScope::Child,
            DelegationPrincipalKind::HttpBrowser,
            "account:1",
            2,
            "cancel-key-forb",
            120,
        ),
        Err(DelegationDbError::Forbidden)
    );
    assert_eq!(
        store.enqueue_delegation_supplement(
            "qsup_forb_12_0123456789abc",
            1,
            &id,
            child_ses,
            DelegationPrincipalKind::HttpBrowser,
            "account:1",
            2,
            "queue-key-forb",
            "forbidden",
            120,
        ),
        Err(DelegationDbError::Forbidden)
    );
    assert_delegation_snapshot_unchanged(&before_cap, &fixture.db, &id);

    // 4. Restore capability and move delegation to terminal -> STRICT AlreadyTerminal for both helpers!
    set_owner_capabilities(&fixture.db, 1, &full_owner_capabilities());
    apply_delegation_update(
        &fixture.db,
        &id,
        "state = 'succeeded', terminal_at = 125, result_delivery_state = 'pending', result_event_id = id || ':result'",
    );
    let before_term = capture_delegation_snapshot(&fixture.db, &id);
    assert_eq!(
        store.record_cancel_operation(
            "can_term_12_0123456789abcd",
            1,
            &id,
            &[&id],
            DelegationCancelScope::Child,
            DelegationPrincipalKind::HttpBrowser,
            "account:1",
            2,
            "cancel-key-term",
            130,
        ),
        Err(DelegationDbError::AlreadyTerminal)
    );
    assert_eq!(
        store.enqueue_delegation_supplement(
            "qsup_term_12_0123456789abc",
            1,
            &id,
            child_ses,
            DelegationPrincipalKind::HttpBrowser,
            "account:1",
            2,
            "queue-key-term",
            "after terminal",
            130,
        ),
        Err(DelegationDbError::AlreadyTerminal)
    );
    assert_delegation_snapshot_unchanged(&before_term, &fixture.db, &id);
}

// ============================================================================
// #114 (S5-3B) Current-turn / child / tree cancel propagation integration tests
// (22 required contract tests: #1-#12, #19-#24, #29-#32)
// ============================================================================

struct CancelDaemonBehavior {
    env_id: String,
    system_account: String,
    instance_id: String,
    canonical_directory: String,
    supports_interrupt: bool,
    supports_delegation: bool,
    chat_stop_outcome: clowder_protocol::StopOutcome,
    chat_stop_hold: bool,
    cancel_outcome: DelegationCancelAckOutcome,
    cancel_error: Option<String>,
    cancel_hold: bool,
    received_chat_stops: Vec<clowder_protocol::ChatStop>,
    received_delegation_cancels: Vec<DelegationCancel>,
    received_chat_submits: Vec<clowder_protocol::ChatSubmit>,
}

impl CancelDaemonBehavior {
    fn new(env_id: &str, system_account: &str) -> Self {
        Self {
            env_id: env_id.to_owned(),
            system_account: system_account.to_owned(),
            instance_id: "opencode-work".to_owned(),
            canonical_directory: "/work".to_owned(),
            supports_interrupt: true,
            supports_delegation: true,
            chat_stop_outcome: clowder_protocol::StopOutcome::Accepted,
            chat_stop_hold: false,
            cancel_outcome: DelegationCancelAckOutcome::Cancelling,
            cancel_error: None,
            cancel_hold: false,
            received_chat_stops: Vec::new(),
            received_delegation_cancels: Vec::new(),
            received_chat_submits: Vec::new(),
        }
    }
}

struct CancelFakeDaemon {
    state: Arc<std::sync::Mutex<CancelDaemonBehavior>>,
    tx: tokio::sync::mpsc::UnboundedSender<WsMessage>,
    handle: tokio::task::JoinHandle<()>,
}

impl CancelFakeDaemon {
    fn spawn(mut ws: DaemonWs, behavior: CancelDaemonBehavior) -> Self {
        let state = Arc::new(std::sync::Mutex::new(behavior));
        let st = Arc::clone(&state);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WsMessage>();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    Some(out_msg) = rx.recv() => {
                        if ws.send(out_msg).await.is_err() {
                            break;
                        }
                    }
                    incoming = ws.next() => {
                        let Some(Ok(msg)) = incoming else {
                            break;
                        };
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
                                let (env_id, sys_acc, inst_id, dir, sup_int, sup_del) = {
                                    let g = st.lock().unwrap();
                                    (
                                        g.env_id.clone(),
                                        g.system_account.clone(),
                                        g.instance_id.clone(),
                                        g.canonical_directory.clone(),
                                        g.supports_interrupt,
                                        g.supports_delegation,
                                    )
                                };
                                let resp = if req.action == TARGET_ACTION_LIST_INSTANCES {
                                    TargetResponse {
                                        bot_memory_proof: None,
                                        supports_bot_prompt: false,
                                        message_type: TARGET_RESPONSE_TYPE.into(),
                                        request_id: req.request_id,
                                        environment_id: env_id,
                                        action: req.action,
                                        ok: true,
                                        instances: vec![TargetInstanceView {
                                            supports_bot_prompt: false,
                                            id: inst_id,
                                            tool: "opencode".into(),
                                            tool_label: "OpenCode".into(),
                                            system_account: sys_acc,
                                            status: "available".into(),
                                            supports_delegation: sup_del,
                                        }],
                                        instance_id: None,
                                        directory: None,
                                        canonical_directory: None,
                                        models: Vec::new(),
                                        interactions: Vec::new(),
                                        supports_interrupt: sup_int,
                                        supports_delegation: sup_del,
                                        capabilities: None,
                                        error: None,
                                    }
                                } else {
                                    TargetResponse {
                                        bot_memory_proof: None,
                                        supports_bot_prompt: false,
                                        message_type: TARGET_RESPONSE_TYPE.into(),
                                        request_id: req.request_id,
                                        environment_id: env_id.clone(),
                                        action: TARGET_ACTION_CHECK_DIRECTORY.into(),
                                        ok: true,
                                        instances: Vec::new(),
                                        instance_id: req.instance_id,
                                        directory: req.directory,
                                        canonical_directory: Some(dir),
                                        models: default_test_models(),
                                        interactions: vec!["permission".into()],
                                        supports_interrupt: sup_int,
                                        supports_delegation: sup_del,
                                        capabilities: Some(default_test_capability_projection(
                                            &inst_id,
                                            last_connected_generation(&env_id),
                                            sup_int,
                                        )),
                                        error: None,
                                    }
                                };
                                let _ = ws
                                    .send(WsMessage::Text(serde_json::to_string(&resp).unwrap().into()))
                                    .await;
                            }
                            Some(DELEGATION_SUBMIT_TYPE) => {
                                let submit: DelegationSubmit = serde_json::from_value(val).unwrap();
                                let (env_id, sup_int, sup_del) = {
                                    let g = st.lock().unwrap();
                                    (g.env_id.clone(), g.supports_interrupt, g.supports_delegation)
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
                                    supports_interrupt: sup_int,
                                    supports_delegation: sup_del,
                                };
                                let _ = ws
                                    .send(WsMessage::Text(serde_json::to_string(&ack).unwrap().into()))
                                    .await;
                            }
                            Some(CHAT_SUBMIT_TYPE) => {
                                let submit: clowder_protocol::ChatSubmit =
                                    serde_json::from_value(val).unwrap();
                                let (env_id, sup_int) = {
                                    let mut g = st.lock().unwrap();
                                    g.received_chat_submits.push(submit.clone());
                                    (g.env_id.clone(), g.supports_interrupt)
                                };
                                let ack = ChatAck {
                                    message_type: CHAT_ACK_TYPE.into(),
                                    request_id: submit.request_id,
                                    session_id: submit.session_id,
                                    environment_id: env_id,
                                    ok: true,
                                    error: None,
                                    interactions: vec!["permission".into()],
                                    supports_interrupt: sup_int,
                                    capabilities: None,
                                };
                                let _ = ws
                                    .send(WsMessage::Text(serde_json::to_string(&ack).unwrap().into()))
                                    .await;
                            }
                            Some(CHAT_STOP_TYPE) => {
                                let stop: clowder_protocol::ChatStop =
                                    serde_json::from_value(val).unwrap();
                                let (hold, outcome) = {
                                    let mut g = st.lock().unwrap();
                                    g.received_chat_stops.push(stop.clone());
                                    (g.chat_stop_hold, g.chat_stop_outcome)
                                };
                                if !hold {
                                    let ack = clowder_protocol::ChatStopAck {
                                        message_type: clowder_protocol::CHAT_STOP_ACK_TYPE.into(),
                                        request_id: stop.request_id,
                                        session_id: stop.session_id,
                                        environment_id: stop.environment_id,
                                        connection_generation: stop.connection_generation,
                                        expected_system_account: stop.expected_system_account,
                                        ok: outcome == clowder_protocol::StopOutcome::Accepted,
                                        outcome,
                                    };
                                    let _ = ws
                                        .send(WsMessage::Text(
                                            serde_json::to_string(&ack).unwrap().into(),
                                        ))
                                        .await;
                                }
                            }
                            Some(DELEGATION_CANCEL_TYPE) => {
                                let cancel: DelegationCancel =
                                    serde_json::from_value(val).unwrap();
                                let (hold, outcome, error) = {
                                    let mut g = st.lock().unwrap();
                                    g.received_delegation_cancels.push(cancel.clone());
                                    (g.cancel_hold, g.cancel_outcome, g.cancel_error.clone())
                                };
                                if !hold {
                                    let ok = outcome != DelegationCancelAckOutcome::Rejected;
                                    let ack = DelegationCancelAck {
                                        message_type: DELEGATION_CANCEL_ACK_TYPE.into(),
                                        cancel_id: cancel.cancel_id,
                                        delegation_id: cancel.delegation_id,
                                        environment_id: cancel.environment_id,
                                        connection_generation: cancel.connection_generation,
                                        ok,
                                        outcome,
                                        error: if ok { None } else { error.or_else(|| Some("query_failed".into())) },
                                    };
                                    let _ = ws
                                        .send(WsMessage::Text(
                                            serde_json::to_string(&ack).unwrap().into(),
                                        ))
                                        .await;
                                }
                            }
                            Some(DELEGATION_SYNC_REQUEST_TYPE) => {
                                let req: DelegationSyncRequest =
                                    serde_json::from_value(val).unwrap();
                                let done = DelegationSyncDone {
                                    message_type: DELEGATION_SYNC_DONE_TYPE.into(),
                                    environment_id: req.environment_id,
                                    connection_generation: req.connection_generation,
                                    expected_system_account: req.expected_system_account,
                                    delegations: req
                                        .delegations
                                        .into_iter()
                                        .map(|c| DelegationSyncStatus {
                                            receipt: None,
                                            delegation_id: c.delegation_id,
                                            child_confirmed: c.child_confirmed,
                                            sync_state: DelegationSyncState::NeedsVerification,
                                            authoritative_state: None,
                                            reason: Some(
                                                DelegationVerificationReason::DaemonRestarted,
                                            ),
                                            supports_delegation: true,
                                        })
                                        .collect(),
                                };
                                let _ = ws
                                    .send(WsMessage::Text(
                                        serde_json::to_string(&done).unwrap().into(),
                                    ))
                                    .await;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });
        Self { state, tx, handle }
    }

    fn send_json<T: serde::Serialize>(&self, frame: &T) {
        let text = serde_json::to_string(frame).unwrap();
        self.tx.send(WsMessage::Text(text.into())).unwrap();
    }

    // Test helper taking flat delegation terminal frame fields.
    #[allow(clippy::too_many_arguments)]
    fn send_delegation_terminal(
        &self,
        delegation_id: &str,
        child_request_id: &str,
        child_session_id: &str,
        env_id: &str,
        generation: u64,
        daemon_seq: u64,
        state: DelegationTerminalState,
    ) {
        let frame = DelegationEventFrame {
            message_type: DELEGATION_EVENT_TYPE.into(),
            delegation_id: delegation_id.to_owned(),
            child_request_id: child_request_id.to_owned(),
            child_session_id: child_session_id.to_owned(),
            environment_id: env_id.to_owned(),
            connection_generation: generation,
            daemon_seq,
            event_id: format!("{child_request_id}:{daemon_seq}"),
            event: DelegationEventData::Terminal {
                state,
                error_code: if state == DelegationTerminalState::Failed {
                    Some("query_failed".into())
                } else {
                    None
                },
                summary: None,
            },
        };
        self.send_json(&frame);
    }

    fn send_chat_terminal(
        &self,
        session_id: &str,
        request_id: &str,
        env_id: &str,
        daemon_seq: u64,
        status: &str,
    ) {
        let frame = clowder_protocol::ChatEventFrame {
            message_type: clowder_protocol::CHAT_EVENT_TYPE.into(),
            request_id: request_id.to_owned(),
            environment_id: env_id.to_owned(),
            session_id: session_id.to_owned(),
            event_id: Some(format!("{request_id}:{daemon_seq}")),
            daemon_seq: Some(daemon_seq),
            event: clowder_protocol::ChatEventData::Terminal {
                status: status.to_owned(),
                error: None,
            },
        };
        self.send_json(&frame);
    }
}

async fn login_browser(
    server: &TestServer,
    client: &reqwest::Client,
    username: &str,
    password: &str,
) -> (String, String) {
    let login_resp = client
        .post(server.url("/api/auth/login"))
        .header("Origin", server.origin())
        .json(&json!({ "username": username, "password": password }))
        .send()
        .await
        .unwrap();
    assert_eq!(login_resp.status(), 200);
    let cookie = login_resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body: Value = login_resp.json().await.unwrap();
    let csrf = body["csrf_token"].as_str().unwrap().to_owned();
    (cookie, csrf)
}

// Test helper taking flat HTTP delegation creation parameters.
#[allow(clippy::too_many_arguments)]
async fn http_create_delegation_running(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    parent_session_id: &str,
    env_id: &str,
    system_account: &str,
    idem_key: &str,
    task_text: &str,
) -> Value {
    let resp = client
        .post(server.url("/api/delegations"))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .header("Idempotency-Key", idem_key)
        .json(&json!({
            "parent_session_id": parent_session_id,
            "target": target_body(env_id, system_account, "/work"),
            "task_text": task_text,
            "references": [],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 202, "create delegation failed: {resp:?}");
    resp.json().await.unwrap()
}

async fn http_takeover(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    delegation_id: &str,
    expected_epoch: i64,
) -> (reqwest::StatusCode, Value) {
    let resp = client
        .post(server.url(&format!("/api/delegations/{delegation_id}/takeover")))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .json(&json!({ "expected_controller_epoch": expected_epoch }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    (status, body)
}

// Test helper taking flat HTTP cancel request parameters.
#[allow(clippy::too_many_arguments)]
async fn http_cancel(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    delegation_id: &str,
    idem_key: &str,
    scope: &str,
    expected_epoch: i64,
) -> (reqwest::StatusCode, Value) {
    let resp = client
        .post(server.url(&format!("/api/delegations/{delegation_id}/cancel")))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .header("Idempotency-Key", idem_key)
        .json(&json!({
            "scope": scope,
            "expected_controller_epoch": expected_epoch,
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    (status, body)
}

// Test helper taking flat HTTP continuation turn parameters.
#[allow(clippy::too_many_arguments)]
async fn http_send_continuation_turn(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    child_session_id: &str,
    request_id: &str,
    generation: u64,
    controller_epoch: i64,
    text: &str,
) -> (reqwest::StatusCode, Value) {
    let resp = client
        .post(server.url("/api/sessions"))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .header("X-Controller-Epoch", controller_epoch.to_string())
        .json(&json!({
            "request_id": request_id,
            "session_id": child_session_id,
            "connection_generation": generation,
            "text": text,
            "references": [],
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    (status, body)
}

async fn http_get_tree(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    delegation_id: &str,
) -> Value {
    let resp = client
        .get(server.url(&format!("/api/delegations/{delegation_id}/tree")))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    resp.json().await.unwrap()
}

fn db_query_i64(db: &Path, sql: &str, param: &str) -> i64 {
    let conn = Connection::open(db).unwrap();
    conn.query_row(sql, params![param], |r| r.get(0)).unwrap()
}

fn db_query_str(db: &Path, sql: &str, param: &str) -> String {
    let conn = Connection::open(db).unwrap();
    conn.query_row(sql, params![param], |r| r.get(0)).unwrap()
}

fn db_target_outcome_error(
    db: &Path,
    cancel_id: &str,
    delegation_id: &str,
) -> (String, Option<String>) {
    let conn = Connection::open(db).unwrap();
    conn.query_row(
        "SELECT outcome, error_code FROM cancel_operation_targets WHERE cancel_id = ?1 AND delegation_id = ?2",
        params![cancel_id, delegation_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn db_cancel_status(db: &Path, cancel_id: &str) -> String {
    db_query_str(
        db,
        "SELECT status FROM cancel_operations WHERE cancel_id = ?1",
        cancel_id,
    )
}

fn db_delegation_state(db: &Path, delegation_id: &str) -> String {
    db_query_str(
        db,
        "SELECT state FROM delegations WHERE id = ?1",
        delegation_id,
    )
}

fn db_seed_queued_supplement(
    db: &Path,
    queue_id: &str,
    delegation_id: &str,
    child_session_id: &str,
    seq: i64,
    state: &str,
) {
    let conn = Connection::open(db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    let materialized_req = (state == "materialized").then(|| {
        let req_id = format!("req_mat_{seq:02}_0123456789abcd");
        let env_id: String = conn
            .query_row(
                "SELECT environment_id FROM chat_sessions WHERE id = ?1",
                params![child_session_id],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO chat_requests (
                request_id, session_id, account_id, environment_id, instance_id,
                directory, canonical_directory, provider_id, model_id, variant,
                text, references_json, state, attempt_id, created_at, updated_at
             ) VALUES (
                ?1, ?2, 1, ?3, 'opencode-work', '/work', '/work',
                'anthropic', 'claude-sonnet', '', 'mat', '[]', 'accepted',
                ?4, 100, 100
             )",
            params![req_id, child_session_id, env_id, format!("att_{req_id}")],
        )
        .unwrap();
        req_id
    });
    conn.execute(
        "INSERT INTO queued_supplements (
            queue_id, account_id, delegation_id, child_session_id, seq,
            controller_kind, controller_id, controller_epoch, idempotency_key,
            text, state, materialized_request_id, error_code, created_at, updated_at
         ) VALUES (
            ?1, 1, ?2, ?3, ?4,
            'http_browser', 'account:1', 2, ?5,
            'queued follow-up', ?6, ?7, NULL, 100, 100
         )",
        params![
            queue_id,
            delegation_id,
            child_session_id,
            seq,
            format!("idem-{queue_id}"),
            state,
            materialized_req,
        ],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn db_seed_descendant_delegation(
    db: &Path,
    id: &str,
    parent_delegation_id: &str,
    parent_session_id: &str,
    root_delegation_id: &str,
    depth: i64,
    env_id: &str,
    system_account: &str,
    generation: u64,
    child_request_id: &str,
    child_session_id: Option<&str>,
    state: &str,
    controller_kind: &str,
    controller_id: &str,
    controller_epoch: i64,
    created_at: i64,
) {
    let conn = Connection::open(db).unwrap();
    conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
    let reserved_sid = child_session_id
        .map(str::to_owned)
        .unwrap_or_else(|| format!("ses_res_{}", &id[id.len().saturating_sub(16)..]));
    if let Some(csid) = child_session_id {
        conn.execute(
            "INSERT OR IGNORE INTO chat_sessions
                (id, account_id, environment_id, instance_id, directory, canonical_directory,
                 provider_id, model_id, variant, created_at, updated_at, bot_id, bot_snapshot)
             VALUES (?1, 1, ?2, 'opencode-work', '/work', '/work', 'anthropic', 'claude-sonnet', '', ?3, ?3, NULL, NULL)",
            params![csid, env_id, created_at],
        )
        .unwrap();
    }
    let confirmed_at = child_session_id.map(|_| created_at);
    let is_terminal = matches!(state, "succeeded" | "failed" | "cancelled" | "incomplete");
    let terminal_at = is_terminal.then_some(created_at);
    let result_delivery_state = if is_terminal { "pending" } else { "none" };
    let result_event_id = is_terminal.then(|| format!("{id}:result"));
    let needs_ver = i64::from(state == "uncertain");
    let uncertain_reason = (state == "uncertain").then_some("daemon_restarted");
    conn.execute(
        "INSERT INTO delegations (
            id, account_id, parent_session_id, parent_delegation_id, root_delegation_id,
            depth, caller_kind, caller_id, parent_environment_id, request_key, fingerprint,
            target_environment_id, target_instance_id, target_system_account, target_directory,
            target_canonical_directory, target_provider_id, target_model_id, target_variant,
            task_text, references_json, child_request_id, reserved_child_session_id,
            child_session_id, child_confirmed_at, target_connection_generation, state,
            uncertain_reason, needs_verification, error_code, result_delivery_state,
            result_event_id, result_summary_json, result_delivered_at, last_event_seq,
            last_daemon_seq, controller_kind, controller_id, controller_epoch,
            created_at, updated_at, terminal_at
         ) VALUES (
            ?1, 1, ?2, ?3, ?4,
            ?5, 'parent_session', ?2, ?6, ?7, ?8,
            ?6, 'opencode-work', ?9, '/work',
            '/work', 'anthropic', 'claude-sonnet', '',
            'descendant task', '[]', ?10, ?11,
            ?12, ?13, ?14, ?15,
            ?16, ?17, NULL, ?23,
            ?24, NULL, NULL, 0,
            0, ?18, ?19, ?20,
            ?21, ?21, ?22
         )",
        params![
            id,
            parent_session_id,
            parent_delegation_id,
            root_delegation_id,
            depth,
            env_id,
            format!("rk-{id}"),
            "a".repeat(64),
            system_account,
            child_request_id,
            reserved_sid,
            child_session_id,
            confirmed_at,
            i64::try_from(generation).unwrap(),
            state,
            uncertain_reason,
            needs_ver,
            controller_kind,
            controller_id,
            controller_epoch,
            created_at,
            terminal_at,
            result_delivery_state,
            result_event_id,
        ],
    )
    .unwrap();
}

async fn wait_until<F>(mut predicate: F, label: &str)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if predicate() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for: {label}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

// #1: current_turn != child != tree
#[tokio::test]
async fn current_child_tree_cancel_scopes_differ() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s1", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c01_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // Depth-1 root D
    let d_json = http_create_delegation_running(
        &server, &client, &cookie, &csrf, parent_sid, &env_id, "alice", "rk-c01-d", "root D",
    )
    .await;
    let d_id = d_json["delegation_id"].as_str().unwrap().to_owned();
    let d_child_sid = d_json["child_session_id"].as_str().unwrap().to_owned();
    let (ts, _) = http_takeover(&server, &client, &cookie, &csrf, &d_id, 1).await;
    assert_eq!(ts, 200);

    // Depth-2 child C and depth-3 grandchild G (un-taken-over under ParentSession)
    let c_id = "dlg_c01_child_0123456789abcd";
    let c_sid = "ses_c01_child_0123456789abcd";
    let g_id = "dlg_c01_grand_0123456789abcd";
    let g_sid = "ses_c01_grand_0123456789abcd";
    db_seed_descendant_delegation(
        &fixture.db,
        c_id,
        &d_id,
        &d_child_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c01_child_0123456789abc",
        Some(c_sid),
        "running",
        "parent_session",
        &d_child_sid,
        1,
        200,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        g_id,
        c_id,
        c_sid,
        &d_id,
        3,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c01_grand_0123456789abc",
        Some(g_sid),
        "running",
        "parent_session",
        c_sid,
        1,
        201,
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c01_d_0123456789abcdef01",
        &d_id,
        &d_child_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c01_c_0123456789abcdef01",
        c_id,
        c_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c01_g_0123456789abcdef01",
        g_id,
        g_sid,
        1,
        "queued",
    );

    // 1. Continuation turn on D -> current_turn sends ONLY chat_stop (0 delegation_cancel),
    //    writes exclusive chat_events stop_requested, does NOT touch queued or C/G.
    let cont_req = "req_c01_cont_0123456789abcde";
    let (cs, _) = http_send_continuation_turn(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_child_sid,
        cont_req,
        ready.connection_generation.unwrap(),
        2,
        "cont 1",
    )
    .await;
    assert_eq!(cs, 202);

    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-c01-ct",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    assert_eq!(b1["scope"], "current_turn");
    assert_eq!(b1["target_turn_kind"], "continuation_turn");
    assert_eq!(b1["terminates_delegation_on_interrupt"], false);
    assert_eq!(b1["cancelled_supplements_count"], 0);
    assert_eq!(b1["targets"].as_array().unwrap().len(), 1);
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 1);
    assert_eq!(
        daemon
            .state
            .lock()
            .unwrap()
            .received_delegation_cancels
            .len(),
        0
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c01_d_0123456789abcdef01"
        ),
        "queued"
    );
    let can_ct_id = b1["cancel_id"].as_str().unwrap().to_owned();
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_requested'",
            &format!("cancel:{can_ct_id}:stop_requested"),
        ),
        1
    );

    // Finish continuation turn so D is clear.
    daemon.send_chat_terminal(&d_child_sid, cont_req, &env_id, 1, "interrupted");
    wait_until(
        || db_cancel_status(&fixture.db, &can_ct_id) == "confirmed",
        "ct confirmed",
    )
    .await;

    // 2. child cancel on C (after takeover of C -> epoch 2) affects ONLY C (not G), clears C's queued only, 0 chat_stop.
    let (ts_c, _) = http_takeover(&server, &client, &cookie, &csrf, c_id, 1).await;
    assert_eq!(ts_c, 200);
    let (st2, b2) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        c_id,
        "idem-c01-child",
        "child",
        2,
    )
    .await;
    assert_eq!(st2, 202);
    assert_eq!(b2["scope"], "child");
    assert_eq!(b2["target_turn_kind"], Value::Null);
    assert_eq!(b2["terminates_delegation_on_interrupt"], Value::Null);
    assert_eq!(b2["cancelled_supplements_count"], 1);
    assert_eq!(b2["targets"].as_array().unwrap().len(), 1);
    assert_eq!(b2["targets"][0]["delegation_id"], c_id);
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 1);
    assert_eq!(
        daemon
            .state
            .lock()
            .unwrap()
            .received_delegation_cancels
            .len(),
        1
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c01_c_0123456789abcdef01"
        ),
        "cancelled"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c01_g_0123456789abcdef01"
        ),
        "queued"
    );

    // 3. tree cancel on D (reset C to un-taken-over or test D2 tree with 3 unfenced nodes) -> cancels all 3 nodes & clears all queued.
    let d2_json = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c01-d2",
        "root D2",
    )
    .await;
    let d2_id = d2_json["delegation_id"].as_str().unwrap().to_owned();
    let d2_sid = d2_json["child_session_id"].as_str().unwrap().to_owned();
    let (ts2, _) = http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1).await;
    assert_eq!(ts2, 200);
    let c2_id = "dlg_c01_c2_0123456789abcdef0";
    let c2_sid = "ses_c01_c2_0123456789abcdef0";
    let g2_id = "dlg_c01_g2_0123456789abcdef0";
    let g2_sid = "ses_c01_g2_0123456789abcdef0";
    db_seed_descendant_delegation(
        &fixture.db,
        c2_id,
        &d2_id,
        &d2_sid,
        &d2_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c01_c2_0123456789abcdef",
        Some(c2_sid),
        "running",
        "parent_session",
        &d2_sid,
        1,
        210,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        g2_id,
        c2_id,
        c2_sid,
        &d2_id,
        3,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c01_g2_0123456789abcdef",
        Some(g2_sid),
        "running",
        "parent_session",
        c2_sid,
        1,
        211,
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c01_d2_0123456789abcdef0",
        &d2_id,
        &d2_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c01_c2_0123456789abcdef0",
        c2_id,
        c2_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c01_g2_0123456789abcdef0",
        g2_id,
        g2_sid,
        1,
        "queued",
    );

    let before_cancels = daemon
        .state
        .lock()
        .unwrap()
        .received_delegation_cancels
        .len();
    let (st3, b3) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c01-tree",
        "tree",
        2,
    )
    .await;
    assert_eq!(st3, 202);
    assert_eq!(b3["scope"], "tree");
    assert_eq!(b3["cancelled_supplements_count"], 3);
    assert_eq!(b3["targets"].as_array().unwrap().len(), 3);
    let sent_tree: Vec<DelegationCancel> =
        daemon.state.lock().unwrap().received_delegation_cancels[before_cancels..].to_vec();
    assert_eq!(sent_tree.len(), 3);
    assert!(
        sent_tree
            .iter()
            .all(|f| f.scope == DelegationCancelScope::Tree
                && f.cancel_id == b3["cancel_id"].as_str().unwrap())
    );

    daemon.handle.abort();
}

// #2: accepted != terminal and converges only on authoritative terminal
#[tokio::test]
async fn cancel_accepted_is_not_terminal_and_converges_only_on_authoritative_terminal() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s2", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c02_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // A. Premature delegation_cancel_ack(Cancelled) must NEVER forge terminal state!
    daemon.state.lock().unwrap().cancel_outcome = DelegationCancelAckOutcome::Cancelled;
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c02-d1",
        "task 1",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_creq = d1["child_request_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c02-1",
        "child",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    assert_eq!(b1["status"], "accepted");
    assert_eq!(b1["targets"][0]["outcome"], "cancelling");
    assert_eq!(db_delegation_state(&fixture.db, &d1_id), "running");
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
            &format!("{d1_id}:result")
        ),
        0
    );

    // Authoritative Terminal(Cancelled) converges D1 and projects <id>:result once.
    daemon.send_delegation_terminal(
        &d1_id,
        &d1_creq,
        &d1_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    let can1 = b1["cancel_id"].as_str().unwrap().to_owned();
    wait_until(
        || db_cancel_status(&fixture.db, &can1) == "confirmed",
        "d1 cancel confirmed",
    )
    .await;
    assert_eq!(db_delegation_state(&fixture.db, &d1_id), "cancelled");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("cancelled".into(), None)
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
            &format!("{d1_id}:result")
        ),
        1
    );

    // B. Natural Terminal(Succeeded) arriving while cancelling keeps succeeded & sets target already_terminal.
    daemon.state.lock().unwrap().cancel_outcome = DelegationCancelAckOutcome::Cancelling;
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c02-d2",
        "task 2",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_creq = d2["child_request_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );

    let (st2, b2) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c02-2",
        "child",
        2,
    )
    .await;
    assert_eq!(st2, 202);
    let can2 = b2["cancel_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &d2_id,
        &d2_creq,
        &d2_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || db_cancel_status(&fixture.db, &can2) == "confirmed",
        "d2 cancel confirmed",
    )
    .await;
    assert_eq!(db_delegation_state(&fixture.db, &d2_id), "succeeded");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can2, &d2_id),
        ("already_terminal".into(), None)
    );

    // C. chat_stop_ack(Accepted) on initial turn leaves D3 running (202, 0 parent result) until Terminal.
    let d3 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c02-d3",
        "task 3",
    )
    .await;
    let d3_id = d3["delegation_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d3_id, 1)
            .await
            .0,
        200
    );
    let (st3, b3) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d3_id,
        "idem-c02-3",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st3, 202);
    assert_eq!(b3["status"], "accepted");
    assert_eq!(b3["targets"][0]["outcome"], "cancelling");
    assert_eq!(db_delegation_state(&fixture.db, &d3_id), "running");
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
            &format!("{d3_id}:result")
        ),
        0
    );

    daemon.handle.abort();
}

// #3: child cancels queued only; continuation current_turn leaves queued & allows future continuations
#[tokio::test]
async fn child_cancel_cancels_queued_supplements_but_not_future_continuations() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s3", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c03_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // D1: child cancel cancels ONLY `queued`, preserves `materialized`, `dispatching`, `uncertain`.
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c03-d1",
        "d1",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    db_seed_queued_supplement(
        &fixture.db,
        "que_c03_q1_0123456789abcdef0",
        &d1_id,
        &d1_csid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c03_q2_0123456789abcdef0",
        &d1_id,
        &d1_csid,
        2,
        "materialized",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c03_q3_0123456789abcdef0",
        &d1_id,
        &d1_csid,
        3,
        "dispatching",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c03_q4_0123456789abcdef0",
        &d1_id,
        &d1_csid,
        4,
        "uncertain",
    );

    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c03-child",
        "child",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    assert_eq!(b1["cancelled_supplements_count"], 1);
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c03_q1_0123456789abcdef0"
        ),
        "cancelled"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c03_q2_0123456789abcdef0"
        ),
        "materialized"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c03_q3_0123456789abcdef0"
        ),
        "dispatching"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c03_q4_0123456789abcdef0"
        ),
        "uncertain"
    );

    // D2: continuation current_turn leaves queued untouched, keeps D2 non-terminal, allows next continuation.
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c03-d2",
        "d2",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c03_d2_0123456789abcdef0",
        &d2_id,
        &d2_csid,
        1,
        "queued",
    );

    let req1 = "req_c03_cont1_0123456789abcd";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d2_csid,
            req1,
            ready.connection_generation.unwrap(),
            2,
            "turn 1"
        )
        .await
        .0,
        202
    );
    let (st2, b2) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c03-ct",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st2, 202);
    assert_eq!(b2["target_turn_kind"], "continuation_turn");
    assert_eq!(b2["terminates_delegation_on_interrupt"], false);
    assert_eq!(b2["cancelled_supplements_count"], 0);
    let can2 = b2["cancel_id"].as_str().unwrap().to_owned();
    daemon.send_chat_terminal(&d2_csid, req1, &env_id, 1, "interrupted");
    wait_until(
        || db_cancel_status(&fixture.db, &can2) == "confirmed",
        "ct confirmed",
    )
    .await;
    assert_eq!(db_delegation_state(&fixture.db, &d2_id), "running");
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c03_d2_0123456789abcdef0"
        ),
        "queued"
    );

    // Next continuation turn succeeds!
    let req2 = "req_c03_cont2_0123456789abcd";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d2_csid,
            req2,
            ready.connection_generation.unwrap(),
            2,
            "turn 2"
        )
        .await
        .0,
        202
    );

    daemon.handle.abort();
}

// #4: tree cancel skips taken-over child subtree with epoch_fenced
#[tokio::test]
async fn tree_cancel_skips_taken_over_child_with_epoch_fenced() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s4", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c04_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d = http_create_delegation_running(
        &server, &client, &cookie, &csrf, parent_sid, &env_id, "alice", "rk-c04-d", "root",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_sid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let c1_id = "dlg_c04_c1_0123456789abcdef0";
    let c1_sid = "ses_c04_c1_0123456789abcdef0";
    let c1_creq = "creq_c04_c1_0123456789abcdef";
    let c2_id = "dlg_c04_c2_0123456789abcdef0";
    let c2_sid = "ses_c04_c2_0123456789abcdef0";
    let g2_id = "dlg_c04_g2_0123456789abcdef0";
    let g2_sid = "ses_c04_g2_0123456789abcdef0";
    db_seed_descendant_delegation(
        &fixture.db,
        c1_id,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        c1_creq,
        Some(c1_sid),
        "running",
        "parent_session",
        &d_sid,
        1,
        200,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        c2_id,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c04_c2_0123456789abcdef",
        Some(c2_sid),
        "running",
        "http_browser",
        "account:1",
        2,
        201,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        g2_id,
        c2_id,
        c2_sid,
        &d_id,
        3,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c04_g2_0123456789abcdef",
        Some(g2_sid),
        "running",
        "parent_session",
        c2_sid,
        1,
        202,
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c04_d_0123456789abcdef01",
        &d_id,
        &d_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c04_c1_0123456789abcdef0",
        c1_id,
        c1_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c04_c2_0123456789abcdef0",
        c2_id,
        c2_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c04_g2_0123456789abcdef0",
        g2_id,
        g2_sid,
        1,
        "queued",
    );

    let (st, body) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-c04-tree",
        "tree",
        2,
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(body["status"], "accepted");
    assert_eq!(body["cancelled_supplements_count"], 2);
    let can_id = body["cancel_id"].as_str().unwrap().to_owned();
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_id, &d_id),
        ("cancelling".into(), None)
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_id, c1_id),
        ("cancelling".into(), None)
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_id, c2_id),
        ("epoch_fenced".into(), Some("epoch_fenced".into()))
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_id, g2_id),
        ("epoch_fenced".into(), Some("epoch_fenced".into()))
    );

    // 0 frames, 0 delegation_events, 0 queued changes for C2 & G2.
    let sent_ids: Vec<String> = daemon
        .state
        .lock()
        .unwrap()
        .received_delegation_cancels
        .iter()
        .map(|c| c.delegation_id.clone())
        .collect();
    assert_eq!(sent_ids.len(), 2);
    assert!(sent_ids.contains(&d_id) && sent_ids.contains(&c1_id.to_owned()));
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
            c2_id
        ),
        0
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
            g2_id
        ),
        0
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c04_c2_0123456789abcdef0"
        ),
        "queued"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c04_g2_0123456789abcdef0"
        ),
        "queued"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c04_d_0123456789abcdef01"
        ),
        "cancelled"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c04_c1_0123456789abcdef0"
        ),
        "cancelled"
    );

    // Converge D and C1 -> status becomes partially_confirmed!
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_sid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    daemon.send_delegation_terminal(
        c1_id,
        c1_creq,
        c1_sid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_cancel_status(&fixture.db, &can_id) == "partially_confirmed",
        "partially_confirmed",
    )
    .await;

    daemon.handle.abort();
}

// #5: submitting cancel is immediate without wire frame (child/tree); current_turn -> 409
#[tokio::test]
async fn submitting_cancel_is_immediate_without_frame() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s5", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c05_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // Seed root delegation in submitting state under Browser epoch 2.
    let sub_id = "dlg_c05_sub_0123456789abcdef";
    let sub_creq = "creq_c05_sub_0123456789abcde";
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO delegations (
                id, account_id, parent_session_id, parent_delegation_id, root_delegation_id,
                depth, caller_kind, caller_id, parent_environment_id, request_key, fingerprint,
                target_environment_id, target_instance_id, target_system_account, target_directory,
                target_canonical_directory, target_provider_id, target_model_id, target_variant,
                task_text, references_json, child_request_id, reserved_child_session_id,
                child_session_id, child_confirmed_at, target_connection_generation, state,
                uncertain_reason, needs_verification, error_code, result_delivery_state,
                result_event_id, result_summary_json, result_delivered_at, last_event_seq,
                last_daemon_seq, controller_kind, controller_id, controller_epoch,
                created_at, updated_at, terminal_at
             ) VALUES (
                ?1, 1, ?2, NULL, ?1,
                1, 'http_browser', 'account:1', NULL, 'rk-c05-sub', ?3,
                ?4, 'opencode-work', 'alice', '/work',
                '/work', 'anthropic', 'claude-sonnet', '',
                'submitting task', '[]', ?5, 'ses_c05_res_0123456789abcdef',
                NULL, NULL, ?6, 'submitting',
                NULL, 0, NULL, 'none',
                NULL, NULL, NULL, 0,
                0, 'http_browser', 'account:1', 2,
                100, 100, NULL
             )",
            params![
                sub_id,
                parent_sid,
                "a".repeat(64),
                env_id,
                sub_creq,
                i64::try_from(ready.connection_generation.unwrap()).unwrap()
            ],
        )
        .unwrap();
    }

    // 1. current_turn on submitting -> 409 invalid_state_transition (0 writes, 0 frames).
    let (st_ct, b_ct) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        sub_id,
        "idem-c05-ct",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_ct, 409);
    assert_eq!(b_ct["error"], "invalid_state_transition");
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM cancel_operations WHERE target_delegation_id = ?1",
            sub_id
        ),
        0
    );

    // 2. child on submitting -> immediate 200 confirmed/cancelled, 0 frames, single parent result projection!
    let (st_ch, b_ch) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        sub_id,
        "idem-c05-ch",
        "child",
        2,
    )
    .await;
    assert_eq!(st_ch, 200);
    assert_eq!(b_ch["status"], "confirmed");
    assert_eq!(b_ch["targets"][0]["outcome"], "cancelled");
    assert_eq!(db_delegation_state(&fixture.db, sub_id), "cancelled");
    assert_eq!(
        daemon
            .state
            .lock()
            .unwrap()
            .received_delegation_cancels
            .len(),
        0
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
            &format!("{sub_id}:result")
        ),
        1
    );

    // 3. Late submit_ack cannot resurrect cancelled delegation.
    daemon.send_json(&DelegationSubmitAck {
        message_type: DELEGATION_SUBMIT_ACK_TYPE.into(),
        delegation_id: sub_id.into(),
        child_request_id: sub_creq.into(),
        child_session_id: "ses_c05_res_0123456789abcdef".into(),
        environment_id: env_id.clone(),
        connection_generation: ready.connection_generation.unwrap(),
        ok: true,
        error: None,
        interactions: vec![],
        supports_interrupt: true,
        supports_delegation: true,
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(db_delegation_state(&fixture.db, sub_id), "cancelled");

    daemon.handle.abort();
}

// #6: offline / revoked / generation_mismatch / uncertain -> sealed unconfirmed; !supports_interrupt -> 422
#[tokio::test]
async fn offline_uncertain_cancel_is_unconfirmed() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s6", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let mut beh = CancelDaemonBehavior::new(&env_id, "alice");
    beh.supports_interrupt = false;
    let daemon = CancelFakeDaemon::spawn(ws, beh);

    let parent_sid = "ses_c06_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // 1. Online with supports_interrupt = false -> current_turn fails closed 422 capability_unsupported!
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c06-d1",
        "no interrupt",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );
    let (st_cap, b_cap) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c06-cap",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_cap, 422);
    assert_eq!(b_cap["error"], "capability_unsupported");
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 0);

    // 2. Generation mismatch -> sealed unconfirmed(generation_mismatch), 0 frames, target_turn_kind=null, replay identical.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET target_connection_generation = ?1 WHERE id = ?2",
            params![
                i64::try_from(ready.connection_generation.unwrap() + 5).unwrap(),
                d1_id
            ],
        )
        .unwrap();
    }
    let (st_gen, b_gen) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c06-gen",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_gen, 202);
    assert_eq!(b_gen["status"], "unconfirmed");
    assert_eq!(b_gen["targets"][0]["outcome"], "unconfirmed");
    assert_eq!(b_gen["targets"][0]["error_code"], "generation_mismatch");
    assert_eq!(b_gen["target_turn_kind"], Value::Null);
    assert_eq!(b_gen["terminates_delegation_on_interrupt"], Value::Null);
    let (st_gen_r, b_gen_r) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c06-gen",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_gen_r, 202);
    assert_eq!(b_gen_r["idempotent_replay"], true);
    assert_eq!(b_gen_r["target_turn_kind"], Value::Null);

    // 3. Uncertain delegation -> sealed unconfirmed(delegation_uncertain), retains uncertain & needs_verification=1, 0 frames.
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c06-d2",
        "uncertain",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c06_u_0123456789abcdef01",
        &d2_id,
        &d2_csid,
        1,
        "queued",
    );
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET state = 'uncertain', uncertain_reason = 'daemon_restarted', needs_verification = 1 WHERE id = ?1",
            params![d2_id],
        )
        .unwrap();
    }
    let (st_u, b_u) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c06-unc-ct",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_u, 202);
    assert_eq!(b_u["targets"][0]["error_code"], "delegation_uncertain");
    assert_eq!(b_u["target_turn_kind"], Value::Null);
    assert_eq!(db_delegation_state(&fixture.db, &d2_id), "uncertain");
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT needs_verification FROM delegations WHERE id = ?1",
            &d2_id
        ),
        1
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c06_u_0123456789abcdef01"
        ),
        "queued"
    );
    // child on uncertain clears queued while keeping uncertain!
    let (st_uc, b_uc) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c06-unc-ch",
        "child",
        2,
    )
    .await;
    assert_eq!(st_uc, 202);
    assert_eq!(b_uc["cancelled_supplements_count"], 1);
    assert_eq!(db_delegation_state(&fixture.db, &d2_id), "uncertain");

    // 4. Offline environment -> sealed unconfirmed(environment_offline).
    let d3 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c06-d3",
        "offline",
    )
    .await;
    let d3_id = d3["delegation_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d3_id, 1)
            .await
            .0,
        200
    );
    // Disconnect daemon and restore D3 to running to test offline preflight.
    daemon.handle.abort();
    wait_until(
        || db_delegation_state(&fixture.db, &d3_id) == "uncertain",
        "disconnect uncertain",
    )
    .await;
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET state = 'running', uncertain_reason = NULL, needs_verification = 0 WHERE id = ?1",
            params![d3_id],
        )
        .unwrap();
    }
    let (st_off, b_off) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d3_id,
        "idem-c06-off",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_off, 202);
    assert_eq!(b_off["targets"][0]["outcome"], "unconfirmed");
    assert_eq!(b_off["targets"][0]["error_code"], "environment_offline");

    // 5. Revoked environment -> sealed unconfirmed(environment_revoked).
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE environment_identities SET status = 'revoked' WHERE environment_id = ?1",
            params![env_id],
        )
        .unwrap();
    }
    let (st_rev, b_rev) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d3_id,
        "idem-c06-rev",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_rev, 202);
    assert_eq!(b_rev["targets"][0]["outcome"], "unconfirmed");
    assert_eq!(b_rev["targets"][0]["error_code"], "environment_revoked");
}

// #7: late and duplicate cancel ACK no regression; only same-gen timeout cancel_unconfirmed upgrades
#[tokio::test]
async fn late_and_duplicate_cancel_ack_no_regression() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s7", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c07_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // 1. Live cancel -> cancelling -> duplicate / stale-gen / cross-env / post-terminal ACKs are strict no-op.
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c07-d1",
        "late ack 1",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_creq = d1["child_request_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );
    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c07-1",
        "child",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    let can1 = b1["cancel_id"].as_str().unwrap().to_owned();
    let events_before = db_query_i64(
        &fixture.db,
        "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'cancel_outcome'",
        &d1_id,
    );
    // Inject duplicate, stale-gen, and cross-env ACKs on WSS -> all no-op.
    for (ack_env, ack_gen, outcome, err) in [
        (
            env_id.as_str(),
            ready.connection_generation.unwrap(),
            DelegationCancelAckOutcome::Cancelling,
            None,
        ),
        (
            env_id.as_str(),
            ready
                .connection_generation
                .unwrap()
                .saturating_sub(1)
                .max(1),
            DelegationCancelAckOutcome::Rejected,
            Some("query_failed"),
        ),
        (
            "env_foreign_0123456789",
            ready.connection_generation.unwrap(),
            DelegationCancelAckOutcome::Rejected,
            Some("query_failed"),
        ),
    ] {
        if ack_gen == ready.connection_generation.unwrap()
            && ack_env == env_id.as_str()
            && outcome == DelegationCancelAckOutcome::Rejected
        {
            continue;
        }
        daemon.send_json(&DelegationCancelAck {
            message_type: DELEGATION_CANCEL_ACK_TYPE.into(),
            cancel_id: can1.clone(),
            delegation_id: d1_id.clone(),
            environment_id: ack_env.to_owned(),
            connection_generation: ack_gen,
            ok: err.is_none(),
            outcome,
            error: err.map(str::to_owned),
        });
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("cancelling".into(), None)
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'cancel_outcome'",
            &d1_id
        ),
        events_before
    );

    // Terminal arrives -> confirmed/cancelled; late Rejected ACK after terminal is strict no-op.
    daemon.send_delegation_terminal(
        &d1_id,
        &d1_creq,
        &d1_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_cancel_status(&fixture.db, &can1) == "confirmed",
        "can1 confirmed",
    )
    .await;
    daemon.send_json(&DelegationCancelAck {
        message_type: DELEGATION_CANCEL_ACK_TYPE.into(),
        cancel_id: can1.clone(),
        delegation_id: d1_id.clone(),
        environment_id: env_id.clone(),
        connection_generation: ready.connection_generation.unwrap(),
        ok: false,
        outcome: DelegationCancelAckOutcome::Rejected,
        error: Some("query_failed".into()),
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("cancelled".into(), None)
    );

    // 2. Same-generation timeout `unconfirmed(cancel_unconfirmed)` upgrades monotonically on late ACK & Terminal,
    //    while sealed `unconfirmed(environment_offline)` NEVER upgrades!
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c07-d2",
        "late ack 2",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_creq = d2["child_request_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );

    let can_to = "can_c07_to_0123456789abcdef0";
    let can_sealed = "can_c07_sl_0123456789abcdef0";
    {
        let conn = Connection::open(&fixture.db).unwrap();
        for (cid, key, err_code) in [
            (can_to, "idem-c07-to", "cancel_unconfirmed"),
            (can_sealed, "idem-c07-sl", "environment_offline"),
        ] {
            conn.execute(
                "INSERT INTO cancel_operations (cancel_id, account_id, root_delegation_id, target_delegation_id, scope, requested_by_controller_kind, requested_by_controller_id, expected_controller_epoch, idempotency_key, status, created_at, updated_at)
                 VALUES (?1, 1, ?2, ?2, 'child', 'http_browser', 'account:1', 2, ?3, 'unconfirmed', 200, 200)",
                params![cid, d2_id, key],
            ).unwrap();
            conn.execute(
                "INSERT INTO cancel_operation_targets (cancel_id, delegation_id, outcome, error_code, updated_at)
                 VALUES (?1, ?2, 'unconfirmed', ?3, 200)",
                params![cid, d2_id, err_code],
            ).unwrap();
        }
    }

    // Send live WSS late Cancelling ACK for both: ONLY `can_to` upgrades to cancelling; `can_sealed` stays sealed!
    for cid in [can_to, can_sealed] {
        daemon.send_json(&DelegationCancelAck {
            message_type: DELEGATION_CANCEL_ACK_TYPE.into(),
            cancel_id: cid.to_owned(),
            delegation_id: d2_id.clone(),
            environment_id: env_id.clone(),
            connection_generation: ready.connection_generation.unwrap(),
            ok: true,
            outcome: DelegationCancelAckOutcome::Cancelling,
            error: None,
        });
    }
    wait_until(
        || db_target_outcome_error(&fixture.db, can_to, &d2_id).0 == "cancelling",
        "timeout late ack upgrade",
    )
    .await;
    assert_eq!(db_cancel_status(&fixture.db, can_to), "accepted");
    assert_eq!(
        db_target_outcome_error(&fixture.db, can_sealed, &d2_id),
        ("unconfirmed".into(), Some("environment_offline".into()))
    );

    // Authoritative Terminal upgrades `can_to` to confirmed/cancelled, leaves `can_sealed` untouched!
    daemon.send_delegation_terminal(
        &d2_id,
        &d2_creq,
        &d2_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_cancel_status(&fixture.db, can_to) == "confirmed",
        "can_to terminal upgrade",
    )
    .await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, can_to, &d2_id),
        ("cancelled".into(), None)
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, can_sealed, &d2_id),
        ("unconfirmed".into(), Some("environment_offline".into()))
    );

    daemon.handle.abort();
}

// #8: restart seals unsettled cancels and NEVER resends frames on reconnect; GET /tree matches replay
#[tokio::test]
async fn cancel_restart_never_resends_only_query_converges() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s8", "alice").await;
    let (ws, _ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c08_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c08-d1",
        "restart task",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c08-1",
        "child",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    let can1 = b1["cancel_id"].as_str().unwrap().to_owned();
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("cancelling".into(), None)
    );

    // Hard stop server and abort old daemon connection.
    daemon.handle.abort();
    server.stop();

    // Restart server on same SQLite DB -> startup recovery seals cancel op to unconfirmed(delegation_uncertain).
    let server2 = fixture.start();
    assert_eq!(db_delegation_state(&fixture.db, &d1_id), "uncertain");
    assert_eq!(db_cancel_status(&fixture.db, &can1), "unconfirmed");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("unconfirmed".into(), Some("delegation_uncertain".into()))
    );

    // Reconnect daemon -> assert 0 auto-resent delegation_cancel or chat_stop frames!
    let (ws2, _ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let daemon2 = CancelFakeDaemon::spawn(ws2, CancelDaemonBehavior::new(&env_id, "alice"));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        daemon2
            .state
            .lock()
            .unwrap()
            .received_delegation_cancels
            .len(),
        0
    );
    assert_eq!(daemon2.state.lock().unwrap().received_chat_stops.len(), 0);

    // GET /tree and same-key idempotent replay agree 100%!
    let (cookie2, csrf2) =
        login_browser(&server2, &client, &fixture.username, &fixture.password).await;
    let tree = http_get_tree(&server2, &client, &cookie2, &d1_id).await;
    let tree_op = tree["tree"]["cancel_operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["cancel_id"] == can1)
        .unwrap();
    assert_eq!(tree_op["status"], "unconfirmed");
    assert_eq!(tree_op["targets"][0]["outcome"], "unconfirmed");

    let (st_r, b_r) = http_cancel(
        &server2,
        &client,
        &cookie2,
        &csrf2,
        &d1_id,
        "idem-c08-1",
        "child",
        2,
    )
    .await;
    assert_eq!(st_r, 202);
    assert_eq!(b_r["idempotent_replay"], true);
    assert_eq!(b_r["status"], "unconfirmed");
    assert_eq!(b_r["targets"][0]["outcome"], "unconfirmed");
    assert_eq!(b_r["targets"][0]["error_code"], "delegation_uncertain");
    assert_eq!(
        daemon2
            .state
            .lock()
            .unwrap()
            .received_delegation_cancels
            .len(),
        0
    );

    daemon2.handle.abort();
}

// #9: full auth/CSRF/Bearer/scope/owner/validation/epoch/idempotency/terminal matrix
#[tokio::test]
async fn cancel_idempotency_key_fingerprint_and_controller_epoch() {
    let fixture = Fixture::new();
    // Create second account (account_id = 2) for cross-account 404 check.
    {
        let store = Store::open_initialized(&fixture.db).unwrap();
        store.create_initial_account("bob", "hash", 50).ok();
    }
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s9", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c09_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c09-d1",
        "auth matrix",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_creq = d1["child_request_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    let url = server.url(&format!("/api/delegations/{d1_id}/cancel"));

    // 1. Anonymous -> 401 unauthenticated.
    let r_anon = client
        .post(&url)
        .json(&json!({"scope":"child","expected_controller_epoch":2}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_anon.status(), 401);
    assert_eq!(
        r_anon.json::<Value>().await.unwrap()["error"],
        "unauthenticated"
    );

    // Create Bearer tokens: (a) delegation only (missing control_stop), (b) control_stop only, (c) both!
    let (_tid_del, tok_del) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "del-only",
        json!(["delegation"]),
    )
    .await;
    let (_tid_stop, tok_stop) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "stop-only",
        json!(["control_stop"]),
    )
    .await;
    let (_tid_both, tok_both) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "both",
        json!(["delegation", "control_stop"]),
    )
    .await;

    // 2. Cookie + Bearer conflict -> 401 bearer_cookie_conflict.
    let r_conflict = client
        .post(&url)
        .header("Cookie", &cookie)
        .header("Authorization", format!("Bearer {tok_both}"))
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "idem-c09-bc")
        .json(&json!({"scope":"child","expected_controller_epoch":2}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_conflict.status(), 401);
    assert_eq!(
        r_conflict.json::<Value>().await.unwrap()["error"],
        "bearer_cookie_conflict"
    );

    // 3. Browser cross-origin & missing CSRF (strictly BEFORE Idempotency-Key and JSON parsing!).
    let r_xorig = client
        .post(&url)
        .header("Cookie", &cookie)
        .header("Origin", "https://evil.example")
        .header("X-CSRF-Token", &csrf)
        .body("not-even-json")
        .send()
        .await
        .unwrap();
    assert_eq!(r_xorig.status(), 403);
    assert_eq!(
        r_xorig.json::<Value>().await.unwrap()["error"],
        "cross_origin"
    );

    let r_csrf = client
        .post(&url)
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .body("not-even-json")
        .send()
        .await
        .unwrap();
    assert_eq!(r_csrf.status(), 403);
    assert_eq!(
        r_csrf.json::<Value>().await.unwrap()["error"],
        "invalid_csrf"
    );

    // 4. Query param -> 400 invalid_query; bad delegation id -> 400 invalid_delegation.
    let r_q = client
        .post(format!("{url}?foo=1"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "idem-c09-q")
        .json(&json!({"scope":"child","expected_controller_epoch":2}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_q.status(), 400);
    assert_eq!(r_q.json::<Value>().await.unwrap()["error"], "invalid_query");

    let r_bad_id = client
        .post(server.url("/api/delegations/bad/cancel"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "idem-c09-id")
        .json(&json!({"scope":"child","expected_controller_epoch":2}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_id.status(), 400);
    assert_eq!(
        r_bad_id.json::<Value>().await.unwrap()["error"],
        "invalid_delegation"
    );

    // 5. Missing/bad Idempotency-Key -> 400 invalid_idempotency_key.
    let r_no_idem = client
        .post(&url)
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({"scope":"child","expected_controller_epoch":2}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_no_idem.status(), 400);
    assert_eq!(
        r_no_idem.json::<Value>().await.unwrap()["error"],
        "invalid_idempotency_key"
    );

    // 6. Unknown field, tree_node scope, epoch <= 0 -> 400 invalid_request; >4KiB -> 413 frame_too_large.
    for bad_body in [
        json!({"scope":"child","expected_controller_epoch":2,"extra":true}),
        json!({"scope":"tree_node","expected_controller_epoch":2}),
        json!({"scope":"child","expected_controller_epoch":0}),
        json!({"scope":"child","expected_controller_epoch":2,"idempotency_key":"k"}),
    ] {
        let r = client
            .post(&url)
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .header("Idempotency-Key", "idem-c09-bad")
            .json(&bad_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "bad body {bad_body}");
        assert_eq!(r.json::<Value>().await.unwrap()["error"], "invalid_request");
    }
    let big_body = format!(
        r#"{{"scope":"child","expected_controller_epoch":2,"pad":"{}"}}"#,
        "x".repeat(4200)
    );
    let r_big = client
        .post(&url)
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("Idempotency-Key", "idem-c09-big")
        .header("Content-Type", "application/json")
        .body(big_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r_big.status(), 413);
    assert_eq!(
        r_big.json::<Value>().await.unwrap()["error"],
        "frame_too_large"
    );

    // 7. Bearer missing control_stop or missing delegation -> 403 forbidden.
    for tok in [&tok_del, &tok_stop] {
        let r = client
            .post(&url)
            .header("Authorization", format!("Bearer {tok}"))
            .header("Idempotency-Key", "idem-c09-scope")
            .json(&json!({"scope":"child","expected_controller_epoch":2}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403);
        assert_eq!(r.json::<Value>().await.unwrap()["error"], "forbidden");
    }

    // 8. Missing/foreign delegation -> 404 not_found.
    let (st_404, b_404) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        "dlg_missing0123456789abcdef0",
        "idem-c09-404",
        "child",
        2,
    )
    .await;
    assert_eq!(st_404, 404);
    assert_eq!(b_404["error"], "not_found");

    // 9. Stale epoch -> 409 stale_controller_epoch; Bearer with both scopes but wrong controller identity -> 409 stale_controller_epoch.
    let (st_stale, b_stale) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c09-stale",
        "child",
        1,
    )
    .await;
    assert_eq!(st_stale, 409);
    assert_eq!(b_stale["error"], "stale_controller_epoch");

    let r_wrong_ctrl = client
        .post(&url)
        .header("Authorization", format!("Bearer {tok_both}"))
        .header(
            "Idempotency-Key",
            format!("{}{}", "idem-c09-", "wrong-ctrl"),
        )
        .json(&json!({"scope":"child","expected_controller_epoch":2}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_wrong_ctrl.status(), 409);
    assert_eq!(
        r_wrong_ctrl.json::<Value>().await.unwrap()["error"],
        "stale_controller_epoch"
    );

    // 10. Valid cancel + same-key replay + same-key scope conflict (409 idempotency_conflict) + stale-epoch beats replay!
    let (st_ok, b_ok) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c09-ok",
        "child",
        2,
    )
    .await;
    assert_eq!(st_ok, 202);
    assert_eq!(b_ok["idempotent_replay"], false);
    let can_ok = b_ok["cancel_id"].as_str().unwrap().to_owned();

    // Same key + different scope -> 409 idempotency_conflict (0 frames).
    let cancels_before = daemon
        .state
        .lock()
        .unwrap()
        .received_delegation_cancels
        .len();
    let (st_ic, b_ic) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c09-ok",
        "tree",
        2,
    )
    .await;
    assert_eq!(st_ic, 409);
    assert_eq!(b_ic["error"], "idempotency_conflict");
    assert_eq!(
        daemon
            .state
            .lock()
            .unwrap()
            .received_delegation_cancels
            .len(),
        cancels_before
    );

    // Same key + same fingerprint -> idempotent replay (0 frames), even while in-flight.
    let (st_rep, b_rep) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c09-ok",
        "child",
        2,
    )
    .await;
    assert_eq!(st_rep, 202);
    assert_eq!(b_rep["idempotent_replay"], true);
    assert_eq!(b_rep["cancel_id"], can_ok);
    assert_eq!(
        daemon
            .state
            .lock()
            .unwrap()
            .received_delegation_cancels
            .len(),
        cancels_before
    );

    // Move D1 to terminal: same-key replay STILL succeeds (200 confirmed), new key returns 409 already_terminal!
    daemon.send_delegation_terminal(
        &d1_id,
        &d1_creq,
        &d1_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_cancel_status(&fixture.db, &can_ok) == "confirmed",
        "c09 terminal",
    )
    .await;

    let (st_rep2, b_rep2) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c09-ok",
        "child",
        2,
    )
    .await;
    assert_eq!(st_rep2, 200);
    assert_eq!(b_rep2["idempotent_replay"], true);
    assert_eq!(b_rep2["status"], "confirmed");

    let (st_term, b_term) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c09-new-after-term",
        "child",
        2,
    )
    .await;
    assert_eq!(st_term, 409);
    assert_eq!(b_term["error"], "already_terminal");

    // Stale epoch on terminal delegation MUST still return 409 stale_controller_epoch (epoch CAS before replay & terminal!).
    let (st_stale_term, b_stale_term) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c09-ok",
        "child",
        1,
    )
    .await;
    assert_eq!(st_stale_term, 409);
    assert_eq!(b_stale_term["error"], "stale_controller_epoch");

    // 11. Takeover a fresh delegation to Bearer (delegation + control_stop) -> Bearer cancel succeeds!
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c09-d2",
        "bearer ok",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let r_to = client
        .post(server.url(&format!("/api/delegations/{d2_id}/takeover")))
        .header("Authorization", format!("Bearer {tok_both}"))
        .json(&json!({"expected_controller_epoch": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_to.status(), 200);
    let r_bc = client
        .post(server.url(&format!("/api/delegations/{d2_id}/cancel")))
        .header("Authorization", format!("Bearer {tok_both}"))
        .header("Idempotency-Key", format!("{}{}", "idem-c09-", "bearer-ok"))
        .json(&json!({"scope": "child", "expected_controller_epoch": 2}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_bc.status(), 202);
    // Browser (old controller) replaying or cancelling with stale epoch -> 409 stale_controller_epoch.
    let (st_old, b_old) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c09-browser-stale",
        "child",
        2,
    )
    .await;
    assert_eq!(st_old, 409);
    assert_eq!(b_old["error"], "stale_controller_epoch");

    daemon.handle.abort();
}

// #10: current_turn reuses chat_stop (0 delegation_cancel), covers all 5 StopOutcomes,
//      and NotActive while running -> failed(invalid_state_transition) + monotonic no-recompute on late Terminal
#[tokio::test]
async fn current_turn_reuses_chat_stop_without_delegation_cancel_frame() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s10", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c10_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c10-d1",
        "stop outcomes",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_creq = d1["child_request_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    // Exercise Unauthorized, Conflict, Failed, and NotActive while running (all fail & write exclusive stop_failed).
    for (idx, (stop_out, exp_err, exp_stop_failed)) in [
        (
            clowder_protocol::StopOutcome::Unauthorized,
            "binding_mismatch",
            "unauthorized",
        ),
        (
            clowder_protocol::StopOutcome::Conflict,
            "invalid_state_transition",
            "conflict",
        ),
        (
            clowder_protocol::StopOutcome::Failed,
            "query_failed",
            "stop_failed",
        ),
        (
            clowder_protocol::StopOutcome::NotActive,
            "invalid_state_transition",
            "not_active",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        daemon.state.lock().unwrap().chat_stop_outcome = stop_out;
        let (st, body) = http_cancel(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_id,
            &format!("idem-c10-{idx}"),
            "current_turn",
            2,
        )
        .await;
        assert_eq!(st, 200, "outcome {stop_out:?}");
        assert_eq!(body["status"], "failed");
        assert_eq!(body["targets"][0]["outcome"], "failed");
        assert_eq!(body["targets"][0]["error_code"], exp_err);
        let cid = body["cancel_id"].as_str().unwrap();
        let sf_payload = db_query_str(
            &fixture.db,
            "SELECT payload FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
            &format!("cancel:{cid}:stop_failed"),
        );
        let sf_json: Value = serde_json::from_str(&sf_payload).unwrap();
        assert_eq!(sf_json["error"], exp_stop_failed);
    }
    assert_eq!(
        daemon
            .state
            .lock()
            .unwrap()
            .received_delegation_cancels
            .len(),
        0
    );
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 4);

    // Record the NotActive failed cancel_id, then retry with Accepted and let authoritative Terminal arrive:
    // the prior NotActive failed cancel MUST stay `failed` (monotonic, NEVER recomputed!).
    let not_active_can_id = db_query_str(
        &fixture.db,
        "SELECT cancel_id FROM cancel_operations WHERE target_delegation_id = ?1 AND idempotency_key = 'idem-c10-3'",
        &d1_id,
    );
    daemon.state.lock().unwrap().chat_stop_outcome = clowder_protocol::StopOutcome::Accepted;
    let (st_ok, b_ok) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c10-retry",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_ok, 202);
    let can_ok = b_ok["cancel_id"].as_str().unwrap().to_owned();
    assert_eq!(
        daemon
            .state
            .lock()
            .unwrap()
            .received_delegation_cancels
            .len(),
        0
    );

    daemon.send_delegation_terminal(
        &d1_id,
        &d1_creq,
        &d1_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_cancel_status(&fixture.db, &can_ok) == "confirmed",
        "retry confirmed",
    )
    .await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &not_active_can_id, &d1_id),
        ("failed".into(), Some("invalid_state_transition".into()))
    );
    assert_eq!(db_cancel_status(&fixture.db, &not_active_can_id), "failed");

    daemon.handle.abort();
}

// #11: ordinary non-delegation chat stop remains epoch-free (ADR-0018 zero regression)
#[tokio::test]
async fn ordinary_chat_stop_remains_epoch_free() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s11", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let ord_sid = "ses_c11_ord_0123456789abcdef";
    seed_parent_session(&fixture.db, ord_sid, 1, &env_id, "opencode-work", "/work");

    // Submit an ordinary chat turn (no X-Controller-Epoch).
    let req_id = "req_c11_ord_0123456789abcdef";
    let r_sub = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({
            "request_id": req_id,
            "session_id": ord_sid,
            "connection_generation": ready.connection_generation.unwrap(),
            "text": "ordinary chat",
            "references": [],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_sub.status(), 202);

    // Stop WITHOUT X-Controller-Epoch -> 202 Accepted!
    let r_stop = client
        .post(server.url(&format!("/api/sessions/{ord_sid}/stop")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({ "connection_generation": ready.connection_generation.unwrap() }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_stop.status(), 202);
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 1);
    assert_eq!(
        daemon.state.lock().unwrap().received_chat_stops[0].request_id,
        req_id
    );

    daemon.handle.abort();
}

// #12: 5-node tree partial success aggregation (partially_confirmed 202, confirmed 200, failed 200)
#[tokio::test]
async fn cancel_partial_success_aggregation() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s12", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c12_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // 5-node tree: Root D (running) + C1 (submitting -> cancelled) + C2 (fenced) + C3 (uncertain) + C4 (already_terminal).
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c12-d",
        "5-node tree",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_sid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let c1 = "dlg_c12_c1_sub_0123456789abc";
    let c2 = "dlg_c12_c2_fnc_0123456789abc";
    let c3 = "dlg_c12_c3_unc_0123456789abc";
    let c4 = "dlg_c12_c4_trm_0123456789abc";
    db_seed_descendant_delegation(
        &fixture.db,
        c1,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c12_c1_0123456789abcdef",
        None,
        "submitting",
        "parent_session",
        &d_sid,
        1,
        200,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        c2,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c12_c2_0123456789abcdef",
        Some("ses_c12_c2_0123456789abcdef0"),
        "running",
        "http_browser",
        "account:1",
        2,
        201,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        c3,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c12_c3_0123456789abcdef",
        Some("ses_c12_c3_0123456789abcdef0"),
        "uncertain",
        "parent_session",
        &d_sid,
        1,
        202,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        c4,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c12_c4_0123456789abcdef",
        Some("ses_c12_c4_0123456789abcdef0"),
        "succeeded",
        "parent_session",
        &d_sid,
        1,
        203,
    );

    let (st, body) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-c12-tree",
        "tree",
        2,
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(body["status"], "partially_confirmed");
    assert_eq!(body["targets"].as_array().unwrap().len(), 5);
    let can_id = body["cancel_id"].as_str().unwrap().to_owned();
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_id, &d_id).0,
        "cancelling"
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_id, c1).0,
        "cancelled"
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_id, c2).0,
        "epoch_fenced"
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_id, c3).0,
        "unconfirmed"
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_id, c4).0,
        "already_terminal"
    );

    let tree = http_get_tree(&server, &client, &cookie, &d_id).await;
    assert_eq!(
        tree["tree"]["cancel_operations"][0]["status"],
        "partially_confirmed"
    );

    // Pure failed (200 OK) path: single child receiving Rejected.
    daemon.state.lock().unwrap().cancel_outcome = DelegationCancelAckOutcome::Rejected;
    daemon.state.lock().unwrap().cancel_error = Some("query_failed".into());
    let d_fail = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c12-df",
        "fail child",
    )
    .await;
    let df_id = d_fail["delegation_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &df_id, 1)
            .await
            .0,
        200
    );
    let (st_f, b_f) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &df_id,
        "idem-c12-fail",
        "child",
        2,
    )
    .await;
    assert_eq!(st_f, 200);
    assert_eq!(b_f["status"], "failed");
    assert_eq!(b_f["targets"][0]["outcome"], "failed");

    daemon.handle.abort();
}

// #19: single unsettled current_turn, sequential turns, unowned terminal no-op, >=2 active requests fail-closed
#[tokio::test]
async fn current_turn_single_unsettled_operation_and_sequential_turns() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s19", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c19_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c19-d1",
        "seq turns",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    // (a) Turn 1 unsettled current_turn: different key -> 409; same key replays cleanly.
    let req1 = "req_c19_t1_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req1,
            ready.connection_generation.unwrap(),
            2,
            "turn 1"
        )
        .await
        .0,
        202
    );
    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c19-k1",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    let can1 = b1["cancel_id"].as_str().unwrap().to_owned();

    let (st_dup_key, b_dup_key) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c19-k2",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_dup_key, 409);
    assert_eq!(b_dup_key["error"], "invalid_state_transition");
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 1);

    let (st_rep, b_rep) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c19-k1",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_rep, 202);
    assert_eq!(b_rep["idempotent_replay"], true);
    assert_eq!(b_rep["cancel_id"], can1);

    // (c) Terminal for an unrelated request_id does NOT mis-settle can1!
    let other_req = "req_c19_oth_0123456789abcdef";
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_requests (request_id, session_id, account_id, environment_id, instance_id, directory, canonical_directory, provider_id, model_id, variant, text, references_json, state, attempt_id, created_at, updated_at)
             VALUES (?1, ?2, 1, ?3, 'opencode-work', '/work', '/work', 'anthropic', 'claude-sonnet', '', 'oth', '[]', 'accepted', 'att_c19_oth', 100, 100)",
            params![other_req, d1_csid, env_id],
        ).unwrap();
    }
    daemon.send_chat_terminal(&d1_csid, other_req, &env_id, 1, "interrupted");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id).0,
        "cancelling"
    );

    // (b) Exact Terminal for req1 settles can1 -> then turn 2 opens and new current_turn succeeds!
    daemon.send_chat_terminal(&d1_csid, req1, &env_id, 2, "interrupted");
    wait_until(
        || db_cancel_status(&fixture.db, &can1) == "confirmed",
        "can1 settled",
    )
    .await;

    let req2 = "req_c19_t2_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req2,
            ready.connection_generation.unwrap(),
            2,
            "turn 2"
        )
        .await
        .0,
        202
    );
    let (st2, b2) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c19-t2",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st2, 202);
    let can2 = b2["cancel_id"].as_str().unwrap().to_owned();
    daemon.send_chat_terminal(&d1_csid, req2, &env_id, 3, "interrupted");
    wait_until(
        || db_cancel_status(&fixture.db, &can2) == "confirmed",
        "can2 settled",
    )
    .await;

    // (d) >= 2 active accepted chat_requests fail closed with 409 invalid_state_transition (0 writes, 0 frames).
    {
        let conn = Connection::open(&fixture.db).unwrap();
        for (rid, att) in [
            ("req_c19_amb1_0123456789abcde", "att_amb1"),
            ("req_c19_amb2_0123456789abcde", "att_amb2"),
        ] {
            conn.execute(
                "INSERT INTO chat_requests (request_id, session_id, account_id, environment_id, instance_id, directory, canonical_directory, provider_id, model_id, variant, text, references_json, state, attempt_id, created_at, updated_at)
                 VALUES (?1, ?2, 1, ?3, 'opencode-work', '/work', '/work', 'anthropic', 'claude-sonnet', '', 'amb', '[]', 'accepted', ?4, 150, 150)",
                params![rid, d1_csid, env_id, att],
            ).unwrap();
        }
    }
    let stops_before = daemon.state.lock().unwrap().received_chat_stops.len();
    let (st_amb, b_amb) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c19-amb",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_amb, 409);
    assert_eq!(b_amb["error"], "invalid_state_transition");
    assert_eq!(
        daemon.state.lock().unwrap().received_chat_stops.len(),
        stops_before
    );

    daemon.handle.abort();
}

// #20: current_turn restart seals unconfirmed(delegation_uncertain) + stop_failed; late Terminal never misattributes
#[tokio::test]
async fn current_turn_restart_unconfirmed_and_late_terminal_no_misattribution() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s20", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c20_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c20-d1",
        "ct restart",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    let req1 = "req_c20_r1_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req1,
            ready.connection_generation.unwrap(),
            2,
            "turn 1"
        )
        .await
        .0,
        202
    );
    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c20-1",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    let can1 = b1["cancel_id"].as_str().unwrap().to_owned();

    // Hard restart -> sealed to unconfirmed(delegation_uncertain) + exclusive stop_failed("target_unavailable").
    daemon.handle.abort();
    server.stop();
    let server2 = fixture.start();
    assert_eq!(db_cancel_status(&fixture.db, &can1), "unconfirmed");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("unconfirmed".into(), Some("delegation_uncertain".into()))
    );
    let sf_payload = db_query_str(
        &fixture.db,
        "SELECT payload FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
        &format!("cancel:{can1}:stop_failed"),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&sf_payload).unwrap()["error"],
        "target_unavailable"
    );

    // Reconnect daemon (0 auto-resends), wait for sync round to settle, restore D1 to running on new generation, send late Terminal(req1) -> can1 stays sealed!
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let daemon2 = CancelFakeDaemon::spawn(ws2, CancelDaemonBehavior::new(&env_id, "alice"));
    wait_until(
        || {
            db_query_i64(
                &fixture.db,
                "SELECT target_connection_generation FROM delegations WHERE id = ?1",
                &d1_id,
            ) == i64::try_from(ready2.connection_generation.unwrap()).unwrap()
        },
        "c20 sync round settled",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(daemon2.state.lock().unwrap().received_chat_stops.len(), 0);
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET state = 'running', uncertain_reason = NULL, needs_verification = 0, target_connection_generation = ?1 WHERE id = ?2",
            params![i64::try_from(ready2.connection_generation.unwrap()).unwrap(), d1_id],
        ).unwrap();
    }
    daemon2.send_chat_terminal(&d1_csid, req1, &env_id, 1, "interrupted");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(db_cancel_status(&fixture.db, &can1), "unconfirmed");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("unconfirmed".into(), Some("delegation_uncertain".into()))
    );

    // New continuation req2 -> new current_turn can2 succeeds and settles only on req2's terminal!
    let (cookie2, csrf2) =
        login_browser(&server2, &client, &fixture.username, &fixture.password).await;
    let req2 = "req_c20_r2_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server2,
            &client,
            &cookie2,
            &csrf2,
            &d1_csid,
            req2,
            ready2.connection_generation.unwrap(),
            2,
            "turn 2"
        )
        .await
        .0,
        202
    );
    let (st2, b2) = http_cancel(
        &server2,
        &client,
        &cookie2,
        &csrf2,
        &d1_id,
        "idem-c20-2",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st2, 202);
    let can2 = b2["cancel_id"].as_str().unwrap().to_owned();
    daemon2.send_chat_terminal(&d1_csid, req2, &env_id, 2, "interrupted");
    wait_until(
        || db_cancel_status(&fixture.db, &can2) == "confirmed",
        "can2 settled",
    )
    .await;
    assert_eq!(db_cancel_status(&fixture.db, &can1), "unconfirmed");

    daemon2.handle.abort();
}

// #21: two concurrent current_turn keys serialize via IMMEDIATE -> exactly one 202 and one 409
#[tokio::test]
async fn current_turn_two_keys_concurrent() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s21", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c21_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c21-d1",
        "concurrent ct",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    let req1 = "req_c21_r1_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req1,
            ready.connection_generation.unwrap(),
            2,
            "turn 1"
        )
        .await
        .0,
        202
    );

    let ((st_a, body_a), (st_b, body_b)) = tokio::join!(
        http_cancel(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_id,
            "idem-c21-a",
            "current_turn",
            2
        ),
        http_cancel(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_id,
            "idem-c21-b",
            "current_turn",
            2
        ),
    );
    let mut statuses = [st_a.as_u16(), st_b.as_u16()];
    statuses.sort();
    assert_eq!(statuses, [202, 409], "bodies: {body_a:?} / {body_b:?}");
    let err_body = if st_a == 409 { &body_a } else { &body_b };
    assert_eq!(err_body["error"], "invalid_state_transition");

    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM cancel_operations WHERE target_delegation_id = ?1",
            &d1_id
        ),
        1
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1 AND kind = 'stop_requested'",
            &d1_csid
        ),
        1
    );
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 1);

    daemon.handle.abort();
}

// #22: initial delegation turn current_turn terminates delegation, clears queued on Terminal(Cancelled), rejects continuation
#[tokio::test]
async fn current_turn_initial_delegation_turn_terminates_clears_queued_and_rejects_continuation() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s22", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c22_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // A. Initial turn interrupted -> D.state=cancelled, queued->cancelled, parent result projected, continuation 409 already_terminal.
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c22-d1",
        "initial turn cancel",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_creq = d1["child_request_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c22_d1_0123456789abcdef0",
        &d1_id,
        &d1_csid,
        1,
        "queued",
    );

    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c22-init",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    assert_eq!(b1["target_turn_kind"], "initial_delegation_turn");
    assert_eq!(b1["terminates_delegation_on_interrupt"], true);
    assert_eq!(b1["cancelled_supplements_count"], 0);
    // Acceptance MUST NOT clear queued (accepted != terminal)!
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c22_d1_0123456789abcdef0"
        ),
        "queued"
    );
    assert_eq!(
        daemon.state.lock().unwrap().received_chat_stops[0].request_id,
        d1_creq
    );
    let can1 = b1["cancel_id"].as_str().unwrap().to_owned();

    // Authoritative delegation_event(Terminal(Cancelled)) terminates D1, clears queued, projects parent result!
    daemon.send_delegation_terminal(
        &d1_id,
        &d1_creq,
        &d1_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_cancel_status(&fixture.db, &can1) == "confirmed",
        "initial turn confirmed",
    )
    .await;
    assert_eq!(db_delegation_state(&fixture.db, &d1_id), "cancelled");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("cancelled".into(), None)
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c22_d1_0123456789abcdef0"
        ),
        "cancelled"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
            &format!("{d1_id}:result")
        ),
        1
    );

    // Subsequent continuation returns 409 already_terminal!
    let (st_cont, b_cont) = http_send_continuation_turn(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_csid,
        "req_c22_after_0123456789abcd",
        ready.connection_generation.unwrap(),
        2,
        "too late",
    )
    .await;
    assert_eq!(st_cont, 409);
    assert_eq!(b_cont["error"], "already_terminal");

    // B. Separate delegation where initial turn finishes naturally Succeeded -> queued stays `queued`!
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c22-d2",
        "initial natural ok",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_creq = d2["child_request_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c22_d2_0123456789abcdef0",
        &d2_id,
        &d2_csid,
        1,
        "queued",
    );
    let (st2, b2) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c22-init2",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st2, 202);
    let can2 = b2["cancel_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &d2_id,
        &d2_creq,
        &d2_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || db_cancel_status(&fixture.db, &can2) == "confirmed",
        "d2 natural terminal",
    )
    .await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can2, &d2_id),
        ("already_terminal".into(), None)
    );
    // Under #116 T1, natural `Succeeded` preserves the queued supplement (never
    // `cancelled`) and automatically materializes `seq = 1` for the next round.
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                "que_c22_d2_0123456789abcdef0",
            ) == "materialized"
        },
        "d2 natural succeeded materializes queued supplement without cancelling",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT materialized_request_id FROM queued_supplements WHERE queue_id = ?1",
            "que_c22_d2_0123456789abcdef0"
        ),
        "req_que_c22_d2_0123456789abcdef0"
    );

    // Restart preserves projection & idempotent replay hint!
    daemon.handle.abort();
    server.stop();
    let server2 = fixture.start();
    let (cookie2, csrf2) =
        login_browser(&server2, &client, &fixture.username, &fixture.password).await;
    let tree = http_get_tree(&server2, &client, &cookie2, &d1_id).await;
    assert_eq!(tree["tree"]["state"], "cancelled");
    assert_eq!(tree["tree"]["cancel_operations"][0]["status"], "confirmed");
    let (st_r, b_r) = http_cancel(
        &server2,
        &client,
        &cookie2,
        &csrf2,
        &d1_id,
        "idem-c22-init",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_r, 200);
    assert_eq!(b_r["idempotent_replay"], true);
    assert_eq!(b_r["target_turn_kind"], "initial_delegation_turn");
    assert_eq!(b_r["terminates_delegation_on_interrupt"], true);
}

// #23: continuation turn current_turn keeps delegation non-terminal, preserves queued, allows next continuation, survives restart
#[tokio::test]
async fn current_turn_continuation_turn_keeps_delegation_non_terminal_and_allows_next_continuation()
{
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s23", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c23_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c23-d1",
        "cont turn cancel",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c23_d1_0123456789abcdef0",
        &d1_id,
        &d1_csid,
        1,
        "queued",
    );

    let req1 = "req_c23_t1_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req1,
            ready.connection_generation.unwrap(),
            2,
            "cont 1"
        )
        .await
        .0,
        202
    );
    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c23-ct",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    assert_eq!(b1["target_turn_kind"], "continuation_turn");
    assert_eq!(b1["terminates_delegation_on_interrupt"], false);
    let can1 = b1["cancel_id"].as_str().unwrap().to_owned();

    daemon.send_chat_terminal(&d1_csid, req1, &env_id, 1, "interrupted");
    wait_until(
        || db_cancel_status(&fixture.db, &can1) == "confirmed",
        "c23 confirmed",
    )
    .await;
    assert_eq!(db_delegation_state(&fixture.db, &d1_id), "running");
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "que_c23_d1_0123456789abcdef0"
        ),
        "queued"
    );

    let req2 = "req_c23_t2_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req2,
            ready.connection_generation.unwrap(),
            2,
            "cont 2"
        )
        .await
        .0,
        202
    );

    // Restart preserves GET /tree and immutable replay hint!
    daemon.handle.abort();
    server.stop();
    let server2 = fixture.start();
    let (cookie2, csrf2) =
        login_browser(&server2, &client, &fixture.username, &fixture.password).await;
    let tree = http_get_tree(&server2, &client, &cookie2, &d1_id).await;
    assert_eq!(tree["tree"]["cancel_operations"][0]["status"], "confirmed");
    let (st_r, b_r) = http_cancel(
        &server2,
        &client,
        &cookie2,
        &csrf2,
        &d1_id,
        "idem-c23-ct",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_r, 200);
    assert_eq!(b_r["idempotent_replay"], true);
    assert_eq!(b_r["target_turn_kind"], "continuation_turn");
    assert_eq!(b_r["terminates_delegation_on_interrupt"], false);
}

// #24: root taken over (epoch=2) is NEVER fenced; multi-sibling fenced branches prune ONLY own subtrees;
//      all unfenced siblings continue; BFS root-first & unique target set verified
#[tokio::test]
async fn tree_cancel_root_taken_over_and_multi_sibling_fenced_pruning() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s24", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c24_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // Root D taken over to Browser epoch=2.
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c24-d",
        "taken over root",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_sid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    // 4 siblings under D:
    // S1 (fenced -> G1), S2 (active unfenced), S3 (fenced -> G3), S4 (submitting unfenced)
    let s1 = "dlg_c24_s1_fnc_0123456789abc";
    let s1_sid = "ses_c24_s1_0123456789abcdef0";
    let g1 = "dlg_c24_g1_fnc_0123456789abc";
    let g1_sid = "ses_c24_g1_0123456789abcdef0";
    let s2 = "dlg_c24_s2_act_0123456789abc";
    let s2_sid = "ses_c24_s2_0123456789abcdef0";
    let s3 = "dlg_c24_s3_fnc_0123456789abc";
    let s3_sid = "ses_c24_s3_0123456789abcdef0";
    let g3 = "dlg_c24_g3_fnc_0123456789abc";
    let g3_sid = "ses_c24_g3_0123456789abcdef0";
    let s4 = "dlg_c24_s4_sub_0123456789abc";

    db_seed_descendant_delegation(
        &fixture.db,
        s1,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c24_s1_0123456789abcdef",
        Some(s1_sid),
        "running",
        "http_browser",
        "account:1",
        2,
        200,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        g1,
        s1,
        s1_sid,
        &d_id,
        3,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c24_g1_0123456789abcdef",
        Some(g1_sid),
        "running",
        "parent_session",
        s1_sid,
        1,
        201,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        s2,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c24_s2_0123456789abcdef",
        Some(s2_sid),
        "running",
        "parent_session",
        &d_sid,
        1,
        202,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        s3,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c24_s3_0123456789abcdef",
        Some(s3_sid),
        "running",
        "http_token",
        "token:tok_other",
        2,
        203,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        g3,
        s3,
        s3_sid,
        &d_id,
        3,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c24_g3_0123456789abcdef",
        Some(g3_sid),
        "running",
        "parent_session",
        s3_sid,
        1,
        204,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        s4,
        &d_id,
        &d_sid,
        &d_id,
        2,
        &env_id,
        "alice",
        ready.connection_generation.unwrap(),
        "creq_c24_s4_0123456789abcdef",
        None,
        "submitting",
        "parent_session",
        &d_sid,
        1,
        205,
    );

    db_seed_queued_supplement(
        &fixture.db,
        "que_c24_d_0123456789abcdef01",
        &d_id,
        &d_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c24_s1_0123456789abcdef0",
        s1,
        s1_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c24_g1_0123456789abcdef0",
        g1,
        g1_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c24_s2_0123456789abcdef0",
        s2,
        s2_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c24_s3_0123456789abcdef0",
        s3,
        s3_sid,
        1,
        "queued",
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c24_g3_0123456789abcdef0",
        g3,
        g3_sid,
        1,
        "queued",
    );

    let (st, body) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-c24-tree",
        "tree",
        2,
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(body["status"], "partially_confirmed");
    assert_eq!(body["cancelled_supplements_count"], 2); // D + S2 only!

    let targets = body["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 7);
    // Target set strictly deduplicated & sorted by delegation_id ASC in response!
    let target_ids: Vec<&str> = targets
        .iter()
        .map(|t| t["delegation_id"].as_str().unwrap())
        .collect();
    let mut sorted_unique = target_ids.clone();
    sorted_unique.sort();
    sorted_unique.dedup();
    assert_eq!(target_ids, sorted_unique);

    let can_id = body["cancel_id"].as_str().unwrap();
    // Root D (even at epoch=2!) is NEVER fenced!
    assert_eq!(
        db_target_outcome_error(&fixture.db, can_id, &d_id),
        ("cancelling".into(), None)
    );
    // Verify BFS insertion order in cancel_operation_targets (rowid 1 is root D!).
    let first_inserted: String = Connection::open(&fixture.db)
        .unwrap()
        .query_row(
            "SELECT delegation_id FROM cancel_operation_targets WHERE cancel_id = ?1 ORDER BY rowid ASC LIMIT 1",
            params![can_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(first_inserted, d_id);

    // Unfenced siblings S2 & S4 proceeded normally!
    assert_eq!(
        db_target_outcome_error(&fixture.db, can_id, s2),
        ("cancelling".into(), None)
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, can_id, s4),
        ("cancelled".into(), None)
    );
    assert_eq!(db_delegation_state(&fixture.db, s4), "cancelled");

    // Both fenced branches S1/G1 and S3/G3 pruned with 0 frames, 0 delegation_events, 0 queued changes!
    for fenced_id in [s1, g1, s3, g3] {
        assert_eq!(
            db_target_outcome_error(&fixture.db, can_id, fenced_id),
            ("epoch_fenced".into(), Some("epoch_fenced".into()))
        );
        assert_eq!(
            db_query_i64(
                &fixture.db,
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
                fenced_id
            ),
            0
        );
    }
    for q_fenced in [
        "que_c24_s1_0123456789abcdef0",
        "que_c24_g1_0123456789abcdef0",
        "que_c24_s3_0123456789abcdef0",
        "que_c24_g3_0123456789abcdef0",
    ] {
        assert_eq!(
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                q_fenced
            ),
            "queued"
        );
    }
    let dispatched: Vec<String> = daemon
        .state
        .lock()
        .unwrap()
        .received_delegation_cancels
        .iter()
        .map(|c| c.delegation_id.clone())
        .collect();
    assert_eq!(dispatched.len(), 2);
    assert!(dispatched.contains(&d_id) && dispatched.contains(&s2.to_owned()));

    daemon.handle.abort();
}

// #29 (v0.3 B1): ordinary chat_stop vs current_turn bidirectional ownership guard & immutable replay hint
#[tokio::test]
async fn current_turn_stop_marker_ownership_no_contamination() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s29", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c29_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c29-d1",
        "b1 ownership",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    // Start continuation req1.
    let req1 = "req_c29_r1_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req1,
            ready.connection_generation.unwrap(),
            2,
            "turn 1"
        )
        .await
        .0,
        202
    );

    // (a) Ordinary POST /api/sessions/{child}/stop writes stop_requested (event_id IS NULL) on req1 ->
    //     subsequent current_turn MUST fail closed 409 invalid_state_transition (0 writes, 0 frames)!
    let r_ord_stop = client
        .post(server.url(&format!("/api/sessions/{d1_csid}/stop")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "2")
        .json(&json!({ "connection_generation": ready.connection_generation.unwrap() }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_ord_stop.status(), 202);
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 1);

    let (st_blocked, b_blocked) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c29-blocked",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_blocked, 409);
    assert_eq!(b_blocked["error"], "invalid_state_transition");
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 1);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM cancel_operations WHERE target_delegation_id = ?1",
            &d1_id
        ),
        0
    );

    // (b) Ordinary stop_chat fails (stop_failed) -> new current_turn (can1) succeeds with exclusive cancel:{can1}:stop_requested!
    {
        let store = Store::open_initialized(&fixture.db).unwrap();
        let _ = store
            .fail_chat_stop(&d1_csid, req1, 1, "stop_failed", 200)
            .unwrap();
    }
    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c29-can1",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    assert_eq!(b1["target_turn_kind"], "continuation_turn");
    assert_eq!(b1["terminates_delegation_on_interrupt"], false);
    let can1 = b1["cancel_id"].as_str().unwrap().to_owned();
    assert_eq!(daemon.state.lock().unwrap().received_chat_stops.len(), 2);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_requested'",
            &format!("cancel:{can1}:stop_requested")
        ),
        1
    );

    // (c) Reverse direction: while can1 holds exclusive marker, ordinary stop_chat hits AlreadyPending
    //     (202, 0 DB writes, 0 chat_stop frames, 0 stop_failed rows)!
    let chat_ev_before = db_query_i64(
        &fixture.db,
        "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
        &d1_csid,
    );
    let stops_before = daemon.state.lock().unwrap().received_chat_stops.len();
    let r_ord_dup = client
        .post(server.url(&format!("/api/sessions/{d1_csid}/stop")))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .header("X-Controller-Epoch", "2")
        .json(&json!({ "connection_generation": ready.connection_generation.unwrap() }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_ord_dup.status(), 202);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
            &d1_csid
        ),
        chat_ev_before
    );
    assert_eq!(
        daemon.state.lock().unwrap().received_chat_stops.len(),
        stops_before
    );

    // Settle req1, then open req2 and add more ordinary + current_turn markers on the same session!
    daemon.send_chat_terminal(&d1_csid, req1, &env_id, 1, "interrupted");
    wait_until(
        || db_cancel_status(&fixture.db, &can1) == "confirmed",
        "can1 settled",
    )
    .await;

    let req2 = "req_c29_r2_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req2,
            ready.connection_generation.unwrap(),
            2,
            "turn 2"
        )
        .await
        .0,
        202
    );
    let (st2, _) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c29-can2",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st2, 202);

    // (d) Replay of can1 across multiple historical markers MUST still return identical hint (never drifts to null)!
    let (st_rep, b_rep) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c29-can1",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_rep, 200);
    assert_eq!(b_rep["idempotent_replay"], true);
    assert_eq!(b_rep["target_turn_kind"], "continuation_turn");
    assert_eq!(b_rep["terminates_delegation_on_interrupt"], false);

    daemon.handle.abort();
}

// #30 (v0.3 B1 + D5): cross-scope upgrade (current_turn -> child/tree), both terminal orders,
//                     atomic unconfirmed(already_terminal) sealing, downgrade 409, initial+upgrade dual convergence
#[tokio::test]
async fn current_turn_child_tree_upgrade_settlement_no_dangling() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s30", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c30_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // Order 1: Continuation current_turn (can_ct) + child upgrade (can_up) ->
    //          delegation_event(Terminal(Cancelled)) arrives BEFORE chat_event(Terminal)!
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c30-d1",
        "upgrade order 1",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_creq = d1["child_request_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );
    db_seed_queued_supplement(
        &fixture.db,
        "que_c30_d1_0123456789abcdef0",
        &d1_id,
        &d1_csid,
        1,
        "queued",
    );

    let req1 = "req_c30_r1_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req1,
            ready.connection_generation.unwrap(),
            2,
            "cont 1"
        )
        .await
        .0,
        202
    );
    let (st_ct, b_ct) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c30-ct1",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_ct, 202);
    let can_ct = b_ct["cancel_id"].as_str().unwrap().to_owned();

    // (a) Upgrade to child succeeds, clears queued, does NOT prematurely settle can_ct!
    let (st_up, b_up) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c30-up1",
        "child",
        2,
    )
    .await;
    assert_eq!(st_up, 202);
    assert_eq!(b_up["cancelled_supplements_count"], 1);
    let can_up = b_up["cancel_id"].as_str().unwrap().to_owned();
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_ct, &d1_id).0,
        "cancelling"
    );

    // (d) Downgrade guard: while child/tree is unsettled, new current_turn returns 409 invalid_state_transition!
    let stops_before = daemon.state.lock().unwrap().received_chat_stops.len();
    let (st_down, b_down) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c30-down",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st_down, 409);
    assert_eq!(b_down["error"], "invalid_state_transition");
    assert_eq!(
        daemon.state.lock().unwrap().received_chat_stops.len(),
        stops_before
    );

    // (b) delegation_event(Terminal(Cancelled)) arrives first ->
    //     can_up = confirmed/cancelled, can_ct = atomically sealed unconfirmed(already_terminal) + stop_failed("not_active")!
    daemon.send_delegation_terminal(
        &d1_id,
        &d1_creq,
        &d1_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_cancel_status(&fixture.db, &can_up) == "confirmed",
        "can_up confirmed",
    )
    .await;
    assert_eq!(db_delegation_state(&fixture.db, &d1_id), "cancelled");
    assert_eq!(db_cancel_status(&fixture.db, &can_ct), "unconfirmed");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_ct, &d1_id),
        ("unconfirmed".into(), Some("already_terminal".into()))
    );
    let sf_payload = db_query_str(
        &fixture.db,
        "SELECT payload FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
        &format!("cancel:{can_ct}:stop_failed"),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&sf_payload).unwrap()["error"],
        "not_active"
    );

    // Late chat_event(Terminal(interrupted)) on req1 is STRICT no-op on can_ct!
    daemon.send_chat_terminal(&d1_csid, req1, &env_id, 1, "interrupted");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(db_cancel_status(&fixture.db, &can_ct), "unconfirmed");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_ct, &d1_id),
        ("unconfirmed".into(), Some("already_terminal".into()))
    );

    // Subsequent continuation and new cancel both return 409 already_terminal!
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            "req_c30_late_0123456789abcde",
            ready.connection_generation.unwrap(),
            2,
            "late"
        )
        .await
        .0,
        409
    );
    let (st_after, b_after) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c30-after",
        "child",
        2,
    )
    .await;
    assert_eq!(st_after, 409);
    assert_eq!(b_after["error"], "already_terminal");

    // (c) Order 2 (reverse): chat_event(Terminal) arrives FIRST -> can_ct confirmed/cancelled;
    //     then delegation_event(Terminal) arrives -> can_up confirmed/cancelled!
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c30-d2",
        "upgrade order 2",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_creq = d2["child_request_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );
    let req2 = "req_c30_r2_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d2_csid,
            req2,
            ready.connection_generation.unwrap(),
            2,
            "cont 2"
        )
        .await
        .0,
        202
    );

    let can_ct2 = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c30-ct2",
        "current_turn",
        2,
    )
    .await
    .1["cancel_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let can_up2 = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c30-up2",
        "tree",
        2,
    )
    .await
    .1["cancel_id"]
        .as_str()
        .unwrap()
        .to_owned();

    daemon.send_chat_terminal(&d2_csid, req2, &env_id, 1, "interrupted");
    wait_until(
        || db_cancel_status(&fixture.db, &can_ct2) == "confirmed",
        "can_ct2 confirmed first",
    )
    .await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_ct2, &d2_id),
        ("cancelled".into(), None)
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_up2, &d2_id).0,
        "cancelling"
    );

    daemon.send_delegation_terminal(
        &d2_id,
        &d2_creq,
        &d2_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_cancel_status(&fixture.db, &can_up2) == "confirmed",
        "can_up2 confirmed second",
    )
    .await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_up2, &d2_id),
        ("cancelled".into(), None)
    );

    // (e) Initial delegation turn current_turn + child upgrade -> BOTH converge to confirmed/cancelled!
    let d3 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c30-d3",
        "initial + upgrade",
    )
    .await;
    let d3_id = d3["delegation_id"].as_str().unwrap().to_owned();
    let d3_creq = d3["child_request_id"].as_str().unwrap().to_owned();
    let d3_csid = d3["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d3_id, 1)
            .await
            .0,
        200
    );

    let can_ct3 = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d3_id,
        "idem-c30-ct3",
        "current_turn",
        2,
    )
    .await
    .1["cancel_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let can_up3 = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d3_id,
        "idem-c30-up3",
        "child",
        2,
    )
    .await
    .1["cancel_id"]
        .as_str()
        .unwrap()
        .to_owned();
    daemon.send_delegation_terminal(
        &d3_id,
        &d3_creq,
        &d3_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || {
            db_cancel_status(&fixture.db, &can_ct3) == "confirmed"
                && db_cancel_status(&fixture.db, &can_up3) == "confirmed"
        },
        "initial + upgrade dual convergence",
    )
    .await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_ct3, &d3_id),
        ("cancelled".into(), None)
    );
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_up3, &d3_id),
        ("cancelled".into(), None)
    );

    daemon.handle.abort();
}

// #31 (v0.3 B1): restart/teardown with multiple markers on same session closes ONLY owned cancel_id marker,
//                never touches ordinary marker, and recovery NEVER settles continuation from D.state
#[tokio::test]
async fn current_turn_restart_multiple_markers_only_owned_closed() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s31", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c31_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // Scenario A: Same child_session has req_a (ordinary stop_requested, event_id IS NULL)
    //             AND req_b (current_turn can1, event_id = cancel:can1:stop_requested).
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c31-d1",
        "multi marker restart",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    let req_b = "req_c31_rb_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req_b,
            ready.connection_generation.unwrap(),
            2,
            "turn b"
        )
        .await
        .0,
        202
    );
    let (st1, b1) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c31-can1",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st1, 202);
    let can1 = b1["cancel_id"].as_str().unwrap().to_owned();

    // Seed an active ordinary chat_stop marker on req_a (event_id IS NULL) in the SAME session!
    let req_a = "req_c31_ra_0123456789abcdef0";
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_requests (request_id, session_id, account_id, environment_id, instance_id, directory, canonical_directory, provider_id, model_id, variant, text, references_json, state, attempt_id, created_at, updated_at)
             VALUES (?1, ?2, 1, ?3, 'opencode-work', '/work', '/work', 'anthropic', 'claude-sonnet', '', 'turn a', '[]', 'accepted', 'att_c31_ra', 90, 90)",
            params![req_a, d1_csid, env_id],
        ).unwrap();
        let next_seq: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_events WHERE session_id = ?1",
                params![d1_csid],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO chat_events (session_id, request_id, seq, daemon_seq, event_id, kind, payload, created_at)
             VALUES (?1, ?2, ?3, NULL, NULL, 'stop_requested', '{\"kind\":\"stop_requested\"}', 95)",
            params![d1_csid, req_a, next_seq],
        ).unwrap();
    }

    // Scenario B & C: D2 is already `cancelled` before crash while continuation can2 (req_c) has NO chat_event(Terminal);
    //                 D3 is already `cancelled` before crash AND continuation can3 (req_d) HAS chat_event(Terminal(interrupted)).
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c31-d2",
        "term no chat term",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );
    let req_c = "req_c31_rc_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d2_csid,
            req_c,
            ready.connection_generation.unwrap(),
            2,
            "turn c"
        )
        .await
        .0,
        202
    );
    let can2 = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-c31-can2",
        "current_turn",
        2,
    )
    .await
    .1["cancel_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let d3 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c31-d3",
        "term with chat term",
    )
    .await;
    let d3_id = d3["delegation_id"].as_str().unwrap().to_owned();
    let d3_csid = d3["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d3_id, 1)
            .await
            .0,
        200
    );
    let req_d = "req_c31_rd_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d3_csid,
            req_d,
            ready.connection_generation.unwrap(),
            2,
            "turn d"
        )
        .await
        .0,
        202
    );
    let can3 = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d3_id,
        "idem-c31-can3",
        "current_turn",
        2,
    )
    .await
    .1["cancel_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Stop server, simulate crash states in SQLite for D2 (cancelled, no chat terminal) and D3 (cancelled + chat terminal interrupted).
    daemon.handle.abort();
    server.stop();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations
             SET state = 'cancelled',
                 terminal_at = 300,
                 result_delivery_state = 'pending',
                 result_event_id = id || ':result',
                 uncertain_reason = NULL,
                 needs_verification = 0
             WHERE id IN (?1, ?2)",
            params![d2_id, d3_id],
        )
        .unwrap();
        let seq_d: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_events WHERE session_id = ?1",
                params![d3_csid],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO chat_events (session_id, request_id, seq, daemon_seq, event_id, kind, payload, created_at)
             VALUES (?1, ?2, ?3, 1, ?4, 'terminal', '{\"kind\":\"terminal\",\"status\":\"interrupted\"}', 301)",
            params![d3_csid, req_d, seq_d, format!("{req_d}:1")],
        ).unwrap();
    }

    // Restart server -> runs recover_delegations_on_startup!
    let _server2 = fixture.start();

    // Assert (a): ONLY req_b got cancel:can1:stop_failed("target_unavailable"); req_a's ordinary marker is 100% untouched!
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE request_id = ?1 AND kind = 'stop_failed'",
            req_b,
        ),
        1
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
            &format!("cancel:{can1}:stop_failed"),
        ),
        1
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE request_id = ?1 AND kind = 'stop_failed'",
            req_a,
        ),
        0
    );

    // Assert (b): D2 cancelled without chat_event(Terminal) -> can2 sealed to unconfirmed(already_terminal) (NEVER forged cancelled!).
    assert_eq!(db_cancel_status(&fixture.db, &can2), "unconfirmed");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can2, &d2_id),
        ("unconfirmed".into(), Some("already_terminal".into()))
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
            &format!("cancel:{can2}:stop_failed"),
        ),
        1
    );

    // Assert (c): D3 had chat_event(Terminal(interrupted)) on req_d -> can3 accurately settled to confirmed/cancelled!
    assert_eq!(db_cancel_status(&fixture.db, &can3), "confirmed");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can3, &d3_id),
        ("cancelled".into(), None)
    );

    // Scenario D (teardown path: converge_delegations_generation): disconnect a live daemon when
    // a session holds BOTH an ordinary stop_requested (req_td_a) and an owned current_turn marker (req_td_b).
    let (cookie2, csrf2) =
        login_browser(&_server2, &client, &fixture.username, &fixture.password).await;
    let (ws_td, ready_td) = connect_daemon(&_server2, &fixture, &cred).await;
    let daemon_td = CancelFakeDaemon::spawn(ws_td, CancelDaemonBehavior::new(&env_id, "alice"));
    let d_td = http_create_delegation_running(
        &_server2,
        &client,
        &cookie2,
        &csrf2,
        parent_sid,
        &env_id,
        "alice",
        "rk-c31-td",
        "teardown multi marker",
    )
    .await;
    let d_td_id = d_td["delegation_id"].as_str().unwrap().to_owned();
    let d_td_csid = d_td["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&_server2, &client, &cookie2, &csrf2, &d_td_id, 1)
            .await
            .0,
        200
    );
    let req_td_b = "req_c31_tdb_0123456789abcdef";
    assert_eq!(
        http_send_continuation_turn(
            &_server2,
            &client,
            &cookie2,
            &csrf2,
            &d_td_csid,
            req_td_b,
            ready_td.connection_generation.unwrap(),
            2,
            "td b"
        )
        .await
        .0,
        202
    );
    let can_td = http_cancel(
        &_server2,
        &client,
        &cookie2,
        &csrf2,
        &d_td_id,
        "idem-c31-td",
        "current_turn",
        2,
    )
    .await
    .1["cancel_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let req_td_a = "req_c31_tda_0123456789abcdef";
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_requests (request_id, session_id, account_id, environment_id, instance_id, directory, canonical_directory, provider_id, model_id, variant, text, references_json, state, attempt_id, created_at, updated_at)
             VALUES (?1, ?2, 1, ?3, 'opencode-work', '/work', '/work', 'anthropic', 'claude-sonnet', '', 'td a', '[]', 'accepted', 'att_c31_tda', 400, 400)",
            params![req_td_a, d_td_csid, env_id],
        ).unwrap();
        let next_seq: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM chat_events WHERE session_id = ?1",
                params![d_td_csid],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO chat_events (session_id, request_id, seq, daemon_seq, event_id, kind, payload, created_at)
             VALUES (?1, ?2, ?3, NULL, NULL, 'stop_requested', '{\"kind\":\"stop_requested\"}', 405)",
            params![d_td_csid, req_td_a, next_seq],
        ).unwrap();
    }
    // Trigger connection teardown by dropping the daemon socket!
    daemon_td.handle.abort();
    wait_until(
        || db_cancel_status(&fixture.db, &can_td) == "unconfirmed",
        "teardown sealed can_td",
    )
    .await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can_td, &d_td_id),
        ("unconfirmed".into(), Some("delegation_uncertain".into()))
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
            &format!("cancel:{can_td}:stop_failed"),
        ),
        1
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE request_id = ?1 AND kind = 'stop_failed'",
            req_td_a,
        ),
        0
    );
}

// #32 (v0.3 B1): closed can_1 + new can_2 coexist; late terminal for old req_1 neither upgrades can_1 nor contaminates can_2;
//                only req_2 terminal settles can_2; both replays return immutable hints
#[tokio::test]
async fn current_turn_late_terminal_after_closed_and_new_operation() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-s32", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = CancelFakeDaemon::spawn(ws, CancelDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_c32_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-c32-d1",
        "late terminal isolation",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );

    // Start req1 & cancel with can1 -> hard restart seals can1 to unconfirmed(delegation_uncertain) + stop_failed.
    let req1 = "req_c32_r1_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server,
            &client,
            &cookie,
            &csrf,
            &d1_csid,
            req1,
            ready.connection_generation.unwrap(),
            2,
            "turn 1"
        )
        .await
        .0,
        202
    );
    let can1 = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-c32-can1",
        "current_turn",
        2,
    )
    .await
    .1["cancel_id"]
        .as_str()
        .unwrap()
        .to_owned();

    daemon.handle.abort();
    server.stop();
    let server2 = fixture.start();
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("unconfirmed".into(), Some("delegation_uncertain".into()))
    );

    // Reconnect daemon, restore D1 to running on new generation, start req2 (while req1 still has no terminal -> close req1 or keep only req2 active?
    // Wait: if req1 has no terminal AND req2 is accepted, there would be 2 active chat_requests (>=2 fails closed!).
    // Mark req1 failed/uncertain in chat_requests (just as server recover_on_startup / disconnect marks stale requests, or keep req1 state='uncertain' so only req2 is accepted!).
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let daemon2 = CancelFakeDaemon::spawn(ws2, CancelDaemonBehavior::new(&env_id, "alice"));
    // Wait until server2's reconnect sync round completes (`delegation_sync_done` finishes).
    tokio::time::sleep(Duration::from_millis(250)).await;
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET state = 'running', uncertain_reason = NULL, needs_verification = 0, target_connection_generation = ?1 WHERE id = ?2",
            params![i64::try_from(ready2.connection_generation.unwrap()).unwrap(), d1_id],
        ).unwrap();
        conn.execute(
            "UPDATE chat_requests SET state = 'uncertain' WHERE request_id = ?1",
            params![req1],
        )
        .unwrap();
    }

    let (cookie2, csrf2) =
        login_browser(&server2, &client, &fixture.username, &fixture.password).await;
    let req2 = "req_c32_r2_0123456789abcdef0";
    assert_eq!(
        http_send_continuation_turn(
            &server2,
            &client,
            &cookie2,
            &csrf2,
            &d1_csid,
            req2,
            ready2.connection_generation.unwrap(),
            2,
            "turn 2"
        )
        .await
        .0,
        202
    );
    let (st2, b2) = http_cancel(
        &server2,
        &client,
        &cookie2,
        &csrf2,
        &d1_id,
        "idem-c32-can2",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(st2, 202);
    let can2 = b2["cancel_id"].as_str().unwrap().to_owned();
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can2, &d1_id).0,
        "cancelling"
    );

    // (a) Inject late chat_event(Terminal(interrupted)) for OLD req1:
    //     MUST neither upgrade can1 NOR contaminate can2!
    daemon2.send_chat_terminal(&d1_csid, req1, &env_id, 1, "interrupted");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(db_cancel_status(&fixture.db, &can1), "unconfirmed");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("unconfirmed".into(), Some("delegation_uncertain".into()))
    );
    assert_eq!(db_cancel_status(&fixture.db, &can2), "accepted");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can2, &d1_id),
        ("cancelling".into(), None)
    );

    // (b) Inject chat_event(Terminal(interrupted)) for req2 -> ONLY can2 settles to confirmed/cancelled!
    daemon2.send_chat_terminal(&d1_csid, req2, &env_id, 2, "interrupted");
    wait_until(
        || db_cancel_status(&fixture.db, &can2) == "confirmed",
        "can2 settled by req2",
    )
    .await;
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can2, &d1_id),
        ("cancelled".into(), None)
    );
    assert_eq!(db_cancel_status(&fixture.db, &can1), "unconfirmed");
    assert_eq!(
        db_target_outcome_error(&fixture.db, &can1, &d1_id),
        ("unconfirmed".into(), Some("delegation_uncertain".into()))
    );

    // (c) Idempotent replay of BOTH can1 and can2 returns exact immutable hints & authoritative states!
    let (r1_st, r1_b) = http_cancel(
        &server2,
        &client,
        &cookie2,
        &csrf2,
        &d1_id,
        "idem-c32-can1",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(r1_st, 202);
    assert_eq!(r1_b["idempotent_replay"], true);
    assert_eq!(r1_b["status"], "unconfirmed");
    assert_eq!(r1_b["target_turn_kind"], "continuation_turn");
    assert_eq!(r1_b["terminates_delegation_on_interrupt"], false);

    let (r2_st, r2_b) = http_cancel(
        &server2,
        &client,
        &cookie2,
        &csrf2,
        &d1_id,
        "idem-c32-can2",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(r2_st, 200);
    assert_eq!(r2_b["idempotent_replay"], true);
    assert_eq!(r2_b["status"], "confirmed");
    assert_eq!(r2_b["target_turn_kind"], "continuation_turn");
    assert_eq!(r2_b["terminates_delegation_on_interrupt"], false);

    daemon2.handle.abort();
}

// ============================================================================
// #116 (S5-3D) Persistent Next-Round Supplement Queue Integration Contract Tests
// (All 18 Server integration groups matching v0.3 §6.1: #1-#12, #14, #15, #18-#20, #23)
// ============================================================================

struct QueueDaemonBehavior {
    env_id: String,
    system_account: String,
    instance_id: String,
    canonical_directory: String,
    supports_interrupt: bool,
    supports_delegation: bool,
    chat_submit_hold: bool,
    chat_submit_reject_error: Option<String>,
    chat_submit_bad_session: bool,
    auto_complete_chat_sync: bool,
    capabilities_projection: Option<clowder_protocol::TargetCapabilityProjection>,
    received_chat_submits: Vec<clowder_protocol::ChatSubmit>,
    received_chat_event_acks: Vec<clowder_protocol::ChatEventAck>,
    received_delegation_cancels: Vec<DelegationCancel>,
}

impl QueueDaemonBehavior {
    fn new(env_id: &str, system_account: &str) -> Self {
        Self {
            env_id: env_id.to_owned(),
            system_account: system_account.to_owned(),
            instance_id: "opencode-work".to_owned(),
            canonical_directory: "/work".to_owned(),
            supports_interrupt: true,
            supports_delegation: true,
            chat_submit_hold: false,
            chat_submit_reject_error: None,
            chat_submit_bad_session: false,
            auto_complete_chat_sync: false,
            capabilities_projection: None,
            received_chat_submits: Vec::new(),
            received_chat_event_acks: Vec::new(),
            received_delegation_cancels: Vec::new(),
        }
    }
}

struct QueueFakeDaemon {
    state: Arc<std::sync::Mutex<QueueDaemonBehavior>>,
    tx: tokio::sync::mpsc::UnboundedSender<WsMessage>,
    handle: tokio::task::JoinHandle<()>,
}

impl QueueFakeDaemon {
    fn spawn(mut ws: DaemonWs, behavior: QueueDaemonBehavior) -> Self {
        let state = Arc::new(std::sync::Mutex::new(behavior));
        let st = Arc::clone(&state);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WsMessage>();
        let handle = tokio::spawn(async move {
            let mut liveness = tokio::time::interval(Duration::from_millis(500));
            liveness.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    Some(out_msg) = rx.recv() => {
                        if ws.send(out_msg).await.is_err() {
                            break;
                        }
                    }
                    _ = liveness.tick() => {
                        if ws
                            .send(WsMessage::Text("ping".to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    incoming = ws.next() => {
                        let Some(Ok(msg)) = incoming else {
                            break;
                        };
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
                                let (env_id, sys_acc, inst_id, dir, sup_int, sup_del, cap_proj) = {
                                    let g = st.lock().unwrap();
                                    (
                                        g.env_id.clone(),
                                        g.system_account.clone(),
                                        g.instance_id.clone(),
                                        g.canonical_directory.clone(),
                                        g.supports_interrupt,
                                        g.supports_delegation,
                                        g.capabilities_projection.clone(),
                                    )
                                };
                                let resp = if req.action == TARGET_ACTION_LIST_INSTANCES {
                                    TargetResponse {
                                        bot_memory_proof: None,
                                        supports_bot_prompt: false,
                                        message_type: TARGET_RESPONSE_TYPE.into(),
                                        request_id: req.request_id,
                                        environment_id: env_id,
                                        action: req.action,
                                        ok: true,
                                        instances: vec![TargetInstanceView {
                                            supports_bot_prompt: false,
                                            id: inst_id,
                                            tool: "opencode".into(),
                                            tool_label: "OpenCode".into(),
                                            system_account: sys_acc,
                                            status: "available".into(),
                                            supports_delegation: sup_del,
                                        }],
                                        instance_id: None,
                                        directory: None,
                                        canonical_directory: None,
                                        models: Vec::new(),
                                        interactions: Vec::new(),
                                        supports_interrupt: sup_int,
                                        supports_delegation: sup_del,
                                        capabilities: None,
                                        error: None,
                                    }
                                } else {
                                    TargetResponse {
                                        bot_memory_proof: None,
                                        supports_bot_prompt: false,
                                        message_type: TARGET_RESPONSE_TYPE.into(),
                                        request_id: req.request_id,
                                        environment_id: env_id.clone(),
                                        action: TARGET_ACTION_CHECK_DIRECTORY.into(),
                                        ok: true,
                                        instances: Vec::new(),
                                        instance_id: req.instance_id,
                                        directory: req.directory,
                                        canonical_directory: Some(dir),
                                        models: default_test_models(),
                                        interactions: vec!["permission".into()],
                                        supports_interrupt: sup_int,
                                        supports_delegation: sup_del,
                                        capabilities: cap_proj.or_else(|| {
                                            Some(default_test_capability_projection(
                                                &inst_id,
                                                last_connected_generation(&env_id),
                                                sup_int,
                                            ))
                                        }),
                                        error: None,
                                    }
                                };
                                let _ = ws
                                    .send(WsMessage::Text(serde_json::to_string(&resp).unwrap().into()))
                                    .await;
                            }
                            Some(DELEGATION_SUBMIT_TYPE) => {
                                let submit: DelegationSubmit = serde_json::from_value(val).unwrap();
                                let (env_id, sup_int, sup_del) = {
                                    let g = st.lock().unwrap();
                                    (g.env_id.clone(), g.supports_interrupt, g.supports_delegation)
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
                                    supports_interrupt: sup_int,
                                    supports_delegation: sup_del,
                                };
                                let _ = ws
                                    .send(WsMessage::Text(serde_json::to_string(&ack).unwrap().into()))
                                    .await;
                            }
                            Some(CHAT_SUBMIT_TYPE) => {
                                let submit: clowder_protocol::ChatSubmit =
                                    serde_json::from_value(val).unwrap();
                                let (env_id, sup_int, hold, reject_err, bad_session, cap_proj) = {
                                    let mut g = st.lock().unwrap();
                                    g.received_chat_submits.push(submit.clone());
                                    (
                                        g.env_id.clone(),
                                        g.supports_interrupt,
                                        g.chat_submit_hold,
                                        g.chat_submit_reject_error.clone(),
                                        g.chat_submit_bad_session,
                                        g.capabilities_projection.clone(),
                                    )
                                };
                                if !hold {
                                    let ack = if let Some(err) = reject_err {
                                        ChatAck {
                                            message_type: CHAT_ACK_TYPE.into(),
                                            request_id: submit.request_id,
                                            session_id: submit.session_id,
                                            environment_id: env_id,
                                            ok: false,
                                            error: Some(err),
                                            interactions: vec![],
                                            supports_interrupt: false,
                                            capabilities: None,
                                        }
                                    } else {
                                        ChatAck {
                                            message_type: CHAT_ACK_TYPE.into(),
                                            request_id: submit.request_id,
                                            session_id: if bad_session {
                                                "ses_wrong_0123456789abcdef01".into()
                                            } else {
                                                submit.session_id
                                            },
                                            environment_id: env_id,
                                            ok: true,
                                            error: None,
                                            interactions: vec!["permission".into()],
                                            supports_interrupt: sup_int,
                                            capabilities: cap_proj,
                                        }
                                    };
                                    let _ = ws
                                        .send(WsMessage::Text(
                                            serde_json::to_string(&ack).unwrap().into(),
                                        ))
                                        .await;
                                }
                            }
                            Some(CHAT_STOP_TYPE) => {
                                let stop: clowder_protocol::ChatStop =
                                    serde_json::from_value(val).unwrap();
                                let ack = clowder_protocol::ChatStopAck {
                                    message_type: clowder_protocol::CHAT_STOP_ACK_TYPE.into(),
                                    request_id: stop.request_id,
                                    session_id: stop.session_id,
                                    environment_id: stop.environment_id,
                                    connection_generation: stop.connection_generation,
                                    expected_system_account: stop.expected_system_account,
                                    ok: true,
                                    outcome: clowder_protocol::StopOutcome::Accepted,
                                };
                                let _ = ws
                                    .send(WsMessage::Text(serde_json::to_string(&ack).unwrap().into()))
                                    .await;
                            }
                            Some(DELEGATION_CANCEL_TYPE) => {
                                let cancel: DelegationCancel =
                                    serde_json::from_value(val).unwrap();
                                st.lock().unwrap().received_delegation_cancels.push(cancel.clone());
                                let ack = DelegationCancelAck {
                                    message_type: DELEGATION_CANCEL_ACK_TYPE.into(),
                                    cancel_id: cancel.cancel_id,
                                    delegation_id: cancel.delegation_id,
                                    environment_id: cancel.environment_id,
                                    connection_generation: cancel.connection_generation,
                                    ok: true,
                                    outcome: DelegationCancelAckOutcome::Cancelling,
                                    error: None,
                                };
                                let _ = ws
                                    .send(WsMessage::Text(serde_json::to_string(&ack).unwrap().into()))
                                    .await;
                            }
                            Some(clowder_protocol::CHAT_EVENT_ACK_TYPE) => {
                                if let Ok(ack) = serde_json::from_value::<clowder_protocol::ChatEventAck>(val) {
                                    st.lock().unwrap().received_chat_event_acks.push(ack);
                                }
                            }
                            Some(clowder_protocol::CHAT_SYNC_REQUEST_TYPE) => {
                                let auto = st.lock().unwrap().auto_complete_chat_sync;
                                if auto {
                                    let req: clowder_protocol::ChatSyncRequest =
                                        serde_json::from_value(val).unwrap();
                                    let done = clowder_protocol::ChatSyncDone {
                                        message_type: clowder_protocol::CHAT_SYNC_DONE_TYPE.into(),
                                        environment_id: req.environment_id,
                                        connection_generation: req.connection_generation,
                                        expected_system_account: req.expected_system_account,
                                        sessions: req
                                            .sessions
                                            .into_iter()
                                            .map(|c| clowder_protocol::ChatSyncSessionStatus {
                                                session_id: c.session_id,
                                                state: clowder_protocol::ChatSyncSessionState::Synced,
                                                reason: None,
                                                unverified_request_id: None,
                                                active_interactions: vec![],
                                                interactions: vec!["permission".into()],
                                                supports_interrupt: true,
                                                capabilities: None,
                                            })
                                            .collect(),
                                    };
                                    let _ = ws
                                        .send(WsMessage::Text(
                                            serde_json::to_string(&done).unwrap().into(),
                                        ))
                                        .await;
                                }
                            }
                            Some(DELEGATION_SYNC_REQUEST_TYPE) => {
                                let req: DelegationSyncRequest =
                                    serde_json::from_value(val).unwrap();
                                let done = DelegationSyncDone {
                                    message_type: DELEGATION_SYNC_DONE_TYPE.into(),
                                    environment_id: req.environment_id,
                                    connection_generation: req.connection_generation,
                                    expected_system_account: req.expected_system_account,
                                    delegations: req
                                        .delegations
                                        .into_iter()
                                        .map(|c| DelegationSyncStatus {
                                            receipt: None,
                                            delegation_id: c.delegation_id,
                                            child_confirmed: c.child_confirmed,
                                            sync_state: DelegationSyncState::NeedsVerification,
                                            authoritative_state: None,
                                            reason: Some(
                                                DelegationVerificationReason::DaemonRestarted,
                                            ),
                                            supports_delegation: true,
                                        })
                                        .collect(),
                                };
                                let _ = ws
                                    .send(WsMessage::Text(
                                        serde_json::to_string(&done).unwrap().into(),
                                    ))
                                    .await;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });
        Self { state, tx, handle }
    }

    fn send_json<T: serde::Serialize>(&self, frame: &T) {
        let text = serde_json::to_string(frame).unwrap();
        self.tx.send(WsMessage::Text(text.into())).unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn send_delegation_terminal(
        &self,
        delegation_id: &str,
        child_request_id: &str,
        child_session_id: &str,
        env_id: &str,
        generation: u64,
        daemon_seq: u64,
        state: DelegationTerminalState,
    ) {
        let frame = DelegationEventFrame {
            message_type: DELEGATION_EVENT_TYPE.into(),
            delegation_id: delegation_id.to_owned(),
            child_request_id: child_request_id.to_owned(),
            child_session_id: child_session_id.to_owned(),
            environment_id: env_id.to_owned(),
            connection_generation: generation,
            daemon_seq,
            event_id: format!("{child_request_id}:{daemon_seq}"),
            event: DelegationEventData::Terminal {
                state,
                error_code: match state {
                    DelegationTerminalState::Failed => Some("query_failed".into()),
                    DelegationTerminalState::Incomplete => Some("delegation_uncertain".into()),
                    _ => None,
                },
                summary: None,
            },
        };
        self.send_json(&frame);
    }

    fn send_chat_delta(
        &self,
        session_id: &str,
        request_id: &str,
        env_id: &str,
        daemon_seq: u64,
        text: &str,
    ) {
        let frame = clowder_protocol::ChatEventFrame {
            message_type: clowder_protocol::CHAT_EVENT_TYPE.into(),
            request_id: request_id.to_owned(),
            environment_id: env_id.to_owned(),
            session_id: session_id.to_owned(),
            event_id: Some(format!("{request_id}:{daemon_seq}")),
            daemon_seq: Some(daemon_seq),
            event: clowder_protocol::ChatEventData::Delta {
                message_id: format!("msg_{daemon_seq}"),
                delta: text.to_owned(),
            },
        };
        self.send_json(&frame);
    }

    fn send_chat_terminal(
        &self,
        session_id: &str,
        request_id: &str,
        env_id: &str,
        daemon_seq: u64,
        status: &str,
    ) {
        let frame = clowder_protocol::ChatEventFrame {
            message_type: clowder_protocol::CHAT_EVENT_TYPE.into(),
            request_id: request_id.to_owned(),
            environment_id: env_id.to_owned(),
            session_id: session_id.to_owned(),
            event_id: Some(format!("{request_id}:{daemon_seq}")),
            daemon_seq: Some(daemon_seq),
            event: clowder_protocol::ChatEventData::Terminal {
                status: status.to_owned(),
                error: None,
            },
        };
        self.send_json(&frame);
    }

    fn send_chat_ack(
        &self,
        request_id: &str,
        session_id: &str,
        env_id: &str,
        ok: bool,
        error: Option<&str>,
    ) {
        let ack = ChatAck {
            message_type: CHAT_ACK_TYPE.into(),
            request_id: request_id.to_owned(),
            session_id: session_id.to_owned(),
            environment_id: env_id.to_owned(),
            ok,
            error: error.map(str::to_owned),
            interactions: if ok {
                vec!["permission".into()]
            } else {
                vec![]
            },
            supports_interrupt: ok,
            capabilities: None,
        };
        self.send_json(&ack);
    }

    fn send_chat_sync_batch(
        &self,
        env_id: &str,
        generation: u64,
        system_account: &str,
        events: Vec<clowder_protocol::ChatSyncEvent>,
    ) {
        let batch = clowder_protocol::ChatSyncBatch {
            message_type: clowder_protocol::CHAT_SYNC_BATCH_TYPE.into(),
            environment_id: env_id.to_owned(),
            connection_generation: generation,
            expected_system_account: system_account.to_owned(),
            verified_request_id: None,
            events,
        };
        self.send_json(&batch);
    }

    fn send_chat_sync_done(
        &self,
        env_id: &str,
        generation: u64,
        system_account: &str,
        sessions: Vec<clowder_protocol::ChatSyncSessionStatus>,
    ) {
        let done = clowder_protocol::ChatSyncDone {
            message_type: clowder_protocol::CHAT_SYNC_DONE_TYPE.into(),
            environment_id: env_id.to_owned(),
            connection_generation: generation,
            expected_system_account: system_account.to_owned(),
            sessions,
        };
        self.send_json(&done);
    }

    fn chat_submits(&self) -> Vec<clowder_protocol::ChatSubmit> {
        self.state.lock().unwrap().received_chat_submits.clone()
    }
}

#[allow(clippy::too_many_arguments)]
async fn http_enqueue_supplement(
    server: &TestServer,
    client: &reqwest::Client,
    cookie: &str,
    csrf: &str,
    delegation_id: &str,
    idem_key: &str,
    text: &str,
    expected_epoch: i64,
) -> (reqwest::StatusCode, Value) {
    let resp = client
        .post(server.url(&format!("/api/delegations/{delegation_id}/supplements")))
        .header("Cookie", cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", csrf)
        .header("Idempotency-Key", idem_key)
        .json(&json!({
            "text": text,
            "expected_controller_epoch": expected_epoch,
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    (status, body)
}

async fn http_enqueue_supplement_bearer(
    server: &TestServer,
    client: &reqwest::Client,
    bearer_secret: &str,
    delegation_id: &str,
    idem_key: &str,
    text: &str,
    expected_epoch: i64,
) -> (reqwest::StatusCode, Value) {
    let resp = client
        .post(server.url(&format!("/api/delegations/{delegation_id}/supplements")))
        .header("Authorization", format!("Bearer {bearer_secret}"))
        .header("Idempotency-Key", idem_key)
        .json(&json!({
            "text": text,
            "expected_controller_epoch": expected_epoch,
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    (status, body)
}

// #1: FIFO next-round only, zero in-turn materialization
#[tokio::test]
async fn queue_fifo_next_round_only_no_in_turn() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q1", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_q01_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q01-d1",
        "initial turn",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    // Enqueue q1 (running), transition to waiting, enqueue q2 & q3.
    let (s1, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q01-1",
        "step 1",
        2,
    )
    .await;
    assert_eq!(s1, 202);
    assert_eq!(b1["seq"], 1);
    assert_eq!(b1["state"], "queued");
    assert_eq!(b1["idempotent_replay"], false);
    assert_eq!(b1["delegation_id"], d_id);
    assert_eq!(b1["child_session_id"], d_csid);
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();

    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET state = 'waiting' WHERE id = ?1",
            params![d_id],
        )
        .unwrap();
    }
    let (s2, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q01-2",
        "step 2",
        2,
    )
    .await;
    let (s3, b3) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q01-3",
        "step 3",
        2,
    )
    .await;
    assert_eq!(s2, 202);
    assert_eq!(b2["seq"], 2);
    assert_eq!(s3, 202);
    assert_eq!(b3["seq"], 3);
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();
    let q3_id = b3["queue_id"].as_str().unwrap().to_owned();

    // While initial turn is still running/waiting: ZERO chat_requests, ZERO chat_submit, ZERO supplement_materialized!
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon.chat_submits().len(), 0);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_requests WHERE session_id = ?1",
            &d_csid
        ),
        0
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        0
    );

    // Complete initial turn Succeeded -> T1 materializes ONLY q1 (`allow_create_session = false`).
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(|| daemon.chat_submits().len() == 1, "q1 materialized").await;
    let sub1 = &daemon.chat_submits()[0];
    assert_eq!(sub1.request_id, format!("req_{q1_id}"));
    assert_eq!(sub1.session_id, d_csid);
    assert_eq!(sub1.text, "step 1");
    assert_eq!(sub1.delegation_generation, ready.connection_generation);
    assert!(!sub1.allow_create_session);
    assert!(sub1.references.is_empty());
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "materialized"
        },
        "q1 settled materialized",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "queued"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q3_id
        ),
        "queued"
    );

    // q1 Delta MUST NOT materialize q2 (no in-turn)!
    daemon.send_chat_delta(&d_csid, &sub1.request_id, &env_id, 1, "working on step 1");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon.chat_submits().len(), 1);
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "queued"
    );

    // q1 Terminal(succeeded) -> T2 materializes ONLY q2!
    daemon.send_chat_terminal(&d_csid, &sub1.request_id, &env_id, 2, "succeeded");
    wait_until(|| daemon.chat_submits().len() == 2, "q2 materialized").await;
    let sub2 = &daemon.chat_submits()[1];
    assert_eq!(sub2.request_id, format!("req_{q2_id}"));
    assert_eq!(sub2.text, "step 2");
    assert!(!sub2.allow_create_session);
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q2_id,
            ) == "materialized"
        },
        "q2 settled materialized",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q3_id
        ),
        "queued"
    );

    // q2 Terminal(succeeded) -> T2 materializes q3!
    daemon.send_chat_terminal(&d_csid, &sub2.request_id, &env_id, 3, "succeeded");
    wait_until(|| daemon.chat_submits().len() == 3, "q3 materialized").await;
    let sub3 = &daemon.chat_submits()[2];
    assert_eq!(sub3.request_id, format!("req_{q3_id}"));
    assert_eq!(sub3.text, "step 3");
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q3_id,
            ) == "materialized"
        },
        "q3 settled materialized",
    )
    .await;
    daemon.send_chat_terminal(&d_csid, &sub3.request_id, &env_id, 4, "succeeded");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(daemon.chat_submits().len(), 3);
    daemon.handle.abort();
}

// #2: Idempotency truth table (replay across active/full/terminal, conflict, stale epoch priority, 16-item quota, monotonic seq)
#[tokio::test]
async fn queue_idempotency_key_fingerprint_and_limit() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q2", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_q02_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q02-d1",
        "quota test",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    // Fill active queue to exact cap (16 items).
    let mut first_qid = String::new();
    for i in 1..=16 {
        let (st, body) = http_enqueue_supplement(
            &server,
            &client,
            &cookie,
            &csrf,
            &d_id,
            &format!("idem-q02-{i}"),
            &format!("task {i}"),
            2,
        )
        .await;
        assert_eq!(st, 202, "item {i} failed: {body}");
        assert_eq!(body["seq"], i);
        assert_eq!(body["idempotent_replay"], false);
        if i == 1 {
            first_qid = body["queue_id"].as_str().unwrap().to_owned();
        }
    }

    // 17th distinct key -> 429 limit_exceeded!
    let (st17, b17) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q02-17",
        "overflow",
        2,
    )
    .await;
    assert_eq!(st17, 429);
    assert_eq!(b17["error"], "limit_exceeded");

    // Same key + same fingerprint while FULL -> 202 idempotent_replay = true (0 new writes/events)!
    let ev_before = db_query_i64(
        &fixture.db,
        "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_queued'",
        &d_id,
    );
    let (st_rep, b_rep) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q02-1",
        "task 1",
        2,
    )
    .await;
    assert_eq!(st_rep, 202);
    assert_eq!(b_rep["idempotent_replay"], true);
    assert_eq!(b_rep["queue_id"], first_qid);
    assert_eq!(b_rep["seq"], 1);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_queued'",
            &d_id
        ),
        ev_before
    );

    // Same key + changed text -> 409 idempotency_conflict!
    let (st_cf, b_cf) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q02-1",
        "mutated text",
        2,
    )
    .await;
    assert_eq!(st_cf, 409);
    assert_eq!(b_cf["error"], "idempotency_conflict");

    // Takeover 2 -> 3 invalidates all 16 old-epoch queued rows -> quota immediately freed, next seq = 17 (monotonic, never reuses 1..16)!
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 2)
            .await
            .0,
        200
    );
    // Stale controller (epoch 2) replaying old key MUST get 409 stale_controller_epoch BEFORE idempotency!
    let (st_stale_rep, b_stale_rep) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q02-1",
        "task 1",
        2,
    )
    .await;
    assert_eq!(st_stale_rep, 409);
    assert_eq!(b_stale_rep["error"], "stale_controller_epoch");

    let (st_e3, b_e3) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q02-e3-17",
        "epoch 3 item",
        3,
    )
    .await;
    assert_eq!(st_e3, 202);
    assert_eq!(b_e3["seq"], 17);
    let q17_id = b_e3["queue_id"].as_str().unwrap().to_owned();

    // Complete initial turn Succeeded -> q17 materializes; now D is terminal `succeeded`:
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q17_id,
            ) == "materialized"
        },
        "q17 materialized",
    )
    .await;

    // D1 Option A truth table on terminal delegation:
    // (a) Current controller replaying existing key with same 4-col fingerprint -> 200 OK, idempotent_replay = true!
    let (st_term_rep, b_term_rep) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q02-e3-17",
        "epoch 3 item",
        3,
    )
    .await;
    assert_eq!(st_term_rep, 200);
    assert_eq!(b_term_rep["idempotent_replay"], true);
    assert_eq!(b_term_rep["state"], "materialized");
    assert_eq!(
        b_term_rep["materialized_request_id"],
        format!("req_{q17_id}")
    );
    // (b) Current controller replaying existing key with mutated text on terminal -> 409 idempotency_conflict!
    let (st_term_cf, b_term_cf) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q02-e3-17",
        "different",
        3,
    )
    .await;
    assert_eq!(st_term_cf, 409);
    assert_eq!(b_term_cf["error"], "idempotency_conflict");
    // (c) Current controller NEW key on terminal succeeded -> 409 already_terminal!
    let (st_term_new, b_term_new) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q02-after-succeeded",
        "new after terminal",
        3,
    )
    .await;
    assert_eq!(st_term_new, 409);
    assert_eq!(b_term_new["error"], "already_terminal");
    // (d) Old epoch on terminal -> 409 stale_controller_epoch (epoch CAS strictly before terminal)!
    let (st_term_old, b_term_old) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q02-old-after-term",
        "old epoch",
        2,
    )
    .await;
    assert_eq!(st_term_old, 409);
    assert_eq!(b_term_old["error"], "stale_controller_epoch");

    daemon.handle.abort();
}

// #3: Controller epoch guard, proactive takeover invalidation, and G1 defensive invalidation
#[tokio::test]
async fn queue_epoch_guard_and_old_epoch_invalidation() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q3", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_q03_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q03-d1",
        "epoch guard",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();

    // Before takeover (still ParentSession epoch 1): Browser enqueue MUST return 409 stale_controller_epoch!
    let (s0, b0) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q03-0",
        "before takeover",
        1,
    )
    .await;
    assert_eq!(s0, 409);
    assert_eq!(b0["error"], "stale_controller_epoch");

    // Controller A (Browser) takes over 1 -> 2 and enqueues q1, q2.
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );
    let (s1, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q03-1",
        "a1",
        2,
    )
    .await;
    let (s2, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q03-2",
        "a2",
        2,
    )
    .await;
    assert_eq!(s1, 202);
    assert_eq!(s2, 202);
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();

    // Controller B (Bearer token with delegation + write_sessions) takes over 2 -> 3.
    let (_tok_id, tok_secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "ctrl-b",
        json!(["delegation", "write_sessions", "read_targets"]),
    )
    .await;
    let tk_resp = client
        .post(server.url(&format!("/api/delegations/{d_id}/takeover")))
        .header("Authorization", format!("Bearer {tok_secret}"))
        .json(&json!({"expected_controller_epoch": 2}))
        .send()
        .await
        .unwrap();
    assert_eq!(tk_resp.status(), 200);

    // q1 & q2 proactively transitioned to `epoch_invalidated` immediately (visible in #110 tree)!
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "epoch_invalidated"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "epoch_invalidated"
    );
    let tree = http_get_tree(&server, &client, &cookie, &d_id).await;
    let qs = tree["tree"]["queued_supplements"].as_array().unwrap();
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[0]["state"], "epoch_invalidated");
    assert_eq!(qs[1]["state"], "epoch_invalidated");

    // Controller A (old controller) cannot enqueue new key OR replay old key (even if guessing epoch 3)!
    assert_eq!(
        http_enqueue_supplement(
            &server,
            &client,
            &cookie,
            &csrf,
            &d_id,
            "idem-q03-1",
            "a1",
            2
        )
        .await
        .0,
        409
    );
    assert_eq!(
        http_enqueue_supplement(
            &server,
            &client,
            &cookie,
            &csrf,
            &d_id,
            "idem-q03-a-guess",
            "a3",
            3
        )
        .await
        .0,
        409
    );

    // Inject a rogue old-epoch `queued` row directly into DB to verify G1 defensive invalidation too!
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO queued_supplements (
                queue_id, account_id, delegation_id, child_session_id, seq,
                controller_kind, controller_id, controller_epoch, idempotency_key,
                text, state, materialized_request_id, error_code, created_at, updated_at
             ) VALUES (
                'qsup_q03_rogue_0123456789abc', 1, ?1, ?2, 3,
                'http_browser', 'account:1', 2, 'idem-q03-rogue',
                'must never run', 'queued', NULL, NULL, 100, 100
             )",
            params![d_id, d_csid],
        )
        .unwrap();
    }

    // Controller B enqueues q4 (seq=4, epoch=3).
    let (s4, b4) = http_enqueue_supplement_bearer(
        &server,
        &client,
        &tok_secret,
        &d_id,
        "idem-q03-b1",
        "b valid item",
        3,
    )
    .await;
    assert_eq!(s4, 202);
    assert_eq!(b4["seq"], 4);
    let q4_id = b4["queue_id"].as_str().unwrap().to_owned();

    // Initial turn completes Succeeded -> rogue epoch-2 row invalidated by G1, ONLY q4 materializes!
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(|| daemon.chat_submits().len() == 1, "q4 materialized").await;
    assert_eq!(daemon.chat_submits()[0].request_id, format!("req_{q4_id}"));
    assert_eq!(daemon.chat_submits()[0].text, "b valid item");
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "qsup_q03_rogue_0123456789abc"
        ),
        "epoch_invalidated"
    );

    daemon.handle.abort();
}

// #4: #114 child/tree cancel clears non-fenced queued, blocks enqueue during pending cancel, preserves fenced child queue
#[tokio::test]
async fn queue_cancel_child_tree_clears_queued_and_blocks_materialization() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q4", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_q04_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let root = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q04-root",
        "root task",
    )
    .await;
    let root_id = root["delegation_id"].as_str().unwrap().to_owned();
    let root_creq = root["child_request_id"].as_str().unwrap().to_owned();
    let root_csid = root["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &root_id, 1)
            .await
            .0,
        200
    );

    // Seed two children under root: C1 (not taken over -> cancelled by tree) and C2 (taken over -> epoch_fenced, preserved!).
    let c1_id = "dlg_q04_c1_0123456789abcdef0";
    let c1_csid = "ses_q04_c1_0123456789abcdef0";
    let c1_creq = "creq_q04_c1_0123456789abcdef";
    let c2_id = "dlg_q04_c2_0123456789abcdef0";
    let c2_csid = "ses_q04_c2_0123456789abcdef0";
    let c2_creq = "creq_q04_c2_0123456789abcdef";
    let conn_gen = ready.connection_generation.unwrap();
    db_seed_descendant_delegation(
        &fixture.db,
        c1_id,
        &root_id,
        &root_csid,
        &root_id,
        2,
        &env_id,
        "alice",
        conn_gen,
        c1_creq,
        Some(c1_csid),
        "running",
        "parent_session",
        &root_csid,
        1,
        101,
    );
    db_seed_descendant_delegation(
        &fixture.db,
        c2_id,
        &root_id,
        &root_csid,
        &root_id,
        2,
        &env_id,
        "alice",
        conn_gen,
        c2_creq,
        Some(c2_csid),
        "running",
        "http_browser",
        "account:1",
        2,
        102,
    );

    let (sr, br) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &root_id,
        "idem-q04-root",
        "root q1",
        2,
    )
    .await;
    assert_eq!(sr, 202);
    let q_root = br["queue_id"].as_str().unwrap().to_owned();
    db_seed_queued_supplement(
        &fixture.db,
        "qsup_q04_c1_0123456789abcdef",
        c1_id,
        c1_csid,
        1,
        "queued",
    );
    let (sc2, bc2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        c2_id,
        "idem-q04-c2",
        "c2 preserved q1",
        2,
    )
    .await;
    assert_eq!(sc2, 202);
    let q_c2 = bc2["queue_id"].as_str().unwrap().to_owned();

    // Tree cancel on root -> cancels root & C1 queued supplements, skips epoch-fenced C2!
    let (stc, bc) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &root_id,
        "idem-q04-tree",
        "tree",
        2,
    )
    .await;
    assert_eq!(stc, 202);
    assert_eq!(bc["cancelled_supplements_count"], 2);
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q_root
        ),
        "cancelled"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "qsup_q04_c1_0123456789abcdef"
        ),
        "cancelled"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q_c2
        ),
        "queued"
    );

    // New enqueue on root while tree cancel is still pending -> 409 invalid_state_transition!
    let (sp, bp) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &root_id,
        "idem-q04-during-cancel",
        "blocked",
        2,
    )
    .await;
    assert_eq!(sp, 409);
    assert_eq!(bp["error"], "invalid_state_transition");

    // Root terminates Cancelled -> 0 chat_submit on root; enqueue now returns 409 already_terminal.
    daemon.send_delegation_terminal(
        &root_id,
        &root_creq,
        &root_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_delegation_state(&fixture.db, &root_id) == "cancelled",
        "root cancelled",
    )
    .await;
    let (sa, ba) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &root_id,
        "idem-q04-after-cancel",
        "too late",
        2,
    )
    .await;
    assert_eq!(sa, 409);
    assert_eq!(ba["error"], "already_terminal");
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &root_id
        ),
        0
    );

    // Epoch-fenced C2 completes Succeeded -> its preserved queue item materializes normally!
    daemon.send_delegation_terminal(
        c2_id,
        c2_creq,
        c2_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || daemon.chat_submits().len() == 1,
        "fenced C2 supplement materialized",
    )
    .await;
    assert_eq!(daemon.chat_submits()[0].request_id, format!("req_{q_c2}"));
    assert_eq!(daemon.chat_submits()[0].session_id, c2_csid);
    daemon.handle.abort();
}

// #5: Initial turn current_turn cancel -> Terminal(Cancelled) clears residual queued & blocks followup
#[tokio::test]
async fn queue_initial_turn_terminal_cancels_residual_and_blocks_followup() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q5", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_q05_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q05-d1",
        "initial cancel",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let (s1, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q05-1",
        "q1",
        2,
    )
    .await;
    let (s2, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q05-2",
        "q2",
        2,
    )
    .await;
    assert_eq!(s1, 202);
    assert_eq!(s2, 202);
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();

    // Initiate #114 initial-turn current_turn cancel: acceptance MUST leave q1/q2 `queued`.
    let (sc, _) = http_cancel(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q05-ct",
        "current_turn",
        2,
    )
    .await;
    assert_eq!(sc, 202);
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "queued"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "queued"
    );

    // Authoritative Terminal(Cancelled) terminates D and clears q1/q2 to `cancelled` in the same tx!
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Cancelled,
    );
    wait_until(
        || db_delegation_state(&fixture.db, &d_id) == "cancelled",
        "d cancelled",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "cancelled"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "cancelled"
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon.chat_submits().len(), 0);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        0
    );
    let (sa, ba) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q05-3",
        "after cancel",
        2,
    )
    .await;
    assert_eq!(sa, 409);
    assert_eq!(ba["error"], "already_terminal");
    daemon.handle.abort();
}

// #6: dispatching -> restart -> uncertain blocks FIFO head strictly (zero auto-resend, q2 never overtakes)
#[tokio::test]
async fn queue_dispatching_restart_becomes_uncertain_blocks_fifo_head() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q6", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let mut beh = QueueDaemonBehavior::new(&env_id, "alice");
    beh.chat_submit_hold = true; // Hold ChatAck so q1 stays `dispatching` at restart!
    let daemon = QueueFakeDaemon::spawn(ws, beh);

    let parent_sid = "ses_q06_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q06-d1",
        "restart head block",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let (s1, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q06-1",
        "q1 dispatching",
        2,
    )
    .await;
    let (s2, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q06-2",
        "q2 must stay blocked",
        2,
    )
    .await;
    assert_eq!(s1, 202);
    assert_eq!(s2, 202);
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();

    // Complete initial turn -> q1 dispatched & held in `dispatching`.
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(|| daemon.chat_submits().len() == 1, "q1 sent while held").await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "dispatching"
    );

    // Simulate hard server restart while q1 is `dispatching` (force DB state to dispatching right before start
    // in case graceful stop ran Drop guard first).
    daemon.handle.abort();
    server.stop();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("UPDATE queued_supplements SET state = 'dispatching', error_code = NULL WHERE queue_id = ?1", params![q1_id]).unwrap();
        conn.execute(
            "UPDATE chat_requests SET state = 'submitting', error = NULL WHERE request_id = ?1",
            params![format!("req_{q1_id}")],
        )
        .unwrap();
    }

    let server2 = fixture.start();
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "uncertain"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT error_code FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "delegation_uncertain"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM chat_requests WHERE request_id = ?1",
            &format!("req_{q1_id}")
        ),
        "uncertain"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "queued"
    );

    // Reconnect Daemon WITHOUT reporting q1 events (Daemon never executed q1) + chat_sync_done(Synced):
    // q1 MUST stay uncertain, 0 auto-resend, q2 MUST NOT overtake!
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let daemon2 = QueueFakeDaemon::spawn(ws2, QueueDaemonBehavior::new(&env_id, "alice"));
    daemon2.send_chat_sync_done(
        &env_id,
        ready2.connection_generation.unwrap(),
        "alice",
        vec![clowder_protocol::ChatSyncSessionStatus {
            session_id: d_csid.clone(),
            state: clowder_protocol::ChatSyncSessionState::Synced,
            reason: None,
            unverified_request_id: None,
            active_interactions: vec![],
            interactions: vec!["permission".into()],
            supports_interrupt: true,
            capabilities: None,
        }],
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        daemon2.chat_submits().len(),
        0,
        "zero auto-resend and zero q2 overtake"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "uncertain"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "queued"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_requests WHERE request_id = ?1",
            &format!("req_{q2_id}")
        ),
        0
    );

    daemon2.handle.abort();
}

// #7: Restart never auto-resends (a) uncertain head, (b) already-materialized q1, (c) quiet queued item on already-delivered delegation
#[tokio::test]
async fn queue_no_auto_resend_after_restart_and_exactly_one_materialized_request() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q7", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_q07_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // (b) D1: q1 already materialized before restart -> after restart + reconnect, 0 resend, 1 chat_request, 1 supplement_materialized.
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q07-d1",
        "already mat",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_creq = d1["child_request_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );
    let (s1, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-q07-1",
        "already materialized",
        2,
    )
    .await;
    assert_eq!(s1, 202);
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &d1_id,
        &d1_creq,
        &d1_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "materialized"
        },
        "q1 materialized",
    )
    .await;

    // (c) D2: already Succeeded + Delivered BEFORE restart with a quiet queued row (e.g. target was offline) -> empty sync MUST NOT auto-dispatch!
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q07-d2",
        "quiet queued",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_creq = d2["child_request_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );
    daemon.send_delegation_terminal(
        &d2_id,
        &d2_creq,
        &d2_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT result_delivery_state FROM delegations WHERE id = ?1",
                &d2_id,
            ) == "delivered"
        },
        "d2 delivered",
    )
    .await;
    db_seed_queued_supplement(
        &fixture.db,
        "qsup_q07_quiet_0123456789abc",
        &d2_id,
        &d2_csid,
        1,
        "queued",
    );

    // Restart server & reconnect daemon with empty sync_done(Synced).
    daemon.handle.abort();
    server.stop();
    let server2 = fixture.start();
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let daemon2 = QueueFakeDaemon::spawn(ws2, QueueDaemonBehavior::new(&env_id, "alice"));
    daemon2.send_chat_sync_done(
        &env_id,
        ready2.connection_generation.unwrap(),
        "alice",
        vec![
            clowder_protocol::ChatSyncSessionStatus {
                session_id: d1_csid.clone(),
                state: clowder_protocol::ChatSyncSessionState::Synced,
                reason: None,
                unverified_request_id: None,
                active_interactions: vec![],
                interactions: vec!["permission".into()],
                supports_interrupt: true,
                capabilities: None,
            },
            clowder_protocol::ChatSyncSessionStatus {
                session_id: d2_csid.clone(),
                state: clowder_protocol::ChatSyncSessionState::Synced,
                reason: None,
                unverified_request_id: None,
                active_interactions: vec![],
                interactions: vec!["permission".into()],
                supports_interrupt: true,
                capabilities: None,
            },
        ],
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        daemon2.chat_submits().len(),
        0,
        "restart + empty sync must never resend or silently dispatch"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_requests WHERE session_id = ?1",
            &d1_csid
        ),
        1
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d1_id
        ),
        1
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            "qsup_q07_quiet_0123456789abc"
        ),
        "queued"
    );
    daemon2.handle.abort();
}

// #8: Predecessor failed / incomplete / interrupted / needs_verification blocks materialization
#[tokio::test]
async fn queue_predecessor_cancel_failed_interrupted_blocks_materialization() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q8", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));
    let conn_gen = ready.connection_generation.unwrap();

    let parent_sid = "ses_q08_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // (a) Initial turn Failed -> queued preserved & 0 chat_submit.
    let da = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q08-a",
        "fail init",
    )
    .await;
    let da_id = da["delegation_id"].as_str().unwrap().to_owned();
    let da_creq = da["child_request_id"].as_str().unwrap().to_owned();
    let da_csid = da["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &da_id, 1)
            .await
            .0,
        200
    );
    let (_, b_qa) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &da_id,
        "idem-q08-a",
        "after fail",
        2,
    )
    .await;
    let qa_id = b_qa["queue_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &da_id,
        &da_creq,
        &da_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Failed,
    );
    wait_until(
        || db_delegation_state(&fixture.db, &da_id) == "failed",
        "da failed",
    )
    .await;

    // (b) Initial turn Incomplete -> queued preserved & 0 chat_submit.
    let db_dlg = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q08-b",
        "incomplete init",
    )
    .await;
    let db_id = db_dlg["delegation_id"].as_str().unwrap().to_owned();
    let db_creq = db_dlg["child_request_id"].as_str().unwrap().to_owned();
    let db_csid = db_dlg["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &db_id, 1)
            .await
            .0,
        200
    );
    let (_, b_qb) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &db_id,
        "idem-q08-b",
        "after incomplete",
        2,
    )
    .await;
    let qb_id = b_qb["queue_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &db_id,
        &db_creq,
        &db_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Incomplete,
    );
    wait_until(
        || db_delegation_state(&fixture.db, &db_id) == "incomplete",
        "db incomplete",
    )
    .await;

    // (c) q1 continuation turn Terminal(failed) -> q2 remains queued & blocked!
    let dc = http_create_delegation_running(
        &server, &client, &cookie, &csrf, parent_sid, &env_id, "alice", "rk-q08-c", "q1 fail",
    )
    .await;
    let dc_id = dc["delegation_id"].as_str().unwrap().to_owned();
    let dc_creq = dc["child_request_id"].as_str().unwrap().to_owned();
    let dc_csid = dc["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &dc_id, 1)
            .await
            .0,
        200
    );
    let (_, b_qc1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &dc_id,
        "idem-q08-c1",
        "c1",
        2,
    )
    .await;
    let (_, b_qc2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &dc_id,
        "idem-q08-c2",
        "c2",
        2,
    )
    .await;
    let qc1_id = b_qc1["queue_id"].as_str().unwrap().to_owned();
    let qc2_id = b_qc2["queue_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &dc_id,
        &dc_creq,
        &dc_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &qc1_id,
            ) == "materialized"
        },
        "qc1 mat",
    )
    .await;
    daemon.send_chat_terminal(&dc_csid, &format!("req_{qc1_id}"), &env_id, 1, "failed");

    // (d) q1 continuation turn Terminal(interrupted) -> q2 remains queued & blocked!
    let dd = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q08-d",
        "q1 interrupted",
    )
    .await;
    let dd_id = dd["delegation_id"].as_str().unwrap().to_owned();
    let dd_creq = dd["child_request_id"].as_str().unwrap().to_owned();
    let dd_csid = dd["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &dd_id, 1)
            .await
            .0,
        200
    );
    let (_, b_qd1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &dd_id,
        "idem-q08-d1",
        "d1",
        2,
    )
    .await;
    let (_, b_qd2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &dd_id,
        "idem-q08-d2",
        "d2",
        2,
    )
    .await;
    let qd1_id = b_qd1["queue_id"].as_str().unwrap().to_owned();
    let qd2_id = b_qd2["queue_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &dd_id,
        &dd_creq,
        &dd_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &qd1_id,
            ) == "materialized"
        },
        "qd1 mat",
    )
    .await;
    daemon.send_chat_terminal(
        &dd_csid,
        &format!("req_{qd1_id}"),
        &env_id,
        1,
        "interrupted",
    );

    // (e) chat_session_recovery.needs_verification = 1 blocks materialization even when initial turn succeeds!
    let de = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q08-e",
        "recovery blocked",
    )
    .await;
    let de_id = de["delegation_id"].as_str().unwrap().to_owned();
    let de_creq = de["child_request_id"].as_str().unwrap().to_owned();
    let de_csid = de["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &de_id, 1)
            .await
            .0,
        200
    );
    let (_, b_qe1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &de_id,
        "idem-q08-e1",
        "e1",
        2,
    )
    .await;
    let qe1_id = b_qe1["queue_id"].as_str().unwrap().to_owned();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_session_recovery (session_id, needs_verification, verification_reason, continuation_unavailable_reason, updated_at)
             VALUES (?1, 1, 'daemon_restarted', NULL, 200)",
            params![de_csid],
        )
        .unwrap();
    }
    daemon.send_delegation_terminal(
        &de_id,
        &de_creq,
        &de_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );

    tokio::time::sleep(Duration::from_millis(200)).await;
    // Only qc1 and qd1 were ever submitted (total 2)! None of qa, qb, qc2, qd2, qe1 materialized!
    let submits = daemon.chat_submits();
    assert_eq!(submits.len(), 2, "unexpected submits: {submits:?}");
    for qid in [&qa_id, &qb_id, &qc2_id, &qd2_id, &qe1_id] {
        assert_eq!(
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                qid
            ),
            "queued"
        );
    }
    daemon.handle.abort();
}

// #9: supplement_queued & supplement_materialized exact §5.7 payloads, once-only, parent projection untouched
#[tokio::test]
async fn queue_materialized_event_once_and_parent_projection() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q9", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));
    let conn_gen = ready.connection_generation.unwrap();

    let parent_sid = "ses_q09_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q09-d1",
        "events",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let (s1, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q09-1",
        "verify events",
        2,
    )
    .await;
    assert_eq!(s1, 202);
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();

    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "materialized"
        },
        "q1 mat",
    )
    .await;

    // Emit Delta + Terminal + duplicate Terminal on child session.
    let req1 = format!("req_{q1_id}");
    daemon.send_chat_delta(&d_csid, &req1, &env_id, 1, "child reply");
    daemon.send_chat_terminal(&d_csid, &req1, &env_id, 2, "succeeded");
    daemon.send_chat_terminal(&d_csid, &req1, &env_id, 2, "succeeded");
    wait_until(
        || {
            db_query_i64(
                &fixture.db,
                "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1 AND kind = 'terminal'",
                &d_csid,
            ) == 1
        },
        "child terminal persisted",
    )
    .await;

    // Verify exact §5.7 event payloads & counts via GET /api/delegations/{id}/events.
    let ev_resp = client
        .get(server.url(&format!("/api/delegations/{d_id}/events")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(ev_resp.status(), 200);
    let ev_json: Value = ev_resp.json().await.unwrap();
    let events = ev_json["events"].as_array().unwrap();
    let queued_evs: Vec<&Value> = events
        .iter()
        .filter(|e| e["kind"] == "supplement_queued")
        .collect();
    let mat_evs: Vec<&Value> = events
        .iter()
        .filter(|e| e["kind"] == "supplement_materialized")
        .collect();
    assert_eq!(queued_evs.len(), 1);
    assert_eq!(mat_evs.len(), 1);
    assert_eq!(
        queued_evs[0]["payload"],
        json!({"kind": "supplement_queued", "queue_id": q1_id, "seq": 1, "controller_epoch": 2})
    );
    assert_eq!(
        mat_evs[0]["payload"],
        json!({"kind": "supplement_materialized", "queue_id": q1_id, "seq": 1, "materialized_request_id": req1})
    );

    // Parent session has strictly 1 `{d_id}:result` event (never duplicated or overwritten by supplement turns).
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
            &format!("{d_id}:result")
        ),
        1
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
            parent_sid
        ),
        1
    );
    daemon.handle.abort();
}

// #10: Ordinary chat zero queue side-effects + D3 Server seam (supports_steer != supported, reject in_turn/steer)
#[tokio::test]
async fn queue_ordinary_chat_no_queue_in_turn_claim() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q10", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let conn_gen = ready.connection_generation.unwrap();
    let mut beh = QueueDaemonBehavior::new(&env_id, "alice");
    let mut proj = clowder_protocol::TargetCapabilityProjection::blocked(
        "opencode",
        "opencode-work",
        conn_gen,
    );
    proj.supports_interrupt = clowder_protocol::CapabilityEntry::confirmed(
        true,
        clowder_protocol::CapabilitySource::AdapterProjection,
    );
    proj.supports_steer = clowder_protocol::CapabilityEntry::confirmed(
        false,
        clowder_protocol::CapabilitySource::AdapterProjection,
    );
    beh.capabilities_projection = Some(proj);
    let daemon = QueueFakeDaemon::spawn(ws, beh);

    // Ordinary non-delegation chat session works normally with zero queued_supplements rows.
    let ord_sid = "ses_q10_ord_0123456789abcdef";
    seed_parent_session(&fixture.db, ord_sid, 1, &env_id, "opencode-work", "/work");
    let send_resp = client
        .post(server.url("/api/sessions"))
        .header("Cookie", &cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf)
        .json(&json!({
            "request_id": "req_q10_ord_0123456789abcdef",
            "session_id": ord_sid,
            "connection_generation": conn_gen,
            "text": "ordinary turn",
            "references": [],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(send_resp.status(), 202);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM queued_supplements WHERE child_session_id = ?1",
            ord_sid
        ),
        0
    );

    // D3 Server seam 2: `in_turn` and `steer` fields are strictly rejected with 400 invalid_request.
    // Creating a delegation also probes `check_directory` and records confirmed instance capabilities.
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        ord_sid,
        &env_id,
        "alice",
        "rk-q10-d1",
        "no steer",
    )
    .await;

    // D3 Server seam 1: GET /api/sessions/{id} MUST strictly project `supports_steer.state` as
    // `"unsupported"` or `"blocked"` (never absent / null, never `"supported"`).
    let detail_resp = client
        .get(server.url(&format!("/api/sessions/{ord_sid}")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(detail_resp.status(), 200);
    let detail: Value = detail_resp.json().await.unwrap();
    let steer_state = detail
        .pointer("/target_capabilities/capabilities/supports_steer/state")
        .and_then(Value::as_str)
        .expect("target_capabilities.capabilities.supports_steer.state must be present");
    assert!(
        matches!(steer_state, "unsupported" | "blocked"),
        "server must strictly project supports_steer as unsupported or blocked, got {steer_state:?}"
    );
    assert_eq!(steer_state, "unsupported");
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    for bad_body in [
        json!({"text": "hi", "expected_controller_epoch": 2, "in_turn": true}),
        json!({"text": "hi", "expected_controller_epoch": 2, "steer": true}),
    ] {
        let resp = client
            .post(server.url(&format!("/api/delegations/{d_id}/supplements")))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .header("Idempotency-Key", "idem-q10-bad-field")
            .json(&bad_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "invalid_request");
    }
    daemon.handle.abort();
}

// #11: Auth, CSRF, Bearer dual scopes, owner 403>404 isolation, frozen validation priority, exact 16KiB/1MiB/chunked 413, UTF-8/escape & redaction
#[tokio::test]
async fn queue_auth_csrf_bearer_scopes_owner_isolation_and_strict_body() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie_a, csrf_a) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) =
        pair_daemon(&server, &client, &cookie_a, &csrf_a, "dev-q11", "alice").await;
    let (ws, _ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_q11_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        parent_sid,
        &env_id,
        "alice",
        "rk-q11-d1",
        "auth matrix",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie_a, &csrf_a, &d_id, 1)
            .await
            .0,
        200
    );

    // Create second account B.
    let acc_b_id = 2i64;
    {
        let hash_b = clowder_server::auth::hash_password("bob-pass-12345").unwrap();
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, username, password_hash, capabilities, created_at)
             VALUES (?1, 'bob', ?2, ?3, 100)",
            params![
                acc_b_id,
                hash_b,
                serde_json::to_string(&["read_targets", "write_sessions", "delegation"]).unwrap(),
            ],
        )
        .unwrap();
    }
    let (cookie_b, csrf_b) = login_browser(&server, &client, "bob", "bob-pass-12345").await;
    let url = server.url(&format!("/api/delegations/{d_id}/supplements"));

    // 1. Account B WITH delegation capability -> 404 not_found (owner isolation).
    let (sb_404, bb_404) = http_enqueue_supplement(
        &server,
        &client,
        &cookie_b,
        &csrf_b,
        &d_id,
        "idem-q11-b1",
        "cross owner",
        2,
    )
    .await;
    assert_eq!(sb_404, 404);
    assert_eq!(bb_404["error"], "not_found");

    // 2. Account B WITHOUT delegation capability -> 403 forbidden STRICTLY BEFORE 404 (and even with 1 MiB body!).
    set_owner_capabilities(&fixture.db, acc_b_id, &["read_targets"]);
    let big_1mib = vec![b'a'; 1_048_576];
    let resp_b_403 = client
        .post(&url)
        .header("Cookie", &cookie_b)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_b)
        .header("Idempotency-Key", format!("idem-q11-b-{}", "nocap"))
        .body(big_1mib.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp_b_403.status(), 403);
    assert_eq!(
        resp_b_403.json::<Value>().await.unwrap()["error"],
        "forbidden"
    );

    // 3. Anonymous -> 401; Cookie + Bearer -> 401 bearer_cookie_conflict.
    let anon = client.post(&url).send().await.unwrap();
    assert_eq!(anon.status(), 401);
    assert_eq!(
        anon.json::<Value>().await.unwrap()["error"],
        "unauthenticated"
    );

    let (tok_both_id, tok_both) = create_token(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        "both",
        json!(["delegation", "write_sessions"]),
    )
    .await;
    let (_tok_del_id, tok_del_only) = create_token(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        "del-only",
        json!(["delegation"]),
    )
    .await;
    let (_tok_ws_id, tok_ws_only) = create_token(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        "ws-only",
        json!(["write_sessions"]),
    )
    .await;

    let conflict = client
        .post(&url)
        .header("Cookie", &cookie_a)
        .header("Authorization", format!("Bearer {tok_both}"))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 401);
    assert_eq!(
        conflict.json::<Value>().await.unwrap()["error"],
        "bearer_cookie_conflict"
    );

    // 4. Frozen priority combinations (BLOCKER 2 v0.3):
    //    Real HTTP/1.1 TLS `Transfer-Encoding: chunked` helper (no Content-Length header).
    let send_chunked_post = |path: String,
                             headers_extra: Vec<(String, String)>,
                             chunk_count: usize,
                             chunk_size: usize,
                             fill: u8| {
        let addr = server.addr;
        let tls_cfg = rustls_client_config(&fixture.ca.ca_der);
        async move {
            tokio::task::spawn_blocking(move || {
                use std::io::{Read, Write};
                let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
                let conn = rustls::ClientConnection::new(tls_cfg, server_name).unwrap();
                let tcp = std::net::TcpStream::connect(addr).unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                while tls.conn.is_handshaking() {
                    tls.conn.complete_io(&mut tls.sock).unwrap();
                }
                let mut req_head = format!(
                    "POST {path} HTTP/1.1\r\nHost: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n",
                    addr
                );
                for (k, v) in headers_extra {
                    req_head.push_str(&format!("{k}: {v}\r\n"));
                }
                req_head.push_str("\r\n");
                let chunk_hdr = format!("{chunk_size:x}\r\n");
                let chunk_data = vec![fill; chunk_size];
                let mut raw: Vec<u8> = Vec::new();
                let pump = |tls: &mut rustls::StreamOwned<
                    rustls::ClientConnection,
                    std::net::TcpStream,
                >,
                           raw: &mut Vec<u8>| {
                    let _ = tls.sock.set_nonblocking(true);
                    loop {
                        match tls.conn.read_tls(&mut tls.sock) {
                            Ok(0) => break,
                            Ok(_) => {
                                let _ = tls.conn.process_new_packets();
                                let mut buf = [0u8; 4096];
                                loop {
                                    match tls.conn.reader().read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                                        Err(ref e)
                                            if e.kind()
                                                == std::io::ErrorKind::WouldBlock =>
                                        {
                                            break
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }
                            Err(ref e)
                                if e.kind() == std::io::ErrorKind::WouldBlock =>
                            {
                                break
                            }
                            Err(_) => break,
                        }
                    }
                    let _ = tls.sock.set_nonblocking(false);
                };
                let send = |tls: &mut rustls::StreamOwned<
                    rustls::ClientConnection,
                    std::net::TcpStream,
                >,
                            data: &[u8]| {
                    let _ = tls.conn.writer().write_all(data);
                    while tls.conn.wants_write() {
                        if tls.conn.write_tls(&mut tls.sock).is_err() {
                            break;
                        }
                    }
                };
                send(&mut tls, req_head.as_bytes());
                pump(&mut tls, &mut raw);
                if raw.is_empty() {
                    for _ in 0..chunk_count {
                        let mut chunk = chunk_hdr.as_bytes().to_vec();
                        chunk.extend_from_slice(&chunk_data);
                        chunk.extend_from_slice(b"\r\n");
                        send(&mut tls, &chunk);
                        // Read concurrently with body writes so an early 403/413
                        // response is captured before the server closes/RSTs the
                        // connection, instead of losing the response buffer.
                        pump(&mut tls, &mut raw);
                        if !raw.is_empty() {
                            break;
                        }
                    }
                }
                if raw.is_empty() {
                    send(&mut tls, b"0\r\n\r\n");
                }
                for _ in 0..400 {
                    pump(&mut tls, &mut raw);
                    let text = String::from_utf8_lossy(&raw);
                    if text.contains("\r\n\r\n")
                        && (text.contains("\"error\"") || text.contains("\"status\""))
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                let status_line = text.lines().next().unwrap_or("");
                let status: u16 = status_line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let body_str = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                // Handle either plain or chunked response body.
                let json_start = body_str.find('{').unwrap_or(0);
                let json_end = body_str.rfind('}').map(|i| i + 1).unwrap_or(body_str.len());
                let body: Value = serde_json::from_str(&body_str[json_start..json_end])
                    .unwrap_or_else(|e| panic!("invalid JSON in response ({status}): {body_str:?} err={e}"));
                (status, body)
            })
            .await
            .unwrap()
        }
    };
    let sup_path = format!("/api/delegations/{d_id}/supplements");

    //    (a) Cross-origin + chunked oversized body -> 403 cross_origin!
    let (cross_st, cross_body) = send_chunked_post(
        sup_path.clone(),
        vec![
            ("Cookie".into(), cookie_a.clone()),
            ("Origin".into(), "https://evil.example".into()),
            ("X-CSRF-Token".into(), csrf_a.clone()),
        ],
        20,
        2048,
        b'x',
    )
    .await;
    assert_eq!(cross_st, 403);
    assert_eq!(cross_body["error"], "cross_origin");

    //    (b) Wrong CSRF + chunked oversized body -> 403 invalid_csrf!
    let (bad_csrf_st, bad_csrf_body) = send_chunked_post(
        sup_path.clone(),
        vec![
            ("Cookie".into(), cookie_a.clone()),
            ("Origin".into(), server.origin()),
            ("X-CSRF-Token".into(), "wrong-csrf".into()),
        ],
        20,
        2048,
        b'x',
    )
    .await;
    assert_eq!(bad_csrf_st, 403);
    assert_eq!(bad_csrf_body["error"], "invalid_csrf");

    //    (c) Invalid query + 16,385 B body -> 400 invalid_query!
    let query_big = client
        .post(server.url(&format!("/api/delegations/{d_id}/supplements?extra=1")))
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .body(vec![b'x'; 16_385])
        .send()
        .await
        .unwrap();
    assert_eq!(query_big.status(), 400);
    assert_eq!(
        query_big.json::<Value>().await.unwrap()["error"],
        "invalid_query"
    );

    //    (d) Invalid `{id}` + 1 MiB body -> 400 invalid_delegation!
    let bad_id_big = client
        .post(server.url("/api/delegations/bad/supplements"))
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .body(big_1mib.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id_big.status(), 400);
    assert_eq!(
        bad_id_big.json::<Value>().await.unwrap()["error"],
        "invalid_delegation"
    );

    //    (e) Bearer missing write_sessions + 1 MiB body -> 403 forbidden!
    let del_only_big = client
        .post(&url)
        .header("Authorization", format!("Bearer {tok_del_only}"))
        .body(big_1mib.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(del_only_big.status(), 403);
    assert_eq!(
        del_only_big.json::<Value>().await.unwrap()["error"],
        "forbidden"
    );

    let ws_only = client
        .post(&url)
        .header("Authorization", format!("Bearer {tok_ws_only}"))
        .send()
        .await
        .unwrap();
    assert_eq!(ws_only.status(), 403);
    assert_eq!(ws_only.json::<Value>().await.unwrap()["error"], "forbidden");

    // 5. OPTIONS / non-POST: zero Access-Control-Allow-* headers; anon 401, Bearer 403, Browser 405.
    for (method, auth_hdr, cookie_hdr, expected_status) in [
        (reqwest::Method::OPTIONS, None, None, 401),
        (reqwest::Method::OPTIONS, Some(tok_both.as_str()), None, 403),
        (reqwest::Method::OPTIONS, None, Some(cookie_a.as_str()), 405),
        (reqwest::Method::GET, None, Some(cookie_a.as_str()), 405),
        (reqwest::Method::DELETE, Some(tok_both.as_str()), None, 403),
    ] {
        let mut req = client.request(method, &url);
        if let Some(tok) = auth_hdr {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }
        if let Some(ck) = cookie_hdr {
            req = req.header("Cookie", ck);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status(), expected_status);
        for (name, _) in resp.headers() {
            assert!(
                !name.as_str().starts_with("access-control-allow-"),
                "unexpected CORS header {name}"
            );
        }
    }

    // 6. Body size boundaries (BLOCKER 4 v0.2):
    //    (a) Exact 16,384 B valid JSON -> 202 Accepted!
    let prefix = r#"{"text":"ok-exact-16384","expected_controller_epoch":2}"#;
    let pad = " ".repeat(16_384 - prefix.len());
    let exact_16384 = format!("{prefix}{pad}");
    assert_eq!(exact_16384.len(), 16_384);
    let r_16384 = client
        .post(&url)
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .header("Idempotency-Key", "idem-q11-16384")
        .header("Content-Type", "application/json")
        .body(exact_16384)
        .send()
        .await
        .unwrap();
    assert_eq!(r_16384.status(), 202);
    let ok_text = r_16384.text().await.unwrap();
    assert!(
        !ok_text.contains("idem-q11-16384"),
        "must redact idempotency_key"
    );
    assert!(
        !ok_text.contains("controller_id"),
        "must redact controller_id"
    );

    //    (b) 16,385 B, 17,409 B, 1 MiB (Content-Length) and 1 MiB (chunked) -> unified 413 {"error":"frame_too_large"}!
    for (label, size) in [
        ("16385", 16_385usize),
        ("17409", 17_409usize),
        ("1MiB", 1_048_576usize),
    ] {
        let resp = client
            .post(&url)
            .header("Cookie", &cookie_a)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf_a)
            .header("Idempotency-Key", format!("idem-q11-{label}"))
            .body(vec![b' '; size])
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 413, "{label} must return 413");
        let raw = resp.text().await.unwrap();
        let parsed: Value = serde_json::from_str(&raw).expect("413 must be clean JSON");
        assert_eq!(
            parsed,
            json!({"error": "frame_too_large"}),
            "{label} raw={raw}"
        );
    }
    let (chunked_st, chunked_body) = send_chunked_post(
        sup_path.clone(),
        vec![
            ("Cookie".into(), cookie_a.clone()),
            ("Origin".into(), server.origin()),
            ("X-CSRF-Token".into(), csrf_a.clone()),
            ("Idempotency-Key".into(), "idem-q11-chunked-1mib".into()),
        ],
        256,
        4096,
        b'z',
    )
    .await;
    assert_eq!(chunked_st, 413);
    assert_eq!(chunked_body, json!({"error": "frame_too_large"}));

    // 7. Missing / malformed / duplicate Idempotency-Key headers, 0 B empty body, non-JSON,
    //    UTF-8 byte boundary (6000 vs 6001 B), escaped JSON >6000 raw bytes.
    let no_key = client
        .post(&url)
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .body(r#"{"text":"hi","expected_controller_epoch":2}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(no_key.status(), 400);
    assert_eq!(
        no_key.json::<Value>().await.unwrap()["error"],
        "invalid_idempotency_key"
    );

    // Malformed Idempotency-Key values: empty, whitespace, leading/trailing spaces, over-length (>200), non-UTF8 bytes.
    let too_long_key = "k".repeat(clowder_protocol::MAX_REQUEST_KEY_CHARS + 1);
    for bad_key in [
        "",
        "   ",
        " idem-lead",
        "idem-trail ",
        too_long_key.as_str(),
    ] {
        let r = client
            .post(&url)
            .header("Cookie", &cookie_a)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf_a)
            .header("Idempotency-Key", bad_key)
            .body(r#"{"text":"hi","expected_controller_epoch":2}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "malformed key {bad_key:?} must return 400");
        assert_eq!(
            r.json::<Value>().await.unwrap()["error"],
            "invalid_idempotency_key"
        );
    }
    let mut non_utf8_headers = reqwest::header::HeaderMap::new();
    non_utf8_headers.insert(
        reqwest::header::HeaderName::from_static("idempotency-key"),
        reqwest::header::HeaderValue::from_bytes(b"idem-\xff-bad").unwrap(),
    );
    let r_non_utf8 = client
        .post(&url)
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .headers(non_utf8_headers)
        .body(r#"{"text":"hi","expected_controller_epoch":2}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r_non_utf8.status(), 400);
    assert_eq!(
        r_non_utf8.json::<Value>().await.unwrap()["error"],
        "invalid_idempotency_key"
    );

    // Duplicate Idempotency-Key headers (identical values and distinct values) -> 400 invalid_idempotency_key!
    for (k1, k2) in [
        ("idem-q11-dup-same", "idem-q11-dup-same"),
        ("idem-q11-dup-a", "idem-q11-dup-b"),
    ] {
        let mut dup_headers = reqwest::header::HeaderMap::new();
        dup_headers.append(
            reqwest::header::HeaderName::from_static("idempotency-key"),
            reqwest::header::HeaderValue::from_str(k1).unwrap(),
        );
        dup_headers.append(
            reqwest::header::HeaderName::from_static("idempotency-key"),
            reqwest::header::HeaderValue::from_str(k2).unwrap(),
        );
        let r_dup = client
            .post(&url)
            .header("Cookie", &cookie_a)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf_a)
            .headers(dup_headers)
            .body(r#"{"text":"hi","expected_controller_epoch":2}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(
            r_dup.status(),
            400,
            "duplicate Idempotency-Key ({k1}, {k2}) must return 400"
        );
        assert_eq!(
            r_dup.json::<Value>().await.unwrap()["error"],
            "invalid_idempotency_key"
        );
    }

    for (idem, raw_body) in [("idem-q11-empty", ""), ("idem-q11-nonjson", "hello")] {
        let r = client
            .post(&url)
            .header("Cookie", &cookie_a)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf_a)
            .header("Idempotency-Key", idem)
            .body(raw_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        assert_eq!(r.json::<Value>().await.unwrap()["error"], "invalid_request");
    }

    // 2000 * 3-byte CJK = 6000 UTF-8 bytes -> 202; +1 ASCII = 6001 bytes -> 422 limit_exceeded!
    let cjk_6000 = "中".repeat(2000);
    assert_eq!(cjk_6000.len(), 6000);
    let (s_6000, _) = http_enqueue_supplement(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        &d_id,
        "idem-q11-utf8-6000",
        &cjk_6000,
        2,
    )
    .await;
    assert_eq!(s_6000, 202);
    let cjk_6001 = format!("{cjk_6000}a");
    assert_eq!(cjk_6001.len(), 6001);
    let (s_6001, b_6001) = http_enqueue_supplement(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        &d_id,
        "idem-q11-utf8-6001",
        &cjk_6001,
        2,
    )
    .await;
    assert_eq!(s_6001, 422);
    assert_eq!(b_6001["error"], "limit_exceeded");

    // Escaped quotes: decoded length = 5000 B (<= 6000), raw JSON body > 10,000 B (<= 16,384 B) -> 202!
    let quotes_5000 = "\"".repeat(5000);
    let escaped_raw =
        serde_json::to_string(&json!({"text": quotes_5000, "expected_controller_epoch": 2}))
            .unwrap();
    assert!(escaped_raw.len() > 10_000 && escaped_raw.len() <= 16_384);
    let (s_esc, _) = http_enqueue_supplement(
        &server,
        &client,
        &cookie_a,
        &csrf_a,
        &d_id,
        "idem-q11-escaped",
        &quotes_5000,
        2,
    )
    .await;
    assert_eq!(s_esc, 202);

    // 8. Dual-scope Bearer works after takeover to that token, and revoked Bearer returns 401.
    let tk = client
        .post(server.url(&format!("/api/delegations/{d_id}/takeover")))
        .header("Authorization", format!("Bearer {tok_both}"))
        .json(&json!({"expected_controller_epoch": 2}))
        .send()
        .await
        .unwrap();
    assert_eq!(tk.status(), 200);
    let (s_br, b_br) = http_enqueue_supplement_bearer(
        &server,
        &client,
        &tok_both,
        &d_id,
        "idem-q11-bearer-ok",
        "bearer item",
        3,
    )
    .await;
    assert_eq!(s_br, 202);
    assert!(
        !b_br.to_string().contains(&tok_both),
        "response must never echo bearer secret"
    );

    // Revoke token -> 401 unauthenticated.
    let rev = client
        .post(server.url(&format!("/api/tokens/{tok_both_id}/revoke")))
        .header("Cookie", &cookie_a)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &csrf_a)
        .send()
        .await
        .unwrap();
    assert_eq!(rev.status(), 204);
    let (s_rev, b_rev) = http_enqueue_supplement_bearer(
        &server,
        &client,
        &tok_both,
        &d_id,
        "idem-q11-revoked",
        "after revoke",
        3,
    )
    .await;
    assert_eq!(s_rev, 401);
    assert_eq!(b_rev["error"], "unauthenticated");

    daemon.handle.abort();
}

// #12: NB-01 child consistency, submitting/uncertain/succeeded rejection, offline target keeps queued
#[tokio::test]
async fn queue_nb01_child_consistency_and_submitting_uncertain_rejection() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, _cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q12", "alice").await;

    let parent_sid = "ses_q12_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d_id = "dlg_q12_main_0123456789abcdef".to_owned();
    let d_csid = "ses_q12_main_0123456789abcdef";
    let d_creq = "creq_q12_main_0123456789abcde";
    seed_delegation_fixture(
        &fixture.db,
        &d_id,
        1,
        parent_sid,
        d_creq,
        d_csid,
        "rk-q12-d1",
        &env_id,
        "alice",
        "nb01",
        "[]",
        100,
    );
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    // 1. `submitting` (child_session_id IS NULL) -> 409 binding_mismatch.
    let sub_id = "dlg_q12_sub_0123456789abcdef";
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO delegations (
                id, account_id, root_delegation_id, parent_delegation_id, parent_session_id, depth,
                caller_kind, caller_id, request_key, fingerprint,
                target_environment_id, target_instance_id, target_system_account,
                target_directory, target_canonical_directory, target_provider_id, target_model_id, target_variant,
                task_text, references_json, child_request_id, reserved_child_session_id, child_session_id,
                target_connection_generation, state, result_delivery_state, needs_verification,
                controller_kind, controller_id, controller_epoch, created_at, updated_at
             ) VALUES (
                ?1, 1, ?1, NULL, ?2, 1,
                'http_browser', 'account:1', 'rk-q12-sub', ?3,
                ?4, 'opencode-work', 'alice', '/work', '/work', 'anthropic', 'claude-sonnet', '',
                'submitting', '[]', 'creq_q12_sub_0123456789abcde', 'ses_q12_rsv_0123456789abcdef', NULL,
                ?5, 'submitting', 'none', 0, 'http_browser', 'account:1', 2, 100, 100
             )",
            params![sub_id, parent_sid, "a".repeat(64), env_id, 1],
        ).unwrap();
    }
    let (s_sub, b_sub) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        sub_id,
        "idem-q12-sub",
        "hi",
        2,
    )
    .await;
    assert_eq!(s_sub, 409);
    assert_eq!(b_sub["error"], "binding_mismatch");

    // 2. `uncertain` / `needs_verification=1` -> 409 delegation_uncertain.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("UPDATE delegations SET needs_verification = 1, uncertain_reason = 'server_restarted' WHERE id = ?1", params![d_id]).unwrap();
    }
    let (s_unc, b_unc) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q12-unc",
        "hi",
        2,
    )
    .await;
    assert_eq!(s_unc, 409);
    assert_eq!(b_unc["error"], "delegation_uncertain");
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET needs_verification = 0, uncertain_reason = NULL WHERE id = ?1",
            params![d_id],
        )
        .unwrap();
    }

    // 3. NB-01 7-column drift -> 409 binding_mismatch.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE chat_sessions SET model_id = 'drifted-model' WHERE id = ?1",
            params![d_csid],
        )
        .unwrap();
    }
    let (s_drift, b_drift) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q12-drift",
        "hi",
        2,
    )
    .await;
    assert_eq!(s_drift, 409);
    assert_eq!(b_drift["error"], "binding_mismatch");
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("UPDATE chat_sessions SET model_id = (SELECT target_model_id FROM delegations WHERE id = ?1) WHERE id = ?2", params![d_id, d_csid]).unwrap();
    }

    // 4. NB-01 execution_account drift -> 409 execution_account_mismatch.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("UPDATE environment_identities SET system_account = 'mallory' WHERE environment_id = ?1", params![env_id]).unwrap();
    }
    let (s_acc, b_acc) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q12-acc",
        "hi",
        2,
    )
    .await;
    assert_eq!(s_acc, 409);
    assert_eq!(b_acc["error"], "execution_account_mismatch");
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE environment_identities SET system_account = 'alice' WHERE environment_id = ?1",
            params![env_id],
        )
        .unwrap();
    }

    // 5. NB-01 environment revoked -> 409 environment_revoked.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE environment_identities SET status = 'revoked' WHERE environment_id = ?1",
            params![env_id],
        )
        .unwrap();
    }
    let (s_rev, b_rev) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q12-envrev",
        "hi",
        2,
    )
    .await;
    assert_eq!(s_rev, 409);
    assert_eq!(b_rev["error"], "environment_revoked");
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE environment_identities SET status = 'active' WHERE environment_id = ?1",
            params![env_id],
        )
        .unwrap();
    }

    // 6. Enqueue succeeds while running; queued item stays `queued` (NOT `uncertain`)
    // even though the target has no live daemon connection.
    let (s_ok, b_ok) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q12-ok",
        "offline queued",
        2,
    )
    .await;
    assert_eq!(s_ok, 202);
    let q_id = b_ok["queue_id"].as_str().unwrap().to_owned();
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q_id
        ),
        "queued"
    );
}

// #14: Integration 3-way ACK/event/sync convergence (1 event) + explicit ACK rejection -> failed blocks q3
#[tokio::test]
async fn queue_three_way_ack_event_sync_race_and_failed_blocking() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q14", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let mut beh = QueueDaemonBehavior::new(&env_id, "alice");
    beh.chat_submit_hold = true; // Hold ChatAck so chat_event races ahead of ChatAck!
    let daemon = QueueFakeDaemon::spawn(ws, beh);
    let conn_gen = ready.connection_generation.unwrap();

    let parent_sid = "ses_q14_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q14-d1",
        "3way",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let (_, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q14-1",
        "q1",
        2,
    )
    .await;
    let (_, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q14-2",
        "q2",
        2,
    )
    .await;
    let (_, b3) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q14-3",
        "q3",
        2,
    )
    .await;
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();
    let q3_id = b3["queue_id"].as_str().unwrap().to_owned();

    // Complete initial turn -> q1 dispatched & held in `dispatching`.
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(|| daemon.chat_submits().len() == 1, "q1 sent").await;
    let req1 = format!("req_{q1_id}");

    // 1. chat_event(Delta) arrives BEFORE ChatAck -> converges q1 -> materialized with 1 event!
    daemon.send_chat_delta(&d_csid, &req1, &env_id, 1, "early delta");
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "materialized"
        },
        "q1 converged by early event",
    )
    .await;

    // 2. Late ChatAck(ok=true) AND chat_sync_batch arrive -> still strictly 1 supplement_materialized event!
    daemon.send_chat_ack(&req1, &d_csid, &env_id, true, None);
    daemon.send_chat_sync_batch(
        &env_id,
        conn_gen,
        "alice",
        vec![clowder_protocol::ChatSyncEvent {
            session_id: d_csid.clone(),
            request_id: req1.clone(),
            event_id: format!("{req1}:1"),
            daemon_seq: 1,
            event: clowder_protocol::ChatEventData::Delta {
                message_id: "msg_1".into(),
                delta: "early delta".into(),
            },
        }],
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        1
    );

    // 3. Configure q2 to fail explicitly with `session_mapping_missing`, then finish q1 -> q2 becomes `failed("binding_mismatch")` and blocks q3!
    {
        let mut g = daemon.state.lock().unwrap();
        g.chat_submit_hold = false;
        g.chat_submit_reject_error = Some("session_mapping_missing".into());
    }
    daemon.send_chat_terminal(&d_csid, &req1, &env_id, 2, "succeeded");
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q2_id,
            ) == "failed"
        },
        "q2 settled failed",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT error_code FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "binding_mismatch"
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        daemon.chat_submits().len(),
        2,
        "q3 must be blocked after q2 failed"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q3_id
        ),
        "queued"
    );
    daemon.handle.abort();
}

// #15: Degraded target (tool_unavailable / request_in_progress / disconnect) -> allow_create_session=false, #110 tree reflects exact state/error_code
#[tokio::test]
async fn queue_old_client_and_degraded_target_behavior() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q15", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let mut beh = QueueDaemonBehavior::new(&env_id, "alice");
    beh.chat_submit_reject_error = Some("tool_unavailable".into());
    let daemon = QueueFakeDaemon::spawn(ws, beh);
    let conn_gen = ready.connection_generation.unwrap();

    let parent_sid = "ses_q15_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // Case A: Daemon rejects with `tool_unavailable` -> `failed("target_unavailable")` projected in #110 tree.
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q15-d1",
        "tool unavail",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_creq = d1["child_request_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );
    let (_, b_q1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-q15-1",
        "degraded 1",
        2,
    )
    .await;
    let q1_id = b_q1["queue_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &d1_id,
        &d1_creq,
        &d1_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "failed"
        },
        "q1 failed",
    )
    .await;
    assert!(!daemon.chat_submits()[0].allow_create_session);
    let tree1 = http_get_tree(&server, &client, &cookie, &d1_id).await;
    assert_eq!(tree1["tree"]["queued_supplements"][0]["state"], "failed");
    assert_eq!(
        tree1["tree"]["queued_supplements"][0]["error_code"],
        "target_unavailable"
    );

    // Case B: Daemon returns `request_in_progress` -> `uncertain("delegation_uncertain")`, projected in #110 sessions/{id}/delegations!
    daemon.state.lock().unwrap().chat_submit_reject_error = Some("request_in_progress".into());
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q15-d2",
        "in progress",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_creq = d2["child_request_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );
    let (_, b_q2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-q15-2",
        "degraded 2",
        2,
    )
    .await;
    let q2_id = b_q2["queue_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &d2_id,
        &d2_creq,
        &d2_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q2_id,
            ) == "uncertain"
        },
        "q2 uncertain",
    )
    .await;
    let sess_del_resp = client
        .get(server.url(&format!("/api/sessions/{parent_sid}/delegations")))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(sess_del_resp.status(), 200);
    let sess_del: Value = sess_del_resp.json().await.unwrap();
    let roots = sess_del["roots"].as_array().unwrap();
    let d2_node = roots.iter().find(|r| r["delegation_id"] == d2_id).unwrap();
    assert_eq!(d2_node["queued_supplements"][0]["state"], "uncertain");
    assert_eq!(
        d2_node["queued_supplements"][0]["error_code"],
        "delegation_uncertain"
    );

    // Case C: Daemon rejects with `session_mapping_missing` -> `failed("target_unavailable")`,
    // marks `chat_session_recovery.continuation_unavailable_reason = 'session_mapping_missing'`,
    // and blocks subsequent queued items!
    daemon.state.lock().unwrap().chat_submit_reject_error = Some("session_mapping_missing".into());
    let d3 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q15-d3",
        "mapping missing",
    )
    .await;
    let d3_id = d3["delegation_id"].as_str().unwrap().to_owned();
    let d3_creq = d3["child_request_id"].as_str().unwrap().to_owned();
    let d3_csid = d3["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d3_id, 1)
            .await
            .0,
        200
    );
    let (_, b_q3a) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d3_id,
        "idem-q15-3a",
        "mapping missing q1",
        2,
    )
    .await;
    let (_, b_q3b) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d3_id,
        "idem-q15-3b",
        "mapping missing q2",
        2,
    )
    .await;
    let q3a_id = b_q3a["queue_id"].as_str().unwrap().to_owned();
    let q3b_id = b_q3b["queue_id"].as_str().unwrap().to_owned();
    daemon.send_delegation_terminal(
        &d3_id,
        &d3_creq,
        &d3_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q3a_id,
            ) == "failed"
        },
        "q3a failed on session_mapping_missing",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT continuation_unavailable_reason FROM chat_session_recovery WHERE session_id = ?1",
            &d3_csid
        ),
        "session_mapping_missing"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q3b_id
        ),
        "queued"
    );

    // Case D: Real WebSocket connection drop while `chat_submit` is held in flight ->
    // `TargetError::Unavailable` -> `queued_supplements` `uncertain("delegation_uncertain")`,
    // `chat_requests` `uncertain("target_unavailable")`, projected in #110 tree!
    {
        let mut st = daemon.state.lock().unwrap();
        st.chat_submit_reject_error = None;
        st.chat_submit_hold = true;
    }
    let submits_before_dc = daemon.chat_submits().len();
    let d4 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q15-d4",
        "disconnect mid-submit",
    )
    .await;
    let d4_id = d4["delegation_id"].as_str().unwrap().to_owned();
    let d4_creq = d4["child_request_id"].as_str().unwrap().to_owned();
    let d4_csid = d4["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d4_id, 1)
            .await
            .0,
        200
    );
    let (_, b_q4) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d4_id,
        "idem-q15-4",
        "disconnect q1",
        2,
    )
    .await;
    let q4_id = b_q4["queue_id"].as_str().unwrap().to_owned();
    let req4 = format!("req_{q4_id}");
    daemon.send_delegation_terminal(
        &d4_id,
        &d4_creq,
        &d4_csid,
        &env_id,
        conn_gen,
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || daemon.chat_submits().len() == submits_before_dc + 1,
        "q4 chat_submit held in flight",
    )
    .await;
    // Abruptly sever the daemon WebSocket connection while ChatSubmit awaits ChatAck!
    daemon.handle.abort();
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q4_id,
            ) == "uncertain"
        },
        "q4 settled uncertain on real WebSocket disconnect",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT error_code FROM queued_supplements WHERE queue_id = ?1",
            &q4_id
        ),
        "delegation_uncertain"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM chat_requests WHERE request_id = ?1",
            &req4
        ),
        "uncertain"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT error FROM chat_requests WHERE request_id = ?1",
            &req4
        ),
        "target_unavailable"
    );
    let tree4 = http_get_tree(&server, &client, &cookie, &d4_id).await;
    assert_eq!(tree4["tree"]["queued_supplements"][0]["state"], "uncertain");
    assert_eq!(
        tree4["tree"]["queued_supplements"][0]["error_code"],
        "delegation_uncertain"
    );
}

// #18: BLOCKER 1 (v0.2): sync replay converges uncertain q1 -> materializes q2 once across generation boundary;
//      Delta-only / failed / repeat replay produce 0 signals; q2 real-time terminal materializes q3!
#[tokio::test]
async fn queue_sync_replay_converges_uncertain_head_and_materializes_next_once() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q18", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let mut beh = QueueDaemonBehavior::new(&env_id, "alice");
    beh.chat_submit_hold = true;
    let daemon = QueueFakeDaemon::spawn(ws, beh);

    let parent_sid = "ses_q18_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q18-d1",
        "sync replay",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let (_, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q18-1",
        "q1",
        2,
    )
    .await;
    let (_, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q18-2",
        "q2",
        2,
    )
    .await;
    let (_, b3) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q18-3",
        "q3",
        2,
    )
    .await;
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();
    let q3_id = b3["queue_id"].as_str().unwrap().to_owned();
    let req1 = format!("req_{q1_id}");

    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(|| daemon.chat_submits().len() == 1, "q1 dispatched").await;

    // Hard restart -> q1 becomes uncertain; then force a second connect on server2 so live_generation = 2 != stored 1!
    daemon.handle.abort();
    server.stop();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("UPDATE queued_supplements SET state = 'dispatching', error_code = NULL WHERE queue_id = ?1", params![q1_id]).unwrap();
        conn.execute(
            "UPDATE chat_requests SET state = 'submitting', error = NULL WHERE request_id = ?1",
            params![req1],
        )
        .unwrap();
    }
    let server2 = fixture.start();
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "uncertain"
    );

    // Connect once and drop so next connection gets generation = 2 (cross-generation vs stored target_connection_generation = 1)!
    let (ws_tmp, _) = connect_daemon(&server2, &fixture, &cred).await;
    drop(ws_tmp);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let gen2 = ready2.connection_generation.unwrap();
    assert!(gen2 >= 2, "expected cross-generation >= 2, got {gen2}");
    let daemon2 = QueueFakeDaemon::spawn(ws2, QueueDaemonBehavior::new(&env_id, "alice"));

    // (c) Delta-only sync batch converges q1 -> materialized, does NOT schedule q2!
    daemon2.send_chat_sync_batch(
        &env_id,
        gen2,
        "alice",
        vec![clowder_protocol::ChatSyncEvent {
            session_id: d_csid.clone(),
            request_id: req1.clone(),
            event_id: format!("{req1}:1"),
            daemon_seq: 1,
            event: clowder_protocol::ChatEventData::Delta {
                message_id: "msg_1".into(),
                delta: "partial".into(),
            },
        }],
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "materialized"
        },
        "q1 converged by sync delta",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon2.chat_submits().len(), 0);

    // (a)+(d) Terminal(succeeded) sync batch on cross-generation `gen2 != 1`:
    // BEFORE chat_sync_done(Synced), G4 MUST block cross-generation dispatch (0 chat_submit)!
    let term_batch = vec![clowder_protocol::ChatSyncEvent {
        session_id: d_csid.clone(),
        request_id: req1.clone(),
        event_id: format!("{req1}:2"),
        daemon_seq: 2,
        event: clowder_protocol::ChatEventData::Terminal {
            status: "succeeded".into(),
            error: None,
        },
    }];
    daemon2.send_chat_sync_batch(&env_id, gen2, "alice", term_batch.clone());
    wait_until(
        || {
            db_query_i64(
                &fixture.db,
                "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1 AND kind = 'terminal'",
                &d_csid,
            ) == 1
        },
        "q1 terminal synced",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        daemon2.chat_submits().len(),
        0,
        "G4 must fence until chat_sync_done(Synced)"
    );

    // Now send chat_sync_done(Synced) -> reconciles generation & pops pending -> materializes q2 ONCE!
    let sync_done_sessions = vec![clowder_protocol::ChatSyncSessionStatus {
        session_id: d_csid.clone(),
        state: clowder_protocol::ChatSyncSessionState::Synced,
        reason: None,
        unverified_request_id: None,
        active_interactions: vec![],
        interactions: vec!["permission".into()],
        supports_interrupt: true,
        capabilities: None,
    }];
    daemon2.send_chat_sync_done(&env_id, gen2, "alice", sync_done_sessions.clone());
    // The daemon records receipt before its ACK. The server commits q2 and its event together.
    wait_until(
        || {
            daemon2.chat_submits().len() == 1
                && db_query_str(
                    &fixture.db,
                    "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                    &q2_id,
                ) == "materialized"
        },
        "q2 materialized after chat_sync_done",
    )
    .await;
    assert_eq!(
        daemon2.chat_submits()[0].request_id,
        format!("req_{q2_id}"),
        "must never resend q1"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        2
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q3_id
        ),
        "queued"
    );

    // (b) Repeat identical sync batch & sync_done -> 0 duplicate submits, 0 duplicate events!
    daemon2.send_chat_sync_batch(&env_id, gen2, "alice", term_batch);
    daemon2.send_chat_sync_done(&env_id, gen2, "alice", sync_done_sessions);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon2.chat_submits().len(), 1);

    // q2 real-time Terminal(succeeded) -> T2 materializes q3!
    daemon2.send_chat_terminal(&d_csid, &format!("req_{q2_id}"), &env_id, 3, "succeeded");
    wait_until(
        || daemon2.chat_submits().len() == 2,
        "q3 materialized after q2 terminal",
    )
    .await;
    assert_eq!(daemon2.chat_submits()[1].request_id, format!("req_{q3_id}"));
    daemon2.handle.abort();
}

// #19: BLOCKER 2 (v0.2): Startup parent delivery recovery converges pending -> delivered & triggers q1 once on reconnect sync_done
#[tokio::test]
async fn queue_parent_delivery_recovery_on_startup_triggers_materialization_once() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q19", "alice").await;
    let (ws, _ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_q19_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );

    // D1: initial turn Succeeded, parent delivery failed/pending (no `{d1_id}:result` yet), q1 & q2 queued.
    let d1 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q19-d1",
        "delivery recover",
    )
    .await;
    let d1_id = d1["delegation_id"].as_str().unwrap().to_owned();
    let d1_csid = d1["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d1_id, 1)
            .await
            .0,
        200
    );
    let (_, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-q19-1",
        "q1 after recovery",
        2,
    )
    .await;
    let (_, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d1_id,
        "idem-q19-2",
        "q2 waits",
        2,
    )
    .await;
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();

    // D2: initial turn Succeeded, parent delivery FAILED (retained without retry) -> must NOT trigger materialization!
    let d2 = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q19-d2",
        "delivery failed",
    )
    .await;
    let d2_id = d2["delegation_id"].as_str().unwrap().to_owned();
    let d2_csid = d2["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d2_id, 1)
            .await
            .0,
        200
    );
    let (_, b_d2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d2_id,
        "idem-q19-d2",
        "must stay queued",
        2,
    )
    .await;
    let q_d2_id = b_d2["queue_id"].as_str().unwrap().to_owned();

    daemon.handle.abort();
    server.stop();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET state = 'succeeded', result_delivery_state = 'pending', terminal_at = 200 WHERE id = ?1",
            params![d1_id],
        ).unwrap();
        conn.execute(
            "UPDATE delegations SET state = 'succeeded', result_delivery_state = 'failed', terminal_at = 200 WHERE id = ?1",
            params![d2_id],
        ).unwrap();
    }

    // Restart Server: T4 startup recovery converges D1 to `delivered` and records T4 pending; D2 stays `failed`.
    let mut server2 = fixture.start();
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT result_delivery_state FROM delegations WHERE id = ?1",
            &d1_id
        ),
        "delivered"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT result_delivery_state FROM delegations WHERE id = ?1",
            &d2_id
        ),
        "failed"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "queued"
    );

    // Reconnect Daemon & complete chat_sync_done(Synced) -> T4 pops pending and materializes D1 q1 ONCE!
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let gen2 = ready2.connection_generation.unwrap();
    let daemon2 = QueueFakeDaemon::spawn(ws2, QueueDaemonBehavior::new(&env_id, "alice"));
    let sync_sessions = vec![
        clowder_protocol::ChatSyncSessionStatus {
            session_id: d1_csid.clone(),
            state: clowder_protocol::ChatSyncSessionState::Synced,
            reason: None,
            unverified_request_id: None,
            active_interactions: vec![],
            interactions: vec!["permission".into()],
            supports_interrupt: true,
            capabilities: None,
        },
        clowder_protocol::ChatSyncSessionStatus {
            session_id: d2_csid.clone(),
            state: clowder_protocol::ChatSyncSessionState::Synced,
            reason: None,
            unverified_request_id: None,
            active_interactions: vec![],
            interactions: vec!["permission".into()],
            supports_interrupt: true,
            capabilities: None,
        },
    ];
    daemon2.send_chat_sync_done(&env_id, gen2, "alice", sync_sessions.clone());
    wait_until(
        || daemon2.chat_submits().len() == 1,
        "T4 materialized D1 q1",
    )
    .await;
    assert_eq!(daemon2.chat_submits()[0].request_id, format!("req_{q1_id}"));
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "materialized"
        },
        "q1 materialized",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "queued"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q_d2_id
        ),
        "queued"
    );

    // Repeat sync_done and another server restart -> idempotent 0 additional dispatches!
    daemon2.send_chat_sync_done(&env_id, gen2, "alice", sync_sessions);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon2.chat_submits().len(), 1);
    daemon2.handle.abort();
    server2.stop();
    let _server3 = fixture.start();
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "queued"
    );
}

// #20: BLOCKER 3 (v0.2): Stale target_connection_generation + NeedsVerification blocks G4 materialization
#[tokio::test]
async fn queue_stale_target_connection_generation_blocks_materialization() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q20", "alice").await;
    let (ws, _ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_q20_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q20-d1",
        "stale gen",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );
    let (_, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q20-1",
        "must wait for valid sync",
        2,
    )
    .await;
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();

    // Put D into succeeded + pending delivery on generation 1, restart server so T4 records pending.
    daemon.handle.abort();
    server.stop();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations SET state = 'succeeded', result_delivery_state = 'pending', target_connection_generation = 1, terminal_at = 200 WHERE id = ?1",
            params![d_id],
        ).unwrap();
    }
    let server2 = fixture.start();
    // Bump live generation to >= 2 via a transient connect.
    let (ws_tmp, _) = connect_daemon(&server2, &fixture, &cred).await;
    drop(ws_tmp);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let gen2 = ready2.connection_generation.unwrap();
    assert!(gen2 >= 2);
    let daemon2 = QueueFakeDaemon::spawn(ws2, QueueDaemonBehavior::new(&env_id, "alice"));

    // Send `chat_sync_done(NeedsVerification)` -> MUST NOT reconcile target_connection_generation and MUST NOT dispatch!
    daemon2.send_chat_sync_done(
        &env_id,
        gen2,
        "alice",
        vec![clowder_protocol::ChatSyncSessionStatus {
            session_id: d_csid.clone(),
            state: clowder_protocol::ChatSyncSessionState::NeedsVerification,
            reason: Some("daemon_restarted".into()),
            unverified_request_id: None,
            active_interactions: vec![],
            interactions: vec![],
            supports_interrupt: false,
            capabilities: None,
        }],
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(daemon2.chat_submits().len(), 0);
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "queued"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT target_connection_generation FROM delegations WHERE id = ?1",
            &d_id
        ),
        1
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_requests WHERE session_id = ?1",
            &d_csid
        ),
        0
    );
    daemon2.handle.abort();
}

// #23: BLOCKER 1 (v0.3): Crash window where `chat_events` already committed Terminal(succeeded)
//      BEFORE queue converged -> restart puts q1/req1 into uncertain -> Duplicate sync replay
//      converges q1 once (1 supplement_materialized, 0 chat_events rewrite, 0 q1 resend) &
//      materializes q2 ONCE while q3 remains queued; repeat Duplicate/sync_done is 0-frame!
#[tokio::test]
async fn queue_sync_duplicate_terminal_after_crash_converges_head_and_materializes_next_once() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-q23", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let mut beh = QueueDaemonBehavior::new(&env_id, "alice");
    beh.chat_submit_hold = true;
    let daemon = QueueFakeDaemon::spawn(ws, beh);

    let parent_sid = "ses_q23_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-q23-d1",
        "dup crash window",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let (_, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q23-1",
        "q1",
        2,
    )
    .await;
    let (_, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q23-2",
        "q2",
        2,
    )
    .await;
    let (_, b3) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-q23-3",
        "q3",
        2,
    )
    .await;
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();
    let q3_id = b3["queue_id"].as_str().unwrap().to_owned();
    let req1 = format!("req_{q1_id}");

    // Dispatch q1 (held in `dispatching`).
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(|| daemon.chat_submits().len() == 1, "q1 dispatched").await;

    // Simulate crash window: canonical `chat_events(Terminal(succeeded))` IS committed in SQLite,
    // while `queued_supplements(q1)` is still `dispatching` (and `chat_requests(req1)` is `submitting`).
    daemon.handle.abort();
    server.stop();
    let canonical_terminal_payload =
        serde_json::to_string(&clowder_protocol::ChatEventData::Terminal {
            status: "succeeded".into(),
            error: None,
        })
        .unwrap();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_events (session_id, seq, request_id, daemon_seq, event_id, kind, payload, created_at)
             VALUES (?1, 1, ?2, 1, ?3, 'terminal', ?4, 200)",
            params![d_csid, req1, format!("{req1}:1"), canonical_terminal_payload],
        )
        .unwrap();
        conn.execute(
            "UPDATE queued_supplements SET state = 'dispatching', error_code = NULL WHERE queue_id = ?1",
            params![q1_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE chat_requests SET state = 'submitting', error = NULL WHERE request_id = ?1",
            params![req1],
        )
        .unwrap();
    }

    // Restart Server -> startup recovery marks q1 & req1 `uncertain`, while `chat_events` already holds the terminal!
    let server2 = fixture.start();
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "uncertain"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM chat_requests WHERE request_id = ?1",
            &req1
        ),
        "uncertain"
    );
    let chat_events_before = db_query_i64(
        &fixture.db,
        "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
        &d_csid,
    );
    assert_eq!(chat_events_before, 1);

    // Reconnect Daemon on new generation (`gen2 >= 2`) and replay the EXACT SAME canonical terminal via `chat_sync_batch`
    // -> `append_chat_event` returns `Duplicate`!
    let (ws_tmp, _) = connect_daemon(&server2, &fixture, &cred).await;
    drop(ws_tmp);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let gen2 = ready2.connection_generation.unwrap();
    assert!(gen2 >= 2);
    let daemon2 = QueueFakeDaemon::spawn(ws2, QueueDaemonBehavior::new(&env_id, "alice"));

    let dup_batch = vec![clowder_protocol::ChatSyncEvent {
        session_id: d_csid.clone(),
        request_id: req1.clone(),
        event_id: format!("{req1}:1"),
        daemon_seq: 1,
        event: clowder_protocol::ChatEventData::Terminal {
            status: "succeeded".into(),
            error: None,
        },
    }];
    daemon2.send_chat_sync_batch(&env_id, gen2, "alice", dup_batch.clone());
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "materialized"
        },
        "q1 converged on Duplicate replay",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM chat_requests WHERE request_id = ?1",
            &req1
        ),
        "accepted"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
            &d_csid
        ),
        chat_events_before,
        "Duplicate must never rewrite or append chat_events"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        1
    );
    // Cross-generation: before chat_sync_done(Synced), 0 chat_submit!
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon2.chat_submits().len(), 0);

    // Complete `chat_sync_done(Synced)` -> reconciles generation & materializes q2 ONCE (never resends q1, q3 stays queued)!
    let done_sessions = vec![clowder_protocol::ChatSyncSessionStatus {
        session_id: d_csid.clone(),
        state: clowder_protocol::ChatSyncSessionState::Synced,
        reason: None,
        unverified_request_id: None,
        active_interactions: vec![],
        interactions: vec!["permission".into()],
        supports_interrupt: true,
        capabilities: None,
    }];
    daemon2.send_chat_sync_done(&env_id, gen2, "alice", done_sessions.clone());
    wait_until(|| daemon2.chat_submits().len() == 1, "q2 materialized once").await;
    assert_eq!(daemon2.chat_submits()[0].request_id, format!("req_{q2_id}"));
    assert_ne!(daemon2.chat_submits()[0].request_id, req1);
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q2_id,
            ) == "materialized"
        },
        "q2 materialized",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q3_id
        ),
        "queued"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        2
    );

    // Repeat Duplicate replay + repeat chat_sync_done(Synced) -> 0 extra events, 0 extra frames!
    daemon2.send_chat_sync_batch(&env_id, gen2, "alice", dup_batch);
    daemon2.send_chat_sync_done(&env_id, gen2, "alice", done_sessions);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(daemon2.chat_submits().len(), 1);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
            &d_csid
        ),
        chat_events_before
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        2
    );
    daemon2.handle.abort();
}

// BLOCKER 2 Regression (1): q1 became `materialized` via normal ChatAck, canonical
// Terminal(succeeded) committed to `chat_events`, Server crashed strictly AFTER
// commit / BEFORE post-commit spawn -> after restart, Duplicate sync replay +
// `chat_sync_done(Synced)` materializes q2 EXACTLY ONCE without resending q1 or
// duplicating `supplement_materialized`!
#[tokio::test]
async fn queue_duplicate_terminal_recovers_after_chat_ack_materialized_crash_before_spawn() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-b2a", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let daemon = QueueFakeDaemon::spawn(ws, QueueDaemonBehavior::new(&env_id, "alice"));

    let parent_sid = "ses_b2a_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-b2a-d1",
        "blocker 2 chat_ack crash before spawn",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let (_, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-b2a-1",
        "q1",
        2,
    )
    .await;
    let (_, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-b2a-2",
        "q2",
        2,
    )
    .await;
    let (_, b3) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-b2a-3",
        "q3",
        2,
    )
    .await;
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();
    let q3_id = b3["queue_id"].as_str().unwrap().to_owned();
    let req1 = format!("req_{q1_id}");

    // Initial turn completes -> q1 dispatches and receives ChatAck(ok=true) -> q1 is `materialized`!
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "materialized"
        },
        "q1 materialized via normal ChatAck",
    )
    .await;
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        1
    );

    // Simulate crash strictly AFTER canonical Terminal(succeeded) for q1 committed to `chat_events`
    // and BEFORE post-commit `spawn` materialized q2!
    daemon.handle.abort();
    server.stop();
    let canonical_terminal_payload =
        serde_json::to_string(&clowder_protocol::ChatEventData::Terminal {
            status: "succeeded".into(),
            error: None,
        })
        .unwrap();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_events (session_id, seq, request_id, daemon_seq, event_id, kind, payload, created_at)
             VALUES (?1, 1, ?2, 1, ?3, 'terminal', ?4, 200)",
            params![d_csid, req1, format!("{req1}:1"), canonical_terminal_payload],
        )
        .unwrap();
    }

    // Restart Server: q1 is STILL `materialized`, q2 is STILL `queued`, `chat_events` has terminal!
    let server2 = fixture.start();
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "materialized"
    );
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q2_id
        ),
        "queued"
    );

    // Reconnect Daemon on new generation and replay q1 Terminal(succeeded) -> Duplicate!
    let (ws_tmp, _) = connect_daemon(&server2, &fixture, &cred).await;
    drop(ws_tmp);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let gen2 = ready2.connection_generation.unwrap();
    assert!(gen2 >= 2);
    let daemon2 = QueueFakeDaemon::spawn(ws2, QueueDaemonBehavior::new(&env_id, "alice"));

    let dup_batch = vec![clowder_protocol::ChatSyncEvent {
        session_id: d_csid.clone(),
        request_id: req1.clone(),
        event_id: format!("{req1}:1"),
        daemon_seq: 1,
        event: clowder_protocol::ChatEventData::Terminal {
            status: "succeeded".into(),
            error: None,
        },
    }];
    daemon2.send_chat_sync_batch(&env_id, gen2, "alice", dup_batch.clone());
    // Cross-generation: before chat_sync_done(Synced), 0 chat_submit!
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon2.chat_submits().len(), 0);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
            &d_csid
        ),
        1
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        1
    );

    // Complete chat_sync_done(Synced) -> q2 MUST materialize EXACTLY ONCE!
    let done_sessions = vec![clowder_protocol::ChatSyncSessionStatus {
        session_id: d_csid.clone(),
        state: clowder_protocol::ChatSyncSessionState::Synced,
        reason: None,
        unverified_request_id: None,
        active_interactions: vec![],
        interactions: vec!["permission".into()],
        supports_interrupt: true,
        capabilities: None,
    }];
    daemon2.send_chat_sync_done(&env_id, gen2, "alice", done_sessions.clone());
    wait_until(|| daemon2.chat_submits().len() == 1, "q2 materialized once").await;
    assert_eq!(daemon2.chat_submits()[0].request_id, format!("req_{q2_id}"));
    assert_ne!(daemon2.chat_submits()[0].request_id, req1);
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q2_id,
            ) == "materialized"
        },
        "q2 materialized",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q3_id
        ),
        "queued"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        2
    );

    // Repeat Duplicate + sync_done emits 0 extra frames and 0 extra events.
    daemon2.send_chat_sync_batch(&env_id, gen2, "alice", dup_batch);
    daemon2.send_chat_sync_done(&env_id, gen2, "alice", done_sessions);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon2.chat_submits().len(), 1);
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        2
    );
    daemon2.handle.abort();
}

// BLOCKER 2 Regression (2): q1 converged from `uncertain -> materialized` in SQLite
// (with 1 `supplement_materialized` event committed), then Server crashed strictly
// BEFORE post-commit `spawn` materialized q2 -> after restart, Duplicate replay still
// recovers & materializes q2 EXACTLY ONCE while keeping q1's `supplement_materialized`
// strictly 1 (total 2 for q1+q2)!
#[tokio::test]
async fn queue_duplicate_terminal_recovers_after_uncertain_convergence_crash_before_spawn() {
    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;
    let (env_id, cred) = pair_daemon(&server, &client, &cookie, &csrf, "dev-b2b", "alice").await;
    let (ws, ready) = connect_daemon(&server, &fixture, &cred).await;
    let mut beh = QueueDaemonBehavior::new(&env_id, "alice");
    beh.chat_submit_hold = true;
    let daemon = QueueFakeDaemon::spawn(ws, beh);

    let parent_sid = "ses_b2b_parent_0123456789abc";
    seed_parent_session(
        &fixture.db,
        parent_sid,
        1,
        &env_id,
        "opencode-work",
        "/work",
    );
    let d = http_create_delegation_running(
        &server,
        &client,
        &cookie,
        &csrf,
        parent_sid,
        &env_id,
        "alice",
        "rk-b2b-d1",
        "blocker 2 uncertain convergence crash before spawn",
    )
    .await;
    let d_id = d["delegation_id"].as_str().unwrap().to_owned();
    let d_creq = d["child_request_id"].as_str().unwrap().to_owned();
    let d_csid = d["child_session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        http_takeover(&server, &client, &cookie, &csrf, &d_id, 1)
            .await
            .0,
        200
    );

    let (_, b1) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-b2b-1",
        "q1",
        2,
    )
    .await;
    let (_, b2) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-b2b-2",
        "q2",
        2,
    )
    .await;
    let (_, b3) = http_enqueue_supplement(
        &server,
        &client,
        &cookie,
        &csrf,
        &d_id,
        "idem-b2b-3",
        "q3",
        2,
    )
    .await;
    let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
    let q2_id = b2["queue_id"].as_str().unwrap().to_owned();
    let q3_id = b3["queue_id"].as_str().unwrap().to_owned();
    let req1 = format!("req_{q1_id}");

    // Dispatch q1 (held in dispatching) -> crash #1 -> restart #1 marks q1 `uncertain`.
    daemon.send_delegation_terminal(
        &d_id,
        &d_creq,
        &d_csid,
        &env_id,
        ready.connection_generation.unwrap(),
        1,
        DelegationTerminalState::Succeeded,
    );
    wait_until(|| daemon.chat_submits().len() == 1, "q1 dispatched").await;
    daemon.handle.abort();
    server.stop();
    let canonical_terminal_payload =
        serde_json::to_string(&clowder_protocol::ChatEventData::Terminal {
            status: "succeeded".into(),
            error: None,
        })
        .unwrap();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO chat_events (session_id, seq, request_id, daemon_seq, event_id, kind, payload, created_at)
             VALUES (?1, 1, ?2, 1, ?3, 'terminal', ?4, 200)",
            params![d_csid, req1, format!("{req1}:1"), canonical_terminal_payload],
        )
        .unwrap();
        conn.execute(
            "UPDATE queued_supplements SET state = 'dispatching', error_code = NULL WHERE queue_id = ?1",
            params![q1_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE chat_requests SET state = 'submitting', error = NULL WHERE request_id = ?1",
            params![req1],
        )
        .unwrap();
    }

    // Restart #1: startup recovery marks q1 & req1 `uncertain`.
    let mut server2 = fixture.start();
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q1_id
        ),
        "uncertain"
    );

    // Connect on gen2 >= 2 so `chat_sync_batch` converges q1 (`uncertain -> materialized`,
    // 1 `supplement_materialized` event committed!) and defers q2 into in-memory pending
    // (NOT yet spawned!). Then CRASH #2 strictly before `chat_sync_done`/spawn!
    let (ws_tmp, _) = connect_daemon(&server2, &fixture, &cred).await;
    drop(ws_tmp);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (ws2, ready2) = connect_daemon(&server2, &fixture, &cred).await;
    let gen2 = ready2.connection_generation.unwrap();
    assert!(gen2 >= 2);
    let daemon2 = QueueFakeDaemon::spawn(ws2, QueueDaemonBehavior::new(&env_id, "alice"));
    let dup_batch = vec![clowder_protocol::ChatSyncEvent {
        session_id: d_csid.clone(),
        request_id: req1.clone(),
        event_id: format!("{req1}:1"),
        daemon_seq: 1,
        event: clowder_protocol::ChatEventData::Terminal {
            status: "succeeded".into(),
            error: None,
        },
    }];
    daemon2.send_chat_sync_batch(&env_id, gen2, "alice", dup_batch.clone());
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q1_id,
            ) == "materialized"
        },
        "q1 converged from uncertain to materialized",
    )
    .await;
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        1
    );
    assert_eq!(daemon2.chat_submits().len(), 0);

    // CRASH #2 right after uncertain->materialized committed, wiping in-memory pending before spawn!
    daemon2.handle.abort();
    server2.stop();

    // Restart #2: q1 is ALREADY `materialized` in SQLite, q2 is STILL `queued`!
    let server3 = fixture.start();
    let (ws3, ready3) = connect_daemon(&server3, &fixture, &cred).await;
    let gen3 = ready3.connection_generation.unwrap();
    let daemon3 = QueueFakeDaemon::spawn(ws3, QueueDaemonBehavior::new(&env_id, "alice"));

    // Replay Duplicate terminal + `chat_sync_done(Synced)` -> MUST still materialize q2 ONCE,
    // while q1's `supplement_materialized` was NEVER duplicated!
    daemon3.send_chat_sync_batch(&env_id, gen3, "alice", dup_batch.clone());
    let done_sessions = vec![clowder_protocol::ChatSyncSessionStatus {
        session_id: d_csid.clone(),
        state: clowder_protocol::ChatSyncSessionState::Synced,
        reason: None,
        unverified_request_id: None,
        active_interactions: vec![],
        interactions: vec!["permission".into()],
        supports_interrupt: true,
        capabilities: None,
    }];
    daemon3.send_chat_sync_done(&env_id, gen3, "alice", done_sessions.clone());
    wait_until(
        || daemon3.chat_submits().len() == 1,
        "q2 materialized once after crash #2",
    )
    .await;
    assert_eq!(daemon3.chat_submits()[0].request_id, format!("req_{q2_id}"));
    assert_ne!(daemon3.chat_submits()[0].request_id, req1);
    wait_until(
        || {
            db_query_str(
                &fixture.db,
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                &q2_id,
            ) == "materialized"
        },
        "q2 materialized",
    )
    .await;
    assert_eq!(
        db_query_str(
            &fixture.db,
            "SELECT state FROM queued_supplements WHERE queue_id = ?1",
            &q3_id
        ),
        "queued"
    );
    assert_eq!(
        db_query_i64(
            &fixture.db,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
            &d_id
        ),
        2,
        "q1 (1) + q2 (1) == 2 supplement_materialized events total"
    );
    // Verify q1 specifically has strictly 1 `supplement_materialized` event!
    {
        let conn = Connection::open(&fixture.db).unwrap();
        let q1_mat_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'supplement_materialized'
                   AND payload_json LIKE ?2",
                params![d_id, format!("%\"{q1_id}\"%")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            q1_mat_count, 1,
            "q1 supplement_materialized must occur strictly once"
        );
    }

    // Repeat Duplicate + sync_done emits 0 extra frames.
    daemon3.send_chat_sync_batch(&env_id, gen3, "alice", dup_batch);
    daemon3.send_chat_sync_done(&env_id, gen3, "alice", done_sessions);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(daemon3.chat_submits().len(), 1);
    daemon3.handle.abort();
}

// =========================================================================
// S5 #210: Authenticated `resolve_delegation` query contract (real Server,
// real SQLite v8, real HTTP, real WSS protocol peer)
// =========================================================================

async fn recv_next_delegation_result(ws: &mut DaemonWs) -> (String, DelegationResult) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                if text.trim() == "ping" {
                    let _ = ws
                        .send(WsMessage::Text(json!({"type":"pong"}).to_string().into()))
                        .await;
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                    if v.get("type").and_then(|t| t.as_str()) == Some("target_request")
                        && let Ok(req) = serde_json::from_value::<TargetRequest>(v.clone())
                    {
                        let resp = TargetResponse {
                            bot_memory_proof: None,
                            supports_bot_prompt: false,
                            message_type: TARGET_RESPONSE_TYPE.into(),
                            request_id: req.request_id,
                            environment_id: req.environment_id,
                            action: req.action,
                            ok: true,
                            instances: Vec::new(),
                            instance_id: req.instance_id,
                            directory: req.directory,
                            canonical_directory: None,
                            models: Vec::new(),
                            interactions: Vec::new(),
                            supports_interrupt: false,
                            supports_delegation: false,
                            capabilities: None,
                            error: None,
                        };
                        let _ = ws
                            .send(WsMessage::Text(
                                serde_json::to_string(&resp).unwrap().into(),
                            ))
                            .await;
                        continue;
                    }
                    if v.get("type").and_then(|t| t.as_str()) == Some(DELEGATION_RESULT_TYPE) {
                        let parsed: DelegationResult = serde_json::from_value(v).unwrap();
                        validate_delegation_result(&parsed).unwrap();
                        return (text.to_string(), parsed);
                    }
                }
            }
            Ok(Some(Ok(WsMessage::Ping(p)))) => {
                let _ = ws.send(WsMessage::Pong(p)).await;
            }
            other => panic!("unexpected ws frame while waiting for delegation_result: {other:?}"),
        }
    }
    panic!("timed out waiting for delegation_result");
}

async fn assert_no_delegation_result_and_conn_alive(ws: &mut DaemonWs, wait_ms: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                if text.trim() == "ping" {
                    let _ = ws
                        .send(WsMessage::Text(json!({"type":"pong"}).to_string().into()))
                        .await;
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                    if v.get("type").and_then(|t| t.as_str()) == Some("pong") {
                        continue;
                    }
                    assert_ne!(
                        v.get("type").and_then(|t| t.as_str()),
                        Some(DELEGATION_RESULT_TYPE),
                        "expected no delegation_result (strict parse / stale gen silent drop), got: {text}"
                    );
                }
            }
            Ok(Some(Ok(WsMessage::Ping(p)))) => {
                let _ = ws.send(WsMessage::Pong(p)).await;
            }
            Ok(Some(Ok(WsMessage::Close(frame)))) => {
                panic!("expected connection to stay open, got Close({frame:?})");
            }
            Ok(None) | Ok(Some(Err(_))) => {
                panic!("expected connection to stay open, stream ended");
            }
            Err(_) => break,
            _ => {}
        }
    }
    // Verify connection is still alive via ping -> pong.
    ws.send(WsMessage::Text("ping".into())).await.unwrap();
    let pong_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < pong_deadline {
        let rem = pong_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(rem, ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                if text.trim() == "ping" {
                    let _ = ws
                        .send(WsMessage::Text(json!({"type":"pong"}).to_string().into()))
                        .await;
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(text.as_str())
                    && v.get("type").and_then(|t| t.as_str()) == Some("pong")
                {
                    return;
                }
            }
            other => panic!("expected pong proving WSS stayed open, got: {other:?}"),
        }
    }
    panic!("timed out waiting for pong after strict-parse rejection");
}

fn db_table_counts(db: &Path) -> (i64, i64, i64, i64) {
    let conn = Connection::open(db).unwrap();
    let dlgs: i64 = conn
        .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
        .unwrap();
    let dlg_events: i64 = conn
        .query_row("SELECT COUNT(*) FROM delegation_events", [], |r| r.get(0))
        .unwrap();
    let chat_events: i64 = conn
        .query_row("SELECT COUNT(*) FROM chat_events", [], |r| r.get(0))
        .unwrap();
    let chat_sessions: i64 = conn
        .query_row("SELECT COUNT(*) FROM chat_sessions", [], |r| r.get(0))
        .unwrap();
    (dlgs, dlg_events, chat_events, chat_sessions)
}

#[tokio::test]
async fn resolve_delegation_e2e_handle_fingerprint_strict_parse_null_matrix_and_legacy_compat() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;

    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "parent-210", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "target-210", "dev_os").await;

    let (mut parent_ws, parent_ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let parent_gen = parent_ready.connection_generation.unwrap();
    let (target_ws, _) = connect_daemon(&server, &fixture, &target_cred).await;
    let (submit_count, target_handle_task) = spawn_fake_target_daemon(
        target_ws,
        FakeTargetConfig {
            env_id: target_env.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/workspace".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: true,
            terminal_summary: Some(DelegationResultSummary {
                text: "done".into(),
                truncated: false,
                error_code: None,
            }),
        },
    );

    let parent_ses = "ses_210_e2e_parent_012345678";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &parent_env,
        "opencode-work",
        "/workspace",
    );

    // 1. Resolve target handle via #195 WSS `delegation_target_resolve`, create delegation via
    //    `delegate_task(target_handle)`, and verify R1 fingerprint computed from `resolved_target`
    //    matches persisted fingerprint identically!
    let target_spec = DelegationTargetSpec {
        environment_id: target_env.clone(),
        instance_id: "opencode-work".into(),
        system_account: "dev_os".into(),
        directory: "/workspace".into(),
        provider_id: "anthropic".into(),
        model_id: "claude-sonnet".into(),
        variant: String::new(),
    };
    let resolve_target_req = DelegationTargetResolve {
        message_type: DELEGATION_TARGET_RESOLVE_TYPE.into(),
        call_id: "call_210_tr_0123456789abcd".into(),
        parent_session_id: parent_ses.into(),
        target: target_spec.clone(),
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&resolve_target_req).unwrap().into(),
        ))
        .await
        .unwrap();
    let resolved_frame: DelegationTargetResolved = loop {
        match parent_ws.next().await.unwrap().unwrap() {
            WsMessage::Text(txt) if txt.trim() == "ping" => {
                let _ = parent_ws
                    .send(WsMessage::Text(json!({"type":"pong"}).to_string().into()))
                    .await;
            }
            WsMessage::Text(txt) => {
                let v: Value = serde_json::from_str(txt.as_str()).unwrap();
                if v.get("type").and_then(|t| t.as_str()) == Some(DELEGATION_TARGET_RESOLVED_TYPE) {
                    break serde_json::from_value(v).unwrap();
                }
            }
            _ => {}
        }
    };
    assert!(resolved_frame.ok);
    let target_handle = resolved_frame.target_handle.unwrap();
    let rt = resolved_frame.resolved_target.unwrap();

    let task_text = "Resolve delegation e2e task";
    let request_key = "rk-210-e2e-001";
    let expected_fp = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: parent_ses,
        target_environment_id: &rt.environment_id,
        target_instance_id: &rt.instance_id,
        target_system_account: &rt.system_account,
        target_directory: &rt.directory,
        target_canonical_directory: &rt.canonical_directory,
        target_provider_id: &rt.provider_id,
        target_model_id: &rt.model_id,
        target_variant: &rt.variant,
        task_text,
        references: &[],
    })
    .unwrap();

    let create_call = DelegationCall {
        message_type: DELEGATION_CALL_TYPE.into(),
        call_id: "call_210_create_0123456789".into(),
        environment_id: parent_env.clone(),
        connection_generation: parent_gen,
        parent_session_id: parent_ses.into(),
        expected_system_account: "owner_os".into(),
        action: DelegationCallAction::DelegateTask,
        request_key: Some(request_key.into()),
        fingerprint: None,
        delegation_id: None,
        target: None,
        target_handle: Some(target_handle.clone()),
        task_text: Some(task_text.into()),
        wait_timeout_secs: Some(5),
        references: None,
    };
    parent_ws
        .send(WsMessage::Text(
            serde_json::to_string(&create_call).unwrap().into(),
        ))
        .await
        .unwrap();
    let (_, created) = recv_next_delegation_result(&mut parent_ws).await;
    assert!(created.ok);
    let created_dlg_id = created.delegation_id.unwrap();
    assert_eq!(submit_count.load(Ordering::SeqCst), 1);

    let counts_before = db_table_counts(&fixture.db);

    // 2. Call `resolve_delegation` -> returns exact delegation_id, ok=true, error=null;
    //    repeated Resolve returns identical delegation_id with 0 DB writes and 0 extra submits.
    for i in 0..2 {
        let resolve_msg = json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": format!("call_210_res_ok_{i:010}"),
            "environment_id": parent_env,
            "connection_generation": parent_gen,
            "parent_session_id": parent_ses,
            "expected_system_account": "owner_os",
            "action": "resolve_delegation",
            "request_key": request_key,
            "fingerprint": expected_fp,
            "wait_timeout_secs": null,
            "target_handle": null,
        });
        parent_ws
            .send(WsMessage::Text(resolve_msg.to_string().into()))
            .await
            .unwrap();
        let (raw, res) = recv_next_delegation_result(&mut parent_ws).await;
        assert!(res.ok, "raw={raw}");
        assert_eq!(res.delegation_id.as_deref(), Some(created_dlg_id.as_str()));
        assert_eq!(res.state, Some(DelegationState::Succeeded));
        assert_eq!(res.error, None);
    }
    assert_eq!(submit_count.load(Ordering::SeqCst), 1);
    assert_eq!(db_table_counts(&fixture.db), counts_before);

    // 3. Explicit follow-up `get_delegation` using discovered ID succeeds!
    let get_after_resolve = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_get_after_0123456",
        "environment_id": parent_env,
        "connection_generation": parent_gen,
        "parent_session_id": parent_ses,
        "expected_system_account": "owner_os",
        "action": "get_delegation",
        "delegation_id": created_dlg_id,
        "fingerprint": null,
        "wait_timeout_secs": 60,
    });
    parent_ws
        .send(WsMessage::Text(get_after_resolve.to_string().into()))
        .await
        .unwrap();
    let (_, get_res) = recv_next_delegation_result(&mut parent_ws).await;
    assert!(get_res.ok);
    assert_eq!(
        get_res.delegation_id.as_deref(),
        Some(created_dlg_id.as_str())
    );

    // 4. Strict parsing layer matrix over REAL WSS: malformed JSON, unknown field,
    //    duplicate fingerprint, duplicate identity, wrong JSON type, and unknown action
    //    (legacy server compatibility) MUST yield NO delegation_result, keep connection open,
    //    and perform 0 DB writes / 0 submits!
    let strict_parse_frames = [
        r#"{"type":"delegation_call","action":"resolve_delegation""#.to_owned(),
        format!(
            r#"{{"type":"delegation_call","call_id":"call_210_sp_unk_0123456789","environment_id":"{parent_env}","connection_generation":{parent_gen},"parent_session_id":"{parent_ses}","expected_system_account":"owner_os","action":"resolve_delegation","request_key":"{request_key}","fingerprint":"{expected_fp}","extra_unknown":1}}"#
        ),
        format!(
            r#"{{"type":"delegation_call","call_id":"call_210_sp_dup_0123456789","environment_id":"{parent_env}","connection_generation":{parent_gen},"parent_session_id":"{parent_ses}","expected_system_account":"owner_os","action":"resolve_delegation","request_key":"{request_key}","fingerprint":"{expected_fp}","fingerprint":"{expected_fp}"}}"#
        ),
        format!(
            r#"{{"type":"delegation_call","call_id":"call_210_sp_did_0123456789","call_id":"call_210_sp_did_0123456780","environment_id":"{parent_env}","connection_generation":{parent_gen},"parent_session_id":"{parent_ses}","expected_system_account":"owner_os","action":"resolve_delegation","request_key":"{request_key}","fingerprint":"{expected_fp}"}}"#
        ),
        format!(
            r#"{{"type":"delegation_call","call_id":"call_210_sp_typ_0123456789","environment_id":"{parent_env}","connection_generation":{parent_gen},"parent_session_id":"{parent_ses}","expected_system_account":"owner_os","action":"resolve_delegation","request_key":"{request_key}","fingerprint":12345}}"#
        ),
        format!(
            r#"{{"type":"delegation_call","call_id":"call_210_sp_act_0123456789","environment_id":"{parent_env}","connection_generation":{parent_gen},"parent_session_id":"{parent_ses}","expected_system_account":"owner_os","action":"legacy_unknown_action","request_key":"{request_key}","fingerprint":"{expected_fp}"}}"#
        ),
    ];
    for frame in &strict_parse_frames {
        parent_ws
            .send(WsMessage::Text(frame.clone().into()))
            .await
            .unwrap();
    }
    assert_no_delegation_result_and_conn_alive(&mut parent_ws, 250).await;
    assert_eq!(db_table_counts(&fixture.db), counts_before);
    assert_eq!(submit_count.load(Ordering::SeqCst), 1);

    // 5. Handler validation layer over REAL WSS: missing/null/empty/bad fingerprint,
    //    bad request_key, and non-null forbidden business fields -> `invalid_request`.
    let handler_invalid_cases = [
        json!({ "request_key": request_key }),
        json!({ "request_key": request_key, "fingerprint": null }),
        json!({ "request_key": request_key, "fingerprint": "" }),
        json!({ "request_key": request_key, "fingerprint": "A".repeat(64) }),
        json!({ "request_key": "", "fingerprint": expected_fp }),
        json!({ "request_key": request_key, "fingerprint": expected_fp, "target_handle": target_handle }),
        json!({ "request_key": request_key, "fingerprint": expected_fp, "target": target_spec }),
        json!({ "request_key": request_key, "fingerprint": expected_fp, "delegation_id": created_dlg_id }),
        json!({ "request_key": request_key, "fingerprint": expected_fp, "task_text": "nope" }),
        json!({ "request_key": request_key, "fingerprint": expected_fp, "wait_timeout_secs": 0 }),
        json!({ "request_key": request_key, "fingerprint": expected_fp, "wait_timeout_secs": 30 }),
        json!({ "request_key": request_key, "fingerprint": expected_fp, "references": [] }),
    ];
    for (idx, patch) in handler_invalid_cases.iter().enumerate() {
        let mut msg = json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": format!("call_210_hv_{idx:014}"),
            "environment_id": parent_env,
            "connection_generation": parent_gen,
            "parent_session_id": parent_ses,
            "expected_system_account": "owner_os",
            "action": "resolve_delegation",
        });
        for (k, v) in patch.as_object().unwrap() {
            msg[k] = v.clone();
        }
        parent_ws
            .send(WsMessage::Text(msg.to_string().into()))
            .await
            .unwrap();
        let (_, res) = recv_next_delegation_result(&mut parent_ws).await;
        assert!(!res.ok, "case {idx} should fail");
        assert_eq!(
            res.error.as_deref(),
            Some("invalid_request"),
            "case {idx} patch={patch}"
        );
    }

    // 6. Legacy action compatibility over REAL WSS:
    //    - list_targets with fingerprint:null + wait_timeout_secs:30 -> ok:true
    //    - list_targets with fingerprint:"" / valid hex / wait_timeout_secs:61 -> invalid_request
    //    - get_delegation with fingerprint:"" / valid hex / wait_timeout_secs:61 -> invalid_request
    //    - delegate_task with non-null fingerprint -> invalid_request
    let list_compat_ok = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_list_ok_012345678",
        "environment_id": parent_env,
        "connection_generation": parent_gen,
        "parent_session_id": parent_ses,
        "expected_system_account": "owner_os",
        "action": "list_targets",
        "fingerprint": null,
        "wait_timeout_secs": 30,
    });
    parent_ws
        .send(WsMessage::Text(list_compat_ok.to_string().into()))
        .await
        .unwrap();
    let (_, list_res) = recv_next_delegation_result(&mut parent_ws).await;
    assert!(list_res.ok);

    let legacy_reject_cases = [
        json!({ "action": "list_targets", "fingerprint": "" }),
        json!({ "action": "list_targets", "fingerprint": expected_fp }),
        json!({ "action": "list_targets", "wait_timeout_secs": 61 }),
        json!({ "action": "get_delegation", "delegation_id": created_dlg_id, "fingerprint": "" }),
        json!({ "action": "get_delegation", "delegation_id": created_dlg_id, "fingerprint": expected_fp }),
        json!({ "action": "get_delegation", "delegation_id": created_dlg_id, "wait_timeout_secs": 61 }),
        json!({
            "action": "delegate_task",
            "request_key": "task-reject-fp",
            "fingerprint": expected_fp,
            "target": target_spec,
            "task_text": "must reject",
        }),
    ];
    for (idx, patch) in legacy_reject_cases.iter().enumerate() {
        let mut msg = json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": format!("call_210_leg_{idx:013}"),
            "environment_id": parent_env,
            "connection_generation": parent_gen,
            "parent_session_id": parent_ses,
            "expected_system_account": "owner_os",
        });
        for (k, v) in patch.as_object().unwrap() {
            msg[k] = v.clone();
        }
        parent_ws
            .send(WsMessage::Text(msg.to_string().into()))
            .await
            .unwrap();
        let (_, res) = recv_next_delegation_result(&mut parent_ws).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_deref(), Some("invalid_request"));
    }

    assert_eq!(db_table_counts(&fixture.db), counts_before);
    assert_eq!(submit_count.load(Ordering::SeqCst), 1);
    target_handle_task.abort();
}

#[tokio::test]
async fn resolve_delegation_e2e_auth_isolation_conflict_uncertain_failed_takeover_revoke_and_restart()
 {
    // Other parents and HTTP calls can take longer than the server's idle window.
    // Start the heartbeat task now. Awaiting the handle returns the same socket
    // without reading or discarding any queued frames.
    fn keep_parent_alive(mut ws: DaemonWs) -> impl Future<Output = DaemonWs> {
        let (resume, idle) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = ws_keepalive_while(&mut ws, idle).await;
            ws
        });
        async move {
            resume.send(()).unwrap();
            task.await.unwrap()
        }
    }

    async fn call(
        ws: &mut DaemonWs,
        ready: &DaemonReady,
        request: Value,
    ) -> (String, DelegationResult) {
        ws.send(WsMessage::Text(request.to_string().into()))
            .await
            .unwrap();
        let (raw, result) = recv_next_delegation_result(ws).await;
        assert_eq!(result.call_id, request["call_id"]);
        assert_eq!(result.environment_id, ready.environment_id);
        assert_eq!(
            Some(result.connection_generation),
            ready.connection_generation
        );
        (raw, result)
    }

    let fixture = Fixture::new();
    let mut server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (alice_cookie, alice_csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;

    // Seed second account Bob with delegation capability and login.
    let bob_password = "BobPassword123!";
    let bob_hash = clowder_server::auth::hash_password(bob_password).unwrap();
    let bob_id: i64 = {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "INSERT INTO accounts (username, password_hash, capabilities, created_at)
             VALUES ('bob', ?1, '[\"delegation\",\"write_sessions\",\"read_targets\",\"control_stop\",\"files\"]', 1)",
            params![bob_hash],
        )
        .unwrap();
        conn.last_insert_rowid()
    };
    let (bob_cookie, bob_csrf) = login_browser(&server, &client, "bob", bob_password).await;

    let (env_a1, cred_a1) = pair_daemon(
        &server,
        &client,
        &alice_cookie,
        &alice_csrf,
        "alice-p1",
        "alice_os",
    )
    .await;
    let (env_a2, cred_a2) = pair_daemon(
        &server,
        &client,
        &alice_cookie,
        &alice_csrf,
        "alice-p2",
        "alice_os",
    )
    .await;
    let (env_target, cred_target) = pair_daemon(
        &server,
        &client,
        &alice_cookie,
        &alice_csrf,
        "alice-tgt",
        "dev_os",
    )
    .await;
    let (env_bob, cred_bob) =
        pair_daemon(&server, &client, &bob_cookie, &bob_csrf, "bob-p1", "bob_os").await;

    let (ws_a1, ready_a1) = connect_daemon(&server, &fixture, &cred_a1).await;
    let gen_a1 = ready_a1.connection_generation.unwrap();
    let idle_a1 = keep_parent_alive(ws_a1);
    let (ws_a2, ready_a2) = connect_daemon(&server, &fixture, &cred_a2).await;
    let gen_a2 = ready_a2.connection_generation.unwrap();
    let idle_a2 = keep_parent_alive(ws_a2);
    let (ws_bob, ready_bob) = connect_daemon(&server, &fixture, &cred_bob).await;
    let gen_bob = ready_bob.connection_generation.unwrap();
    let idle_bob = keep_parent_alive(ws_bob);
    let (ws_tgt, _) = connect_daemon(&server, &fixture, &cred_target).await;
    let (submit_count, target_task) = spawn_fake_target_daemon(
        ws_tgt,
        FakeTargetConfig {
            env_id: env_target.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/work".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: true,
            terminal_summary: Some(DelegationResultSummary {
                text: "done".into(),
                truncated: false,
                error_code: None,
            }),
        },
    );

    let ses_a1 = "ses_210_iso_a1_0123456789abc";
    let ses_a2 = "ses_210_iso_a2_0123456789abc";
    let ses_bob = "ses_210_iso_bob_0123456789ab";
    seed_parent_session(&fixture.db, ses_a1, 1, &env_a1, "opencode-work", "/work");
    seed_parent_session(&fixture.db, ses_a2, 1, &env_a2, "opencode-work", "/work");
    seed_parent_session(
        &fixture.db,
        ses_bob,
        bob_id,
        &env_bob,
        "opencode-work",
        "/work",
    );

    let fp_a1 = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: ses_a1,
        target_environment_id: &env_target,
        target_instance_id: "opencode-work",
        target_system_account: "dev_os",
        target_directory: "/work",
        target_canonical_directory: "/work",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "Alice env1 task",
        references: &[],
    })
    .unwrap();
    let fp_a2 = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: ses_a2,
        target_environment_id: &env_target,
        target_instance_id: "opencode-work",
        target_system_account: "dev_os",
        target_directory: "/work",
        target_canonical_directory: "/work",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "Alice env2 restart task",
        references: &[],
    })
    .unwrap();

    // Create WSS delegations on env_a1 and env_a2, plus an HTTP delegation on ses_a1.
    let mut ws_a1 = idle_a1.await;
    let create_a1 = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_ca1_012345678",
        "environment_id": env_a1,
        "connection_generation": gen_a1,
        "parent_session_id": ses_a1,
        "expected_system_account": "alice_os",
        "action": "delegate_task",
        "request_key": "rk-iso-a1",
        "target": target_body(&env_target, "dev_os", "/work"),
        "task_text": "Alice env1 task",
        "wait_timeout_secs": 5,
    });
    let (_, res_ca1) = call(&mut ws_a1, &ready_a1, create_a1).await;
    assert!(res_ca1.ok);
    let dlg_a1 = res_ca1.delegation_id.unwrap();

    let idle_a1 = keep_parent_alive(ws_a1);
    let mut ws_a2 = idle_a2.await;
    let create_a2 = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_ca2_012345678",
        "environment_id": env_a2,
        "connection_generation": gen_a2,
        "parent_session_id": ses_a2,
        "expected_system_account": "alice_os",
        "action": "delegate_task",
        "request_key": "rk-iso-a2",
        "target": target_body(&env_target, "dev_os", "/work"),
        "task_text": "Alice env2 restart task",
        "wait_timeout_secs": 5,
    });
    let (_, res_ca2) = call(&mut ws_a2, &ready_a2, create_a2).await;
    assert!(res_ca2.ok);
    let dlg_a2 = res_ca2.delegation_id.unwrap();

    let idle_a2 = keep_parent_alive(ws_a2);
    let http_resp = client
        .post(server.url("/api/delegations"))
        .header("Cookie", &alice_cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &alice_csrf)
        .header("Idempotency-Key", "rk-iso-http")
        .json(&json!({
            "parent_session_id": ses_a1,
            "target": target_body(&env_target, "dev_os", "/work"),
            "task_text": "Alice HTTP task",
            "wait_timeout_secs": 5,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(http_resp.status(), 200);
    let fp_http = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: ses_a1,
        target_environment_id: &env_target,
        target_instance_id: "opencode-work",
        target_system_account: "dev_os",
        target_directory: "/work",
        target_canonical_directory: "/work",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "Alice HTTP task",
        references: &[],
    })
    .unwrap();
    assert_eq!(submit_count.load(Ordering::SeqCst), 3);

    // 1. Same scope, wrong fingerprint -> `idempotency_conflict`, zero ID/summary/fingerprint leak!
    let mut ws_a1 = idle_a1.await;
    let wrong_fp = "f".repeat(64);
    let conflict_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_conf_01234567",
        "environment_id": env_a1,
        "connection_generation": gen_a1,
        "parent_session_id": ses_a1,
        "expected_system_account": "alice_os",
        "action": "resolve_delegation",
        "request_key": "rk-iso-a1",
        "fingerprint": wrong_fp,
    });
    let (raw_conf, res_conf) = call(&mut ws_a1, &ready_a1, conflict_call).await;
    assert!(!res_conf.ok);
    assert_eq!(res_conf.error.as_deref(), Some("idempotency_conflict"));
    assert_eq!(res_conf.delegation_id, None);
    assert_eq!(res_conf.summary, None);
    assert!(!raw_conf.contains(&dlg_a1));
    assert!(!raw_conf.contains(&fp_a1));

    // 2. Unknown request_key, HTTP-originated row (parent_environment_id IS NULL),
    //    unknown parent_session_id -> uniform `not_found`.
    for (idx, (ps, rk, fp)) in [
        (ses_a1, "rk-does-not-exist", fp_a1.as_str()),
        (ses_a1, "rk-iso-http", fp_http.as_str()),
        ("ses_unknown_parent_01234567", "rk-iso-a1", fp_a1.as_str()),
    ]
    .iter()
    .enumerate()
    {
        let msg = json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": format!("call_210_iso_nf_{idx:010}"),
            "environment_id": env_a1,
            "connection_generation": gen_a1,
            "parent_session_id": ps,
            "expected_system_account": "alice_os",
            "action": "resolve_delegation",
            "request_key": rk,
            "fingerprint": fp,
        });
        let (raw, res) = call(&mut ws_a1, &ready_a1, msg).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_deref(), Some("not_found"));
        assert!(!raw.contains(&dlg_a1));
    }

    // 3. Same account, cross-environment: env_a2 querying ses_a1 -> `not_found` for Resolve
    //    (while legacy GetDelegation on env_a2 for ses_a1 still returns `binding_mismatch`).
    let idle_a1 = keep_parent_alive(ws_a1);
    let mut ws_a2 = idle_a2.await;
    let cross_env_resolve = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_xenv_01234567",
        "environment_id": env_a2,
        "connection_generation": gen_a2,
        "parent_session_id": ses_a1,
        "expected_system_account": "alice_os",
        "action": "resolve_delegation",
        "request_key": "rk-iso-a1",
        "fingerprint": fp_a1,
    });
    let (raw_xe, res_xe) = call(&mut ws_a2, &ready_a2, cross_env_resolve).await;
    assert!(!res_xe.ok);
    assert_eq!(res_xe.error.as_deref(), Some("not_found"));
    assert!(!raw_xe.contains(&dlg_a1));

    let cross_env_get = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_xget_01234567",
        "environment_id": env_a2,
        "connection_generation": gen_a2,
        "parent_session_id": ses_a1,
        "expected_system_account": "alice_os",
        "action": "get_delegation",
        "delegation_id": dlg_a1,
    });
    let (_, res_xget) = call(&mut ws_a2, &ready_a2, cross_env_get).await;
    assert!(!res_xget.ok);
    assert_eq!(res_xget.error.as_deref(), Some("binding_mismatch"));

    // 4. Cross-account (Bob querying Alice's session/key/fingerprint) -> uniform `not_found`.
    let idle_a2 = keep_parent_alive(ws_a2);
    let mut ws_bob = idle_bob.await;
    for (idx, (ps, fp)) in [
        (ses_a1, fp_a1.as_str()),
        (ses_a1, wrong_fp.as_str()),
        (ses_bob, fp_a1.as_str()),
    ]
    .iter()
    .enumerate()
    {
        let msg = json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": format!("call_210_iso_bob_{idx:09}"),
            "environment_id": env_bob,
            "connection_generation": gen_bob,
            "parent_session_id": ps,
            "expected_system_account": "bob_os",
            "action": "resolve_delegation",
            "request_key": "rk-iso-a1",
            "fingerprint": fp,
        });
        let (raw, res) = call(&mut ws_bob, &ready_bob, msg).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_deref(), Some("not_found"));
        assert!(!raw.contains(&dlg_a1));
    }

    // 5. Connection identity mismatch -> `environment_mismatch` / `execution_account_mismatch`.
    let idle_bob = keep_parent_alive(ws_bob);
    let mut ws_a1 = idle_a1.await;
    let env_mis = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_emis_01234567",
        "environment_id": env_a2,
        "connection_generation": gen_a1,
        "parent_session_id": ses_a1,
        "expected_system_account": "alice_os",
        "action": "resolve_delegation",
        "request_key": "rk-iso-a1",
        "fingerprint": fp_a1,
    });
    let (_, res_em) = call(&mut ws_a1, &ready_a1, env_mis).await;
    assert_eq!(res_em.error.as_deref(), Some("environment_mismatch"));

    let acc_mis = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_amis_01234567",
        "environment_id": env_a1,
        "connection_generation": gen_a1,
        "parent_session_id": ses_a1,
        "expected_system_account": "wrong_os",
        "action": "resolve_delegation",
        "request_key": "rk-iso-a1",
        "fingerprint": fp_a1,
    });
    let (_, res_am) = call(&mut ws_a1, &ready_a1, acc_mis).await;
    assert_eq!(res_am.error.as_deref(), Some("execution_account_mismatch"));

    // 6. Revoke Alice's `delegation` capability -> `forbidden`; restore -> succeeds.
    set_owner_capabilities(&fixture.db, 1, &["read_targets", "write_sessions"]);
    let cap_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_cap_012345678",
        "environment_id": env_a1,
        "connection_generation": gen_a1,
        "parent_session_id": ses_a1,
        "expected_system_account": "alice_os",
        "action": "resolve_delegation",
        "request_key": "rk-iso-a1",
        "fingerprint": fp_a1,
    });
    let (_, res_forb) = call(&mut ws_a1, &ready_a1, cap_call).await;
    assert_eq!(res_forb.error.as_deref(), Some("forbidden"));
    set_owner_capabilities(
        &fixture.db,
        1,
        &["delegation", "read_targets", "write_sessions", "files"],
    );

    // 7. Uncertain & Failed rows project ok=true with error=null (never downgraded to internal_error).
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations
             SET state = 'uncertain', needs_verification = 1,
                 uncertain_reason = 'sync_wait_timeout',
                 result_delivery_state = 'none', result_event_id = NULL,
                 result_delivered_at = NULL, terminal_at = NULL,
                 error_code = 'sync_wait_timeout'
             WHERE id = ?1",
            params![dlg_a1],
        )
        .unwrap();
    }
    let unc_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_unc_012345678",
        "environment_id": env_a1,
        "connection_generation": gen_a1,
        "parent_session_id": ses_a1,
        "expected_system_account": "alice_os",
        "action": "resolve_delegation",
        "request_key": "rk-iso-a1",
        "fingerprint": fp_a1,
    });
    let (_, res_unc) = call(&mut ws_a1, &ready_a1, unc_call).await;
    assert!(res_unc.ok);
    assert_eq!(res_unc.delegation_id.as_deref(), Some(dlg_a1.as_str()));
    assert_eq!(res_unc.state, Some(DelegationState::Uncertain));
    assert_eq!(res_unc.next_action.as_deref(), Some("get_delegation"));
    assert_eq!(res_unc.error, None);

    // Takeover (controller epoch 1 -> 2) on uncertain dlg_a1 does NOT break read-only Resolve
    // or mutate controller_epoch/state.
    let idle_a1 = keep_parent_alive(ws_a1);
    let takeover_resp = client
        .post(server.url(&format!("/api/delegations/{dlg_a1}/takeover")))
        .header("Cookie", &alice_cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &alice_csrf)
        .json(&json!({ "expected_controller_epoch": 1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(takeover_resp.status(), 200);
    let snapshot_delegation_state = |db_path: &std::path::Path, id: &str| {
        let conn = Connection::open(db_path).unwrap();
        conn.query_row(
            "SELECT controller_epoch, state, result_delivery_state, controller_kind, controller_id
             FROM delegations WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .unwrap()
    };
    let before_takeover_resolve = snapshot_delegation_state(&fixture.db, &dlg_a1);
    let counts_before_takeover_resolve = db_table_counts(&fixture.db);
    assert_eq!(before_takeover_resolve.0, 2);
    assert_eq!(before_takeover_resolve.1, "uncertain");
    let mut ws_a1 = idle_a1.await;
    let after_to_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_ep2_012345678",
        "environment_id": env_a1,
        "connection_generation": gen_a1,
        "parent_session_id": ses_a1,
        "expected_system_account": "alice_os",
        "action": "resolve_delegation",
        "request_key": "rk-iso-a1",
        "fingerprint": fp_a1,
    });
    let (_, res_ep2) = call(&mut ws_a1, &ready_a1, after_to_call).await;
    assert!(res_ep2.ok);
    assert_eq!(res_ep2.state, Some(DelegationState::Uncertain));
    assert_eq!(res_ep2.error, None);
    let after_takeover_resolve = snapshot_delegation_state(&fixture.db, &dlg_a1);
    assert_eq!(
        after_takeover_resolve, before_takeover_resolve,
        "read-only Resolve must not mutate controller_epoch, state, delivery state, or controller"
    );
    assert_eq!(db_table_counts(&fixture.db), counts_before_takeover_resolve);

    // Failed terminal row with error_code -> ok=true, state=failed, error=null.
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute(
            "UPDATE delegations
             SET state = 'failed', needs_verification = 0, uncertain_reason = NULL,
                 result_delivery_state = 'delivered',
                 result_event_id = id || ':result',
                 result_delivered_at = 21, terminal_at = 20,
                 error_code = 'query_failed'
             WHERE id = ?1",
            params![dlg_a1],
        )
        .unwrap();
    }
    let fail_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_fail_01234567",
        "environment_id": env_a1,
        "connection_generation": gen_a1,
        "parent_session_id": ses_a1,
        "expected_system_account": "alice_os",
        "action": "resolve_delegation",
        "request_key": "rk-iso-a1",
        "fingerprint": fp_a1,
    });
    let (_, res_fail) = call(&mut ws_a1, &ready_a1, fail_call).await;
    assert!(res_fail.ok);
    assert_eq!(res_fail.state, Some(DelegationState::Failed));
    assert_eq!(res_fail.error, None);

    // 8. Revoke env_a1 -> WSS closed with 4403.
    let revoke_resp = client
        .post(server.url(&format!("/api/environments/{env_a1}/revoke")))
        .header("Cookie", &alice_cookie)
        .header("Origin", server.origin())
        .header("X-CSRF-Token", &alice_csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_resp.status(), 200);
    let close_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_4403 = false;
    while tokio::time::Instant::now() < close_deadline {
        match tokio::time::timeout(Duration::from_millis(500), ws_a1.next()).await {
            Ok(Some(Ok(WsMessage::Close(Some(cf))))) => {
                assert_eq!(u16::from(cf.code), 4403);
                saw_4403 = true;
                break;
            }
            Ok(Some(Ok(WsMessage::Text(_))))
            | Ok(Some(Ok(WsMessage::Ping(_))))
            | Ok(Some(Ok(WsMessage::Pong(_)))) => continue,
            _ => break,
        }
    }
    assert!(
        saw_4403,
        "revoking parent env must close WSS with Close(4403)"
    );

    // 9. Server restart across real SQLite v8: env_a2 reconnects on restarted Server and
    //    resolves persisted `dlg_a2` cleanly with 0 submits and 0 DB writes!
    target_task.abort();
    drop(idle_a2.await);
    drop(idle_bob.await);
    server.stop();

    let server2 = fixture.start();
    let counts_after_restart = db_table_counts(&fixture.db);
    let (mut ws_a2_restarted, ready_a2_restarted) =
        connect_daemon(&server2, &fixture, &cred_a2).await;
    let gen_a2_restarted = ready_a2_restarted.connection_generation.unwrap();

    let restart_resolve = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_iso_rst_012345678",
        "environment_id": env_a2,
        "connection_generation": gen_a2_restarted,
        "parent_session_id": ses_a2,
        "expected_system_account": "alice_os",
        "action": "resolve_delegation",
        "request_key": "rk-iso-a2",
        "fingerprint": fp_a2,
    });
    let (_, res_rst) = call(&mut ws_a2_restarted, &ready_a2_restarted, restart_resolve).await;
    assert!(res_rst.ok);
    assert_eq!(res_rst.delegation_id.as_deref(), Some(dlg_a2.as_str()));
    assert_eq!(res_rst.state, Some(DelegationState::Succeeded));
    assert_eq!(res_rst.error, None);
    assert_eq!(db_table_counts(&fixture.db), counts_after_restart);
    assert_eq!(submit_count.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn resolve_delegation_e2e_wss_rate_limit_30_n1_generation_and_disconnect_reset() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;

    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "rate-parent", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "rate-target", "dev_os").await;

    let (mut ws1, ready1) = connect_daemon(&server, &fixture, &parent_cred).await;
    let gen1 = ready1.connection_generation.unwrap();
    let (target_ws, _) = connect_daemon(&server, &fixture, &target_cred).await;
    let (_submit_count, target_task) = spawn_fake_target_daemon(
        target_ws,
        FakeTargetConfig {
            env_id: target_env.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/work".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: true,
            terminal_summary: Some(DelegationResultSummary {
                text: "done".into(),
                truncated: false,
                error_code: None,
            }),
        },
    );

    let parent_ses = "ses_210_rate_parent_01234567";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &parent_env,
        "opencode-work",
        "/work",
    );

    let fp = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: parent_ses,
        target_environment_id: &target_env,
        target_instance_id: "opencode-work",
        target_system_account: "dev_os",
        target_directory: "/work",
        target_canonical_directory: "/work",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "Rate test task",
        references: &[],
    })
    .unwrap();

    let create_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_rl_create_0123456",
        "environment_id": parent_env,
        "connection_generation": gen1,
        "parent_session_id": parent_ses,
        "expected_system_account": "owner_os",
        "action": "delegate_task",
        "request_key": "rk-rate-1",
        "target": target_body(&target_env, "dev_os", "/work"),
        "task_text": "Rate test task",
        "wait_timeout_secs": 5,
    });
    ws1.send(WsMessage::Text(create_call.to_string().into()))
        .await
        .unwrap();
    let (_, created) = recv_next_delegation_result(&mut ws1).await;
    assert!(created.ok);
    let dlg_id = created.delegation_id.unwrap();

    // 1. Send 30 sequential resolve_delegation calls within <1s -> all 30 succeed.
    for i in 0..30 {
        let msg = json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": format!("call_210_rl_{i:014}"),
            "environment_id": parent_env,
            "connection_generation": gen1,
            "parent_session_id": parent_ses,
            "expected_system_account": "owner_os",
            "action": "resolve_delegation",
            "request_key": "rk-rate-1",
            "fingerprint": fp,
        });
        ws1.send(WsMessage::Text(msg.to_string().into()))
            .await
            .unwrap();
        let (_, res) = recv_next_delegation_result(&mut ws1).await;
        assert!(res.ok, "call {i} must succeed");
        assert_eq!(res.delegation_id.as_deref(), Some(dlg_id.as_str()));
        assert_eq!(res.error, None);
    }

    // 2. 31st call immediately hits per-connection 30/sec limit -> `limit_exceeded`.
    let msg31 = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_rl_31st_012345678",
        "environment_id": parent_env,
        "connection_generation": gen1,
        "parent_session_id": parent_ses,
        "expected_system_account": "owner_os",
        "action": "resolve_delegation",
        "request_key": "rk-rate-1",
        "fingerprint": fp,
    });
    ws1.send(WsMessage::Text(msg31.to_string().into()))
        .await
        .unwrap();
    let (_, res31) = recv_next_delegation_result(&mut ws1).await;
    assert!(!res31.ok);
    assert_eq!(res31.error.as_deref(), Some("limit_exceeded"));

    // 3. N1: Stale generation while rate limit is exhausted MUST be silently dropped (no frame)!
    let stale_while_limited = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_rl_stale_01234567",
        "environment_id": parent_env,
        "connection_generation": gen1 + 1,
        "parent_session_id": parent_ses,
        "expected_system_account": "owner_os",
        "action": "resolve_delegation",
        "request_key": "rk-rate-1",
        "fingerprint": fp,
    });
    ws1.send(WsMessage::Text(stale_while_limited.to_string().into()))
        .await
        .unwrap();
    assert_no_delegation_result_and_conn_alive(&mut ws1, 200).await;

    // 4. Replace connection (gen1 -> gen2): new WSS connection gets a clean per-connection
    //    budget immediately (not reused from gen1!), and late gen1 frame on gen2 is silently dropped.
    let (mut ws2, ready2) = connect_daemon(&server, &fixture, &parent_cred).await;
    let gen2 = ready2.connection_generation.unwrap();
    assert!(gen2 > gen1);
    drop(ws1);

    let fresh_gen2 = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_rl_gen2_012345678",
        "environment_id": parent_env,
        "connection_generation": gen2,
        "parent_session_id": parent_ses,
        "expected_system_account": "owner_os",
        "action": "resolve_delegation",
        "request_key": "rk-rate-1",
        "fingerprint": fp,
    });
    ws2.send(WsMessage::Text(fresh_gen2.to_string().into()))
        .await
        .unwrap();
    let (_, res_g2) = recv_next_delegation_result(&mut ws2).await;
    assert!(res_g2.ok);
    assert_eq!(res_g2.delegation_id.as_deref(), Some(dlg_id.as_str()));

    let stale_gen1_on_gen2 = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_rl_late_012345678",
        "environment_id": parent_env,
        "connection_generation": gen1,
        "parent_session_id": parent_ses,
        "expected_system_account": "owner_os",
        "action": "resolve_delegation",
        "request_key": "rk-rate-1",
        "fingerprint": fp,
    });
    ws2.send(WsMessage::Text(stale_gen1_on_gen2.to_string().into()))
        .await
        .unwrap();
    assert_no_delegation_result_and_conn_alive(&mut ws2, 200).await;

    target_task.abort();
}

#[tokio::test]
async fn resolve_delegation_e2e_races_capability_revoke_session_delete_and_pipelined_burst() {
    let fixture = Fixture::new();
    let server = fixture.start();
    let client = http_client(&fixture.ca.ca_pem);
    let (cookie, csrf) =
        login_browser(&server, &client, &fixture.username, &fixture.password).await;

    let (parent_env, parent_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "race-parent", "owner_os").await;
    let (target_env, target_cred) =
        pair_daemon(&server, &client, &cookie, &csrf, "race-target", "dev_os").await;

    let (mut ws, ready) = connect_daemon(&server, &fixture, &parent_cred).await;
    let gen1 = ready.connection_generation.unwrap();
    let (target_ws, _) = connect_daemon(&server, &fixture, &target_cred).await;
    let secret_summary = "e2e-race-secret-summary-never-leak";
    let (_submit_count, target_task) = spawn_fake_target_daemon(
        target_ws,
        FakeTargetConfig {
            env_id: target_env.clone(),
            system_account: "dev_os".into(),
            instance_id: "opencode-work".into(),
            canonical_directory: "/work".into(),
            supports_delegation: true,
            accept_submit: true,
            reject_error: None,
            emit_terminal: true,
            terminal_summary: Some(DelegationResultSummary {
                text: secret_summary.into(),
                truncated: false,
                error_code: None,
            }),
        },
    );

    let parent_ses = "ses_210_race_parent_0123456";
    seed_parent_session(
        &fixture.db,
        parent_ses,
        1,
        &parent_env,
        "opencode-work",
        "/work",
    );

    let fp = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: parent_ses,
        target_environment_id: &target_env,
        target_instance_id: "opencode-work",
        target_system_account: "dev_os",
        target_directory: "/work",
        target_canonical_directory: "/work",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "E2E race task",
        references: &[],
    })
    .unwrap();

    let create_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_rc_create_0123456",
        "environment_id": parent_env,
        "connection_generation": gen1,
        "parent_session_id": parent_ses,
        "expected_system_account": "owner_os",
        "action": "delegate_task",
        "request_key": "rk-race-e2e-1",
        "target": target_body(&target_env, "dev_os", "/work"),
        "task_text": "E2E race task",
        "wait_timeout_secs": 5,
    });
    ws.send(WsMessage::Text(create_call.to_string().into()))
        .await
        .unwrap();
    let (_, created) = recv_next_delegation_result(&mut ws).await;
    assert!(created.ok);
    let dlg_id = created.delegation_id.unwrap();

    let assert_no_leak = |raw: &str| {
        assert!(!raw.contains(&dlg_id), "leaked delegation_id: {raw}");
        assert!(!raw.contains(secret_summary), "leaked summary: {raw}");
        assert!(!raw.contains(&fp), "leaked fingerprint: {raw}");
    };

    // 1. Healthy pipelined burst of 4 concurrent resolve_delegation calls (within both
    //    concurrency=4 and bounded queue=8 caps) succeeds cleanly over real WSS.
    for i in 0..4 {
        let msg = json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": format!("call_210_pipe_{i:012}"),
            "environment_id": parent_env,
            "connection_generation": gen1,
            "parent_session_id": parent_ses,
            "expected_system_account": "owner_os",
            "action": "resolve_delegation",
            "request_key": "rk-race-e2e-1",
            "fingerprint": fp,
        });
        ws.send(WsMessage::Text(msg.to_string().into()))
            .await
            .unwrap();
    }
    let mut seen_pipe_ids = std::collections::HashSet::new();
    for _ in 0..4 {
        let (_, res) = recv_next_delegation_result(&mut ws).await;
        assert!(res.ok, "pipelined burst call within limits must succeed");
        assert_eq!(res.delegation_id.as_deref(), Some(dlg_id.as_str()));
        assert_eq!(res.error, None);
        seen_pipe_ids.insert(res.call_id);
    }
    assert_eq!(seen_pipe_ids.len(), 4);

    // 2. Capability revoke fail-closed with zero leak of delegation_id/summary/fingerprint.
    set_owner_capabilities(&fixture.db, 1, &["read_targets", "write_sessions"]);
    let cap_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_rc_cap_0123456789",
        "environment_id": parent_env,
        "connection_generation": gen1,
        "parent_session_id": parent_ses,
        "expected_system_account": "owner_os",
        "action": "resolve_delegation",
        "request_key": "rk-race-e2e-1",
        "fingerprint": fp,
    });
    ws.send(WsMessage::Text(cap_call.to_string().into()))
        .await
        .unwrap();
    let (raw_cap, res_cap) = recv_next_delegation_result(&mut ws).await;
    assert!(!res_cap.ok);
    assert_eq!(res_cap.error.as_deref(), Some("forbidden"));
    assert_no_leak(&raw_cap);

    // Restore capability.
    set_owner_capabilities(
        &fixture.db,
        1,
        &["delegation", "read_targets", "write_sessions", "files"],
    );

    // 3. Parent session deleted (real SQLite FK cascade) -> fail-closed `not_found`
    //    with zero leak of delegation_id/summary/fingerprint.
    let del_ses = "ses_210_race_del_0123456789";
    seed_parent_session(
        &fixture.db,
        del_ses,
        1,
        &parent_env,
        "opencode-work",
        "/work",
    );
    let fp_del = compute_delegation_fingerprint(DelegationFingerprintParams {
        parent_session_id: del_ses,
        target_environment_id: &target_env,
        target_instance_id: "opencode-work",
        target_system_account: "dev_os",
        target_directory: "/work",
        target_canonical_directory: "/work",
        target_provider_id: "anthropic",
        target_model_id: "claude-sonnet",
        target_variant: "",
        task_text: "E2E delete race task",
        references: &[],
    })
    .unwrap();
    let create_del_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_rc_crdel_01234567",
        "environment_id": parent_env,
        "connection_generation": gen1,
        "parent_session_id": del_ses,
        "expected_system_account": "owner_os",
        "action": "delegate_task",
        "request_key": "rk-race-e2e-del",
        "target": target_body(&target_env, "dev_os", "/work"),
        "task_text": "E2E delete race task",
        "wait_timeout_secs": 5,
    });
    ws.send(WsMessage::Text(create_del_call.to_string().into()))
        .await
        .unwrap();
    let (_, created_del) = recv_next_delegation_result(&mut ws).await;
    assert!(created_del.ok);
    let dlg_del_id = created_del.delegation_id.unwrap();
    {
        let conn = Connection::open(&fixture.db).unwrap();
        conn.execute("DELETE FROM chat_sessions WHERE id = ?1", params![del_ses])
            .unwrap();
        let remaining_sessions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_sessions WHERE id = ?1",
                params![del_ses],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_sessions, 0);
    }
    let del_call = json!({
        "type": DELEGATION_CALL_TYPE,
        "call_id": "call_210_rc_del_0123456789",
        "environment_id": parent_env,
        "connection_generation": gen1,
        "parent_session_id": del_ses,
        "expected_system_account": "owner_os",
        "action": "resolve_delegation",
        "request_key": "rk-race-e2e-del",
        "fingerprint": fp_del,
    });
    ws.send(WsMessage::Text(del_call.to_string().into()))
        .await
        .unwrap();
    let (raw_del, res_del) = recv_next_delegation_result(&mut ws).await;
    assert!(!res_del.ok);
    assert_eq!(res_del.error.as_deref(), Some("not_found"));
    assert!(
        !raw_del.contains(&dlg_del_id),
        "leaked dlg_del_id: {raw_del}"
    );
    assert!(
        !raw_del.contains(secret_summary),
        "leaked summary: {raw_del}"
    );
    assert!(!raw_del.contains(&fp_del), "leaked fp_del: {raw_del}");

    // 4. Environment revoke concurrent with resolve_delegation calls on still-active `parent_ses`
    //    -> WSS MUST close with real Close(4403), and any error frame received before close MUST
    //    NOT leak sensitive data.
    let revoke_client = client.clone();
    let revoke_url = server.url(&format!("/api/environments/{parent_env}/revoke"));
    // Resolve the origin before spawning: moving `server` into the task would drop
    // (and kill) the TestServer as soon as the HTTP response arrives, possibly before
    // the main test has read the real WSS Close(4403) frame.
    let revoke_origin = server.origin();
    let revoke_cookie = cookie.clone();
    let revoke_csrf = csrf.clone();
    let revoke_task = tokio::spawn(async move {
        revoke_client
            .post(revoke_url)
            .header("Cookie", revoke_cookie)
            .header("Origin", revoke_origin)
            .header("X-CSRF-Token", revoke_csrf)
            .send()
            .await
            .unwrap()
    });
    for i in 0..4 {
        let msg = json!({
            "type": DELEGATION_CALL_TYPE,
            "call_id": format!("call_210_rev_{i:013}"),
            "environment_id": parent_env,
            "connection_generation": gen1,
            "parent_session_id": parent_ses,
            "expected_system_account": "owner_os",
            "action": "resolve_delegation",
            "request_key": "rk-race-e2e-1",
            "fingerprint": fp,
        });
        let _ = ws.send(WsMessage::Text(msg.to_string().into())).await;
    }
    let revoke_resp = revoke_task.await.unwrap();
    assert_eq!(revoke_resp.status(), 200);

    let close_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_4403 = false;
    while tokio::time::Instant::now() < close_deadline {
        // Each slice is bounded by the remaining budget: an empty slice only means
        // "no frame yet" and must keep waiting until the deadline rather than fail.
        let remaining = close_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining.min(Duration::from_millis(500)), ws.next()).await {
            Ok(Some(Ok(WsMessage::Close(Some(cf))))) => {
                assert_eq!(u16::from(cf.code), 4403);
                saw_4403 = true;
                break;
            }
            Ok(Some(Ok(WsMessage::Text(txt)))) => {
                if let Ok(res) = serde_json::from_str::<DelegationResult>(txt.as_str())
                    && !res.ok
                {
                    assert_no_leak(txt.as_str());
                }
            }
            Ok(Some(Ok(WsMessage::Ping(_)))) | Ok(Some(Ok(WsMessage::Pong(_)))) => continue,
            // Slice elapsed without any frame: keep waiting until the deadline.
            Err(_) => continue,
            Ok(None) => panic!("WSS ended before Close(4403)"),
            Ok(Some(Err(tokio_tungstenite::tungstenite::Error::Io(e)))) => {
                panic!("WSS I/O error before Close(4403): {:?}", e.kind())
            }
            Ok(Some(Err(tokio_tungstenite::tungstenite::Error::Protocol(
                tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
            )))) => panic!("WSS reset without closing handshake before Close(4403)"),
            Ok(Some(Err(_))) => panic!("WSS read failed before Close(4403)"),
            Ok(Some(Ok(WsMessage::Close(None)))) => panic!("WSS close without status code"),
            Ok(Some(Ok(_))) => panic!("unexpected WSS frame before Close(4403)"),
        }
    }
    assert!(
        saw_4403,
        "timed out: concurrent environment revoke must close WSS with real Close(4403)"
    );

    target_task.abort();
}

const LOOKUP_PARENT: &str = "ses_epoch_parent_0123456789ab";
const LOOKUP_KEY: &str = "epoch-request-key";

async fn assert_lookup_error(request: reqwest::RequestBuilder, status: u16, code: &str) {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error": code})
    );
}

#[tokio::test]
async fn lookup_wrong_caller_hidden() {
    let (fixture, server, client, cookie, csrf, id) = seeded_epoch_fixture().await;
    let lookup = |parent: &str| {
        client
            .post(server.url("/api/delegations/lookup"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
            .header("Idempotency-Key", LOOKUP_KEY)
            .json(&json!({"parent_session_id":parent}))
    };
    let db = &fixture.db;
    let other = "ses_other_parent_0123456789abcd";
    seed_parent_session(db, other, 1, "env_epoch", "opencode-work", "/workspace");
    assert_lookup_error(lookup(other), 404, "not_found").await;
    let child = "ses_epoch_child_0123456789";
    seed_delegation_fixture(
        db,
        "dlg_nested_0123456789abcd",
        1,
        child,
        "creq_nested_0123456789abcd",
        "ses_nested_0123456789abcd",
        LOOKUP_KEY,
        "env_epoch",
        "alice_os",
        "nested task",
        "[]",
        200,
    );
    assert_lookup_error(lookup(child), 404, "not_found").await;
    seed_account_and_env(db, 2, "other", "env_other", "other_os");
    let foreign = "ses_foreign_parent_0123456789abcd";
    seed_parent_session(db, foreign, 2, "env_other", "opencode-work", "/workspace");
    seed_delegation_fixture(
        db,
        "dlg_foreign_0123456789abcd",
        2,
        foreign,
        "creq_foreign_0123456789abcd",
        "ses_foreign_0123456789abcd",
        LOOKUP_KEY,
        "env_other",
        "other_os",
        "other task",
        "[]",
        200,
    );
    assert_lookup_error(lookup(foreign), 404, "not_found").await;
    for assignments in [
        "caller_kind='http_token', caller_id='token:tok_other'",
        "caller_kind='parent_session', caller_id=parent_session_id, parent_environment_id='env_epoch'",
    ] {
        apply_delegation_update(db, &id, assignments);
        assert_lookup_error(lookup(LOOKUP_PARENT), 404, "not_found").await;
    }
}

#[tokio::test]
async fn lookup_rejects_invalid_keys_and_non_object_or_ambiguous_requests() {
    let (_fixture, server, client, cookie, csrf, _id) = seeded_epoch_fixture().await;
    let post = || {
        client
            .post(server.url("/api/delegations/lookup"))
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
            .header("X-CSRF-Token", &csrf)
    };
    let valid = || post().json(&json!({"parent_session_id":LOOKUP_PARENT}));
    for request in [
        valid(),
        valid().header("Idempotency-Key", ""),
        valid().header("Idempotency-Key", "a".repeat(201)),
        valid().header("Idempotency-Key", "a\tb"),
        valid()
            .header("Idempotency-Key", LOOKUP_KEY)
            .header("Idempotency-Key", LOOKUP_KEY),
    ] {
        assert_lookup_error(request, 400, "invalid_idempotency_key").await;
    }
    for body in [
        "{}".to_owned(),
        json!({"parent_session_id":"!"}).to_string(),
        format!(
            r#"{{"parent_session_id":"{LOOKUP_PARENT}","parent_session_id":"{LOOKUP_PARENT}"}}"#
        ),
        json!({"parent_session_id":LOOKUP_PARENT,"task_text":"extra"}).to_string(),
        json!({"parent_session_id":LOOKUP_PARENT,"caller_id":"account:1"}).to_string(),
        json!([LOOKUP_PARENT]).to_string(),
    ] {
        assert_lookup_error(
            post().header("Idempotency-Key", LOOKUP_KEY).body(body),
            400,
            "invalid_request",
        )
        .await;
    }
    for request in [
        valid().query(&[("caller_id", "account:1")]),
        valid().header("X-Controller-Epoch", "1"),
    ] {
        assert_lookup_error(
            request.header("Idempotency-Key", LOOKUP_KEY),
            400,
            "invalid_request",
        )
        .await;
    }
}

#[tokio::test]
async fn lookup_requires_current_browser_and_delegation_permission() {
    let (fixture, server, client, cookie, csrf, _) = seeded_epoch_fixture().await;
    let post = || {
        client
            .post(server.url("/api/delegations/lookup"))
            .header("Idempotency-Key", LOOKUP_KEY)
            .json(&json!({"parent_session_id":LOOKUP_PARENT}))
    };
    let same_origin = || {
        post()
            .header("Cookie", &cookie)
            .header("Origin", server.origin())
    };
    let browser = || same_origin().header("X-CSRF-Token", &csrf);
    let (_, secret) = create_token(
        &server,
        &client,
        &cookie,
        &csrf,
        "lookup",
        json!(["delegation", "read_targets", "write_sessions"]),
    )
    .await;
    assert_lookup_error(post().bearer_auth(secret), 403, "forbidden").await;
    assert_lookup_error(post(), 401, "unauthenticated").await;
    assert_lookup_error(
        same_origin().header("X-CSRF-Token", "wrong"),
        403,
        "invalid_csrf",
    )
    .await;
    assert_lookup_error(
        post()
            .header("Cookie", &cookie)
            .header("X-CSRF-Token", &csrf),
        403,
        "cross_origin",
    )
    .await;
    assert_eq!(browser().send().await.unwrap().status(), 200);
    set_owner_capabilities(&fixture.db, 1, &["read_targets"]);
    assert_lookup_error(browser(), 403, "forbidden").await;
    set_owner_capabilities(&fixture.db, 1, &full_owner_capabilities());
    let db = Connection::open(&fixture.db).unwrap();
    db.execute("ALTER TABLE delegations RENAME TO unavailable", [])
        .unwrap();
    assert_lookup_error(browser(), 500, "internal_error").await;
    db.execute("DELETE FROM login_sessions", []).unwrap();
    assert_lookup_error(browser(), 401, "unauthenticated").await;
}

#[test]
fn session_organization_checks_owner_and_root_before_reading_or_creating_a_revision() {
    use clowder_server::db::{OrganizationChange::Pinned, OrganizationWrite, SessionOrganization};

    let fixture = DatabaseFixture::new();
    let db = &fixture.db;
    let root = "root_session_1234";
    let child = "child_session_1234";
    seed_parent_session(db, root, 1, "env", "work", "/workspace");
    seed_delegation_fixture(
        db,
        "delegation_123456",
        1,
        root,
        "request_id_123456",
        child,
        "request",
        "env",
        "user",
        "task",
        "[]",
        100,
    );
    let store = Store::open_initialized(db).unwrap();
    let before = std::fs::read(db).unwrap();
    assert_eq!(
        store.session_organization(1, root).unwrap(),
        Some(SessionOrganization {
            title: None,
            pinned: false,
            archived: false,
            revision: 0,
        })
    );
    for (owner, id) in [(2, root), (1, child), (1, "missing")] {
        assert_eq!(store.session_organization(owner, id).unwrap(), None);
        assert_eq!(
            store
                .update_session_organization(owner, id, 0, Pinned(true))
                .unwrap(),
            OrganizationWrite::NotFound
        );
    }
    assert_eq!(
        store
            .update_session_organization(1, root, 1, Pinned(true))
            .unwrap(),
        OrganizationWrite::Conflict
    );
    assert_eq!(std::fs::read(db).unwrap(), before);
    assert_eq!(
        store
            .update_session_organization(1, root, 0, Pinned(true))
            .unwrap(),
        OrganizationWrite::Updated(1)
    );
    assert!(store.session_organization(1, root).unwrap().unwrap().pinned);
    assert_eq!(store.session_organization(2, root).unwrap(), None);
}

#[test]
fn session_organization_competing_connections_share_one_revision_without_losing_fields() {
    use clowder_server::db::{OrganizationChange::*, OrganizationWrite::*, SessionOrganization};
    let fixture = DatabaseFixture::new();
    let root = "root_session_1234";
    seed_parent_session(&fixture.db, root, 1, "env", "work", "/workspace");
    let barrier = std::sync::Barrier::new(2);
    let titles = ["first", "second"];
    let results = std::thread::scope(|scope| {
        titles
            .map(|title| (title, Store::open_initialized(&fixture.db).unwrap()))
            .map(|(title, store)| {
                let start = &barrier;
                scope.spawn(move || {
                    start.wait();
                    store
                        .update_session_organization(1, root, 0, Title(Some(title)))
                        .unwrap()
                })
            })
            .map(|handle| handle.join().unwrap())
    });
    let winner = match results {
        [Updated(1), Conflict] => titles[0],
        [Conflict, Updated(1)] => titles[1],
        other => panic!("unexpected outcomes {other:?}"),
    };
    let store = Store::open_initialized(&fixture.db).unwrap();
    let write = |rev, change| {
        store
            .update_session_organization(1, root, rev, change)
            .unwrap()
    };
    assert_eq!(write(1, Pinned(true)), Updated(2));
    assert_eq!(write(1, Title(None)), Conflict);
    assert_eq!(write(2, Archived(true)), NotEnded);
    Connection::open(&fixture.db).unwrap().execute_batch(
        "INSERT INTO chat_requests
         SELECT 'completed',id,account_id,environment_id,instance_id,directory,canonical_directory,
                provider_id,model_id,variant,'task','[]','accepted',NULL,'attempt',100,100 FROM chat_sessions;
         INSERT INTO chat_events(session_id,request_id,seq,kind,payload,created_at)
         SELECT id,'completed',1,'terminal','{\"kind\":\"terminal\",\"status\":\"succeeded\"}',101 FROM chat_sessions",
    ).unwrap();
    assert_eq!(write(2, Archived(true)), Updated(3));
    let read = || store.session_organization(1, root).unwrap().unwrap();
    assert_eq!(
        read(),
        SessionOrganization {
            title: Some(winner.to_owned()),
            pinned: true,
            archived: true,
            revision: 3,
        }
    );
    assert_eq!(write(3, Title(None)), Updated(4));
    assert_eq!(
        read(),
        SessionOrganization {
            title: None,
            pinned: true,
            archived: true,
            revision: 4,
        }
    );
}
