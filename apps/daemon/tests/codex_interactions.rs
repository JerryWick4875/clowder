//! Tests for Codex 0.179.0 approval/question interactions (#105).
//!
//! Determinstic tests use the in-memory fake transport at the protocol
//! boundary (never mocking the production parser, client or state machine).
//! Real Codex 0.179.0 approval verification lives in the independent
//! run-and-prove step and in the ignored adapter tests.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clowder_daemon::adapter::{
    AdapterCapabilities, AdapterFactory, AdapterFuture, AdapterLaunchRequest, AdapterRegistry,
    AdapterTurn, AgentAdapter, ProcessLifecyclePolicy, SessionAdoptRequest, SessionCreateRequest,
    TurnRequest,
};
use clowder_daemon::chat::ChatService;
use clowder_daemon::codex::fake_transport::{FakeHandle, FakeTransport};
use clowder_daemon::codex::{CodexAdapter, CodexInstanceConfig, codex_capabilities};
use clowder_daemon::opencode::{
    AdapterError, AdapterEvent, ModelSelection, PermissionDecision, PermissionRequest,
    SafeErrorCategory, TurnStatus,
};
use clowder_daemon::targets::{InstanceDef, current_system_account};
use clowder_protocol::{
    CHAT_SUBMIT_TYPE, ChatInteractionAck, ChatInteractionReply, ChatSubmit, InteractionDecision,
    InteractionKind, InteractionOutcome,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
const THREAD_ID: &str = "thread_native_secret_105";
const TURN_ID_PREFIX: &str = "turn_native_secret_105";
const ITEM_ID_PREFIX: &str = "item_native_secret_105";
const APPROVAL_COMMAND: &str = "touch marker-should-not-exist-105";
const MARKER_NAME: &str = "marker-should-not-exist-105";

fn unique_suffix() -> String {
    let seq = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
    format!("{}-{seq}", std::process::id())
}

fn make_auth_file(work: &TempDir) -> PathBuf {
    let dir = work.path().join(format!("auth-{}", unique_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("auth.json");
    std::fs::write(&path, b"{\"dummy\":\"not-a-real-credential\"}\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::canonicalize(path).unwrap()
}

fn make_project(work: &TempDir) -> PathBuf {
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::canonicalize(project).unwrap()
}

fn expected_capabilities() -> AdapterCapabilities {
    let mut capabilities = codex_capabilities();
    // Confirmed adapter capabilities publish delegation through the #104 gate.
    capabilities.supports_delegation = true;
    capabilities
}

fn assert_capability_matrix(caps: &AdapterCapabilities) {
    assert_eq!(caps.interactions, vec!["permission".to_owned()]);
    assert!(!caps.interactions.iter().any(|kind| kind == "question"));
    assert!(!caps.supports_permission_reject_message);
    assert!(!caps.supports_steer);
    assert!(!caps.supports_config_options);
    assert!(caps.supports_interrupt);
    assert!(caps.supports_history_replay);
    assert!(!caps.supports_tool_injection);
    assert!(caps.config_options.is_empty());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnMode {
    Interactive,
    InvalidBinding,
    Question,
    OtherApproval,
    InFlightWrongBinding,
    InFlightCorrectBinding,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingKind {
    CommandApproval,
    Question,
    OtherApproval,
}

#[derive(Clone, Debug)]
struct PendingRequest {
    kind: PendingKind,
    request_id: u64,
    thread_id: String,
    turn_id: String,
    item_id: String,
}

struct FakeState {
    codex_home: String,
    thread_id: String,
    thread_cwd: String,
    thread_model: String,
    mode: TurnMode,
    turn_seq: u64,
    turn_counter: u64,
    server_request_counter: u64,
    pending: Option<PendingRequest>,
    server_responses: Vec<Value>,
    turn_start_requests: Vec<Value>,
}

fn fake_pair(
    config: &CodexInstanceConfig,
    mode: TurnMode,
) -> (Arc<FakeTransport>, FakeHandle, Arc<Mutex<FakeState>>) {
    let codex_home = config
        .session_root
        .join("codex-home")
        .to_string_lossy()
        .into_owned();
    let state = Arc::new(Mutex::new(FakeState {
        codex_home,
        thread_id: THREAD_ID.to_owned(),
        thread_cwd: String::new(),
        thread_model: String::new(),
        mode,
        turn_seq: 0,
        turn_counter: 0,
        server_request_counter: 100,
        pending: None,
        server_responses: Vec::new(),
        turn_start_requests: Vec::new(),
    }));
    let responder_state = Arc::clone(&state);
    let (transport, handle) = FakeTransport::with_responder(move |frame, handle| {
        respond(frame, handle, &responder_state);
    });
    (transport, handle, state)
}

fn next_request_id(state: &mut FakeState) -> u64 {
    state.server_request_counter += 1;
    state.server_request_counter
}

fn respond(frame: &Value, handle: &FakeHandle, state: &Arc<Mutex<FakeState>>) {
    let Some(method) = frame.get("method").and_then(Value::as_str) else {
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        let mut pushes = Vec::new();
        {
            let mut st = state.lock().unwrap();
            let matches = st
                .pending
                .as_ref()
                .is_some_and(|pending| pending.request_id == id.as_u64().unwrap_or(u64::MAX));
            if matches {
                let pending = st.pending.take().expect("matched pending request");
                st.server_responses.push(frame.clone());
                let decision = frame.pointer("/result/decision").and_then(Value::as_str);
                let error_code = frame.pointer("/error/code").and_then(Value::as_i64);
                match pending.kind {
                    PendingKind::CommandApproval => {
                        let status = match decision {
                            Some("decline") => "declined",
                            Some("accept") => "completed",
                            _ if error_code == Some(-32601) => "failed",
                            _ => "failed",
                        };
                        pushes.push(json!({
                            "jsonrpc": "2.0",
                            "method": "serverRequest/resolved",
                            "params": {
                                "threadId": pending.thread_id,
                                "requestId": pending.request_id
                            }
                        }));
                        pushes.push(json!({
                            "jsonrpc": "2.0",
                            "method": "item/completed",
                            "params": {
                                "threadId": pending.thread_id,
                                "turnId": pending.turn_id,
                                "item": {
                                    "id": pending.item_id,
                                    "type": "commandExecution",
                                    "status": status
                                }
                            }
                        }));
                        pushes.push(json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": {
                                "threadId": pending.thread_id,
                                "turn": {"id": pending.turn_id, "status": "completed"}
                            }
                        }));
                    }
                    PendingKind::Question => {
                        pushes.push(json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": {
                                "threadId": pending.thread_id,
                                "turn": {"id": pending.turn_id, "status": "failed"}
                            }
                        }));
                    }
                    PendingKind::OtherApproval => {
                        pushes.push(json!({
                            "jsonrpc": "2.0",
                            "method": "item/completed",
                            "params": {
                                "threadId": pending.thread_id,
                                "turnId": pending.turn_id,
                                "item": {
                                    "id": pending.item_id,
                                    "type": "commandExecution",
                                    "status": "failed"
                                }
                            }
                        }));
                        pushes.push(json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": {
                                "threadId": pending.thread_id,
                                "turn": {"id": pending.turn_id, "status": "completed"}
                            }
                        }));
                    }
                }
            }
        }
        for frame in pushes {
            handle.push_inbound(frame);
        }
        return;
    };

    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    let params = frame.get("params").cloned().unwrap_or(Value::Null);
    let mut pushes = Vec::new();
    match method {
        "initialize" => {
            let codex_home = state.lock().unwrap().codex_home.clone();
            pushes.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "codexHome": codex_home,
                    "platformFamily": "unix",
                    "platformOs": "linux",
                    "userAgent": "clowder/0.179.0"
                }
            }));
        }
        "initialized" => {}
        "model/list" => {
            pushes.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "data": [{
                        "id": "gpt-6.3-astra",
                        "displayName": "Astra",
                        "isDefault": true,
                        "hidden": false,
                        "defaultReasoningEffort": "low",
                        "supportedReasoningEfforts": [
                            {"reasoningEffort": "low"},
                            {"reasoningEffort": "medium"}
                        ]
                    }],
                    "nextCursor": null
                }
            }));
        }
        "thread/start" => {
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let model = params
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let thread_id = {
                let mut st = state.lock().unwrap();
                st.thread_cwd = cwd.clone();
                st.thread_model = model.clone();
                st.thread_id.clone()
            };
            pushes.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "thread": {"id": thread_id, "historyMode": "paginated", "ephemeral": false},
                    "model": model,
                    "cwd": cwd,
                    "approvalPolicy": params.get("approvalPolicy"),
                    "sandbox": {"type": "readOnly", "networkAccess": false}
                }
            }));
        }
        "thread/resume" => {
            let requested = params
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let (thread_id, cwd, model) = {
                let st = state.lock().unwrap();
                (
                    st.thread_id.clone(),
                    st.thread_cwd.clone(),
                    st.thread_model.clone(),
                )
            };
            if requested == thread_id {
                pushes.push(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "thread": {
                            "id": thread_id,
                            "cwd": cwd,
                            "model": model,
                            "historyMode": "paginated",
                            "status": "idle"
                        },
                        "cwd": cwd,
                        "model": model,
                        "itemsRevision": null
                    }
                }));
            } else {
                pushes.push(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32600, "message": "no rollout found for thread id"}
                }));
            }
        }
        "turn/start" => {
            let mut pushes_turn = Vec::new();
            let mut st = state.lock().unwrap();
            st.turn_start_requests.push(frame.clone());
            st.turn_seq += 1;
            st.turn_counter += 1;
            let seq = st.turn_seq;
            let turn_id = format!("{TURN_ID_PREFIX}_{seq}");
            let thread_id = st.thread_id.clone();
            let mode = st.mode;
            let item_id = format!("{ITEM_ID_PREFIX}_{seq}");
            let inflight = matches!(
                mode,
                TurnMode::InFlightWrongBinding | TurnMode::InFlightCorrectBinding
            );
            if !inflight {
                pushes_turn.push(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"turn": {"id": turn_id}}
                }));
                pushes_turn.push(json!({
                    "jsonrpc": "2.0",
                    "method": "turn/started",
                    "params": {"threadId": thread_id, "turn": {"id": turn_id}}
                }));
            }
            match mode {
                TurnMode::Interactive => {
                    pushes_turn.push(json!({
                        "jsonrpc": "2.0",
                        "method": "item/started",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {"id": item_id, "type": "commandExecution"}
                        }
                    }));
                    let request_id = next_request_id(&mut st);
                    st.pending = Some(PendingRequest {
                        kind: PendingKind::CommandApproval,
                        request_id,
                        thread_id: thread_id.clone(),
                        turn_id: turn_id.clone(),
                        item_id: item_id.clone(),
                    });
                    pushes_turn.push(json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "method": "item/commandExecution/requestApproval",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "itemId": item_id,
                            "cwd": st.thread_cwd.clone(),
                            "command": APPROVAL_COMMAND,
                            "availableDecisions": ["accept", "cancel"]
                        }
                    }));
                }
                TurnMode::InvalidBinding => {
                    pushes_turn.push(json!({
                        "jsonrpc": "2.0",
                        "method": "item/started",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {"id": item_id, "type": "commandExecution"}
                        }
                    }));
                    let request_id = next_request_id(&mut st);
                    st.pending = Some(PendingRequest {
                        kind: PendingKind::CommandApproval,
                        request_id,
                        thread_id: thread_id.clone(),
                        turn_id: turn_id.clone(),
                        item_id: item_id.clone(),
                    });
                    // Mismatched turn binding must fail closed with
                    // `-32601` and never surface a pending permission.
                    pushes_turn.push(json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "method": "item/commandExecution/requestApproval",
                        "params": {
                            "threadId": thread_id,
                            "turnId": "turn_native_secret_invalid_105",
                            "itemId": item_id,
                            "command": APPROVAL_COMMAND
                        }
                    }));
                }
                TurnMode::Question => {
                    let request_id = next_request_id(&mut st);
                    st.pending = Some(PendingRequest {
                        kind: PendingKind::Question,
                        request_id,
                        thread_id: thread_id.clone(),
                        turn_id: turn_id.clone(),
                        item_id: item_id.clone(),
                    });
                    pushes_turn.push(json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "method": "item/tool/requestUserInput",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "itemId": item_id,
                            "question": "must stay blocked"
                        }
                    }));
                }
                TurnMode::OtherApproval => {
                    pushes_turn.push(json!({
                        "jsonrpc": "2.0",
                        "method": "item/started",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {"id": item_id, "type": "commandExecution"}
                        }
                    }));
                    let request_id = next_request_id(&mut st);
                    st.pending = Some(PendingRequest {
                        kind: PendingKind::OtherApproval,
                        request_id,
                        thread_id: thread_id.clone(),
                        turn_id: turn_id.clone(),
                        item_id: item_id.clone(),
                    });
                    pushes_turn.push(json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "method": "item/permissions/requestApproval",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "itemId": item_id
                        }
                    }));
                }
                TurnMode::InFlightWrongBinding | TurnMode::InFlightCorrectBinding => {
                    let request_id = next_request_id(&mut st);
                    st.pending = Some(PendingRequest {
                        kind: PendingKind::CommandApproval,
                        request_id,
                        thread_id: thread_id.clone(),
                        turn_id: turn_id.clone(),
                        item_id: item_id.clone(),
                    });
                    let approval_turn = if mode == TurnMode::InFlightWrongBinding {
                        "turn_native_secret_invalid_105".to_owned()
                    } else {
                        turn_id.clone()
                    };
                    pushes_turn.push(json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "method": "item/commandExecution/requestApproval",
                        "params": {
                            "threadId": thread_id,
                            "turnId": approval_turn,
                            "itemId": item_id,
                            "command": APPROVAL_COMMAND
                        }
                    }));
                }
            }
            drop(st);
            pushes.extend(pushes_turn);
        }
        _ => {
            pushes.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32600, "message": "unknown test method"}
            }));
        }
    }
    for frame in pushes {
        handle.push_inbound(frame);
    }
}

struct Harness {
    adapter: Arc<CodexAdapter>,
    handle: FakeHandle,
    state: Arc<Mutex<FakeState>>,
    project: PathBuf,
    session_id: String,
}

async fn setup(work: &TempDir, mode: TurnMode) -> Harness {
    let auth = make_auth_file(work);
    let project = make_project(work);
    let base_root = work.path().join(format!("root-{}", unique_suffix()));
    std::fs::create_dir_all(&base_root).unwrap();
    let base_root = std::fs::canonicalize(base_root).unwrap();
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let session_root = base_root.join(format!("session-{}", unique_suffix()));
    let mut config = CodexInstanceConfig::new(
        "codex-interaction",
        PathBuf::from("/nonexistent/codex-for-fake-transport"),
        base_root,
        session_root,
        vec![allowed],
        Some(auth),
    );
    config.request_timeout = Duration::from_secs(2);
    config.turn_timeout = Duration::from_secs(10);
    let (transport, handle, state) = fake_pair(&config, mode);
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    let probe = adapter.probe_directory(&project).await.unwrap();
    assert_capability_matrix(
        &probe
            .capabilities
            .clone()
            .expect("probe reports confirmed capabilities"),
    );
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    assert_eq!(session.info.id, THREAD_ID);
    let caps = session.capabilities.expect("create reports capabilities");
    assert_capability_matrix(&caps);
    Harness {
        adapter,
        handle,
        state,
        project,
        session_id: session.info.id,
    }
}

async fn open_turn(adapter: &CodexAdapter, session_id: &str, text: &str) -> Box<dyn AdapterTurn> {
    adapter
        .open_turn(
            session_id,
            TurnRequest {
                bot_prompt: None,
                text: text.to_owned(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                effort: Some("low".to_owned()),
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap()
}

async fn next_event(turn: &mut Box<dyn AdapterTurn>) -> Option<AdapterEvent> {
    tokio::time::timeout(Duration::from_secs(5), turn.next_event())
        .await
        .expect("turn event timeout")
        .expect("turn event failed")
}

async fn wait_for_permission(
    turn: &mut Box<dyn AdapterTurn>,
    events: &mut Vec<AdapterEvent>,
) -> PermissionRequest {
    loop {
        match next_event(turn).await {
            Some(event) => {
                let request = match &event {
                    AdapterEvent::PermissionAsked(request) => Some(request.clone()),
                    _ => None,
                };
                events.push(event);
                if let Some(request) = request {
                    return request;
                }
            }
            None => panic!("turn ended before PermissionAsked"),
        }
    }
}

async fn collect_remaining(
    mut turn: Box<dyn AdapterTurn>,
    events: &mut Vec<AdapterEvent>,
) -> (TurnStatus, clowder_daemon::opencode::TurnResult) {
    while let Some(event) = next_event(&mut turn).await {
        events.push(event);
    }
    let status = turn.terminal().cloned().expect("terminal status");
    let result = turn.finish(None);
    (status, result)
}

#[tokio::test]
async fn codex_approval_single_winner_under_concurrency() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let session_id = harness.session_id.clone();
    let mut turn = open_turn(&harness.adapter, &session_id, "approval concurrency").await;
    let mut events = Vec::new();
    let permission = wait_for_permission(&mut turn, &mut events).await;
    assert_eq!(permission.session_id, session_id);
    assert_eq!(permission.action, "command");
    assert_eq!(permission.resources, vec![APPROVAL_COMMAND.to_owned()]);
    assert!(!permission.id.contains(THREAD_ID));
    assert!(!permission.id.contains(TURN_ID_PREFIX));
    assert!(!permission.id.contains(ITEM_ID_PREFIX));
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, &permission.id)
            .await
            .unwrap()
            .id,
        permission.id
    );

    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let adapter = Arc::clone(&harness.adapter);
        let barrier = Arc::clone(&barrier);
        let session = session_id.clone();
        let public_id = permission.id.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            adapter
                .reply_permission(&session, &public_id, PermissionDecision::Reject, None)
                .await
        }));
    }
    barrier.wait().await;
    let mut winners = 0usize;
    let mut not_pending = 0usize;
    for task in tasks {
        match task.await.unwrap() {
            Ok(()) => winners += 1,
            Err(AdapterError::InteractionNotPending) => not_pending += 1,
            Err(other) => panic!("unexpected concurrent reply error: {other:?}"),
        }
    }
    assert_eq!(winners, 1, "exactly one reply must win the CAS");
    assert_eq!(not_pending, 1, "the duplicate must be NotPending");
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1, "exactly one wire response is allowed");
    assert_eq!(
        responses[0]
            .pointer("/result/decision")
            .and_then(Value::as_str),
        Some("decline")
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                &permission.id,
                PermissionDecision::Reject,
                None
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    );

    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::ToolFailed {
            error: clowder_daemon::opencode::SafeError {
                category: SafeErrorCategory::PermissionRejected,
                ..
            },
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert!(!harness.project.join(MARKER_NAME).exists());
    assert_eq!(harness.state.lock().unwrap().server_responses.len(), 1);
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_approval_decline_is_failed_closed() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let session_id = harness.session_id.clone();
    let mut turn = open_turn(&harness.adapter, &session_id, "decline approval").await;
    let mut events = Vec::new();
    let permission = wait_for_permission(&mut turn, &mut events).await;
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, &permission.id)
            .await
            .unwrap(),
        permission
    );
    harness
        .adapter
        .reply_permission(
            &session_id,
            &permission.id,
            PermissionDecision::Reject,
            None,
        )
        .await
        .unwrap();
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]
            .pointer("/result/decision")
            .and_then(Value::as_str),
        Some("decline")
    );
    assert!(!responses[0].to_string().contains("accept"));
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, &permission.id)
            .await,
        Err(AdapterError::InteractionNotPending)
    );

    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::ToolFailed {
            error: clowder_daemon::opencode::SafeError {
                category: SafeErrorCategory::PermissionRejected,
                ..
            },
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert!(!harness.project.join(MARKER_NAME).exists());
    assert_eq!(harness.state.lock().unwrap().server_responses.len(), 1);
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_approval_minus_32601_is_failed_closed() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::InvalidBinding).await;
    let session_id = harness.session_id.clone();
    let turn = open_turn(&harness.adapter, &session_id, "invalid approval binding").await;
    let mut events = Vec::new();
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::PermissionAsked(_))),
        "misbound approval must not surface a pending permission"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::ToolFailed {
            error: clowder_daemon::opencode::SafeError {
                category: SafeErrorCategory::Tool,
                ..
            },
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0].pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert!(responses[0].get("result").is_none());
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, "codex-permission-1")
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert!(!harness.project.join(MARKER_NAME).exists());
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_duplicate_or_late_reply_is_not_pending() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let session_id = harness.session_id.clone();
    let mut turn = open_turn(&harness.adapter, &session_id, "duplicate reply").await;
    let mut events = Vec::new();
    let permission = wait_for_permission(&mut turn, &mut events).await;

    // Wrong session binding is Unauthorized at the ChatService projection and
    // SessionNotOwned here, with zero wire side effect and no claim.
    let wrong_session = harness
        .adapter
        .reply_permission(
            "other_native_session_105",
            &permission.id,
            PermissionDecision::Once,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(wrong_session, AdapterError::SessionNotOwned(_)));
    assert!(harness.state.lock().unwrap().server_responses.is_empty());
    assert!(
        harness
            .adapter
            .get_permission(&session_id, &permission.id)
            .await
            .is_ok(),
        "wrong binding must not consume the pending interaction"
    );

    harness
        .adapter
        .reply_permission(&session_id, &permission.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                &permission.id,
                PermissionDecision::Reject,
                None
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                "codex-permission-unknown",
                PermissionDecision::Reject,
                None
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                &permission.id,
                PermissionDecision::Reject,
                None
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(
        responses.len(),
        1,
        "late/duplicate replies have no wire effect"
    );
    assert_eq!(
        responses[0]
            .pointer("/result/decision")
            .and_then(Value::as_str),
        Some("accept")
    );
    assert!(!harness.project.join(MARKER_NAME).exists());
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_unknown_server_request_is_not_success() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::OtherApproval).await;
    let session_id = harness.session_id.clone();
    let turn = open_turn(&harness.adapter, &session_id, "unknown approval class").await;
    let mut events = Vec::new();
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::FormCreated(_)))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolFailed { .. }))
    );
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0].pointer("/error/code").and_then(Value::as_i64),
        Some(-32601),
        "unknown server request must receive JSON-RPC -32601: {:?}",
        responses[0]
    );
    assert!(responses[0].get("result").is_none());
    assert_eq!(harness.adapter.client().server_requests_seen(), 1);
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, "codex-permission-1")
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert!(!harness.project.join(MARKER_NAME).exists());
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_question_without_wire_evidence_stays_blocked() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Question).await;
    let session_id = harness.session_id.clone();
    assert_capability_matrix(&harness.adapter.capabilities());
    assert_eq!(
        harness
            .adapter
            .get_form(&session_id, "question-1")
            .await
            .unwrap_err(),
        AdapterError::Unsupported("codex question interaction is blocked".into())
    );
    assert_eq!(
        harness
            .adapter
            .reply_form(&session_id, "question-1", serde_json::Map::new())
            .await
            .unwrap_err(),
        AdapterError::Unsupported("codex question interaction is blocked".into())
    );
    assert_eq!(
        harness
            .adapter
            .cancel_form(&session_id, "question-1", None)
            .await
            .unwrap_err(),
        AdapterError::Unsupported("codex question interaction is blocked".into())
    );

    let turn = open_turn(&harness.adapter, &session_id, "question without evidence").await;
    let mut events = Vec::new();
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Failed { .. }));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::FormCreated(_)))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0].pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert!(responses[0].get("result").is_none());
    assert_eq!(harness.adapter.client().server_requests_seen(), 1);
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_reject_message_is_not_advertised_without_evidence() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let session_id = harness.session_id.clone();
    assert!(
        !harness
            .adapter
            .capabilities()
            .supports_permission_reject_message
    );
    assert!(!expected_capabilities().supports_permission_reject_message);

    let mut turn = open_turn(&harness.adapter, &session_id, "reject message").await;
    let mut events = Vec::new();
    let permission = wait_for_permission(&mut turn, &mut events).await;
    let unsupported = harness
        .adapter
        .reply_permission(
            &session_id,
            &permission.id,
            PermissionDecision::Reject,
            Some("private reject message must not be sent"),
        )
        .await
        .unwrap_err();
    assert!(matches!(unsupported, AdapterError::Unsupported(_)));
    assert!(
        harness.state.lock().unwrap().server_responses.is_empty(),
        "unsupported reject message must not touch the wire"
    );
    assert!(
        harness
            .adapter
            .get_permission(&session_id, &permission.id)
            .await
            .is_ok(),
        "unsupported reject message must not claim/consume the pending approval"
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                &permission.id,
                PermissionDecision::Always,
                None
            )
            .await
            .unwrap_err(),
        AdapterError::Unsupported("codex permission always is not supported".into())
    );
    assert!(
        harness.state.lock().unwrap().server_responses.is_empty(),
        "unsupported decision must not claim/send"
    );
    harness
        .adapter
        .reply_permission(&session_id, &permission.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]
            .pointer("/result/decision")
            .and_then(Value::as_str),
        Some("accept")
    );
    assert!(!responses[0].to_string().contains("message"));
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(!harness.project.join(MARKER_NAME).exists());
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_interaction_capability_matrix_public_paths() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let session_id = harness.session_id.clone();
    let adapter_caps = harness.adapter.capabilities();
    assert_capability_matrix(&adapter_caps);
    let same_process = harness
        .adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: session_id,
            directory: harness.project.clone(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap()
        .expect("same-process adopt capabilities");
    assert_capability_matrix(&same_process);
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_all_remaining_server_requests_fail_closed_with_minus_32601() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let methods = [
        "item/fileChange/requestApproval",
        "item/permissions/requestApproval",
        "applyPatchApproval",
        "execCommandApproval",
        "item/tool/requestUserInput",
        "item/tool/call",
        "mcpServer/elicitation/request",
        "attestation/generate",
        "account/chatgptAuthTokens/refresh",
    ];
    let mut expected_ids = Vec::new();
    for (index, method) in methods.iter().enumerate() {
        let id = 500u64 + index as u64;
        expected_ids.push(id);
        harness.handle.push_inbound(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": {
                "threadId": THREAD_ID,
                "turnId": "turn_native_secret_unbound_105",
                "question": "blocked"
            }
        }));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let frames = harness.handle.sent_frames();
        let matched = expected_ids
            .iter()
            .filter(|id| {
                frames.iter().any(|frame| {
                    frame.get("method").is_none()
                        && frame.get("id") == Some(&json!(**id))
                        && frame.pointer("/error/code") == Some(&json!(-32601))
                        && frame.get("result").is_none()
                })
            })
            .count();
        if matched == methods.len() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "all remaining server requests must fail closed with -32601"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        harness.adapter.client().server_requests_seen(),
        methods.len() as u64
    );
    // No pending permission or question was registered for any of them.
    assert_eq!(
        harness
            .adapter
            .get_permission(&harness.session_id, "codex-permission-1")
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_server_request_resolved_clears_pending_without_wire_reply() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let session_id = harness.session_id.clone();
    let mut turn = open_turn(&harness.adapter, &session_id, "resolved mid-turn").await;
    let mut events = Vec::new();
    let permission = wait_for_permission(&mut turn, &mut events).await;
    let (request_id, turn_id, item_id) = {
        let st = harness.state.lock().unwrap();
        let pending = st.pending.as_ref().expect("fake approval pending");
        (
            pending.request_id,
            pending.turn_id.clone(),
            pending.item_id.clone(),
        )
    };

    // A resolved notification for another thread must be ignored.
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "serverRequest/resolved",
        "params": {"threadId": "other_native_thread_105", "requestId": request_id}
    }));
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "item/agentMessage/delta",
        "params": {
            "threadId": THREAD_ID,
            "turnId": turn_id,
            "itemId": "item_native_secret_probe_105",
            "delta": "probe"
        }
    }));
    wait_for_delta(&mut turn, &mut events).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::PermissionReplied { .. }))
    );
    assert!(
        harness
            .adapter
            .get_permission(&session_id, &permission.id)
            .await
            .is_ok(),
        "wrong-thread resolved must not clear the pending approval"
    );

    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "serverRequest/resolved",
        "params": {"threadId": THREAD_ID, "requestId": request_id}
    }));
    let resolved = loop {
        let event = next_event(&mut turn).await.expect("turn event");
        let matched = matches!(&event, AdapterEvent::PermissionReplied { .. });
        events.push(event.clone());
        if matched {
            break event;
        }
    };
    match &resolved {
        AdapterEvent::PermissionReplied {
            session_id: public_session,
            request_id: public_id,
            reply,
        } => {
            assert!(!public_session.contains(THREAD_ID));
            assert_eq!(public_id, &permission.id);
            assert_eq!(reply, "resolved");
        }
        other => panic!("expected PermissionReplied, got {other:?}"),
    }
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, &permission.id)
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(&session_id, &permission.id, PermissionDecision::Once, None)
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                &permission.id,
                PermissionDecision::Reject,
                None
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert!(
        harness.state.lock().unwrap().server_responses.is_empty(),
        "late reply after resolved must have zero wire side effect"
    );

    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": THREAD_ID,
            "turnId": turn_id,
            "item": {
                "id": item_id,
                "type": "commandExecution",
                "status": "failed"
            }
        }
    }));
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {"threadId": THREAD_ID, "turn": {"id": turn_id, "status": "completed"}}
    }));
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::PermissionReplied { .. }))
            .count(),
        1,
        "item/completed must not emit a second resolved event"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::ToolFailed {
            error: clowder_daemon::opencode::SafeError {
                category: SafeErrorCategory::Tool,
                ..
            },
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert!(harness.state.lock().unwrap().server_responses.is_empty());
    assert!(!harness.project.join(MARKER_NAME).exists());
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_item_completed_clears_pending_and_emits_resolved() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let session_id = harness.session_id.clone();
    let mut turn = open_turn(&harness.adapter, &session_id, "item completed fallback").await;
    let mut events = Vec::new();
    let permission = wait_for_permission(&mut turn, &mut events).await;
    let (turn_id, item_id) = {
        let st = harness.state.lock().unwrap();
        let pending = st.pending.as_ref().expect("fake approval pending");
        (pending.turn_id.clone(), pending.item_id.clone())
    };
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": THREAD_ID,
            "turnId": turn_id,
            "item": {
                "id": item_id,
                "type": "commandExecution",
                "status": "failed"
            }
        }
    }));
    let resolved = loop {
        let event = next_event(&mut turn).await.expect("turn event");
        let matched = matches!(&event, AdapterEvent::PermissionReplied { .. });
        events.push(event.clone());
        if matched {
            break event;
        }
    };
    match &resolved {
        AdapterEvent::PermissionReplied {
            request_id, reply, ..
        } => {
            assert_eq!(request_id, &permission.id);
            assert_eq!(reply, "resolved");
        }
        other => panic!("expected PermissionReplied, got {other:?}"),
    }
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, &permission.id)
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(&session_id, &permission.id, PermissionDecision::Once, None)
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert!(harness.state.lock().unwrap().server_responses.is_empty());

    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {"threadId": THREAD_ID, "turn": {"id": turn_id, "status": "completed"}}
    }));
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::PermissionReplied { .. }))
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolFailed { .. }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert!(harness.state.lock().unwrap().server_responses.is_empty());
    assert!(!harness.project.join(MARKER_NAME).exists());
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_chat_service_resolved_clears_pending_and_late_reply_is_not_pending() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let mut chat = setup_chat(&work, Arc::clone(&harness.adapter), &harness.project).await;
    let submit_task =
        tokio::spawn(Arc::clone(&chat.chat).handle_submit(chat.submit.clone(), chat.tx.clone()));
    let (frame, mut frames) = wait_chat_permission(&mut chat.rx).await;
    let permission_id = frame["event"]["permission_id"]
        .as_str()
        .expect("public permission id")
        .to_owned();
    let (request_id, turn_id, _item_id) = {
        let st = harness.state.lock().unwrap();
        let pending = st.pending.as_ref().expect("fake approval pending");
        (
            pending.request_id,
            pending.turn_id.clone(),
            pending.item_id.clone(),
        )
    };
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "serverRequest/resolved",
        "params": {"threadId": THREAD_ID, "requestId": request_id}
    }));
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "item/agentMessage/delta",
        "params": {
            "threadId": THREAD_ID,
            "turnId": turn_id,
            "itemId": "item_native_secret_probe_105",
            "delta": "after-resolved"
        }
    }));
    frames = collect_chat_until(&mut chat.rx, frames, |frames| {
        frames.iter().any(|frame| {
            frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("delta")
        })
    })
    .await;
    let reply = interaction_reply(&chat, &permission_id, InteractionDecision::Once, None);
    chat.chat.handle_interaction(reply, chat.tx.clone()).await;
    frames = collect_chat_until(&mut chat.rx, frames, |frames| {
        frames
            .iter()
            .any(|frame| frame["type"] == json!("chat_interaction_ack"))
    })
    .await;
    let ack = parse_ack(&frames);
    assert_eq!(ack.outcome, InteractionOutcome::NotPending);
    assert!(!ack.ok);
    assert_eq!(ack.decision, InteractionDecision::Once);
    assert!(
        harness.state.lock().unwrap().server_responses.is_empty(),
        "late ChatService reply after resolved must not write wire"
    );

    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": THREAD_ID,
            "turnId": turn_id,
            "item": {
                "id": "item_native_secret_105_1",
                "type": "commandExecution",
                "status": "failed"
            }
        }
    }));
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {"threadId": THREAD_ID, "turn": {"id": turn_id, "status": "completed"}}
    }));
    frames = collect_chat_until(&mut chat.rx, frames, |frames| {
        frames.iter().any(|frame| {
            frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("terminal")
        })
    })
    .await;
    assert_no_native_leak(&frames);
    submit_task.await.unwrap();
    assert!(!harness.project.join(MARKER_NAME).exists());
    chat.chat.shutdown().await;
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_duplicate_native_request_id_keeps_single_pending() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let session_id = harness.session_id.clone();
    let mut turn = open_turn(&harness.adapter, &session_id, "duplicate request id").await;
    let mut events = Vec::new();
    let permission = wait_for_permission(&mut turn, &mut events).await;
    let (request_id, turn_id) = {
        let st = harness.state.lock().unwrap();
        let pending = st.pending.as_ref().expect("fake approval pending");
        (pending.request_id, pending.turn_id.clone())
    };
    let sent_before = harness.handle.sent_frames().len();
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "item/commandExecution/requestApproval",
        "params": {
            "threadId": THREAD_ID,
            "turnId": turn_id,
            "itemId": "item_native_secret_duplicate_105",
            "command": "touch duplicate-should-not-exist-105"
        }
    }));
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "item/agentMessage/delta",
        "params": {
            "threadId": THREAD_ID,
            "turnId": turn_id,
            "itemId": "item_native_secret_probe_105",
            "delta": "probe"
        }
    }));
    wait_for_delta(&mut turn, &mut events).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
            .count(),
        1,
        "duplicate native id must not create a second pending permission"
    );
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, "codex-permission-2")
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                "codex-permission-2",
                PermissionDecision::Once,
                None,
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert_eq!(
        harness.handle.sent_frames().len(),
        sent_before,
        "duplicate native id must not emit a wire response"
    );
    let original = harness
        .adapter
        .get_permission(&session_id, &permission.id)
        .await
        .expect("original pending stays intact");
    assert_eq!(original.resources, vec![APPROVAL_COMMAND.to_owned()]);
    harness
        .adapter
        .reply_permission(
            &session_id,
            &permission.id,
            PermissionDecision::Reject,
            None,
        )
        .await
        .unwrap();
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]
            .pointer("/result/decision")
            .and_then(Value::as_str),
        Some("decline")
    );
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(!harness.project.join(MARKER_NAME).exists());
    assert!(
        !harness
            .project
            .join("duplicate-should-not-exist-105")
            .exists()
    );
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_invalid_approval_request_ids_are_dropped_without_response() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let session_id = harness.session_id.clone();
    let mut turn = open_turn(&harness.adapter, &session_id, "invalid request ids").await;
    let mut events = Vec::new();
    let _permission = wait_for_permission(&mut turn, &mut events).await;
    let (turn_id, _item_id) = {
        let st = harness.state.lock().unwrap();
        let pending = st.pending.as_ref().expect("fake approval pending");
        (pending.turn_id.clone(), pending.item_id.clone())
    };
    let sent_before = harness.handle.sent_frames().len();
    let invalid_ids = vec![
        Value::Null,
        json!(true),
        json!(false),
        json!([]),
        json!({}),
        json!(1.5),
        json!(" bad "),
        json!("bad\nid"),
        json!("x".repeat(300)),
    ];
    for (index, invalid_id) in invalid_ids.into_iter().enumerate() {
        harness.handle.push_inbound(json!({
            "jsonrpc": "2.0",
            "id": invalid_id,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": THREAD_ID,
                "turnId": turn_id,
                "itemId": format!("item_invalid_{index}"),
                "command": "touch marker-invalid-should-not-exist-105"
            }
        }));
    }
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "item/agentMessage/delta",
        "params": {
            "threadId": THREAD_ID,
            "turnId": turn_id,
            "itemId": "item_native_secret_probe_105",
            "delta": "probe"
        }
    }));
    wait_for_delta(&mut turn, &mut events).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
            .count(),
        1
    );
    assert_eq!(harness.handle.sent_frames().len(), sent_before);
    assert!(
        harness
            .handle
            .sent_frames()
            .iter()
            .all(|frame| frame.get("method").is_some()),
        "invalid ids must not be answered with a forged response"
    );
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, "codex-permission-2")
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    let original = harness
        .adapter
        .get_permission(&session_id, "codex-permission-1")
        .await
        .expect("original pending stays intact");
    harness
        .adapter
        .reply_permission(&session_id, &original.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]
            .pointer("/result/decision")
            .and_then(Value::as_str),
        Some("accept")
    );
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(!harness.project.join(MARKER_NAME).exists());
    assert!(
        !harness
            .project
            .join("marker-invalid-should-not-exist-105")
            .exists()
    );
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_turn_start_inflight_wrong_binding_is_staged_until_bind() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::InFlightWrongBinding).await;
    let session_id = harness.session_id.clone();
    let adapter = Arc::clone(&harness.adapter);
    let open_session = session_id.clone();
    let open_task =
        tokio::spawn(
            async move { open_turn(&adapter, &open_session, "inflight wrong binding").await },
        );
    let (turn_request_id, turn_id, pending_request_id) = wait_for_inflight_turn(&harness).await;
    sync_reader_with_ignored_response(&harness.adapter, &harness.handle).await;
    assert!(!open_task.is_finished());
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, "codex-permission-1")
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                "codex-permission-1",
                PermissionDecision::Once,
                None,
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                "codex-permission-1",
                PermissionDecision::Reject,
                None,
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert!(
        harness
            .handle
            .sent_frames()
            .iter()
            .all(|frame| frame.get("method").is_some()),
        "staged approval must not accept or reply before bind_turn"
    );
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "id": turn_request_id,
        "result": {"turn": {"id": turn_id}}
    }));
    let turn = open_task.await.unwrap();
    assert!(
        harness
            .handle
            .wait_for_sent(Duration::from_secs(2), |frames| {
                frames.iter().any(|frame| {
                    frame.get("method").is_none()
                        && frame.get("id") == Some(&json!(pending_request_id))
                        && frame.pointer("/error/code") == Some(&json!(-32601))
                        && frame.get("result").is_none()
                })
            }),
        "bind_turn must fail closed the mismatched staged approval with -32601"
    );
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, "codex-permission-1")
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    let mut events = Vec::new();
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::PermissionAsked(_)))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::ToolFailed {
            error: clowder_daemon::opencode::SafeError {
                category: SafeErrorCategory::Tool,
                ..
            },
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0].pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert!(!harness.project.join(MARKER_NAME).exists());
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_turn_start_inflight_correct_binding_promotes_after_bind() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::InFlightCorrectBinding).await;
    let session_id = harness.session_id.clone();
    let adapter = Arc::clone(&harness.adapter);
    let open_session = session_id.clone();
    let open_task = tokio::spawn(async move {
        open_turn(&adapter, &open_session, "inflight correct binding").await
    });
    let (turn_request_id, turn_id, _pending_request_id) = wait_for_inflight_turn(&harness).await;
    sync_reader_with_ignored_response(&harness.adapter, &harness.handle).await;
    assert_eq!(
        harness
            .adapter
            .get_permission(&session_id, "codex-permission-1")
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    assert_eq!(
        harness
            .adapter
            .reply_permission(
                &session_id,
                "codex-permission-1",
                PermissionDecision::Once,
                None,
            )
            .await,
        Err(AdapterError::InteractionNotPending)
    );
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "id": turn_request_id,
        "result": {"turn": {"id": turn_id}}
    }));
    let mut turn = open_task.await.unwrap();
    let mut events = Vec::new();
    let permission = wait_for_permission(&mut turn, &mut events).await;
    assert_eq!(permission.id, "codex-permission-1");
    assert_eq!(permission.resources, vec![APPROVAL_COMMAND.to_owned()]);
    harness
        .adapter
        .reply_permission(
            &session_id,
            &permission.id,
            PermissionDecision::Reject,
            None,
        )
        .await
        .unwrap();
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]
            .pointer("/result/decision")
            .and_then(Value::as_str),
        Some("decline")
    );
    let (status, _result) = collect_remaining(turn, &mut events).await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::ToolFailed {
            error: clowder_daemon::opencode::SafeError {
                category: SafeErrorCategory::PermissionRejected,
                ..
            },
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert!(!harness.project.join(MARKER_NAME).exists());
    harness.adapter.shutdown().await;
}

async fn wait_for_inflight_turn(harness: &Harness) -> (Value, String, u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let data = {
            let st = harness.state.lock().unwrap();
            st.turn_start_requests.first().and_then(|frame| {
                let pending = st.pending.as_ref()?;
                Some((
                    frame.get("id").cloned().unwrap_or(Value::Null),
                    format!("{TURN_ID_PREFIX}_{}", st.turn_seq),
                    pending.request_id,
                ))
            })
        };
        if let Some(data) = data {
            return data;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "turn/start was not requested"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn sync_reader_with_ignored_response(adapter: &CodexAdapter, handle: &FakeHandle) {
    let before = adapter.client().ignored_responses();
    handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "id": 9_000_001u64,
        "result": {}
    }));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while adapter.client().ignored_responses() == before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "reader did not process barrier response"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_for_delta(turn: &mut Box<dyn AdapterTurn>, events: &mut Vec<AdapterEvent>) {
    loop {
        let event = next_event(turn).await.expect("turn event before delta");
        let is_delta = matches!(event, AdapterEvent::TextDelta { .. });
        events.push(event);
        if is_delta {
            return;
        }
    }
}

struct PrebuiltCodexFactory {
    adapter: Arc<dyn AgentAdapter>,
}

impl AdapterFactory for PrebuiltCodexFactory {
    fn tool_id(&self) -> &str {
        "codex"
    }

    fn tool_label(&self) -> &str {
        "Codex"
    }

    fn process_policy(&self) -> ProcessLifecyclePolicy {
        ProcessLifecyclePolicy::PerSession
    }

    fn is_available(&self, _def: &InstanceDef) -> bool {
        true
    }

    fn launch<'a>(
        &'a self,
        _request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
        let adapter = Arc::clone(&self.adapter);
        Box::pin(async move { Ok(adapter) })
    }
}

struct ChatHarness {
    chat: Arc<ChatService>,
    tx: mpsc::UnboundedSender<Message>,
    rx: mpsc::UnboundedReceiver<Message>,
    submit: ChatSubmit,
    account: String,
}

async fn setup_chat(work: &TempDir, adapter: Arc<CodexAdapter>, project: &Path) -> ChatHarness {
    let account = current_system_account().unwrap();
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let def = InstanceDef {
        id: "codex-work".into(),
        tool: "codex".into(),
        binary: PathBuf::from("/nonexistent/codex-prebuilt"),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        root: work.path().join("prebuilt-instance-root"),
        allowed_directories: vec![allowed],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account.clone()),
    };
    let mut registry = AdapterRegistry::new();
    assert!(registry.register(Arc::new(PrebuiltCodexFactory { adapter })));
    let state_dir = work.path().join(format!("state-{}", unique_suffix()));
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let chat = Arc::new(
        ChatService::new("env_codex", account.clone(), vec![def], &state_dir)
            .unwrap()
            .with_adapter_registry(Arc::new(registry))
            .with_turn_timeout(Duration::from_secs(5)),
    );
    chat.set_instance_adapter_capabilities("codex-work", expected_capabilities());
    let (tx, rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_codex_interaction_105".into(),
        session_id: "clw_codex_interaction_105".into(),
        environment_id: "env_codex".into(),
        instance_id: "codex-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account.clone()),
        allow_create_session: true,
        provider_id: "codex".into(),
        model_id: "gpt-6.3-astra".into(),
        variant: "low".into(),
        text: "request approval".into(),
        references: Vec::new(),
    };
    ChatHarness {
        chat,
        tx,
        rx,
        submit,
        account,
    }
}

async fn next_chat_frame(rx: &mut mpsc::UnboundedReceiver<Message>) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("chat frame timeout")
        .expect("chat channel closed");
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        _ => panic!("expected text frame"),
    }
}

async fn wait_chat_permission(rx: &mut mpsc::UnboundedReceiver<Message>) -> (Value, Vec<Value>) {
    let mut frames = Vec::new();
    loop {
        let frame = next_chat_frame(rx).await;
        let is_permission =
            frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("permission");
        frames.push(frame.clone());
        if is_permission {
            return (frame, frames);
        }
    }
}

async fn collect_chat_until(
    rx: &mut mpsc::UnboundedReceiver<Message>,
    mut frames: Vec<Value>,
    mut done: impl FnMut(&[Value]) -> bool,
) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !done(&frames) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "chat interaction frame timeout");
        let message = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("chat frame timeout")
            .expect("chat channel closed");
        let Message::Text(text) = message else {
            continue;
        };
        frames.push(serde_json::from_str(text.as_str()).unwrap());
    }
    frames
}

fn interaction_reply(
    harness: &ChatHarness,
    permission_id: &str,
    decision: InteractionDecision,
    message: Option<String>,
) -> ChatInteractionReply {
    ChatInteractionReply {
        message_type: "chat_interaction_reply".into(),
        interaction_id: format!("permission:{permission_id}"),
        request_id: harness.submit.request_id.clone(),
        session_id: harness.submit.session_id.clone(),
        environment_id: harness.submit.environment_id.clone(),
        expected_system_account: harness.account.clone(),
        kind: InteractionKind::Permission,
        decision,
        answer: None,
        message,
    }
}

fn parse_ack(frames: &[Value]) -> ChatInteractionAck {
    let value = frames
        .iter()
        .rev()
        .find(|frame| frame["type"] == json!("chat_interaction_ack"))
        .expect("chat_interaction_ack frame");
    serde_json::from_value(value.clone()).unwrap()
}

fn assert_no_native_leak(frames: &[Value]) {
    let serialized = frames
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    // FakeTransport has no stderr channel; real stderr redaction is covered by
    // codex_adapter.rs::codex_native_ids_and_stderr_never_cross_public_event.
    for forbidden in [
        THREAD_ID,
        TURN_ID_PREFIX,
        ITEM_ID_PREFIX,
        "item_native_secret",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "public frame leaked forbidden value {forbidden}"
        );
    }
}

#[tokio::test]
async fn codex_chat_service_reject_is_applied_and_redacted() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let mut chat = setup_chat(&work, Arc::clone(&harness.adapter), &harness.project).await;
    let submit_task =
        tokio::spawn(Arc::clone(&chat.chat).handle_submit(chat.submit.clone(), chat.tx.clone()));
    let permission_frame = {
        let (frame, mut frames) = wait_chat_permission(&mut chat.rx).await;
        let ack = frames
            .iter()
            .find(|frame| frame["type"] == json!("chat_ack"))
            .expect("chat_ack");
        assert_eq!(ack["ok"], json!(true));
        let permission_id = frame["event"]["permission_id"]
            .as_str()
            .expect("public permission id")
            .to_owned();
        assert!(permission_id.starts_with("codex-permission-"));
        assert_eq!(frame["event"]["action"], json!("command"));
        assert_eq!(
            frame["event"]["resources"][0]["raw"],
            json!(APPROVAL_COMMAND)
        );
        assert_eq!(frame["event"]["options"], json!(["once", "reject"]));
        assert!(frame["event"].get("message").is_none() || frame["event"]["message"].is_null());
        let reply = interaction_reply(&chat, &permission_id, InteractionDecision::Reject, None);

        chat.chat
            .handle_interaction(reply.clone(), chat.tx.clone())
            .await;
        frames = collect_chat_until(&mut chat.rx, frames, |frames| {
            frames
                .iter()
                .any(|frame| frame["type"] == json!("chat_interaction_ack"))
        })
        .await;
        let ack = parse_ack(&frames);
        assert_eq!(ack.outcome, InteractionOutcome::Applied);
        assert!(ack.ok);
        assert_eq!(ack.decision, InteractionDecision::Reject);
        let responses = harness.state.lock().unwrap().server_responses.clone();
        assert_eq!(responses.len(), 1);
        assert_eq!(
            responses[0]
                .pointer("/result/decision")
                .and_then(Value::as_str),
            Some("decline")
        );

        // Duplicate public reply after the pending was removed -> NotPending.
        chat.chat.handle_interaction(reply, chat.tx.clone()).await;
        frames = collect_chat_until(&mut chat.rx, frames, |frames| {
            frames
                .iter()
                .filter(|frame| frame["type"] == json!("chat_interaction_ack"))
                .count()
                >= 2
        })
        .await;
        let duplicate_ack = parse_ack(&frames);
        assert_eq!(duplicate_ack.outcome, InteractionOutcome::NotPending);
        assert!(!duplicate_ack.ok);
        assert_eq!(harness.state.lock().unwrap().server_responses.len(), 1);
        (frame, frames)
    };
    let mut frames = permission_frame.1;
    frames = collect_chat_until(&mut chat.rx, frames, |frames| {
        frames.iter().any(|frame| {
            frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("terminal")
        })
    })
    .await;
    assert_no_native_leak(&frames);
    let terminal = frames
        .iter()
        .rev()
        .find(|frame| {
            frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("terminal")
        })
        .expect("terminal event");
    assert_eq!(terminal["event"]["status"], json!("succeeded"));
    assert!(
        frames.iter().any(|frame| {
            frame["type"] == json!("chat_event")
                && frame["event"]["kind"] == json!("tool")
                && frame["event"]["state"] == json!("failed")
        }),
        "declined command must surface as failed tool"
    );
    submit_task.await.unwrap();
    assert!(!harness.project.join(MARKER_NAME).exists());
    chat.chat.shutdown().await;
    harness.adapter.shutdown().await;
}

#[tokio::test]
async fn codex_chat_service_reject_message_is_unsupported_and_keeps_pending() {
    let work = TempDir::new().unwrap();
    let harness = setup(&work, TurnMode::Interactive).await;
    let mut chat = setup_chat(&work, Arc::clone(&harness.adapter), &harness.project).await;
    let submit_task =
        tokio::spawn(Arc::clone(&chat.chat).handle_submit(chat.submit.clone(), chat.tx.clone()));
    let (frame, mut frames) = wait_chat_permission(&mut chat.rx).await;
    let permission_id = frame["event"]["permission_id"]
        .as_str()
        .expect("public permission id")
        .to_owned();
    let with_message = interaction_reply(
        &chat,
        &permission_id,
        InteractionDecision::Reject,
        Some("private reject message".to_owned()),
    );
    chat.chat
        .handle_interaction(with_message, chat.tx.clone())
        .await;
    frames = collect_chat_until(&mut chat.rx, frames, |frames| {
        frames
            .iter()
            .any(|frame| frame["type"] == json!("chat_interaction_ack"))
    })
    .await;
    let unsupported = parse_ack(&frames);
    assert_eq!(unsupported.outcome, InteractionOutcome::Unsupported);
    assert!(!unsupported.ok);
    assert!(harness.state.lock().unwrap().server_responses.is_empty());
    assert!(
        !frames
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            .contains("private reject message")
    );

    let without_message = interaction_reply(&chat, &permission_id, InteractionDecision::Once, None);
    chat.chat
        .handle_interaction(without_message, chat.tx.clone())
        .await;
    frames = collect_chat_until(&mut chat.rx, frames, |frames| {
        frames
            .iter()
            .filter(|frame| frame["type"] == json!("chat_interaction_ack"))
            .count()
            >= 2
    })
    .await;
    let applied = parse_ack(&frames);
    assert_eq!(applied.outcome, InteractionOutcome::Applied);
    assert!(applied.ok);
    assert_eq!(applied.decision, InteractionDecision::Once);
    let responses = harness.state.lock().unwrap().server_responses.clone();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]
            .pointer("/result/decision")
            .and_then(Value::as_str),
        Some("accept")
    );
    frames = collect_chat_until(&mut chat.rx, frames, |frames| {
        frames.iter().any(|frame| {
            frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("terminal")
        })
    })
    .await;
    assert_no_native_leak(&frames);
    submit_task.await.unwrap();
    assert!(!harness.project.join(MARKER_NAME).exists());
    chat.chat.shutdown().await;
    harness.adapter.shutdown().await;
}
