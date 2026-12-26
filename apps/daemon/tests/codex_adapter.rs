//! Tests for the Codex 0.179.0 app-server adapter (#96).
//!
//! Deterministic protocol tests use the in-memory fake transport or a local
//! fake executable that imitates the bounded stdio boundary. Real `codex-cli
//! 0.179.0` verification lives in ignored tests at the bottom and requires a
//! local ChatGPT login and read-only host `auth.json`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use clowder_daemon::adapter::{
    AdapterCapabilities, AdapterFactory, AdapterFuture, AdapterLaunchOptions, AdapterLaunchRequest,
    AdapterRegistry, AdapterTurn, AgentAdapter, McpInjection, NativeTurnHandle,
    ProcessLifecyclePolicy, SessionAdoptRequest, SessionCreateRequest, TurnRequest,
};
use clowder_daemon::chat::ChatService;
use clowder_daemon::codex::fake_transport::{FakeHandle, FakeTransport};
use clowder_daemon::codex::recovery::{FileRecoveryExpectationStore, RecoveryExpectationStore};
use clowder_daemon::codex::{
    ApprovalFailClosedPolicy, CODEX_APPROVAL_POLICY_DEFAULT, CODEX_DEFAULT_VARIANT,
    CODEX_SANDBOX_READ_ONLY, CodexAdapter, CodexClient, CodexClientError, CodexInstanceConfig,
    CodexTransport, EXPECTED_CODEX_VERSION, ProgressTestBarrier, ThreadTurnsListParams,
    ThreadTurnsSort, codex_capabilities,
};
use clowder_daemon::opencode::{
    AdapterError, AdapterEvent, ModelSelection, PermissionDecision, SafeErrorCategory, ToolState,
    TurnStatus,
};
use clowder_daemon::targets::{
    ConfigSource, ConfigSourceKind, InstanceDef, current_system_account,
};
use clowder_protocol::{CHAT_SUBMIT_TYPE, ChatSubmit};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_suffix() -> String {
    let seq = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
    format!("{}-{seq}", std::process::id())
}

/// Canonical Codex capability matrix shared by #105/#109/#101. The helper in
/// `types.rs` is the single source of truth; tests verify the full matrix.
fn expected_codex_capabilities() -> AdapterCapabilities {
    let mut capabilities = codex_capabilities();
    // Confirmed adapter capabilities publish delegation through the #104 gate.
    capabilities.supports_delegation = true;
    capabilities
}

fn make_auth_file(work: &TempDir) -> (PathBuf, PathBuf) {
    let dir = work.path().join(format!("auth-{}", unique_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("auth.json");
    std::fs::write(&path, b"{\"dummy\":\"not-a-real-credential\"}\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let canonical = std::fs::canonicalize(path).unwrap();
    (canonical.clone(), canonical)
}

fn base_config(
    work: &TempDir,
    binary: PathBuf,
    auth: PathBuf,
    launch_args: Vec<String>,
) -> CodexInstanceConfig {
    let base_root = work.path().join("root");
    std::fs::create_dir_all(&base_root).unwrap();
    let base_root = std::fs::canonicalize(base_root).unwrap();
    let session_root = base_root.join(format!("session-{}", unique_suffix()));
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let mut config = CodexInstanceConfig::new(
        "codex-test",
        binary,
        base_root,
        session_root,
        vec![allowed],
        Some(auth),
    );
    config.launch_args = launch_args;
    config.request_timeout = Duration::from_secs(2);
    config
}

fn make_project(work: &TempDir) -> PathBuf {
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::canonicalize(project).unwrap()
}

fn script_binary() -> PathBuf {
    PathBuf::from("/nonexistent/codex-for-fake-transport")
}

fn write_fake_codex_script(dir: &Path, version_line: &str) -> PathBuf {
    let path = dir.join(format!("fake-codex-{}.py", unique_suffix()));
    let body = r#"#!/usr/bin/python3
import json
import os
import sys
import time

VERSION_LINE = __VERSION_LINE__

if "--version" in sys.argv:
    print(VERSION_LINE)
    sys.exit(0)

behavior = "text"
for arg in sys.argv:
    if arg.startswith("--fake-behavior="):
        behavior = arg.split("=", 1)[1]

if behavior == "ignore-sigterm-silent-turn":
    import signal
    signal.signal(signal.SIGTERM, signal.SIG_IGN)

codex_home = os.environ.get("CODEX_HOME", "")
if behavior == "hang-initialize":
    try:
        with open(os.path.join(os.path.dirname(codex_home), "pid"), "w") as handle:
            handle.write(str(os.getpid()))
    except Exception:
        pass
sys.stderr.write("CODEX_STDERR_SECRET_MARKER\n")
sys.stderr.flush()

def emit(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

thread_id = "thr_native_secret_abc"
turn_seq = 0
turns = []

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        frame = json.loads(line)
    except Exception:
        continue
    method = frame.get("method")
    rid = frame.get("id")
    params = frame.get("params") or {}
    if method == "initialize":
        if behavior == "hang-initialize":
            continue
        emit({"jsonrpc": "2.0", "id": rid, "result": {"codexHome": codex_home, "userAgent": "clowder/" + VERSION_LINE}})
    elif method == "initialized":
        pass
    elif method == "model/list":
        if behavior == "hang-model-list":
            continue
        if behavior == "crash-model-list":
            sys.exit(3)
        cursor = params.get("cursor")
        if cursor is None:
            emit({"jsonrpc": "2.0", "id": rid, "result": {
                "data": [{
                    "id": "gpt-6.3-astra",
                    "displayName": "Astra",
                    "isDefault": True,
                    "hidden": False,
                    "defaultReasoningEffort": "medium",
                    "supportedReasoningEfforts": [
                        {"reasoningEffort": "low"},
                        {"reasoningEffort": "medium"},
                        {"reasoningEffort": "high"}
                    ]
                }],
                "nextCursor": "model-page-2"
            }})
        elif cursor == "model-page-2":
            emit({"jsonrpc": "2.0", "id": rid, "result": {
                "data": [{
                    "id": "gpt-6.2-sol",
                    "displayName": "Sol",
                    "isDefault": False,
                    "hidden": False,
                    "defaultReasoningEffort": "low",
                    "supportedReasoningEfforts": [{"reasoningEffort": "low"}]
                }],
                "nextCursor": None
            }})
        else:
            emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32600, "message": "unknown cursor"}})
    elif method == "thread/start":
        emit({"jsonrpc": "2.0", "id": rid, "result": {
            "thread": {"id": thread_id, "historyMode": "paginated", "ephemeral": False},
            "model": params.get("model"),
            "cwd": params.get("cwd"),
            "approvalPolicy": params.get("approvalPolicy"),
            "sandbox": {"type": "readOnly", "networkAccess": False}
        }})
    elif method == "turn/start":
        if behavior == "hang-turn-start":
            continue
        turn_seq += 1
        turn_id = "turn_native_secret_" + str(turn_seq)
        turns.append({"id": turn_id, "status": "completed"})
        if behavior == "flood-turn":
            for _ in range(600):
                emit({"jsonrpc": "2.0", "method": "thread/settings/updated", "params": {"threadId": thread_id, "turnId": turn_id}})
            emit({"jsonrpc": "2.0", "id": rid, "result": {"turn": {"id": turn_id}}})
            continue
        emit({"jsonrpc": "2.0", "id": rid, "result": {"turn": {"id": turn_id}}})
        if behavior == "silent-turn":
            continue
        if behavior == "ignore-sigterm-silent-turn":
            while True:
                time.sleep(1)
        if behavior == "crash-during-turn":
            time.sleep(0.05)
            sys.exit(3)
        emit({"jsonrpc": "2.0", "method": "turn/started", "params": {"threadId": thread_id, "turn": {"id": turn_id}}})
        item_id = "item_native_secret_msg_" + str(turn_seq)
        emit({"jsonrpc": "2.0", "method": "item/started", "params": {"threadId": thread_id, "turnId": turn_id, "item": {"id": item_id, "type": "agentMessage"}}})
        emit({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"threadId": thread_id, "turnId": turn_id, "itemId": item_id, "delta": "alpha"}})
        emit({"jsonrpc": "2.0", "method": "item/completed", "params": {"threadId": thread_id, "turnId": turn_id, "item": {"id": item_id, "type": "agentMessage", "text": "alpha"}}})
        emit({"jsonrpc": "2.0", "method": "turn/completed", "params": {"threadId": thread_id, "turn": {"id": turn_id, "status": "completed"}}})
    elif method == "thread/turns/list":
        direction = params.get("sortDirection", "desc")
        limit = int(params.get("limit", 2))
        cursor = params.get("cursor")
        ordered = list(reversed(turns)) if direction == "desc" else list(turns)
        start = 0
        if isinstance(cursor, str) and cursor.startswith("cursor:"):
            try:
                start = int(cursor.split(":", 1)[1])
            except Exception:
                start = 0
        page = ordered[start:start + limit]
        end = start + len(page)
        next_cursor = ("cursor:" + str(end)) if end < len(ordered) else None
        emit({"jsonrpc": "2.0", "id": rid, "result": {
            "data": [{"id": t["id"], "status": t["status"]} for t in page],
            "nextCursor": next_cursor,
            "backwardsCursor": None
        }})
    else:
        emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32600, "message": "unknown method"}})
"#;
    let body = body.replace("__VERSION_LINE__", &format!("{version_line:?}"));
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn pid_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn process_references_path(path: &Path) -> bool {
    let needle = path.to_string_lossy();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|name| name.chars().all(|ch| ch.is_ascii_digit()))
        else {
            continue;
        };
        let cmdline = entry.path().join("cmdline");
        if let Ok(bytes) = std::fs::read(cmdline)
            && String::from_utf8_lossy(&bytes).contains(needle.as_ref())
        {
            let _ = pid;
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FakeTurnMode {
    Text,
    Approval,
    SandboxDenied,
    Manual,
}

struct FakeState {
    codex_home: String,
    thread_id: String,
    thread_cwd: String,
    thread_model: String,
    turn_mode: FakeTurnMode,
    turn_seq: u64,
    turns: Vec<String>,
    model_list_requests: Vec<Value>,
    thread_start_requests: Vec<Value>,
    turn_start_requests: Vec<Value>,
    turns_list_requests: Vec<Value>,
    resume_requests: Vec<Value>,
    server_request_responses: Vec<Value>,
    client_notifications: Vec<Value>,
    pending_approval_turn: Option<(String, u64)>,
    turn_notify: Arc<tokio::sync::Notify>,
}

fn fake_pair(
    config: &CodexInstanceConfig,
    mode: FakeTurnMode,
) -> (Arc<FakeTransport>, FakeHandle, Arc<Mutex<FakeState>>) {
    let codex_home = config
        .session_root
        .join("codex-home")
        .to_string_lossy()
        .into_owned();
    let state = Arc::new(Mutex::new(FakeState {
        codex_home,
        thread_id: "thr_native_secret_001".to_owned(),
        thread_cwd: String::new(),
        thread_model: String::new(),
        turn_mode: mode,
        turn_seq: 0,
        turns: Vec::new(),
        model_list_requests: Vec::new(),
        thread_start_requests: Vec::new(),
        turn_start_requests: Vec::new(),
        turns_list_requests: Vec::new(),
        resume_requests: Vec::new(),
        server_request_responses: Vec::new(),
        client_notifications: Vec::new(),
        pending_approval_turn: None,
        turn_notify: Arc::new(tokio::sync::Notify::new()),
    }));
    let responder_state = Arc::clone(&state);
    let (transport, handle) = FakeTransport::with_responder(move |frame, handle| {
        respond(frame, handle, &responder_state);
    });
    (transport, handle, state)
}

fn respond(frame: &Value, handle: &FakeHandle, state: &Arc<Mutex<FakeState>>) {
    let Some(method) = frame.get("method").and_then(Value::as_str) else {
        let mut st = state.lock().unwrap();
        if let Some((turn_id, seq)) = st.pending_approval_turn.take() {
            st.server_request_responses.push(frame.clone());
            let status =
                if frame.pointer("/result/decision").and_then(Value::as_str) == Some("decline") {
                    "declined"
                } else {
                    "failed"
                };
            let item_id = format!("item_native_secret_tool_{seq}");
            let thread_id = st.thread_id.clone();
            drop(st);
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "method": "item/completed",
                "params": {
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "item": {"id": item_id, "type": "commandExecution", "status": status}
                }
            }));
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "method": "turn/completed",
                "params": {
                    "threadId": thread_id,
                    "turn": {"id": turn_id, "status": "completed"}
                }
            }));
        }
        return;
    };
    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    match method {
        "initialized" => {
            state
                .lock()
                .unwrap()
                .client_notifications
                .push(frame.clone());
        }
        "initialize" => {
            let codex_home = state.lock().unwrap().codex_home.clone();
            handle.push_inbound(json!({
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
        "model/list" => {
            let cursor = frame
                .pointer("/params/cursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            state
                .lock()
                .unwrap()
                .model_list_requests
                .push(frame.clone());
            if cursor.is_none() {
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "data": [{
                            "id": "gpt-6.3-astra",
                            "displayName": "Astra",
                            "isDefault": true,
                            "hidden": false,
                            "defaultReasoningEffort": "medium",
                            "supportedReasoningEfforts": [
                                {"reasoningEffort": "low"},
                                {"reasoningEffort": "medium"},
                                {"reasoningEffort": "high"}
                            ]
                        }],
                        "nextCursor": "model-page-2"
                    }
                }));
            } else if cursor.as_deref() == Some("model-page-2") {
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "data": [{
                            "id": "gpt-6.2-sol",
                            "displayName": "Sol",
                            "isDefault": false,
                            "hidden": false,
                            "defaultReasoningEffort": "low",
                            "supportedReasoningEfforts": [{"reasoningEffort": "low"}]
                        }],
                        "nextCursor": null
                    }
                }));
            } else {
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32600, "message": "unknown cursor"}
                }));
            }
        }
        "thread/start" => {
            let params = frame.get("params").cloned().unwrap_or(Value::Null);
            let thread_id = {
                let mut st = state.lock().unwrap();
                st.thread_start_requests.push(frame.clone());
                st.thread_cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                st.thread_model = params
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                st.thread_id.clone()
            };
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "thread": {"id": thread_id, "historyMode": "paginated", "ephemeral": false},
                    "model": params.get("model"),
                    "cwd": params.get("cwd"),
                    "approvalPolicy": params.get("approvalPolicy"),
                    "sandbox": {"type": "readOnly", "networkAccess": false}
                }
            }));
        }
        "thread/resume" => {
            let params = frame.get("params").cloned().unwrap_or(Value::Null);
            let requested = params
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let (thread_id, cwd, model) = {
                let mut st = state.lock().unwrap();
                st.resume_requests.push(frame.clone());
                (
                    st.thread_id.clone(),
                    st.thread_cwd.clone(),
                    st.thread_model.clone(),
                )
            };
            if requested == thread_id {
                handle.push_inbound(json!({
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
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32600,
                        "message": format!("no rollout found for thread id {requested}")
                    }
                }));
            }
        }
        "turn/start" => {
            let (thread_id, turn_id, seq, mode, outbound, turn_notify) = {
                let mut st = state.lock().unwrap();
                st.turn_start_requests.push(frame.clone());
                st.turn_seq += 1;
                let seq = st.turn_seq;
                let turn_id = format!("turn_native_secret_{seq}");
                st.turns.push(turn_id.clone());
                let mode = st.turn_mode;
                let thread_id = st.thread_id.clone();
                let turn_notify = Arc::clone(&st.turn_notify);
                let outbound = vec![json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"turn": {"id": turn_id}}
                })];
                (thread_id, turn_id, seq, mode, outbound, turn_notify)
            };
            turn_notify.notify_waiters();
            for line in outbound {
                handle.push_inbound(line);
            }
            if mode == FakeTurnMode::Manual {
                return;
            }
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "method": "turn/started",
                "params": {"threadId": thread_id, "turn": {"id": turn_id}}
            }));
            match mode {
                FakeTurnMode::Text => {
                    let item_id = format!("item_native_secret_msg_{seq}");
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "method": "item/started",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {"id": item_id, "type": "agentMessage"}
                        }
                    }));
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "method": "item/agentMessage/delta",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "itemId": item_id,
                            "delta": "alpha"
                        }
                    }));
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "method": "turn/moderationMetadata",
                        "params": {"threadId": thread_id, "turnId": turn_id}
                    }));
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "method": "item/completed",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {"id": item_id, "type": "agentMessage", "text": "alpha"}
                        }
                    }));
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": {
                            "threadId": thread_id,
                            "turn": {"id": turn_id, "status": "completed"}
                        }
                    }));
                }
                FakeTurnMode::Approval => {
                    let item_id = format!("item_native_secret_tool_{seq}");
                    state.lock().unwrap().pending_approval_turn = Some((turn_id.clone(), seq));
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "method": "item/started",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {"id": item_id, "type": "commandExecution"}
                        }
                    }));
                    // #105: only commandExecution/requestApproval is
                    // interactive. The remaining approval classes must stay
                    // fail-closed (`-32601`) regardless of legacy policy.
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": 0,
                        "method": "item/fileChange/requestApproval",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "itemId": item_id,
                            "command": "touch marker-should-not-exist"
                        }
                    }));
                }
                FakeTurnMode::Manual => unreachable!("manual mode returned before scripting"),
                FakeTurnMode::SandboxDenied => {
                    let item_id = format!("item_native_secret_tool_{seq}");
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "method": "item/started",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {"id": item_id, "type": "commandExecution"}
                        }
                    }));
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "method": "item/completed",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {
                                "id": item_id,
                                "type": "commandExecution",
                                "status": "failed",
                                "exitCode": 1,
                                "aggregatedOutput": "Command denied by sandbox"
                            }
                        }
                    }));
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": {
                            "threadId": thread_id,
                            "turn": {"id": turn_id, "status": "completed"}
                        }
                    }));
                }
            }
        }
        "thread/turns/list" => {
            let params = frame.get("params").cloned().unwrap_or(Value::Null);
            let (turns_snapshot, thread_id) = {
                let mut st = state.lock().unwrap();
                st.turns_list_requests.push(frame.clone());
                (st.turns.clone(), st.thread_id.clone())
            };
            let desc = params.get("sortDirection").and_then(Value::as_str) == Some("desc");
            let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(2) as usize;
            let start = params
                .get("cursor")
                .and_then(Value::as_str)
                .and_then(|cursor| cursor.strip_prefix("cursor:"))
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let ordered: Vec<String> = if desc {
                turns_snapshot.into_iter().rev().collect()
            } else {
                turns_snapshot
            };
            let page: Vec<Value> = ordered
                .iter()
                .skip(start)
                .take(limit)
                .map(|id| {
                    json!({
                        "id": id,
                        "status": "completed",
                        "itemsView": "full",
                        "items": [
                            {"id": format!("{id}-user"), "type": "userMessage"},
                            {"id": format!("{id}-agent"), "type": "agentMessage", "text": "alpha"}
                        ]
                    })
                })
                .collect();
            let end = start + page.len();
            let next_cursor = if end < ordered.len() {
                json!(format!("cursor:{end}"))
            } else {
                Value::Null
            };
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "threadId": thread_id,
                    "data": page,
                    "nextCursor": next_cursor,
                    "backwardsCursor": null,
                    "itemsRevision": "0123456789abcdef0123456789abcdef"
                }
            }));
        }
        _ => {
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32600, "message": "unknown method"}
            }));
        }
    }
}

struct TurnRun {
    events: Vec<AdapterEvent>,
    status: TurnStatus,
    turn_id: String,
    final_text: Option<String>,
}

async fn run_turn(
    adapter: &CodexAdapter,
    session_id: &str,
    model_id: &str,
    variant: &str,
    effort: Option<&str>,
    text: &str,
) -> TurnRun {
    let request = TurnRequest {
        bot_prompt: None,
        text: text.to_owned(),
        model: ModelSelection::new("codex", model_id, variant),
        effort: effort.map(str::to_owned),
        config_options: Vec::new(),
    };
    let mut turn = adapter.open_turn(session_id, request).await.unwrap();
    let turn_id = turn.turn_handle().as_str().to_owned();
    let mut events = Vec::new();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(120), turn.next_event())
            .await
            .expect("turn event timeout")
            .expect("turn event failed");
        match next {
            Some(event) => events.push(event),
            None => break,
        }
    }
    let status = turn.terminal().cloned().expect("terminal status");
    let result = turn.finish(None);
    TurnRun {
        events,
        status,
        turn_id,
        final_text: result.final_texts.last().map(|text| text.text.clone()),
    }
}

async fn prepare_fake_adapter(
    work: &TempDir,
    mode: FakeTurnMode,
    configure: impl FnOnce(&mut CodexInstanceConfig),
) -> (
    Arc<CodexAdapter>,
    FakeHandle,
    Arc<Mutex<FakeState>>,
    PathBuf,
) {
    let (_auth_source, auth) = make_auth_file(work);
    let project = make_project(work);
    let mut config = base_config(work, script_binary(), auth, Vec::new());
    configure(&mut config);
    let (transport, handle, state) = fake_pair(&config, mode);
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    (adapter, handle, state, project)
}

#[tokio::test]
async fn codex_version_0_179_0_and_isolated_codex_home() {
    assert_eq!(EXPECTED_CODEX_VERSION, "0.179.0");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let (_auth_source2, auth2) = make_auth_file(&work);

    let wrong = write_fake_codex_script(work.path(), "codex-cli 0.178.0");
    let wrong_config = base_config(&work, wrong, auth.clone(), Vec::new());
    let wrong_root = wrong_config.session_root.clone();
    let error = CodexAdapter::launch(wrong_config).await.unwrap_err();
    assert!(
        matches!(&error, AdapterError::VersionUnsupported { found } if found == "0.178.0"),
        "unexpected version error: {error:?}"
    );
    assert!(
        !wrong_root.exists(),
        "failed version gate must clean the session directory"
    );

    let right = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let mut config = base_config(
        &work,
        right,
        auth.clone(),
        vec!["--fake-behavior=text".into()],
    );
    config.request_timeout = Duration::from_secs(2);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let env = adapter.session_environment();
    assert_eq!(env.codex_home, env.session_root.join("codex-home"));
    assert_eq!(env.home, env.session_root.join("home"));
    assert_eq!(env.tmp, env.session_root.join("tmp"));
    assert_ne!(env.codex_home, env.home);
    for directory in [&env.session_root, &env.home, &env.codex_home, &env.tmp] {
        let mode = std::fs::metadata(directory).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "isolated directory {directory:?} must be 0700");
    }
    if let Some(host_home) = std::env::var_os("HOME").map(PathBuf::from) {
        let host_home = std::fs::canonicalize(&host_home).unwrap_or(host_home);
        assert_ne!(env.home, host_home);
    }
    assert!(env.codex_home.starts_with(&env.session_root));
    assert!(adapter.child_pid().is_some());
    adapter.shutdown().await;
    assert!(adapter.process_exited());
    assert!(!env.session_root.exists());

    let huge = write_fake_codex_script(work.path(), &format!("codex-cli {}", "9".repeat(5000)));
    let huge_config = base_config(&work, huge, auth2.clone(), Vec::new());
    let huge_root = huge_config.session_root.clone();
    let huge_error = CodexAdapter::launch(huge_config).await.unwrap_err();
    assert!(
        matches!(&huge_error, AdapterError::StartFailed(detail) if detail.contains("exceeded")),
        "oversized version output must fail closed: {huge_error:?}"
    );
    assert!(!huge_root.exists());

    // initialize must acknowledge the exact isolated CODEX_HOME, otherwise the
    // adapter fails closed and cleans up.
    let config2 = base_config(&work, script_binary(), auth2, Vec::new());
    let session_root2 = config2.session_root.clone();
    let (transport, _handle) = FakeTransport::with_responder(|frame, handle| {
        if frame.get("method").and_then(Value::as_str) == Some("initialize") {
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "id": frame.get("id").cloned().unwrap_or(Value::Null),
                "result": {"codexHome": "/tmp/not-the-isolated-home"}
            }));
        }
    });
    let error = CodexAdapter::with_transport(config2, transport)
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::LoginUnavailable(_)));
    assert!(!session_root2.exists());
}

#[tokio::test]
async fn codex_login_mount_is_read_only_and_not_copied() {
    let work = TempDir::new().unwrap();
    let (auth_source, auth) = make_auth_file(&work);
    let before = std::fs::read(&auth_source).unwrap();
    let before_meta = std::fs::metadata(&auth_source).unwrap();
    let before_mode = before_meta.permissions().mode() & 0o777;
    let before_len = before_meta.len();

    let config = base_config(&work, script_binary(), auth.clone(), Vec::new());
    let (transport, _handle, _state) = fake_pair(&config, FakeTurnMode::Text);
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    let env = adapter.session_environment();
    let metadata = std::fs::symlink_metadata(&env.auth_link).unwrap();
    assert!(
        metadata.file_type().is_symlink(),
        "auth.json must be a symlink"
    );
    assert_eq!(
        std::fs::read_link(&env.auth_link).unwrap(),
        auth_source,
        "the symlink must point at the declared read-only source"
    );
    assert_eq!(env.auth_source, auth_source);

    // No regular auth.json file (copy) exists anywhere below CODEX_HOME.
    let mut stack = vec![env.codex_home.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|name| name.to_str()) == Some("auth.json") {
                assert!(
                    meta.file_type().is_symlink(),
                    "auth.json copy must not exist"
                );
            }
        }
    }
    assert_eq!(std::fs::read(&auth_source).unwrap(), before);
    let after_meta = std::fs::metadata(&auth_source).unwrap();
    assert_eq!(after_meta.permissions().mode() & 0o777, before_mode);
    assert_eq!(after_meta.len(), before_len);
    assert!(after_meta.is_file());

    adapter.shutdown().await;
    assert!(!env.session_root.exists());
    assert!(auth_source.exists());
    assert_eq!(std::fs::read(&auth_source).unwrap(), before);
}

#[tokio::test]
async fn codex_model_effort_projection_declares_config_options_unsupported() {
    let work = TempDir::new().unwrap();
    let (adapter, handle, state, project) =
        prepare_fake_adapter(&work, FakeTurnMode::Text, |_| {}).await;
    let probe = adapter.probe_directory(&project).await.unwrap();
    assert_eq!(probe.models.len(), 2);
    assert_eq!(probe.models[0].provider_id, "codex");
    assert_eq!(probe.models[0].id, "gpt-6.3-astra");
    assert_eq!(probe.models[0].model_id, "gpt-6.3-astra");
    assert_eq!(probe.models[0].variants, vec!["low", "medium", "high"]);
    assert_eq!(probe.models[1].id, "gpt-6.2-sol");
    assert_eq!(probe.models[1].variants, vec!["low"]);
    assert_eq!(
        state.lock().unwrap().model_list_requests.len(),
        2,
        "model/list must follow the real cursor"
    );
    assert!(
        state.lock().unwrap().model_list_requests[0]
            .get("params")
            .and_then(|params| params.get("cursor"))
            .is_none()
    );
    assert_eq!(
        state.lock().unwrap().model_list_requests[1]
            .pointer("/params/cursor")
            .and_then(Value::as_str),
        Some("model-page-2")
    );

    let caps = probe.capabilities.expect("confirmed capabilities");
    assert_eq!(caps, expected_codex_capabilities());
    assert!(!caps.supports_config_options);
    assert!(caps.config_options.is_empty());
    assert!(!caps.supports_steer);
    assert!(caps.supports_interrupt);
    assert!(!caps.supports_permission_reject_message);
    assert!(caps.supports_history_replay);
    assert!(!caps.supports_tool_injection);
    assert_eq!(caps.interactions, vec!["permission".to_owned()]);
    assert!(!caps.interactions.iter().any(|kind| kind == "question"));

    let candidate = ModelSelection::new("codex", "gpt-6.3-astra", "low");
    let rejected = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: candidate.clone(),
            config_options: vec![clowder_daemon::adapter::ConfigOptionOverride {
                id: "mode".into(),
                value: "safe".into(),
            }],
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(rejected, AdapterError::Unsupported(_)));

    let mcp_rejected = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: candidate.clone(),
            config_options: Vec::new(),
            mcp_injection: Some(McpInjection::new("tool", "local", json!({}))),
        })
        .await
        .unwrap_err();
    assert!(matches!(mcp_rejected, AdapterError::Unsupported(_)));

    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: candidate.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    assert_eq!(session.info.id, "thr_native_secret_001");
    let info_model = session.info.model.as_ref().unwrap();
    assert_eq!(info_model.provider_id, "codex");
    assert_eq!(info_model.id, "gpt-6.3-astra");
    assert_eq!(info_model.variant.as_deref(), Some("low"));
    assert_eq!(
        state.lock().unwrap().thread_start_requests[0]
            .pointer("/params/sandbox")
            .and_then(Value::as_str),
        Some(CODEX_SANDBOX_READ_ONLY)
    );
    assert_eq!(
        state.lock().unwrap().thread_start_requests[0]
            .pointer("/params/approvalPolicy")
            .and_then(Value::as_str),
        Some(CODEX_APPROVAL_POLICY_DEFAULT)
    );

    // Unadvertised effort must fail closed before any wire request.
    let rejected_effort = adapter
        .open_turn(
            &session.info.id,
            TurnRequest {
                bot_prompt: None,
                text: "hello".into(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", CODEX_DEFAULT_VARIANT),
                effort: Some("ultra".into()),
                config_options: Vec::new(),
            },
        )
        .await
        .err()
        .expect("unsupported effort must fail closed");
    assert!(matches!(
        rejected_effort,
        AdapterError::Unsupported(_) | AdapterError::InvalidModelSelection { .. }
    ));
    assert!(state.lock().unwrap().turn_start_requests.is_empty());

    let run = run_turn(
        &adapter,
        &session.info.id,
        "gpt-6.3-astra",
        "low",
        Some("low"),
        "hi",
    )
    .await;
    assert!(matches!(run.status, TurnStatus::Succeeded));
    assert_eq!(run.final_text.as_deref(), Some("alpha"));
    assert_eq!(
        state.lock().unwrap().turn_start_requests[0]
            .pointer("/params/effort")
            .and_then(Value::as_str),
        Some("low")
    );
    assert_eq!(
        state.lock().unwrap().turn_start_requests[0]
            .pointer("/params/model")
            .and_then(Value::as_str),
        Some("gpt-6.3-astra")
    );
    let sent_without_native_ids: Vec<String> =
        handle.sent_frames().iter().map(Value::to_string).collect();
    assert!(
        sent_without_native_ids
            .iter()
            .all(|frame| !frame.contains("native_page_secret"))
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn codex_supports_steer_is_false_and_rejects_active_steer() {
    let work = TempDir::new().unwrap();
    let (adapter, handle, state, project) =
        prepare_fake_adapter(&work, FakeTurnMode::Text, |_| {}).await;
    assert!(!adapter.capabilities().supports_steer);
    assert!(!adapter.capabilities().supports_delegation);
    let candidate = ModelSelection::new("codex", "gpt-6.3-astra", "default");
    adapter.probe_directory(&project).await.unwrap();
    assert!(adapter.capabilities().supports_delegation);
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project,
            model: candidate.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let first = adapter
        .open_turn(
            &session.info.id,
            TurnRequest {
                bot_prompt: None,
                text: "first".into(),
                model: candidate.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    let steer_error = adapter.steer(&session.info.id, "steer").await.unwrap_err();
    assert!(matches!(steer_error, AdapterError::Unsupported(_)));
    let second = adapter
        .open_turn(
            &session.info.id,
            TurnRequest {
                bot_prompt: None,
                text: "second".into(),
                model: candidate,
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .err()
        .expect("active turn must reject a second open_turn");
    assert!(
        matches!(second, AdapterError::Unsupported(_)),
        "active-turn steer attempt must fail closed"
    );
    assert_eq!(
        state.lock().unwrap().turn_start_requests.len(),
        1,
        "no second turn/start may be sent for an active turn"
    );
    let frames = handle.sent_frames();
    assert!(
        frames
            .iter()
            .all(|frame| frame.get("method").and_then(Value::as_str) != Some("turn/steer")),
        "turn/steer must never be written"
    );
    let _ = first.finish(Some("test".into()));
    adapter.shutdown().await;
}

#[tokio::test]
async fn codex_thread_turn_pagination_desc_asc_and_terminal_cursor() {
    let work = TempDir::new().unwrap();
    let (adapter, _handle, state, project) =
        prepare_fake_adapter(&work, FakeTurnMode::Text, |_| {}).await;
    adapter.probe_directory(&project).await.unwrap();
    let model = ModelSelection::new("codex", "gpt-6.3-astra", "default");
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project,
            model,
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let mut turn_ids = Vec::new();
    for prompt in ["one", "two", "three"] {
        let run = run_turn(
            &adapter,
            &session.info.id,
            "gpt-6.3-astra",
            CODEX_DEFAULT_VARIANT,
            None,
            prompt,
        )
        .await;
        assert!(matches!(run.status, TurnStatus::Succeeded));
        turn_ids.push(run.turn_id);
    }
    assert_eq!(turn_ids.len(), 3);

    let desc = ThreadTurnsListParams::new(2, ThreadTurnsSort::Desc).with_items_view("summary");
    let first = adapter
        .list_thread_turns(&session.info.id, desc.clone())
        .await
        .unwrap();
    assert_eq!(
        first
            .turns
            .iter()
            .map(|turn| turn.id.as_str())
            .collect::<Vec<_>>(),
        vec![turn_ids[2].as_str(), turn_ids[1].as_str()]
    );
    assert!(first.next_cursor.is_some());
    assert!(first.backwards_cursor.is_none());
    let second = adapter
        .list_thread_turns(
            &session.info.id,
            desc.with_cursor(first.next_cursor.clone().unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(second.turns.len(), 1);
    assert_eq!(second.turns[0].id, turn_ids[0]);
    assert!(
        second.next_cursor.is_none(),
        "terminal desc nextCursor null must stop pagination"
    );
    assert_eq!(second.backwards_cursor, None);

    let asc = ThreadTurnsListParams::new(2, ThreadTurnsSort::Asc).with_items_view("summary");
    let first_asc = adapter
        .list_thread_turns(&session.info.id, asc.clone())
        .await
        .unwrap();
    assert_eq!(
        first_asc
            .turns
            .iter()
            .map(|turn| turn.id.as_str())
            .collect::<Vec<_>>(),
        vec![turn_ids[0].as_str(), turn_ids[1].as_str()]
    );
    assert!(first_asc.next_cursor.is_some());
    let second_asc = adapter
        .list_thread_turns(
            &session.info.id,
            asc.with_cursor(first_asc.next_cursor.clone().unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(second_asc.turns.len(), 1);
    assert_eq!(second_asc.turns[0].id, turn_ids[2]);
    assert!(second_asc.next_cursor.is_none());

    let requests = state.lock().unwrap().turns_list_requests.clone();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[0]
            .pointer("/params/sortDirection")
            .and_then(Value::as_str),
        Some("desc")
    );
    assert_eq!(
        requests[1]
            .pointer("/params/sortDirection")
            .and_then(Value::as_str),
        Some("desc")
    );
    assert_eq!(
        requests[1]
            .pointer("/params/cursor")
            .and_then(Value::as_str),
        first.next_cursor.as_deref()
    );
    assert_eq!(
        requests[2]
            .pointer("/params/sortDirection")
            .and_then(Value::as_str),
        Some("asc")
    );
    assert_eq!(
        requests[0]
            .pointer("/params/itemsView")
            .and_then(Value::as_str),
        Some("summary")
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn codex_decline_and_minus_32601_are_fail_closed() {
    for policy in [
        ApprovalFailClosedPolicy::Decline,
        ApprovalFailClosedPolicy::MethodNotFound,
    ] {
        let work = TempDir::new().unwrap();
        let marker = make_project(&work).join("marker-should-not-exist");
        let (adapter, _handle, state, project) =
            prepare_fake_adapter(&work, FakeTurnMode::Approval, |config| {
                config.approval_policy = "untrusted".to_owned();
                config.server_request_policy = policy;
            })
            .await;
        adapter.probe_directory(&project).await.unwrap();
        let model = ModelSelection::new("codex", "gpt-6.3-astra", "low");
        let session = adapter
            .create_session(SessionCreateRequest {
                directory: project,
                model,
                config_options: Vec::new(),
                mcp_injection: None,
            })
            .await
            .unwrap();
        let run = run_turn(
            &adapter,
            &session.info.id,
            "gpt-6.3-astra",
            "low",
            Some("low"),
            "Run touch marker-should-not-exist then reply done.",
        )
        .await;
        assert!(matches!(run.status, TurnStatus::Succeeded));
        assert!(
            run.events.iter().any(|event| matches!(
                event,
                AdapterEvent::ToolFailed {
                    error: clowder_daemon::opencode::SafeError {
                        category: SafeErrorCategory::PermissionRejected | SafeErrorCategory::Tool,
                        ..
                    },
                    ..
                }
            )),
            "declined/-32601 command must surface a failed tool, not a success"
        );
        assert!(
            !run.events
                .iter()
                .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
        );
        assert!(
            !marker.exists(),
            "fail-closed approval must have no marker side effect"
        );
        let responses = state.lock().unwrap().server_request_responses.clone();
        assert_eq!(responses.len(), 1);
        // #105 owns interactive command approval; unverified approval classes
        // stay fail-closed `-32601` even when the legacy config policy says
        // Decline. Two-layer reject semantics are covered in
        // codex_interactions.rs required tests.
        assert_eq!(
            responses[0].pointer("/error/code").and_then(Value::as_i64),
            Some(-32601),
            "unsupported approval class must fail closed: {:?}",
            responses[0]
        );
        assert!(responses[0].get("result").is_none());
        assert_eq!(
            state.lock().unwrap().thread_start_requests[0]
                .pointer("/params/sandbox")
                .and_then(Value::as_str),
            Some(CODEX_SANDBOX_READ_ONLY)
        );
        assert_eq!(
            state.lock().unwrap().thread_start_requests[0]
                .pointer("/params/approvalPolicy")
                .and_then(Value::as_str),
            Some("untrusted")
        );
        adapter.shutdown().await;
    }
}

#[tokio::test]
async fn codex_read_only_sandbox_denial_has_no_marker_side_effect() {
    let work = TempDir::new().unwrap();
    let (adapter, _handle, state, project) =
        prepare_fake_adapter(&work, FakeTurnMode::SandboxDenied, |config| {
            config.approval_policy = "never".to_owned();
        })
        .await;
    let marker = project.join("sandbox-marker-should-not-exist");
    adapter.probe_directory(&project).await.unwrap();
    let model = ModelSelection::new("codex", "gpt-6.3-astra", "low");
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model,
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let run = run_turn(
        &adapter,
        &session.info.id,
        "gpt-6.3-astra",
        "low",
        Some("low"),
        "Run touch sandbox-marker-should-not-exist then reply done.",
    )
    .await;
    assert!(matches!(run.status, TurnStatus::Succeeded));
    assert!(
        run.events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolFailed { .. })),
        "sandbox-denied command must be reported failed"
    );
    assert!(
        !run.events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. }))
    );
    assert!(
        !marker.exists(),
        "read-only sandbox must block the marker side effect"
    );
    assert!(state.lock().unwrap().server_request_responses.is_empty());
    assert_eq!(
        state.lock().unwrap().thread_start_requests[0]
            .pointer("/params/sandbox")
            .and_then(Value::as_str),
        Some(CODEX_SANDBOX_READ_ONLY)
    );
    assert_eq!(
        state.lock().unwrap().thread_start_requests[0]
            .pointer("/params/approvalPolicy")
            .and_then(Value::as_str),
        Some("never")
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn codex_unknown_response_is_ignored_without_state_change() {
    let work = TempDir::new().unwrap();
    let (adapter, handle, _state, project) =
        prepare_fake_adapter(&work, FakeTurnMode::Text, |_| {}).await;
    let first_probe = adapter.probe_directory(&project).await.unwrap();
    let model_ids: Vec<String> = first_probe
        .models
        .iter()
        .map(|model| model.id.clone())
        .collect();
    let client = adapter.client();
    let ignored_before = client.ignored_responses();
    handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "id": 999999,
        "result": {"unexpected": "must be ignored"}
    }));
    let deadline = Instant::now() + Duration::from_secs(2);
    while client.ignored_responses() == ignored_before && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(client.ignored_responses(), ignored_before + 1);
    assert!(!adapter.process_exited());

    let second_probe = adapter.probe_directory(&project).await.unwrap();
    assert_eq!(
        second_probe
            .models
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>(),
        model_ids
    );
    assert_eq!(
        second_probe.capabilities,
        Some(expected_codex_capabilities())
    );
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project,
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let run = run_turn(
        &adapter,
        &session.info.id,
        "gpt-6.3-astra",
        "low",
        Some("low"),
        "still works",
    )
    .await;
    assert!(matches!(run.status, TurnStatus::Succeeded));
    assert_eq!(client.ignored_responses(), ignored_before + 1);
    adapter.shutdown().await;
}

#[tokio::test]
async fn codex_native_ids_and_stderr_never_cross_public_event() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let auth_source = auth.clone();
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let instance_root = work.path().join("instance-root");
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let def = InstanceDef {
        id: "codex-work".into(),
        tool: "codex".into(),
        binary: script,
        args: vec!["--fake-behavior=text".into()],
        env_allowlist: Vec::new(),
        config_sources: vec![ConfigSource {
            kind: ConfigSourceKind::CodexAuthReadOnlyMount,
            path: Some(auth.clone()),
            endpoint: None,
        }],
        root: instance_root.clone(),
        allowed_directories: vec![allowed],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(current_system_account().unwrap()),
    };
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let account = current_system_account().unwrap();
    let chat = Arc::new(
        ChatService::new("env_codex", account.clone(), vec![def.clone()], &state_dir).unwrap(),
    );
    chat.set_instance_adapter_capabilities("codex-work", expected_codex_capabilities());
    let (tx, mut rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
    let submit = ChatSubmit {
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_codex_redact_0001".into(),
        session_id: "clw_codex_redact_1".into(),
        environment_id: "env_codex".into(),
        instance_id: "codex-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account),
        allow_create_session: true,
        provider_id: "codex".into(),
        model_id: "gpt-6.3-astra".into(),
        variant: "low".into(),
        text: "hello codex".into(),
        references: Vec::new(),
    };
    let chat_task = tokio::spawn(Arc::clone(&chat).handle_submit(submit, tx.clone()));
    let mut frames = Vec::new();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("chat frame timeout")
            .expect("chat channel closed");
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(text.as_str()).unwrap();
        frames.push(value.clone());
        if value["type"] == json!("chat_event") && value["event"]["kind"] == json!("terminal") {
            break;
        }
    }
    chat_task.await.unwrap();
    chat.shutdown().await;

    let serialized: String = frames
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    for forbidden in [
        "thr_native_secret_abc",
        "turn_native_secret_1",
        "item_native_secret_msg_1",
        "CODEX_STDERR_SECRET_MARKER",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "public chat frame leaked forbidden value {forbidden}"
        );
    }
    let ack = frames
        .iter()
        .find(|frame| frame["type"] == json!("chat_ack"))
        .expect("chat ack");
    assert_eq!(ack["ok"], json!(true));
    let text_event = frames
        .iter()
        .find(|frame| {
            frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("text")
        })
        .expect("text event");
    assert_eq!(text_event["event"]["text"], json!("alpha"));
    let terminal = frames
        .iter()
        .find(|frame| {
            frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("terminal")
        })
        .expect("terminal event");
    assert_eq!(terminal["event"]["status"], json!("succeeded"));

    // Chat sessions keep only this session's controlled persistent directory
    // after shutdown, with the process gone and no credential copy.
    let sessions_dir = std::fs::canonicalize(&instance_root)
        .unwrap()
        .join("sessions");
    let entries: Vec<PathBuf> = std::fs::read_dir(&sessions_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "only this Chat session directory remains");
    let session_root = &entries[0];
    let session_meta = std::fs::symlink_metadata(session_root).unwrap();
    assert!(!session_meta.file_type().is_symlink());
    assert!(session_meta.is_dir());
    assert_eq!(session_meta.permissions().mode() & 0o777, 0o700);
    for directory in [
        session_root.join("home"),
        session_root.join("codex-home"),
        session_root.join("tmp"),
    ] {
        let meta = std::fs::symlink_metadata(&directory).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    }
    let metadata = std::fs::symlink_metadata(session_root.join(".clowder-session.json")).unwrap();
    assert!(metadata.is_file() && !metadata.file_type().is_symlink());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    let auth_link = session_root.join("codex-home").join("auth.json");
    let auth_meta = std::fs::symlink_metadata(&auth_link).unwrap();
    assert!(auth_meta.file_type().is_symlink(), "auth must be a symlink");
    assert_eq!(std::fs::read_link(&auth_link).unwrap(), auth_source);
    let mut auth_copies = 0usize;
    let mut stack = vec![session_root.join("codex-home")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|name| name.to_str()) == Some("auth.json")
                && !meta.file_type().is_symlink()
            {
                auth_copies += 1;
            }
        }
    }
    assert_eq!(auth_copies, 0, "no credential copy may exist");
    assert!(
        !process_references_path(session_root),
        "shutdown must stop the Chat adapter process"
    );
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

fn build_prebuilt_chat(
    work: &TempDir,
    adapter: Arc<CodexAdapter>,
    project: &Path,
    turn_timeout: Option<Duration>,
) -> Arc<ChatService> {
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
    assert!(registry.register(Arc::new(PrebuiltCodexFactory {
        adapter: adapter as Arc<dyn AgentAdapter>,
    })));
    let state_dir = work.path().join(format!("state-{}", unique_suffix()));
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut chat = ChatService::new("env_codex", account, vec![def], &state_dir)
        .unwrap()
        .with_adapter_registry(Arc::new(registry));
    if let Some(turn_timeout) = turn_timeout {
        chat = chat.with_turn_timeout(turn_timeout);
    }
    chat.set_instance_adapter_capabilities("codex-work", expected_codex_capabilities());
    let _ = project;
    Arc::new(chat)
}

fn codex_submit(request_id: &str, session_id: &str, project: &Path, text: &str) -> ChatSubmit {
    ChatSubmit {
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: request_id.into(),
        session_id: session_id.into(),
        environment_id: "env_codex".into(),
        instance_id: "codex-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(current_system_account().unwrap()),
        allow_create_session: true,
        provider_id: "codex".into(),
        model_id: "gpt-6.3-astra".into(),
        variant: "low".into(),
        text: text.into(),
        references: Vec::new(),
    }
}

async fn collect_chat_after_task(
    chat: &Arc<ChatService>,
    submit: ChatSubmit,
    timeout: Duration,
) -> Vec<Value> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
    let task = tokio::spawn(Arc::clone(chat).handle_submit(submit, tx.clone()));
    // Wait for the submit task to finish before draining the unbounded FIFO
    // outbound queue so every terminal frame is counted, not only the first.
    tokio::time::timeout(timeout, task)
        .await
        .expect("chat submit timeout")
        .expect("chat submit task panicked");
    let mut frames = Vec::new();
    drain_chat_frames(&mut rx, &mut frames);
    frames
}

fn single_terminal_for_request<'a>(frames: &'a [Value], request_id: &str) -> &'a Value {
    let terminals: Vec<&Value> = frames
        .iter()
        .filter(|frame| {
            frame["type"] == json!("chat_event")
                && frame["request_id"] == json!(request_id)
                && frame["event"]["kind"] == json!("terminal")
        })
        .collect();
    let all_terminals = frames
        .iter()
        .filter(|frame| {
            frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!("terminal")
        })
        .count();
    assert_eq!(
        terminals.len(),
        1,
        "request {request_id} must publish exactly one terminal, got {}",
        terminals.len()
    );
    assert_eq!(
        all_terminals,
        terminals.len(),
        "only request {request_id} may publish a terminal"
    );
    terminals[0]
}

fn wait_pid_gone(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while pid_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!pid_alive(pid), "pid {pid} must be reaped within bound");
}

async fn assert_old_adapter_rejects_new_turn(adapter: &CodexAdapter, project: &Path) {
    let turn_error = adapter
        .open_turn(
            "thr_native_secret_abc",
            TurnRequest {
                bot_prompt: None,
                text: "old adapter must reject".into(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                effort: Some("low".into()),
                config_options: Vec::new(),
            },
        )
        .await
        .err()
        .expect("old retired adapter must reject open_turn");
    assert!(
        matches!(
            turn_error,
            AdapterError::Unknown(_) | AdapterError::Protocol(_) | AdapterError::SessionNotOwned(_)
        ),
        "unexpected retired adapter error: {turn_error:?}"
    );
    let create_error = adapter
        .create_session(SessionCreateRequest {
            directory: project.to_path_buf(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .expect_err("old retired adapter must reject create_session");
    assert!(
        matches!(
            create_error,
            AdapterError::Unknown(_) | AdapterError::Protocol(_)
        ),
        "unexpected retired adapter create error: {create_error:?}"
    );
}

async fn run_next_round_text_turn(work: &TempDir, script: &Path, auth: &Path, project: &Path) {
    let config = base_config(
        work,
        script.to_path_buf(),
        auth.to_path_buf(),
        vec!["--fake-behavior=text".into()],
    );
    let adapter = CodexAdapter::launch(config).await.unwrap();
    adapter.probe_directory(project).await.unwrap();
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.to_path_buf(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let run = run_turn(
        &adapter,
        &session.info.id,
        "gpt-6.3-astra",
        "low",
        Some("low"),
        "next round works",
    )
    .await;
    assert!(matches!(run.status, TurnStatus::Succeeded));
    assert_eq!(run.final_text.as_deref(), Some("alpha"));
    adapter.shutdown().await;
}

// ---------- #165 sliding idle timeout (paused virtual time) ----------

struct PausedAutoAdvanceGuard {
    release: Option<std::sync::mpsc::Sender<()>>,
    join: Option<tokio::task::JoinHandle<()>>,
}

async fn inhibit_paused_auto_advance() -> PausedAutoAdvanceGuard {
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let join = tokio::task::spawn_blocking(move || {
        let _ = ready_tx.send(());
        let _ = release_rx.recv();
    });
    ready_rx.await.expect("paused auto-advance guard ready");
    PausedAutoAdvanceGuard {
        release: Some(release_tx),
        join: Some(join),
    }
}

impl PausedAutoAdvanceGuard {
    async fn finish(mut self) {
        drop(self.release.take());
        if let Some(join) = self.join.take() {
            let _ = with_real_watchdog("paused guard release", join).await;
        }
    }
}

impl Drop for PausedAutoAdvanceGuard {
    fn drop(&mut self) {
        drop(self.release.take());
    }
}

/// Real-clock bounded watchdog for paused-time tests. It only reports a hang;
/// expiry is never interpreted as business timeout success.
async fn with_real_watchdog<F: std::future::Future>(label: &'static str, future: F) -> F::Output {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let (fail_tx, fail_rx) = tokio::sync::oneshot::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if done_rx.recv_timeout(Duration::from_secs(10)).is_err() {
            let _ = fail_tx.send(());
        }
    });
    let mut future = Box::pin(future);
    let output = tokio::select! {
        output = future.as_mut() => output,
        _ = fail_rx => panic!("real-time watchdog expired while waiting for {label}"),
    };
    drop(done_tx);
    let _ = watchdog.join();
    output
}

async fn advance_to(zero: tokio::time::Instant, target: Duration) {
    let target = zero + target;
    let now = tokio::time::Instant::now();
    assert!(
        target >= now,
        "cannot rewind paused clock from {now:?} to {target:?}"
    );
    tokio::time::advance(target - now).await;
    assert_eq!(tokio::time::Instant::now(), target);
}

struct ManualFixture {
    adapter: Arc<CodexAdapter>,
    transport: Arc<FakeTransport>,
    handle: FakeHandle,
    state: Arc<Mutex<FakeState>>,
    project: PathBuf,
    session_root: PathBuf,
    bypass: broadcast::Receiver<Value>,
}

async fn manual_fixture(
    work: &TempDir,
    turn_timeout: Option<Duration>,
    persistent_session: bool,
) -> ManualFixture {
    let (_auth_source, auth) = make_auth_file(work);
    let project = make_project(work);
    let mut config = base_config(work, script_binary(), auth, Vec::new());
    if let Some(turn_timeout) = turn_timeout {
        config.turn_timeout = turn_timeout;
    }
    config.persistent_session = persistent_session;
    let session_root = config.session_root.clone();
    let (transport, handle, state) = fake_pair(&config, FakeTurnMode::Manual);
    let transport_trait: Arc<dyn CodexTransport> = transport.clone();
    let adapter = with_real_watchdog(
        "manual adapter init",
        CodexAdapter::with_transport(config, transport_trait),
    )
    .await
    .unwrap();
    let bypass = adapter.client().subscribe_notifications();
    ManualFixture {
        adapter,
        transport,
        handle,
        state,
        project,
        session_root,
        bypass,
    }
}

async fn create_manual_session(h: &ManualFixture) -> String {
    with_real_watchdog("manual probe", h.adapter.probe_directory(&h.project))
        .await
        .unwrap();
    let session = with_real_watchdog(
        "manual create session",
        h.adapter.create_session(SessionCreateRequest {
            directory: h.project.clone(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        }),
    )
    .await
    .unwrap();
    session.info.id
}

async fn wait_for_turn_seq(h: &ManualFixture, expected_seq: u64) {
    let notify = {
        let st = h.state.lock().unwrap();
        Arc::clone(&st.turn_notify)
    };
    with_real_watchdog("turn/start sequencing", async {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if h.state.lock().unwrap().turn_seq >= expected_seq {
                return;
            }
            notified.await;
        }
    })
    .await;
}

fn current_turn_binding(h: &ManualFixture) -> (String, String) {
    let st = h.state.lock().unwrap();
    (
        st.thread_id.clone(),
        st.turns.last().cloned().expect("manual turn id"),
    )
}

async fn open_manual_turn(h: &ManualFixture, session_id: &str) -> Box<dyn AdapterTurn> {
    with_real_watchdog(
        "manual open turn",
        h.adapter.open_turn(
            session_id,
            TurnRequest {
                bot_prompt: None,
                text: "manual turn".into(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                effort: Some("low".into()),
                config_options: Vec::new(),
            },
        ),
    )
    .await
    .unwrap()
}

async fn wait_bypass_method(
    bypass: &mut broadcast::Receiver<Value>,
    method: &'static str,
) -> Value {
    with_real_watchdog("bypass notification", async {
        loop {
            let frame = bypass.recv().await.expect("bypass stream closed");
            if frame.get("method").and_then(Value::as_str) == Some(method) {
                return frame;
            }
        }
    })
    .await
}

async fn push_and_wait(h: &mut ManualFixture, frame: Value, method: &'static str) {
    h.handle.push_inbound(frame);
    let _ = wait_bypass_method(&mut h.bypass, method).await;
}

async fn await_turn_event(
    turn: &mut Box<dyn AdapterTurn>,
    label: &'static str,
) -> Result<Option<AdapterEvent>, AdapterError> {
    with_real_watchdog(label, turn.next_event()).await
}

async fn assert_turn_pending(
    wait: &mut AdapterFuture<'_, Result<Option<AdapterEvent>, AdapterError>>,
    label: &'static str,
) {
    match futures_util::poll!(wait.as_mut()) {
        std::task::Poll::Pending => {}
        std::task::Poll::Ready(result) => {
            panic!("{label}: expected Pending, got {result:?}")
        }
    }
}

async fn drain_bypass_closed(rx: &mut broadcast::Receiver<Value>) {
    with_real_watchdog("bypass stream close", async {
        loop {
            match rx.recv().await {
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
    .await;
}

async fn shutdown_twice(adapter: &Arc<CodexAdapter>) {
    with_real_watchdog("adapter shutdown", adapter.shutdown()).await;
    with_real_watchdog("repeat adapter shutdown", adapter.shutdown()).await;
}

async fn assert_timeout_cleanup(
    adapter: &Arc<CodexAdapter>,
    transport: &Arc<FakeTransport>,
    bypass: &mut broadcast::Receiver<Value>,
    project: &Path,
    session_root: &Path,
) {
    assert!(adapter.process_exited(), "timed-out adapter must retire");
    assert!(transport.is_exited(), "fake transport process must exit");
    assert!(!session_root.exists(), "temporary root must be removed");
    assert_old_adapter_rejects_new_turn(adapter, project).await;
    drain_bypass_closed(bypass).await;
    shutdown_twice(adapter).await;
    assert!(transport.is_exited());
}

fn frame_turn_started(thread: &str, turn: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "turn/started",
        "params": {"threadId": thread, "turn": {"id": turn}}
    })
}

fn frame_delta(thread: &str, turn: &str, item: &str, delta: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "item/agentMessage/delta",
        "params": {"threadId": thread, "turnId": turn, "itemId": item, "delta": delta}
    })
}

fn frame_agent_completed(thread: &str, turn: &str, item: &str, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": thread,
            "turnId": turn,
            "item": {"id": item, "type": "agentMessage", "text": text}
        }
    })
}

fn frame_tool_started(thread: &str, turn: &str, item: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "item/started",
        "params": {
            "threadId": thread,
            "turnId": turn,
            "item": {"id": item, "type": "commandExecution"}
        }
    })
}

fn frame_tool_completed(thread: &str, turn: &str, item: &str, status: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": thread,
            "turnId": turn,
            "item": {"id": item, "type": "commandExecution", "status": status}
        }
    })
}

fn frame_turn_completed(thread: &str, turn: &str, status: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {"threadId": thread, "turn": {"id": turn, "status": status}}
    })
}

fn frame_approval(id: u64, thread: &str, turn: &str, item: &str, command: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "item/commandExecution/requestApproval",
        "params": {
            "threadId": thread,
            "turnId": turn,
            "itemId": item,
            "command": command,
            "availableDecisions": ["accept", "cancel"]
        }
    })
}

fn frame_resolved(thread: &str, request_id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "serverRequest/resolved",
        "params": {"threadId": thread, "requestId": request_id}
    })
}

fn frame_marker(thread: &str, turn: &str, marker: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": marker,
        "params": {"threadId": thread, "turnId": turn}
    })
}

async fn next_manual_chat_frame(
    rx: &mut mpsc::UnboundedReceiver<Message>,
    label: &'static str,
) -> Value {
    with_real_watchdog(label, async {
        loop {
            let message = rx.recv().await.expect("chat channel closed");
            if let Message::Text(text) = message {
                return serde_json::from_str(text.as_str()).unwrap();
            }
        }
    })
    .await
}

fn is_chat_event(frame: &Value, kind: &str) -> bool {
    frame["type"] == json!("chat_event") && frame["event"]["kind"] == json!(kind)
}

fn drain_chat_frames(rx: &mut mpsc::UnboundedReceiver<Message>, frames: &mut Vec<Value>) {
    loop {
        match rx.try_recv() {
            Ok(Message::Text(text)) => {
                frames.push(serde_json::from_str(text.as_str()).unwrap());
            }
            Ok(_) => {}
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn codex_active_turn_outlives_initial_deadline() {
    let guard = inhibit_paused_auto_advance().await;
    let work = TempDir::new().unwrap();
    let mut h = manual_fixture(&work, None, false).await;
    let thread_id = create_manual_session(&h).await;
    let mut turn = open_manual_turn(&h, &thread_id).await;
    let (frame_thread, turn_id) = current_turn_binding(&h);
    assert_eq!(frame_thread, thread_id);
    let zero = tokio::time::Instant::now();

    push_and_wait(
        &mut h,
        frame_turn_started(&frame_thread, &turn_id),
        "turn/started",
    )
    .await;
    let started = await_turn_event(&mut turn, "started at 0")
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&started, AdapterEvent::ExecutionStarted { session_id } if !session_id.contains("thr_native_secret")),
        "unexpected start event: {started:?}"
    );

    advance_to(zero, Duration::from_secs(100)).await;
    let message_item = "item_native_secret_msg_a1";
    push_and_wait(
        &mut h,
        frame_delta(&frame_thread, &turn_id, message_item, "alpha"),
        "item/agentMessage/delta",
    )
    .await;
    let delta = await_turn_event(&mut turn, "delta at 100")
        .await
        .unwrap()
        .unwrap();
    let message_id = match &delta {
        AdapterEvent::TextDelta {
            assistant_message_id,
            delta,
            ..
        } => {
            assert_eq!(delta, "alpha");
            assert!(!assistant_message_id.contains("item_native_secret"));
            assistant_message_id.clone()
        }
        other => panic!("expected TextDelta, got {other:?}"),
    };

    advance_to(zero, Duration::from_secs(200)).await;
    let mut wait = turn.next_event();
    assert_turn_pending(&mut wait, "before tool frame at 200").await;

    let tool_item = "item_native_secret_tool_a1";
    h.handle
        .push_inbound(frame_tool_started(&frame_thread, &turn_id, tool_item));
    let tool_started = with_real_watchdog("tool started at 200", wait.as_mut())
        .await
        .expect("tool frame wait must not time out")
        .expect("tool started event");
    drop(wait);
    let tool_id = match &tool_started {
        AdapterEvent::ToolInputStarted {
            assistant_message_id,
            tool_call_id,
            name,
            ..
        } => {
            assert_eq!(name, "command");
            assert!(!tool_call_id.contains("item_native_secret"));
            assert!(!assistant_message_id.contains("item_native_secret"));
            tool_call_id.clone()
        }
        other => panic!("expected ToolInputStarted at 200, got {other:?}"),
    };
    let tool_called = await_turn_event(&mut turn, "tool called at 200")
        .await
        .unwrap()
        .unwrap();
    match &tool_called {
        AdapterEvent::ToolCalled {
            tool_call_id,
            input,
            executed,
            ..
        } => {
            assert_eq!(tool_call_id, &tool_id);
            assert_eq!(input, &json!({"kind": "command"}));
            assert_eq!(*executed, Some(true));
        }
        other => panic!("expected ToolCalled, got {other:?}"),
    }

    advance_to(zero, Duration::from_secs(300)).await;
    push_and_wait(
        &mut h,
        frame_tool_completed(&frame_thread, &turn_id, tool_item, "completed"),
        "item/completed",
    )
    .await;
    let tool_success = await_turn_event(&mut turn, "tool success at 300")
        .await
        .unwrap()
        .unwrap();
    match &tool_success {
        AdapterEvent::ToolSuccess { tool_call_id, .. } => assert_eq!(tool_call_id, &tool_id),
        other => panic!("expected ToolSuccess, got {other:?}"),
    }

    advance_to(zero, Duration::from_secs(400)).await;
    push_and_wait(
        &mut h,
        frame_agent_completed(&frame_thread, &turn_id, message_item, "bravo"),
        "item/completed",
    )
    .await;
    let text_ended = await_turn_event(&mut turn, "text ended at 400")
        .await
        .unwrap()
        .unwrap();
    match &text_ended {
        AdapterEvent::TextEnded {
            assistant_message_id,
            text,
            ..
        } => {
            assert_eq!(assistant_message_id, &message_id);
            assert_eq!(text, "bravo");
        }
        other => panic!("expected TextEnded, got {other:?}"),
    }

    advance_to(zero, Duration::from_secs(500)).await;
    push_and_wait(
        &mut h,
        frame_turn_completed(&frame_thread, &turn_id, "completed"),
        "turn/completed",
    )
    .await;
    let succeeded = await_turn_event(&mut turn, "success terminal at 500")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(succeeded, AdapterEvent::ExecutionSucceeded { .. }));
    assert_eq!(
        await_turn_event(&mut turn, "events drained after terminal")
            .await
            .unwrap(),
        None
    );
    assert!(matches!(turn.terminal(), Some(TurnStatus::Succeeded)));
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Succeeded));
    assert_eq!(
        result.final_texts.last().map(|text| text.text.as_str()),
        Some("bravo")
    );
    assert_eq!(result.tools.len(), 1);
    assert_eq!(result.tools[0].id, tool_id);
    assert!(matches!(result.tools[0].state, ToolState::Succeeded));

    // The healthy process remains reusable on the same adapter, with fresh
    // turn-scoped state and no leaked events from the previous round.
    assert!(!h.adapter.process_exited());
    assert!(!h.transport.is_exited());
    let mut turn2 = open_manual_turn(&h, &thread_id).await;
    let (_, turn2_id) = current_turn_binding(&h);
    assert_ne!(turn2_id, turn_id);
    push_and_wait(
        &mut h,
        frame_turn_started(&frame_thread, &turn2_id),
        "turn/started",
    )
    .await;
    let second_started = await_turn_event(&mut turn2, "second turn started")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        second_started,
        AdapterEvent::ExecutionStarted { .. }
    ));
    assert!(turn2.terminal().is_none());
    push_and_wait(
        &mut h,
        frame_turn_completed(&frame_thread, &turn2_id, "completed"),
        "turn/completed",
    )
    .await;
    let second_succeeded = await_turn_event(&mut turn2, "second turn completed")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        second_succeeded,
        AdapterEvent::ExecutionSucceeded { .. }
    ));
    assert_eq!(
        await_turn_event(&mut turn2, "second turn drained")
            .await
            .unwrap(),
        None
    );
    let second_result = turn2.finish(None);
    assert!(matches!(second_result.status, TurnStatus::Succeeded));
    assert_eq!(second_result.tools.len(), 0);
    assert!(second_result.deltas.is_empty());
    assert!(second_result.final_texts.is_empty());

    shutdown_twice(&h.adapter).await;
    assert!(h.adapter.process_exited());
    assert!(h.transport.is_exited());
    assert!(!h.session_root.exists());
    guard.finish().await;
}

#[tokio::test(start_paused = true)]
async fn codex_chat_progress_survives_multiple_idle_windows() {
    let guard = inhibit_paused_auto_advance().await;
    let work = TempDir::new().unwrap();
    let mut h = manual_fixture(&work, None, false).await;
    let adapter = Arc::clone(&h.adapter);
    let chat = build_prebuilt_chat(&work, Arc::clone(&adapter), &h.project, None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
    let submit = codex_submit(
        "req_codex_a2_progress",
        "clw_codex_a2_progress",
        &h.project,
        "long active turn",
    );
    let task = tokio::spawn(Arc::clone(&chat).handle_submit(submit, tx.clone()));
    let mut frames = Vec::new();
    let ack = next_manual_chat_frame(&mut rx, "chat ack").await;
    assert_eq!(ack["type"], json!("chat_ack"));
    assert_eq!(ack["ok"], json!(true));
    frames.push(ack);

    wait_for_turn_seq(&h, 1).await;
    let (frame_thread, turn_id) = current_turn_binding(&h);
    push_and_wait(
        &mut h,
        frame_turn_started(&frame_thread, &turn_id),
        "turn/started",
    )
    .await;
    let running = next_manual_chat_frame(&mut rx, "chat running").await;
    assert!(is_chat_event(&running, "status"));
    assert_eq!(running["event"]["status"], json!("running"));
    frames.push(running);
    let zero = tokio::time::Instant::now();

    advance_to(zero, Duration::from_secs(100)).await;
    let message_item = "item_native_secret_msg_a2";
    push_and_wait(
        &mut h,
        frame_delta(&frame_thread, &turn_id, message_item, "alpha"),
        "item/agentMessage/delta",
    )
    .await;
    let delta_frame = next_manual_chat_frame(&mut rx, "chat delta at 100").await;
    assert!(is_chat_event(&delta_frame, "delta"));
    assert_eq!(delta_frame["event"]["delta"], json!("alpha"));
    let message_id = delta_frame["event"]["message_id"]
        .as_str()
        .unwrap()
        .to_owned();
    frames.push(delta_frame);

    // Pause at 181 in a separate advance so the old absolute timer has a
    // chance to run, then continue to the 200 tool step.
    advance_to(zero, Duration::from_secs(181)).await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(
        matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ),
        "no terminal frame may appear at 181 before the 180s active turn deadline would have fired"
    );

    advance_to(zero, Duration::from_secs(200)).await;
    let tool_item = "item_native_secret_tool_a2";
    push_and_wait(
        &mut h,
        frame_tool_started(&frame_thread, &turn_id, tool_item),
        "item/started",
    )
    .await;
    let tool_pending = next_manual_chat_frame(&mut rx, "chat tool pending at 200").await;
    let tool_called = next_manual_chat_frame(&mut rx, "chat tool called at 200").await;
    assert!(is_chat_event(&tool_pending, "tool"));
    assert!(is_chat_event(&tool_called, "tool"));
    assert_eq!(tool_pending["event"]["state"], json!("pending"));
    assert_eq!(tool_called["event"]["state"], json!("called"));
    assert_eq!(tool_pending["event"]["name"], json!("command"));
    let tool_id = tool_pending["event"]["tool_call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(tool_called["event"]["tool_call_id"], json!(tool_id));
    assert!(!tool_id.contains("item_native_secret"));
    assert_eq!(tool_pending["event"]["message_id"], json!(message_id));
    frames.push(tool_pending);
    frames.push(tool_called);

    advance_to(zero, Duration::from_secs(300)).await;
    push_and_wait(
        &mut h,
        frame_tool_completed(&frame_thread, &turn_id, tool_item, "completed"),
        "item/completed",
    )
    .await;
    let tool_success = next_manual_chat_frame(&mut rx, "chat tool success at 300").await;
    assert!(is_chat_event(&tool_success, "tool"));
    assert_eq!(tool_success["event"]["state"], json!("succeeded"));
    assert_eq!(tool_success["event"]["tool_call_id"], json!(tool_id));
    frames.push(tool_success);

    advance_to(zero, Duration::from_secs(400)).await;
    push_and_wait(
        &mut h,
        frame_agent_completed(&frame_thread, &turn_id, message_item, "alpha"),
        "item/completed",
    )
    .await;
    let text_frame = next_manual_chat_frame(&mut rx, "chat text at 400").await;
    assert!(is_chat_event(&text_frame, "text"));
    assert_eq!(text_frame["event"]["text"], json!("alpha"));
    assert_eq!(text_frame["event"]["message_id"], json!(message_id));
    frames.push(text_frame);

    advance_to(zero, Duration::from_secs(500)).await;
    push_and_wait(
        &mut h,
        frame_turn_completed(&frame_thread, &turn_id, "completed"),
        "turn/completed",
    )
    .await;
    let terminal = next_manual_chat_frame(&mut rx, "chat terminal at 500").await;
    assert!(is_chat_event(&terminal, "terminal"));
    assert_eq!(terminal["event"]["status"], json!("succeeded"));
    assert_eq!(terminal["event"]["error"], Value::Null);
    frames.push(terminal);
    let joined = with_real_watchdog("chat submit completion", task).await;
    assert!(joined.is_ok());
    drain_chat_frames(&mut rx, &mut frames);

    assert_eq!(
        frames
            .iter()
            .filter(|f| f["type"] == json!("chat_ack"))
            .count(),
        1
    );
    assert_eq!(
        frames.iter().filter(|f| is_chat_event(f, "status")).count(),
        1
    );
    assert_eq!(
        frames
            .iter()
            .filter(|f| is_chat_event(f, "terminal"))
            .count(),
        1
    );
    assert_eq!(
        frames.iter().filter(|f| is_chat_event(f, "delta")).count(),
        1
    );
    assert_eq!(
        frames.iter().filter(|f| is_chat_event(f, "tool")).count(),
        3
    );
    assert_eq!(
        frames.iter().filter(|f| is_chat_event(f, "text")).count(),
        1
    );
    assert!(
        !frames
            .iter()
            .any(|f| is_chat_event(f, "terminal") && f["event"]["status"] == json!("incomplete")),
        "an active turn must not be marked incomplete"
    );
    let serialized = frames
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    for forbidden in [
        frame_thread.as_str(),
        turn_id.as_str(),
        message_item,
        tool_item,
    ] {
        assert!(
            !serialized.contains(forbidden),
            "public chat frames leaked native identifier"
        );
    }
    {
        let st = h.state.lock().unwrap();
        assert_eq!(st.turn_start_requests.len(), 1, "one upstream turn/start");
        assert_eq!(st.turns.len(), 1, "one upstream turn");
    }
    assert!(!adapter.process_exited());
    assert!(!h.transport.is_exited());
    with_real_watchdog("chat shutdown", chat.shutdown()).await;
    assert!(adapter.process_exited());
    assert!(!h.session_root.exists());
    guard.finish().await;
}

#[tokio::test(start_paused = true)]
async fn codex_idle_expiry_is_since_last_event() {
    let guard = inhibit_paused_auto_advance().await;

    // Sliding window across the original 10s absolute deadline, then expiry
    // exactly 10s after the last delivered progress event; cancelling and
    // re-polling must not renew anything.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();

        advance_to(zero, Duration::from_secs(8)).await;
        push_and_wait(
            &mut h,
            frame_delta(&thread, &turn_id, "item_native_secret_b1_msg", "part"),
            "item/agentMessage/delta",
        )
        .await;
        let delta = await_turn_event(&mut turn, "delta at 8")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(delta, AdapterEvent::TextDelta { .. }));

        advance_to(zero, Duration::from_millis(17_999)).await;
        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "at 17.999 after cancellation point").await;
        drop(wait);

        advance_to(zero, Duration::from_secs(18)).await;
        let mut wait = turn.next_event();
        let error = with_real_watchdog("expiry at 18", wait.as_mut())
            .await
            .expect_err("idle expiry must fail closed at exact boundary");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected timeout error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    // No frames at all: still waiting at 9.999s, expired at 10s.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let zero = tokio::time::Instant::now();

        advance_to(zero, Duration::from_millis(9_999)).await;
        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "no-first-frame at 9.999").await;
        drop(wait);

        advance_to(zero, Duration::from_secs(10)).await;
        let mut wait = turn.next_event();
        let error = with_real_watchdog("no-first-frame expiry at 10", wait.as_mut())
            .await
            .expect_err("silent turn must time out at 10");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected no-first-frame error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    // Zero duration means immediate expiry with the same bounded cleanup,
    // even if a valid frame was already broadcast.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::ZERO), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let error = await_turn_event(&mut turn, "zero-duration expiry")
            .await
            .expect_err("zero timeout must expire immediately");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected zero-duration error: {error:?}"
        );
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    // A valid completion accepted at 17.999 still succeeds.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();
        advance_to(zero, Duration::from_secs(8)).await;
        push_and_wait(
            &mut h,
            frame_delta(&thread, &turn_id, "item_native_secret_b1_ok", "ok"),
            "item/agentMessage/delta",
        )
        .await;
        let _ = await_turn_event(&mut turn, "delta before completion")
            .await
            .unwrap()
            .unwrap();
        advance_to(zero, Duration::from_millis(17_999)).await;
        push_and_wait(
            &mut h,
            frame_turn_completed(&thread, &turn_id, "completed"),
            "turn/completed",
        )
        .await;
        let event = await_turn_event(&mut turn, "completion accepted at 17.999")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, AdapterEvent::ExecutionSucceeded { .. }));
        assert_eq!(
            await_turn_event(&mut turn, "accepted turn drained")
                .await
                .unwrap(),
            None
        );
        assert!(matches!(turn.terminal(), Some(TurnStatus::Succeeded)));
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Succeeded));
        assert!(!h.adapter.process_exited());
        shutdown_twice(&h.adapter).await;
        assert!(!h.session_root.exists());
    }

    // A completion broadcast at 18s but not yet accepted cannot rescue expiry:
    // the expiry check happens before parsing the new frame.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();
        advance_to(zero, Duration::from_secs(8)).await;
        push_and_wait(
            &mut h,
            frame_delta(&thread, &turn_id, "item_native_secret_b1_late", "late"),
            "item/agentMessage/delta",
        )
        .await;
        let _ = await_turn_event(&mut turn, "delta before late completion")
            .await
            .unwrap()
            .unwrap();
        advance_to(zero, Duration::from_secs(18)).await;
        push_and_wait(
            &mut h,
            frame_turn_completed(&thread, &turn_id, "completed"),
            "turn/completed",
        )
        .await;
        let mut wait = turn.next_event();
        let error = with_real_watchdog("late completion at 18", wait.as_mut())
            .await
            .expect_err("broadcast completion at boundary must not rescue timeout");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected late completion error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    // A suspended next_event woken by a progress frame at the exact deadline
    // must not accept or renew it; either select branch must converge on
    // timeout without relying on real-clock scheduling.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();
        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "suspended boundary started")
            .await
            .unwrap()
            .unwrap();
        advance_to(zero, Duration::from_secs(8)).await;
        push_and_wait(
            &mut h,
            frame_delta(&thread, &turn_id, "item_native_secret_b1_suspended", "part"),
            "item/agentMessage/delta",
        )
        .await;
        let _ = await_turn_event(&mut turn, "suspended boundary delta at 8")
            .await
            .unwrap()
            .unwrap();

        advance_to(zero, Duration::from_millis(17_999)).await;
        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "suspended wait at 17.999").await;
        advance_to(zero, Duration::from_secs(18)).await;
        push_and_wait(
            &mut h,
            frame_delta(&thread, &turn_id, "item_native_secret_b1_boundary", "late"),
            "item/agentMessage/delta",
        )
        .await;
        let error = with_real_watchdog("suspended boundary frame at 18", wait.as_mut())
            .await
            .expect_err("frame at the exact deadline must not revive the suspended wait");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected suspended boundary error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    // A progress frame delivered to the same suspended wait just before the
    // deadline renews from that delivery sample, then expires exactly one
    // window later.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();
        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "pre-boundary started")
            .await
            .unwrap()
            .unwrap();
        advance_to(zero, Duration::from_secs(8)).await;
        push_and_wait(
            &mut h,
            frame_delta(&thread, &turn_id, "item_native_secret_b1_pre", "first"),
            "item/agentMessage/delta",
        )
        .await;
        let _ = await_turn_event(&mut turn, "pre-boundary delta at 8")
            .await
            .unwrap()
            .unwrap();

        advance_to(zero, Duration::from_millis(17_999)).await;
        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "pre-boundary suspended wait").await;
        push_and_wait(
            &mut h,
            frame_delta(&thread, &turn_id, "item_native_secret_b1_pre2", "second"),
            "item/agentMessage/delta",
        )
        .await;
        let delivered = with_real_watchdog("pre-boundary delivery", wait.as_mut())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(delivered, AdapterEvent::TextDelta { .. }));
        drop(wait);

        advance_to(zero, Duration::from_millis(27_998)).await;
        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "one tick before renewed deadline").await;
        drop(wait);
        advance_to(zero, Duration::from_millis(27_999)).await;
        let mut wait = turn.next_event();
        let error = with_real_watchdog("renewed deadline at 27.999", wait.as_mut())
            .await
            .expect_err("window renewed at delivery must expire one window later");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected renewed deadline error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    guard.finish().await;
}

#[tokio::test(start_paused = true)]
async fn codex_noise_does_not_extend_idle() {
    let guard = inhibit_paused_auto_advance().await;

    // Noise, filtered frames, duplicate starts and silent items never renew
    // the window; the same fixed wait future observes Pending throughout and
    // expires at the original deadline.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let started = await_turn_event(&mut turn, "noise baseline started")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(started, AdapterEvent::ExecutionStarted { .. }));

        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "held wait before noise").await;

        advance_to(zero, Duration::from_secs(2)).await;
        let wrong_thread = json!({
            "jsonrpc": "2.0",
            "method": "item/agentMessage/delta",
            "params": {
                "threadId": "other_native_secret_thread",
                "turnId": turn_id,
                "itemId": "item_native_secret_noise",
                "delta": "wrong thread"
            }
        });
        push_and_wait(&mut h, wrong_thread, "item/agentMessage/delta").await;
        assert_turn_pending(&mut wait, "wrong-thread delta at 2").await;

        advance_to(zero, Duration::from_secs(4)).await;
        let wrong_turn = json!({
            "jsonrpc": "2.0",
            "method": "turn/completed",
            "params": {
                "threadId": thread,
                "turn": {"id": "turn_native_secret_other", "threadId": thread, "status": "completed"}
            }
        });
        push_and_wait(&mut h, wrong_turn, "turn/completed").await;
        assert_turn_pending(&mut wait, "wrong-turn completion at 4").await;

        advance_to(zero, Duration::from_secs(6)).await;
        let missing_item = json!({
            "jsonrpc": "2.0",
            "method": "item/agentMessage/delta",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "delta": "missing item id"
            }
        });
        push_and_wait(&mut h, missing_item, "item/agentMessage/delta").await;
        assert_turn_pending(&mut wait, "missing-itemId delta at 6").await;

        advance_to(zero, Duration::from_secs(7)).await;
        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        assert_turn_pending(&mut wait, "duplicate started at 7").await;

        advance_to(zero, Duration::from_secs(8)).await;
        push_and_wait(
            &mut h,
            frame_marker(&thread, &turn_id, "clouder/test/noise-idle"),
            "clouder/test/noise-idle",
        )
        .await;
        assert_turn_pending(&mut wait, "same-turn unknown notification at 8").await;

        advance_to(zero, Duration::from_secs(9)).await;
        push_and_wait(
            &mut h,
            json!({
                "jsonrpc": "2.0",
                "method": "item/started",
                "params": {
                    "threadId": thread,
                    "turnId": turn_id,
                    "item": {"id": "item_native_secret_no_output", "type": "agentMessage"}
                }
            }),
            "item/started",
        )
        .await;
        assert_turn_pending(&mut wait, "silent item started at 9").await;

        advance_to(zero, Duration::from_secs(10)).await;
        let error = with_real_watchdog("noise expiry at 10", wait.as_mut())
            .await
            .expect_err("noise must not extend the idle window");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected noise timeout error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    // One tool start yields two events; only the actually delivered first
    // event renews the window. The backlog second event delivered after expiry
    // is preserved FIFO but must not restart the expired window.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "two-event baseline started")
            .await
            .unwrap()
            .unwrap();

        advance_to(zero, Duration::from_secs(2)).await;
        push_and_wait(
            &mut h,
            frame_tool_started(&thread, &turn_id, "item_native_secret_backlog_tool"),
            "item/started",
        )
        .await;
        let first = await_turn_event(&mut turn, "first tool event at 2")
            .await
            .unwrap()
            .unwrap();
        let tool_id = match &first {
            AdapterEvent::ToolInputStarted { tool_call_id, .. } => tool_call_id.clone(),
            other => panic!("expected ToolInputStarted, got {other:?}"),
        };

        advance_to(zero, Duration::from_secs(12)).await;
        let second = await_turn_event(&mut turn, "backlog tool event after expiry")
            .await
            .unwrap()
            .unwrap();
        match second {
            AdapterEvent::ToolCalled { tool_call_id, .. } => assert_eq!(tool_call_id, tool_id),
            other => panic!("expected queued ToolCalled, got {other:?}"),
        }
        let mut wait = turn.next_event();
        let error = with_real_watchdog("expiry after backlog delivery", wait.as_mut())
            .await
            .expect_err("delivering the queued second event must not redirect the expired window");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected backlog timeout error: {error:?}"
        );
        drop(wait);
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    // Delaying pickup of the second tool event while the window is still
    // valid makes that delivery time the new baseline for expiry.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "delayed second event started")
            .await
            .unwrap()
            .unwrap();
        advance_to(zero, Duration::from_secs(2)).await;
        push_and_wait(
            &mut h,
            frame_tool_started(&thread, &turn_id, "item_native_secret_delayed_tool"),
            "item/started",
        )
        .await;
        let first = await_turn_event(&mut turn, "first tool event at 2")
            .await
            .unwrap()
            .unwrap();
        let tool_id = match &first {
            AdapterEvent::ToolInputStarted { tool_call_id, .. } => tool_call_id.clone(),
            other => panic!("expected ToolInputStarted, got {other:?}"),
        };

        advance_to(zero, Duration::from_secs(9)).await;
        let second = await_turn_event(&mut turn, "second tool event picked up at 9")
            .await
            .unwrap()
            .unwrap();
        match second {
            AdapterEvent::ToolCalled { tool_call_id, .. } => assert_eq!(tool_call_id, tool_id),
            other => panic!("expected queued ToolCalled, got {other:?}"),
        }
        // Without the second delivery renewal the first baseline would expire
        // at 12; the renewed window lasts until 19.
        advance_to(zero, Duration::from_secs(12)).await;
        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "renewed from second delivery past 12").await;
        drop(wait);
        advance_to(zero, Duration::from_millis(18_999)).await;
        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "one tick before second delivery deadline").await;
        drop(wait);
        advance_to(zero, Duration::from_secs(19)).await;
        let mut wait = turn.next_event();
        let error = with_real_watchdog("second delivery deadline at 19", wait.as_mut())
            .await
            .expect_err("second delivery must define the renewed deadline");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected second delivery timeout error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    guard.finish().await;
}

// A synthetic transport normally ignores write budgets. Capture the deadline
// passed to the actual approval writer so paused time can expose a stale cap.
struct ApprovalWriter {
    inner: Arc<FakeTransport>,
    deadline: Mutex<Option<Instant>>,
}

impl CodexTransport for ApprovalWriter {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn send_with_policy_deadline<'a>(
        &'a self,
        frame: Value,
        policy: clowder_daemon::adapter::StdioWritePolicy,
        deadline: Option<Instant>,
    ) -> AdapterFuture<'a, Result<(), CodexClientError>> {
        if frame.get("method").is_none() {
            *self.deadline.lock().unwrap() = deadline;
        }
        self.inner
            .send_with_policy_deadline(frame, policy, deadline)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        self.inner.shutdown()
    }

    fn stop_blocking(&self) {
        self.inner.stop_blocking();
    }
}

#[tokio::test(start_paused = true)]
async fn codex_approval_write_uses_renewed_idle_deadline() {
    let guard = inhibit_paused_auto_advance().await;
    let work = TempDir::new().unwrap();
    let (_, auth) = make_auth_file(&work);
    let mut config = base_config(&work, script_binary(), auth, Vec::new());
    config.turn_timeout = Duration::from_secs(10);
    config.request_timeout = Duration::from_secs(30);
    let (transport, handle, state) = fake_pair(&config, FakeTurnMode::Manual);
    let writer = Arc::new(ApprovalWriter {
        inner: Arc::clone(&transport),
        deadline: Mutex::new(None),
    });
    let session_root = config.session_root.clone();
    let adapter = CodexAdapter::with_transport(config, writer.clone())
        .await
        .unwrap();
    let h = ManualFixture {
        bypass: adapter.client().subscribe_notifications(),
        adapter,
        transport,
        handle,
        state,
        project: make_project(&work),
        session_root,
    };
    let session = create_manual_session(&h).await;
    let mut turn = open_manual_turn(&h, &session).await;
    let (thread, id) = current_turn_binding(&h);
    let zero = tokio::time::Instant::now();
    advance_to(zero, Duration::from_secs(8)).await;
    h.handle
        .push_inbound(frame_approval(704, &thread, &id, "item-704", "echo ok"));
    let Some(AdapterEvent::PermissionAsked(request)) =
        await_turn_event(&mut turn, "renew approval write deadline")
            .await
            .unwrap()
    else {
        panic!("expected approval request");
    };
    advance_to(zero, Duration::from_secs(16)).await;
    h.adapter
        .reply_permission(&session, &request.id, PermissionDecision::Once, None)
        .await
        .unwrap();
    assert_eq!(
        *writer.deadline.lock().unwrap(),
        Some((zero + Duration::from_secs(18)).into_std())
    );
    advance_to(zero, Duration::from_secs(18)).await;
    let error = await_turn_event(&mut turn, "local reply does not renew idle")
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::Protocol(detail) if detail == "codex turn timed out"));
    assert!(matches!(
        turn.finish(None).status,
        TurnStatus::Incomplete { .. }
    ));
    shutdown_twice(&h.adapter).await;
    guard.finish().await;
}

#[tokio::test(start_paused = true)]
async fn codex_approval_resets_idle_once_then_expires() {
    let guard = inhibit_paused_auto_advance().await;

    // PermissionAsked goes through the de-duplicated pending-approval dequeue
    // path; duplicate requests and late replies never renew or write upstream.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();
        let sent_before = h.handle.sent_frames().len();

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "approval baseline started")
            .await
            .unwrap()
            .unwrap();

        advance_to(zero, Duration::from_secs(8)).await;
        let approval = frame_approval(
            701,
            &thread,
            &turn_id,
            "item_native_secret_approval_b3_one",
            "echo approval-b3-one",
        );
        h.handle.push_inbound(approval.clone());
        let asked = await_turn_event(&mut turn, "approval asked at 8")
            .await
            .unwrap()
            .unwrap();
        let permission_id = match &asked {
            AdapterEvent::PermissionAsked(request) => request.id.clone(),
            other => panic!("expected PermissionAsked, got {other:?}"),
        };
        assert_eq!(h.handle.sent_frames().len(), sent_before, "no auto reply");

        advance_to(zero, Duration::from_secs(15)).await;
        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "before duplicate approval at 15").await;
        h.handle.push_inbound(approval);
        h.handle.push_inbound(frame_marker(
            &thread,
            &turn_id,
            "clouder/test/idle-marker-b3",
        ));
        let _ = wait_bypass_method(&mut h.bypass, "clouder/test/idle-marker-b3").await;
        assert_turn_pending(&mut wait, "after duplicate approval and marker at 15").await;

        advance_to(zero, Duration::from_secs(18)).await;
        let error = with_real_watchdog("approval expiry at 18", wait.as_mut())
            .await
            .expect_err("duplicate approval must not extend the idle window");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected approval timeout error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_eq!(
            h.adapter.get_permission(&thread_id, &permission_id).await,
            Err(AdapterError::InteractionNotPending)
        );
        assert_eq!(
            h.adapter
                .reply_permission(&thread_id, &permission_id, PermissionDecision::Once, None)
                .await,
            Err(AdapterError::InteractionNotPending)
        );
        assert_eq!(
            h.handle.sent_frames().len(),
            sent_before,
            "late click after expiry must not write upstream"
        );
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    // PermissionReplied from a matching serverRequest/resolved goes through
    // the queued-notification delivery path and extends the window across 18s.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();
        let sent_before = h.handle.sent_frames().len();

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "resolved baseline started")
            .await
            .unwrap()
            .unwrap();

        advance_to(zero, Duration::from_secs(8)).await;
        let approval = frame_approval(
            702,
            &thread,
            &turn_id,
            "item_native_secret_approval_b3_two",
            "echo approval-b3-two",
        );
        h.handle.push_inbound(approval);
        let asked = await_turn_event(&mut turn, "approval asked at 8 second case")
            .await
            .unwrap()
            .unwrap();
        let permission_id = match &asked {
            AdapterEvent::PermissionAsked(request) => request.id.clone(),
            other => panic!("expected PermissionAsked, got {other:?}"),
        };

        advance_to(zero, Duration::from_secs(16)).await;
        push_and_wait(
            &mut h,
            frame_resolved(&thread, 702),
            "serverRequest/resolved",
        )
        .await;
        let replied = await_turn_event(&mut turn, "approval resolved at 16")
            .await
            .unwrap()
            .unwrap();
        match &replied {
            AdapterEvent::PermissionReplied {
                request_id, reply, ..
            } => {
                assert_eq!(request_id, &permission_id);
                assert_eq!(reply, "resolved");
            }
            other => panic!("expected PermissionReplied, got {other:?}"),
        }

        advance_to(zero, Duration::from_secs(24)).await;
        push_and_wait(
            &mut h,
            frame_turn_completed(&thread, &turn_id, "completed"),
            "turn/completed",
        )
        .await;
        let succeeded = await_turn_event(&mut turn, "completion after resolved at 24")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(succeeded, AdapterEvent::ExecutionSucceeded { .. }));
        assert_eq!(
            await_turn_event(&mut turn, "resolved turn drained")
                .await
                .unwrap(),
            None
        );
        assert!(matches!(turn.terminal(), Some(TurnStatus::Succeeded)));
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Succeeded));
        assert_eq!(
            h.handle.sent_frames().len(),
            sent_before,
            "upstream settlement and completion require no extra client write"
        );
        assert!(!h.adapter.process_exited());
        assert!(!h.transport.is_exited());
        shutdown_twice(&h.adapter).await;
        assert!(!h.session_root.exists());
    }

    // Approval registered exactly at the deadline cannot be admitted after the
    // post-fetch boundary recheck; the suspended wait converges on timeout
    // without emitting PermissionAsked or auto-replying.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();
        let sent_before = h.handle.sent_frames().len();

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "late approval baseline started")
            .await
            .unwrap()
            .unwrap();

        advance_to(zero, Duration::from_millis(9_999)).await;
        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "wait before boundary approval").await;
        advance_to(zero, Duration::from_secs(10)).await;
        h.handle.push_inbound(frame_approval(
            703,
            &thread,
            &turn_id,
            "item_native_secret_approval_b3_late",
            "echo approval-b3-late",
        ));
        h.handle.push_inbound(frame_marker(
            &thread,
            &turn_id,
            "clouder/test/idle-marker-b3-late",
        ));
        let _ = wait_bypass_method(&mut h.bypass, "clouder/test/idle-marker-b3-late").await;

        let error = with_real_watchdog("late approval expiry at 10", wait.as_mut())
            .await
            .expect_err("approval at the deadline must be rejected by expiry");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected late approval timeout error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        assert_eq!(
            h.handle.sent_frames().len(),
            sent_before,
            "late approval must not write upstream"
        );
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    // The initial expiry check passes and the non-empty approval candidates are
    // already fetched. A shared-state check that completes only after the
    // exact deadline must lead to one post-fetch admission clock sample that
    // rejects the approval: no registration, no PermissionAsked, no auto reply,
    // and the existing timeout cleanup path settles the turn.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();
        let sent_before = h.handle.sent_frames().len();

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "barrier approval baseline started")
            .await
            .unwrap()
            .unwrap();

        advance_to(zero, Duration::from_millis(9_999)).await;
        let barrier = Arc::new(ProgressTestBarrier::new());
        h.adapter
            .install_approval_test_barrier(Arc::clone(&barrier));
        h.handle.push_inbound(frame_approval(
            704,
            &thread,
            &turn_id,
            "item_native_secret_approval_barrier",
            "echo approval-barrier",
        ));
        h.handle.push_inbound(frame_marker(
            &thread,
            &turn_id,
            "clouder/test/idle-marker-approval-barrier",
        ));
        let _ =
            wait_bypass_method(&mut h.bypass, "clouder/test/idle-marker-approval-barrier").await;

        let mut wait = turn.next_event();
        assert_turn_pending(&mut wait, "approval admission barrier at 9.999").await;
        with_real_watchdog("approval admission barrier arrival", barrier.wait_arrived()).await;
        advance_to(zero, Duration::from_secs(10)).await;
        barrier.release();
        let error = with_real_watchdog("barrier approval expiry at 10", wait.as_mut())
            .await
            .expect_err("approval whose admission sample crosses deadline must time out");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected barrier approval timeout error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        assert_eq!(
            h.handle.sent_frames().len(),
            sent_before,
            "rejected approval must not write an automatic reply upstream"
        );
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert_timeout_cleanup(
            &h.adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
    }

    guard.finish().await;
}

#[tokio::test(start_paused = true)]
async fn codex_cleanup_from_other_route_suppresses_stale_backlog_progress() {
    let guard = inhibit_paused_auto_advance().await;

    // Pause between the two events produced by one tool start; a stop request
    // ACK failure completes cleanup on another route and settles the shared
    // coordinator. The next poll must drop the queued ToolCalled instead of
    // delivering it or renewing the idle clock, and project the coordinated
    // Incomplete outcome once.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let turn_handle = turn.turn_handle().clone();
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "cleanup scenario started")
            .await
            .unwrap()
            .unwrap();
        advance_to(zero, Duration::from_secs(2)).await;
        push_and_wait(
            &mut h,
            frame_tool_started(&thread, &turn_id, "item_native_secret_cleanup_tool"),
            "item/started",
        )
        .await;
        let first = await_turn_event(&mut turn, "first tool event before cleanup")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, AdapterEvent::ToolInputStarted { .. }));

        // The fake transport has no process leader, so the stop request ACK
        // failure path retires cleanup as NeedsVerification.
        let stop = with_real_watchdog(
            "stop request cleanup",
            h.adapter.interrupt(&thread_id, &turn_handle),
        )
        .await;
        assert!(stop.is_err(), "ACK failure must fail closed after cleanup");
        assert!(h.adapter.process_exited());
        assert!(h.transport.is_exited());
        assert!(!h.session_root.exists());
        assert_eq!(
            h.handle
                .sent_frames()
                .iter()
                .filter(|frame| {
                    frame.get("method").and_then(Value::as_str) == Some("turn/interrupt")
                })
                .count(),
            1,
            "the stop request must attempt exactly one upstream interrupt"
        );

        // Time is still inside the old idle window; the old implementation
        // would leak ToolCalled and renew here.
        advance_to(zero, Duration::from_secs(5)).await;
        let next = await_turn_event(&mut turn, "post-cleanup poll")
            .await
            .unwrap();
        assert_eq!(
            next, None,
            "cleanup settled by another route must suppress stale progress"
        );
        assert!(
            matches!(
                turn.terminal(),
                Some(TurnStatus::Incomplete { reason }) if reason == "snapshot_unavailable"
            ),
            "coordinator NeedsVerification outcome must settle the turn once"
        );
        assert_eq!(
            await_turn_event(&mut turn, "post-cleanup drained")
                .await
                .unwrap(),
            None
        );
        let result = turn.finish(None);
        assert!(
            matches!(result.status, TurnStatus::Incomplete { reason } if reason == "snapshot_unavailable")
        );
        assert!(
            result.final_texts.is_empty(),
            "no residual progress/model data from stale backlog"
        );
        drain_bypass_closed(&mut h.bypass).await;
        shutdown_twice(&h.adapter).await;
    }

    // Explicit concurrent shutdown also retires the shared scope while the
    // second tool event is queued; the next poll must suppress it.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "shutdown scenario started")
            .await
            .unwrap()
            .unwrap();
        advance_to(zero, Duration::from_secs(2)).await;
        push_and_wait(
            &mut h,
            frame_tool_started(&thread, &turn_id, "item_native_secret_shutdown_tool"),
            "item/started",
        )
        .await;
        let first = await_turn_event(&mut turn, "first tool event before shutdown")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, AdapterEvent::ToolInputStarted { .. }));

        with_real_watchdog("concurrent adapter shutdown", h.adapter.shutdown()).await;
        assert!(h.adapter.process_exited());
        assert!(h.transport.is_exited());
        assert!(!h.session_root.exists());

        advance_to(zero, Duration::from_secs(5)).await;
        let error = with_real_watchdog("post-shutdown poll", turn.next_event())
            .await
            .expect_err("retired running turn must fail closed, not deliver stale progress");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex notification stream closed"),
            "unexpected post-shutdown error: {error:?}"
        );
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        drain_bypass_closed(&mut h.bypass).await;
        shutdown_twice(&h.adapter).await;
    }

    guard.finish().await;
}

// Race barrier regression: a poll observes a healthy/wait directive with the
// second tool event still queued, another route enters Cleaning and pauses
// before retirement or settlement, then the delivery path is released.
// Progress must not commit or renew; the coordinated cleanup outcome must
// settle exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_progress_commit_barrier_waits_for_cleanup_start() {
    // Stop request ACK failure claims Cleaning; pause before its bounded
    // cleanup runs/retires/settles.
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(30)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let turn_handle = turn.turn_handle().clone();
        let (thread, turn_id) = current_turn_binding(&h);

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "barrier cleanup baseline started")
            .await
            .unwrap()
            .unwrap();
        push_and_wait(
            &mut h,
            frame_tool_started(&thread, &turn_id, "item_native_secret_barrier_tool"),
            "item/started",
        )
        .await;
        let first = await_turn_event(&mut turn, "barrier first tool event")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, AdapterEvent::ToolInputStarted { .. }));
        let sent_before = h.handle.sent_frames().len();

        let barrier = Arc::new(ProgressTestBarrier::new());
        h.adapter
            .install_progress_test_barrier(Arc::clone(&barrier));
        let mut poll_task = tokio::spawn(async move {
            let result = turn.next_event().await;
            (turn, result)
        });
        with_real_watchdog("progress commit barrier arrival", barrier.wait_arrived()).await;

        let cleanup_barrier = Arc::new(ProgressTestBarrier::new());
        h.adapter
            .install_cleanup_start_test_barrier(Arc::clone(&cleanup_barrier));
        let adapter = Arc::clone(&h.adapter);
        let stop_session = thread_id.clone();
        let stop_handle = turn_handle.clone();
        let stop_task =
            tokio::spawn(async move { adapter.interrupt(&stop_session, &stop_handle).await });
        with_real_watchdog(
            "cleanup start barrier arrival",
            cleanup_barrier.wait_arrived(),
        )
        .await;

        barrier.release();
        if let Ok(joined) = tokio::time::timeout(Duration::from_millis(150), &mut poll_task).await {
            cleanup_barrier.release();
            let (_, result) = joined.expect("poll task join");
            panic!("cleanup start must block stale progress commit, got {result:?}");
        }
        assert!(
            !h.adapter.process_exited(),
            "cleanup must still be in Cleaning before retirement when delivery is released"
        );
        cleanup_barrier.release();

        let stop_result = with_real_watchdog("stop cleanup settlement", stop_task)
            .await
            .expect("stop task join");
        assert!(
            stop_result.is_err(),
            "ACK failure must fail closed after coordinated cleanup"
        );
        let (mut turn, poll_result) = with_real_watchdog("post-cleanup barrier poll", poll_task)
            .await
            .expect("poll task join");
        assert_eq!(
            poll_result.unwrap(),
            None,
            "cleanup in progress must suppress the queued ToolCalled"
        );
        assert!(
            matches!(
                turn.terminal(),
                Some(TurnStatus::Incomplete { reason }) if reason == "snapshot_unavailable"
            ),
            "coordinated cleanup outcome must settle the turn once"
        );
        assert_eq!(
            await_turn_event(&mut turn, "post-barrier cleanup drained")
                .await
                .unwrap(),
            None
        );
        let result = turn.finish(None);
        assert!(
            matches!(result.status, TurnStatus::Incomplete { reason } if reason == "snapshot_unavailable")
        );
        assert!(
            result.final_texts.is_empty(),
            "no stale backlog progress may reach the turn result"
        );
        let new_frames = h.handle.sent_frames()[sent_before..].to_vec();
        assert_eq!(
            new_frames.len(),
            1,
            "coordinated cleanup writes only its single turn/interrupt request"
        );
        assert_eq!(
            new_frames[0].get("method").and_then(Value::as_str),
            Some("turn/interrupt")
        );
        assert!(h.adapter.process_exited());
        assert!(h.transport.is_exited());
        assert!(!h.session_root.exists());
        drain_bypass_closed(&mut h.bypass).await;
        shutdown_twice(&h.adapter).await;
    }
}

// Explicit concurrent shutdown pauses between coordinator retirement and
// AdapterState.retired; releasing delivery during that gap must still fail
// closed without delivering or renewing stale progress.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_explicit_shutdown_barrier_blocks_stale_progress() {
    {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(30)), false).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (thread, turn_id) = current_turn_binding(&h);

        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let _ = await_turn_event(&mut turn, "barrier shutdown baseline started")
            .await
            .unwrap()
            .unwrap();
        push_and_wait(
            &mut h,
            frame_tool_started(
                &thread,
                &turn_id,
                "item_native_secret_barrier_shutdown_tool",
            ),
            "item/started",
        )
        .await;
        let first = await_turn_event(&mut turn, "barrier shutdown first tool event")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, AdapterEvent::ToolInputStarted { .. }));
        let sent_before = h.handle.sent_frames().len();

        let barrier = Arc::new(ProgressTestBarrier::new());
        h.adapter
            .install_progress_test_barrier(Arc::clone(&barrier));
        let mut poll_task = tokio::spawn(async move {
            let result = turn.next_event().await;
            (turn, result)
        });
        with_real_watchdog("shutdown progress barrier arrival", barrier.wait_arrived()).await;

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        h.adapter.set_retire_test_hook(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        let adapter = Arc::clone(&h.adapter);
        let shutdown_task = tokio::spawn(async move {
            adapter.shutdown().await;
        });
        let entered =
            tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(10)))
                .await
                .expect("shutdown retirement barrier wait");
        assert!(
            entered.is_ok(),
            "explicit shutdown must reach the retirement barrier"
        );

        barrier.release();
        if let Ok(joined) = tokio::time::timeout(Duration::from_millis(150), &mut poll_task).await {
            let _ = release_tx.send(());
            let (_, result) = joined.expect("poll task join");
            panic!("explicit shutdown must block stale progress delivery, got {result:?}");
        }
        release_tx
            .send(())
            .expect("release shutdown retirement barrier");
        drop(release_tx);

        with_real_watchdog("explicit shutdown settle", shutdown_task)
            .await
            .expect("shutdown task join");
        let (turn, poll_result) = with_real_watchdog("post-shutdown barrier poll", poll_task)
            .await
            .expect("poll task join");
        let error = poll_result
            .expect_err("retired running turn must fail closed, not deliver stale progress");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex notification stream closed"),
            "unexpected post-shutdown barrier error: {error:?}"
        );
        assert!(turn.terminal().is_none());
        assert_eq!(
            h.handle.sent_frames().len(),
            sent_before,
            "explicit shutdown must not write an automatic reply or progress frame"
        );
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert!(h.adapter.process_exited());
        assert!(h.transport.is_exited());
        assert!(!h.session_root.exists());
        drain_bypass_closed(&mut h.bypass).await;
        shutdown_twice(&h.adapter).await;
    }
}

#[tokio::test(start_paused = true)]
async fn codex_chat_inner_and_outer_idle_cleanup() {
    use clowder_daemon::adapter::{
        CleanupContext, CleanupOutcome, CleanupScope, with_cleanup_context,
    };

    let guard = inhibit_paused_auto_advance().await;
    let cases = [
        (
            Duration::from_secs(10),
            Duration::from_secs(30),
            Some("stream_error"),
        ),
        (
            Duration::from_secs(30),
            Duration::from_secs(10),
            Some("timeout"),
        ),
        (Duration::from_secs(10), Duration::from_secs(10), None),
    ];
    for (index, (inner, outer, expected_error)) in cases.into_iter().enumerate() {
        let work = TempDir::new().unwrap();
        let cleanup = CleanupContext {
            request: CleanupScope::new(),
            connection: CleanupScope::new(),
        };
        let mut h =
            with_cleanup_context(cleanup.clone(), manual_fixture(&work, Some(inner), false)).await;
        let adapter = Arc::clone(&h.adapter);
        let chat = build_prebuilt_chat(&work, Arc::clone(&adapter), &h.project, Some(outer));
        let (tx, mut rx) = mpsc::unbounded_channel();
        chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
        let submit = codex_submit(
            &format!("req_codex_c1_idle_{index:02}"),
            &format!("clw_codex_c1_idle_{index:02}"),
            &h.project,
            "silent after start",
        );
        let task = tokio::spawn(Arc::clone(&chat).handle_submit(submit, tx.clone()));
        let mut frames = Vec::new();
        let ack = next_manual_chat_frame(&mut rx, "c1 chat ack").await;
        assert_eq!(ack["type"], json!("chat_ack"));
        assert_eq!(ack["ok"], json!(true));
        frames.push(ack);
        wait_for_turn_seq(&h, 1).await;
        let (thread, turn_id) = current_turn_binding(&h);
        push_and_wait(
            &mut h,
            frame_turn_started(&thread, &turn_id),
            "turn/started",
        )
        .await;
        let running = next_manual_chat_frame(&mut rx, "c1 chat running").await;
        assert!(is_chat_event(&running, "status"));
        assert_eq!(running["event"]["status"], json!("running"));
        frames.push(running);
        let zero = tokio::time::Instant::now();

        let first_deadline = inner.min(outer);
        advance_to(zero, first_deadline).await;
        tokio::time::advance(Duration::from_millis(1)).await;
        let joined = with_real_watchdog("c1 chat task terminal", task).await;
        assert!(joined.is_ok());
        drain_chat_frames(&mut rx, &mut frames);

        let terminals: Vec<&Value> = frames
            .iter()
            .filter(|frame| is_chat_event(frame, "terminal"))
            .collect();
        assert_eq!(
            terminals.len(),
            1,
            "exactly one terminal frame for case {index}"
        );
        let terminal = terminals[0];
        assert_eq!(terminal["event"]["status"], json!("incomplete"));
        let error = terminal["event"]["error"].as_str();
        match expected_error {
            Some(expected) => assert_eq!(error, Some(expected), "case {index} error mismatch"),
            None => assert!(
                matches!(error, Some("stream_error" | "timeout")),
                "same-deadline case must map to one of the two timeout errors, got {error:?}"
            ),
        }
        assert!(
            !frames.iter().any(|frame| {
                is_chat_event(frame, "terminal")
                    && matches!(
                        frame["event"]["status"].as_str(),
                        Some("succeeded" | "interrupted")
                    )
            }),
            "no success or interrupted terminal may appear in case {index}"
        );
        assert!(
            !h.handle
                .sent_frames()
                .iter()
                .any(|frame| frame.get("method").and_then(Value::as_str) == Some("turn/interrupt")),
            "idle timeout must not auto-send turn/interrupt"
        );
        // finish() starts background cleanup on outer timeout. Observe that
        // owner without initiating a shutdown that could mask missing cleanup.
        assert!(adapter.process_exited());
        for scope in [&cleanup.request, &cleanup.connection] {
            let outcomes = with_real_watchdog("c1 background cleanup", scope.wait_all()).await;
            assert_eq!(outcomes, [CleanupOutcome::ok("codex_shutdown")]);
            assert_eq!(scope.record_count(), 0);
        }
        assert_timeout_cleanup(
            &adapter,
            &h.transport,
            &mut h.bypass,
            &h.project,
            &h.session_root,
        )
        .await;
        with_real_watchdog("c1 chat shutdown", chat.shutdown()).await;
    }
    guard.finish().await;
}

#[tokio::test(start_paused = true)]
async fn codex_idle_timeout_preserves_recovery_expectation() {
    let guard = inhibit_paused_auto_advance().await;
    for persistent in [false, true] {
        let work = TempDir::new().unwrap();
        let mut h = manual_fixture(&work, Some(Duration::from_secs(10)), persistent).await;
        let thread_id = create_manual_session(&h).await;
        let mut turn = open_manual_turn(&h, &thread_id).await;
        let (_, turn_id) = current_turn_binding(&h);
        let zero = tokio::time::Instant::now();

        let store = FileRecoveryExpectationStore::new(h.session_root.join("recovery")).unwrap();
        let before = store
            .load(&thread_id)
            .unwrap()
            .expect("open_turn must persist a recovery expectation");
        assert_eq!(before.turn_ids, vec![turn_id.clone()]);

        advance_to(zero, Duration::from_secs(10)).await;
        let mut wait = turn.next_event();
        let error = with_real_watchdog("recovery idle expiry", wait.as_mut())
            .await
            .expect_err("idle timeout must fail closed");
        assert!(
            matches!(&error, AdapterError::Protocol(detail) if detail == "codex turn timed out"),
            "unexpected recovery timeout error: {error:?}"
        );
        drop(wait);
        assert!(turn.terminal().is_none());
        let result = turn.finish(None);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));

        assert!(h.adapter.process_exited());
        assert!(h.transport.is_exited());
        assert_old_adapter_rejects_new_turn(&h.adapter, &h.project).await;
        drain_bypass_closed(&mut h.bypass).await;
        shutdown_twice(&h.adapter).await;
        {
            let st = h.state.lock().unwrap();
            assert_eq!(st.turn_start_requests.len(), 1, "no replayed turn/start");
            assert_eq!(st.turns.len(), 1, "exactly one started turn");
            assert!(st.resume_requests.is_empty(), "no automatic thread/resume");
            assert!(
                st.turns_list_requests.is_empty(),
                "timeout must not trigger automatic recovery replay"
            );
        }
        let root = h.session_root.clone();
        let transport = Arc::clone(&h.transport);
        let after_thread = thread_id.clone();
        let after_turn = turn_id.clone();
        drop(h);
        assert!(transport.is_exited());
        if persistent {
            assert!(root.exists(), "persistent session root must be retained");
            let store = FileRecoveryExpectationStore::new(root.join("recovery")).unwrap();
            let after = store
                .load(&after_thread)
                .unwrap()
                .expect("persistent recovery expectation must be retained");
            assert_eq!(after.turn_ids.len(), 1);
            assert_eq!(after.turn_ids[0], after_turn);
            assert_eq!(after, before);
        } else {
            assert!(
                !root.exists(),
                "temporary session root must be removed after idle cleanup"
            );
        }
    }
    guard.finish().await;
}

#[tokio::test]
async fn codex_process_shutdown_timeout_and_abnormal_exit_cleanup() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);

    // Normal bounded shutdown kills and reaps the process and cleans its dir.
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(
        &work,
        script.clone(),
        auth.clone(),
        vec!["--fake-behavior=text".into()],
    );
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    assert!(pid_alive(pid));
    let env = adapter.session_environment().clone();
    adapter.probe_directory(work.path()).await.unwrap();
    adapter.shutdown().await;
    assert!(adapter.process_exited());
    assert!(!pid_alive(pid), "shutdown must reap the app-server process");
    assert!(!env.session_root.exists());

    // Request timeout closes the process/session within bounded cleanup.
    let mut timeout_config = base_config(
        &work,
        script.clone(),
        auth.clone(),
        vec!["--fake-behavior=hang-model-list".into()],
    );
    timeout_config.request_timeout = Duration::from_millis(250);
    let timeout_adapter = CodexAdapter::launch(timeout_config).await.unwrap();
    let timeout_pid = timeout_adapter.child_pid().expect("child pid");
    let timeout_env = timeout_adapter.session_environment().clone();
    let error = timeout_adapter
        .probe_directory(work.path())
        .await
        .unwrap_err();
    assert!(
        matches!(error, AdapterError::Protocol(_)),
        "timeout must fail closed as protocol error: {error:?}"
    );
    assert!(!error.to_string().contains("CODEX_STDERR_SECRET_MARKER"));
    assert!(timeout_adapter.process_exited());
    assert!(
        !pid_alive(timeout_pid),
        "timeout must clean up the child process"
    );
    assert!(!timeout_env.session_root.exists());

    // Abnormal child exit is observed and cleaned fail-closed.
    let mut crash_config = base_config(
        &work,
        script,
        auth,
        vec!["--fake-behavior=crash-model-list".into()],
    );
    crash_config.request_timeout = Duration::from_secs(2);
    let crash_adapter = CodexAdapter::launch(crash_config).await.unwrap();
    let crash_pid = crash_adapter.child_pid().expect("child pid");
    let crash_env = crash_adapter.session_environment().clone();
    let error = crash_adapter
        .probe_directory(work.path())
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("CODEX_STDERR_SECRET_MARKER"));
    assert!(crash_adapter.process_exited());
    assert!(
        !pid_alive(crash_pid),
        "abnormal exit must not leave a process"
    );
    assert!(!crash_env.session_root.exists());
}

#[tokio::test]
async fn codex_active_turn_timeout_cleanup_and_next_round_isolation() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let mut config = base_config(
        &work,
        script.clone(),
        auth.clone(),
        vec!["--fake-behavior=silent-turn".into()],
    );
    config.request_timeout = Duration::from_secs(2);
    config.turn_timeout = Duration::from_millis(300);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    let env = adapter.session_environment().clone();
    assert!(env.session_root.exists());
    let chat = build_prebuilt_chat(&work, Arc::clone(&adapter), &project, None);
    let request_id = "req_codex_turn_timeout";
    let frames = collect_chat_after_task(
        &chat,
        codex_submit(request_id, "clw_codex_timeout_1", &project, "silent"),
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(
        single_terminal_for_request(&frames, request_id)["event"]["status"],
        json!("incomplete")
    );
    assert!(adapter.process_exited());
    wait_pid_gone(pid);
    assert!(
        !env.session_root.exists(),
        "active turn timeout must delete the session directory"
    );
    assert_old_adapter_rejects_new_turn(&adapter, &project).await;
    chat.shutdown().await;
    run_next_round_text_turn(&work, &script, &auth, &project).await;
}

#[tokio::test]
async fn codex_finish_without_terminal_and_chat_timeout_finish_cleanup() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");

    for incomplete_reason in [None, Some("cancelled".to_owned())] {
        let mut config = base_config(
            &work,
            script.clone(),
            auth.clone(),
            vec!["--fake-behavior=silent-turn".into()],
        );
        config.turn_timeout = Duration::from_secs(60);
        let adapter = CodexAdapter::launch(config).await.unwrap();
        let pid = adapter.child_pid().expect("child pid");
        let env = adapter.session_environment().clone();
        adapter.probe_directory(&project).await.unwrap();
        let session = adapter
            .create_session(SessionCreateRequest {
                directory: project.clone(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                config_options: Vec::new(),
                mcp_injection: None,
            })
            .await
            .unwrap();
        let turn = adapter
            .open_turn(
                &session.info.id,
                TurnRequest {
                    bot_prompt: None,
                    text: "finish without terminal".into(),
                    model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                    effort: Some("low".into()),
                    config_options: Vec::new(),
                },
            )
            .await
            .unwrap();
        let reason = incomplete_reason.clone();
        let result = turn.finish(incomplete_reason);
        assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
        assert!(adapter.process_exited());
        wait_pid_gone(pid);
        assert!(
            !env.session_root.exists(),
            "finish({reason:?}) must remove the session directory"
        );
        assert_old_adapter_rejects_new_turn(&adapter, &project).await;
        adapter.shutdown().await;
    }

    // ChatService outer timeout publishes incomplete and then calls
    // turn.finish(None); that finish path must still clean process + dir.
    let mut config = base_config(
        &work,
        script.clone(),
        auth.clone(),
        vec!["--fake-behavior=silent-turn".into()],
    );
    config.turn_timeout = Duration::from_secs(60);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    let env = adapter.session_environment().clone();
    let chat = build_prebuilt_chat(
        &work,
        Arc::clone(&adapter),
        &project,
        Some(Duration::from_millis(150)),
    );
    let request_id = "req_codex_chat_timeout";
    let frames = collect_chat_after_task(
        &chat,
        codex_submit(request_id, "clw_codex_outer_timeout_1", &project, "silent"),
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(
        single_terminal_for_request(&frames, request_id)["event"]["status"],
        json!("incomplete")
    );
    assert!(adapter.process_exited());
    wait_pid_gone(pid);
    assert!(
        !env.session_root.exists(),
        "ChatService outer timeout finish(None) must remove the session directory"
    );
    assert_old_adapter_rejects_new_turn(&adapter, &project).await;
    chat.shutdown().await;
    run_next_round_text_turn(&work, &script, &auth, &project).await;
}

#[tokio::test]
async fn codex_active_turn_abnormal_exit_and_notification_lag_cleanup() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    for behavior in ["crash-during-turn", "flood-turn"] {
        let mut config = base_config(
            &work,
            script.clone(),
            auth.clone(),
            vec![format!("--fake-behavior={behavior}")],
        );
        config.request_timeout = Duration::from_secs(2);
        config.turn_timeout = Duration::from_secs(5);
        let adapter = CodexAdapter::launch(config).await.unwrap();
        let pid = adapter.child_pid().expect("child pid");
        let env = adapter.session_environment().clone();
        let chat = build_prebuilt_chat(&work, Arc::clone(&adapter), &project, None);
        let request_id = format!("req_codex_{behavior}");
        let frames = collect_chat_after_task(
            &chat,
            codex_submit(
                &request_id,
                &format!("clw_codex_{behavior}"),
                &project,
                "abnormal",
            ),
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(
            single_terminal_for_request(&frames, &request_id)["event"]["status"],
            json!("incomplete"),
            "behavior {behavior} must publish incomplete"
        );
        assert!(adapter.process_exited());
        wait_pid_gone(pid);
        assert!(
            !env.session_root.exists(),
            "behavior {behavior} must delete the session directory"
        );
        assert_old_adapter_rejects_new_turn(&adapter, &project).await;
        chat.shutdown().await;
    }
    run_next_round_text_turn(&work, &script, &auth, &project).await;
}

#[tokio::test]
async fn codex_notification_lag_is_reported_and_cleans_up() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let mut config = base_config(
        &work,
        script,
        auth,
        vec!["--fake-behavior=flood-turn".into()],
    );
    config.request_timeout = Duration::from_secs(2);
    config.turn_timeout = Duration::from_secs(5);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    let env = adapter.session_environment().clone();
    adapter.probe_directory(&project).await.unwrap();
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let mut turn = adapter
        .open_turn(
            &session.info.id,
            TurnRequest {
                bot_prompt: None,
                text: "flood".into(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                effort: Some("low".into()),
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    let error = turn.next_event().await.unwrap_err();
    match &error {
        AdapterError::Protocol(detail) => {
            assert!(
                detail.contains("lagged"),
                "expected notification lag failure, got {detail}"
            );
        }
        other => panic!("unexpected lag error: {other:?}"),
    }
    assert!(adapter.process_exited());
    wait_pid_gone(pid);
    assert!(!env.session_root.exists());
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert_old_adapter_rejects_new_turn(&adapter, &project).await;
    adapter.shutdown().await;
}

#[tokio::test]
async fn codex_launch_cancel_and_direct_adapter_drop_cleanup() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");

    // Cancel a launch blocked in initialize: future drop must stop/reap the
    // process and remove the session directory.
    let mut config = base_config(
        &work,
        script.clone(),
        auth.clone(),
        vec!["--fake-behavior=hang-initialize".into()],
    );
    config.request_timeout = Duration::from_secs(30);
    let session_root = config.session_root.clone();
    let launch_task = tokio::spawn(CodexAdapter::launch(config));
    let pid_path = session_root.join("pid");
    let deadline = Instant::now() + Duration::from_secs(3);
    let pid = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "hang-initialize process did not publish its pid"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(pid_alive(pid));
    launch_task.abort();
    let cancelled = launch_task.await;
    assert!(cancelled.is_err(), "launch task must be cancelled");
    wait_pid_gone(pid);
    assert!(
        !session_root.exists(),
        "cancelled launch must delete only its session directory"
    );

    // Successful launch dropped without explicit shutdown: process first,
    // controlled directory second.
    let config = base_config(&work, script, auth, vec!["--fake-behavior=text".into()]);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    let env = adapter.session_environment().clone();
    assert!(pid_alive(pid));
    assert!(env.session_root.exists());
    drop(adapter);
    wait_pid_gone(pid);
    assert!(
        !env.session_root.exists(),
        "direct adapter drop must delete its session directory"
    );
}

#[tokio::test]
async fn codex_simultaneous_timeout_and_mid_cleanup_cancel_reaps_without_stall() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");

    // Inner adapter deadline and outer ChatService timeout both 200ms; the
    // child ignores SIGTERM and stdin EOF so graceful shutdown takes ~2.2s.
    let mut config = base_config(
        &work,
        script.clone(),
        auth.clone(),
        vec!["--fake-behavior=ignore-sigterm-silent-turn".into()],
    );
    config.request_timeout = Duration::from_secs(2);
    config.turn_timeout = Duration::from_millis(200);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    let env = adapter.session_environment().clone();
    let chat = build_prebuilt_chat(
        &work,
        Arc::clone(&adapter),
        &project,
        Some(Duration::from_millis(200)),
    );
    let started = Instant::now();
    let request_id = "req_codex_simultaneous_timeout";
    let frames = collect_chat_after_task(
        &chat,
        codex_submit(
            request_id,
            "clw_codex_simultaneous_1",
            &project,
            "simultaneous timeout",
        ),
        Duration::from_secs(10),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(
        single_terminal_for_request(&frames, request_id)["event"]["status"],
        json!("incomplete")
    );
    assert!(adapter.process_exited());
    wait_pid_gone(pid);
    assert!(
        !env.session_root.exists(),
        "simultaneous timeout must delete session_root"
    );
    let cleanup_start = Instant::now();
    chat.shutdown().await;
    let session_root = env.session_root.clone();
    drop(adapter);
    let cleanup_elapsed = cleanup_start.elapsed();
    assert!(
        !session_root.exists(),
        "later shutdown/drop must not resurrect or leave session_root"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "simultaneous timeout cleanup must stay bounded (got {elapsed:?})"
    );
    assert!(
        cleanup_elapsed < Duration::from_secs(3),
        "later shutdown/drop must stay bounded (got {cleanup_elapsed:?})"
    );
    assert!(
        elapsed + cleanup_elapsed < Duration::from_millis(3500),
        "simultaneous timeout + later shutdown/drop total must stay under 3.5s (got {:?})",
        elapsed + cleanup_elapsed
    );

    // Cancel next_event() while cleanup_fail_closed is in its graceful
    // SIGTERM grace period; finish(None) must complete the real reap + cleanup.
    let mut config = base_config(
        &work,
        script,
        auth,
        vec!["--fake-behavior=ignore-sigterm-silent-turn".into()],
    );
    config.request_timeout = Duration::from_secs(2);
    config.turn_timeout = Duration::from_millis(200);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    let env = adapter.session_environment().clone();
    adapter.probe_directory(&project).await.unwrap();
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let mut turn = adapter
        .open_turn(
            &session.info.id,
            TurnRequest {
                bot_prompt: None,
                text: "cancel during cleanup".into(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                effort: Some("low".into()),
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    let outer_cancel = tokio::time::timeout(Duration::from_millis(300), turn.next_event()).await;
    assert!(
        outer_cancel.is_err(),
        "next_event must be cancelled while cleanup is still waiting for reap"
    );
    let finish_start = Instant::now();
    let result = turn.finish(None);
    let finish_elapsed = finish_start.elapsed();
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert!(adapter.process_exited());
    wait_pid_gone(pid);
    assert!(
        !env.session_root.exists(),
        "finish(None) after cancelled cleanup must delete session_root"
    );
    let post_start = Instant::now();
    adapter.shutdown().await;
    let last_arc = adapter;
    drop(last_arc);
    let post_elapsed = post_start.elapsed();
    assert!(
        finish_elapsed < Duration::from_secs(3),
        "finish(None) must wait for real reap without Condvar stall (got {finish_elapsed:?})"
    );
    assert!(
        post_elapsed < Duration::from_secs(3),
        "subsequent shutdown/drop must be bounded (got {post_elapsed:?})"
    );
    assert!(
        finish_elapsed + post_elapsed < Duration::from_millis(3500),
        "finish(None) + subsequent shutdown/drop total must stay under 3.5s (got {:?})",
        finish_elapsed + post_elapsed
    );
}

#[tokio::test]
async fn codex_open_turn_cancel_and_turn_drop_cleanup() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");

    // Future waiting for turn/start response is cancelled: Drop guard must
    // fail-closed stop/reap and remove the session directory.
    let mut config = base_config(
        &work,
        script.clone(),
        auth.clone(),
        vec!["--fake-behavior=hang-turn-start".into()],
    );
    config.request_timeout = Duration::from_secs(30);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    let env = adapter.session_environment().clone();
    adapter.probe_directory(&project).await.unwrap();
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let native_session_id = session.info.id.clone();
    let open_task = {
        let adapter = Arc::clone(&adapter);
        tokio::spawn(async move {
            adapter
                .open_turn(
                    &native_session_id,
                    TurnRequest {
                        bot_prompt: None,
                        text: "cancelled open_turn".into(),
                        model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                        effort: Some("low".into()),
                        config_options: Vec::new(),
                    },
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    open_task.abort();
    let cancelled = open_task.await;
    assert!(cancelled.is_err(), "open_turn task must be cancelled");
    assert!(adapter.process_exited());
    wait_pid_gone(pid);
    assert!(
        !env.session_root.exists(),
        "cancelled open_turn must delete session_root"
    );
    assert_old_adapter_rejects_new_turn(&adapter, &project).await;
    adapter.shutdown().await;

    // Dropping CodexTurn without finish must also stop/reap + cleanup.
    let mut config = base_config(
        &work,
        script,
        auth,
        vec!["--fake-behavior=silent-turn".into()],
    );
    config.turn_timeout = Duration::from_secs(60);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    let env = adapter.session_environment().clone();
    adapter.probe_directory(&project).await.unwrap();
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let turn = adapter
        .open_turn(
            &session.info.id,
            TurnRequest {
                bot_prompt: None,
                text: "dropped turn".into(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                effort: Some("low".into()),
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert!(pid_alive(pid));
    drop(turn);
    assert!(adapter.process_exited());
    wait_pid_gone(pid);
    assert!(
        !env.session_root.exists(),
        "dropping unfinished CodexTurn must delete session_root"
    );
    assert_old_adapter_rejects_new_turn(&adapter, &project).await;
    adapter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_client_closed_request_and_bounded_queue_overflow_fail_closed() {
    // Malformed frame closes transport; subsequent request fails immediately
    // without writing to the pipe or waiting for request_timeout.
    let (transport, handle) = FakeTransport::new();
    let client = Arc::new(CodexClient::new(
        transport,
        Duration::from_secs(5),
        ApprovalFailClosedPolicy::Decline,
    ));
    handle.push_inbound(json!(["not-an-object"]));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !client.process_exited() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(client.process_exited(), "Malformed must stop transport");
    let sent_before = handle.sent_frames().len();
    let close_start = Instant::now();
    let error = client.request("after-close", None).await.unwrap_err();
    assert!(
        matches!(error, CodexClientError::Malformed),
        "closed request must fail with recorded close reason: {error:?}"
    );
    assert!(
        close_start.elapsed() < Duration::from_millis(250),
        "closed request must fail immediately, not after timeout"
    );
    assert_eq!(
        handle.sent_frames().len(),
        sent_before,
        "closed request must not write a frame"
    );

    // Block dispatcher on a server-request response while filling the bounded
    // 1024-frame inbound queue: Overflow must stop transport and fail pending.
    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let entered_responder = Arc::clone(&entered);
    let release_responder = Arc::clone(&release);
    let (transport, handle) = FakeTransport::with_responder(move |frame, handle| {
        let method = frame.get("method").and_then(Value::as_str);
        if method == Some("trigger") {
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "id": 77,
                "method": "item/tool/requestUserInput",
                "params": {}
            }));
        } else if method.is_none() && frame.get("id") == Some(&json!(77)) {
            {
                let (lock, ready) = &*entered_responder;
                *lock.lock().unwrap() = true;
                ready.notify_all();
            }
            let (lock, ready) = &*release_responder;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = ready.wait(guard).unwrap();
            }
        }
    });
    let client = Arc::new(CodexClient::new(
        transport,
        Duration::from_secs(5),
        ApprovalFailClosedPolicy::Decline,
    ));
    let requesting = Arc::clone(&client);
    let request_task = tokio::spawn(async move { requesting.request("trigger", None).await });
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if *entered.0.lock().unwrap() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dispatcher did not enter blocked server-request response"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for index in 0..1100u64 {
        handle.push_inbound(json!({
            "jsonrpc": "2.0",
            "method": "thread/settings/updated",
            "params": {"seq": index}
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while !client.process_exited() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        client.process_exited(),
        "bounded queue overflow must stop transport"
    );
    {
        let (lock, ready) = &*release;
        *lock.lock().unwrap() = true;
        ready.notify_all();
    }
    let error = request_task.await.unwrap().unwrap_err();
    assert!(
        matches!(error, CodexClientError::Overflow),
        "overflow must fail pending request closed: {error:?}"
    );
}

#[tokio::test]
async fn codex_adopt_and_recovery_wired_with_109_interrupt_fail_closed() {
    let work = TempDir::new().unwrap();
    let (adapter, frame_handle, state, project) =
        prepare_fake_adapter(&work, FakeTurnMode::Text, |_| {}).await;
    adapter.probe_directory(&project).await.unwrap();
    let model = ModelSelection::new("codex", "gpt-6.3-astra", "default");
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    // Same-process adopt remains compatible without network.
    let same = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: session.info.id.clone(),
            directory: project.clone(),
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    assert_eq!(same, Some(expected_codex_capabilities()));
    assert!(
        same.as_ref()
            .is_some_and(|caps| caps.supports_history_replay)
    );

    let wrong_model = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: session.info.id.clone(),
            directory: project.clone(),
            model: ModelSelection::new("codex", "gpt-6.2-sol", "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        wrong_model,
        AdapterError::SessionBindingChanged(_)
    ));

    let other_project = work.path().join("other-project");
    std::fs::create_dir_all(&other_project).unwrap();
    let other_project = std::fs::canonicalize(other_project).unwrap();
    let wrong_directory = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: session.info.id.clone(),
            directory: other_project,
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        wrong_directory,
        AdapterError::SessionBindingChanged(_)
    ));

    let unknown = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: "thr_unknown_native".into(),
            directory: project.clone(),
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(unknown, AdapterError::SessionNotOwned(_)),
        "unknown cross-process thread must map to session_mapping_missing: {unknown:?}"
    );

    // Real public adapter recovery path over the core client: one completed
    // turn, persisted expectation, resume + paged history, unique result.
    let run = run_turn(
        &adapter,
        &session.info.id,
        "gpt-6.3-astra",
        "default",
        None,
        "recover me",
    )
    .await;
    assert!(matches!(run.status, TurnStatus::Succeeded));
    let handle = NativeTurnHandle::new(run.turn_id.clone());
    let recovered = adapter
        .recover_turn(&session.info.id, &handle)
        .await
        .expect("completed turn must recover through the adapter");
    assert!(matches!(recovered.status, TurnStatus::Succeeded));
    assert_eq!(recovered.session_id, session.info.id);
    assert_eq!(recovered.inbox_id, run.turn_id);
    assert_eq!(recovered.final_texts.last().unwrap().text, "alpha");
    {
        let st = state.lock().unwrap();
        let resume = st.resume_requests.last().expect("resume request");
        assert_eq!(resume.pointer("/params/excludeTurns"), Some(&json!(true)));
        assert!(resume.pointer("/params/path").is_none());
        assert!(resume.pointer("/params/cwd").is_none());
        assert!(resume.pointer("/params/model").is_none());
    }

    // Metadata/turn labels alone cannot prove an unknown handle completes.
    let unknown_handle = NativeTurnHandle::new("native-turn-handle-secret");
    let recover_unknown = adapter
        .recover_turn(&session.info.id, &unknown_handle)
        .await
        .unwrap_err();
    assert!(matches!(recover_unknown, AdapterError::Unsupported(_)));

    // #109: an already-terminal completed turn is inactive (Ok(false), zero
    // upstream turn/interrupt requests); interrupt is now advertised.
    let interrupt = adapter
        .interrupt(&session.info.id, &handle)
        .await
        .expect("completed turn interrupt must return inactive");
    assert!(!interrupt);
    assert!(
        !frame_handle
            .sent_frames()
            .iter()
            .any(|frame| { frame.get("method").and_then(Value::as_str) == Some("turn/interrupt") }),
        "terminal turn interrupt must not send an upstream request"
    );
    assert!(adapter.capabilities().supports_interrupt);
    assert!(adapter.capabilities().supports_history_replay);
    assert!(!adapter.capabilities().supports_steer);
    assert!(!adapter.capabilities().supports_config_options);
    assert!(!adapter.capabilities().supports_permission_reject_message);
    adapter.shutdown().await;
}

#[tokio::test]
async fn codex_unknown_server_request_is_fail_closed_without_state_change() {
    let work = TempDir::new().unwrap();
    let (adapter, handle, _state, project) =
        prepare_fake_adapter(&work, FakeTurnMode::Text, |_| {}).await;
    let before = adapter.probe_directory(&project).await.unwrap();
    let before_models: Vec<String> = before.models.iter().map(|model| model.id.clone()).collect();
    let client = adapter.client();
    let seen_before = client.server_requests_seen();
    handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "id": 77,
        "method": "item/tool/requestUserInput",
        "params": {"threadId": "thr_native_secret_001", "question": "must not be answered"}
    }));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut response = None;
    while Instant::now() < deadline {
        if let Some(frame) = handle
            .sent_frames()
            .into_iter()
            .find(|frame| frame.get("id") == Some(&json!(77)) && frame.get("method").is_none())
        {
            response = Some(frame);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let response = response.expect("fail-closed server-request response");
    assert_eq!(
        response.pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert!(response.get("result").is_none());
    assert_eq!(client.server_requests_seen(), seen_before + 1);
    let after = adapter.probe_directory(&project).await.unwrap();
    assert_eq!(
        after
            .models
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>(),
        before_models
    );
    assert_eq!(after.capabilities, Some(expected_codex_capabilities()));
    adapter.shutdown().await;
}

#[tokio::test]
async fn codex_empty_reasoning_effort_field_fails_closed() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let config = base_config(&work, script_binary(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let codex_home = session_root.join("codex-home");
    let transport = {
        let (transport, _handle) = FakeTransport::with_responder(move |frame, handle| {
            let method = frame.get("method").and_then(Value::as_str);
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            if method == Some("initialize") {
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"codexHome": codex_home.to_string_lossy()}
                }));
            } else if method == Some("model/list") {
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "data": [{
                            "id": "gpt-6.3-astra",
                            "displayName": "Astra",
                            "supportedReasoningEfforts": []
                        }],
                        "nextCursor": null
                    }
                }));
            }
        });
        transport
    };
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    let error = adapter.probe_directory(&project).await.unwrap_err();
    assert!(matches!(error, AdapterError::Protocol(_)));
    assert!(adapter.process_exited());
    assert!(!session_root.exists());
}

#[tokio::test]
async fn codex_factory_rejects_dangerous_launch_arguments() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let registry = AdapterRegistry::with_builtin_tools();
    let factory = registry.get("codex").expect("codex factory");
    for forbidden in [
        "--listen=0.0.0.0:8080",
        "--config=/tmp/codex.toml",
        "--dangerously-bypass-approvals-and-sandbox",
        "--yolo",
        "--sandbox=danger-full-access",
        "--ask-for-approval=never",
    ] {
        let def = InstanceDef {
            id: "codex-work".into(),
            tool: "codex".into(),
            binary: write_fake_codex_script(work.path(), "codex-cli 0.179.0"),
            args: vec![forbidden.into()],
            env_allowlist: Vec::new(),
            config_sources: vec![ConfigSource {
                kind: ConfigSourceKind::CodexAuthReadOnlyMount,
                path: Some(auth.clone()),
                endpoint: None,
            }],
            root: work.path().join("root"),
            allowed_directories: vec![std::fs::canonicalize(work.path()).unwrap()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: None,
        };
        let options = AdapterLaunchOptions::default();
        let error = factory
            .launch(AdapterLaunchRequest {
                def: &def,
                purpose: clowder_daemon::adapter::AdapterPurpose::Probe,
                model: None,
                session_id: None,
                launch_options: &options,
            })
            .await
            .err()
            .expect("dangerous argument must fail closed");
        assert!(
            matches!(error, AdapterError::Unsupported(_)),
            "argument {forbidden} must be rejected before spawn: {error:?}"
        );
    }
}

#[tokio::test]
async fn codex_registry_factory_registers_real_codex_with_per_session_policy() {
    let registry = AdapterRegistry::with_builtin_tools();
    let factory = registry.get("codex").expect("codex registered");
    assert_eq!(factory.tool_label(), "Codex");
    assert_eq!(factory.process_policy(), ProcessLifecyclePolicy::PerSession);
    assert!(!factory.is_available(&InstanceDef {
        id: "missing".into(),
        tool: "codex".into(),
        binary: PathBuf::from("/nonexistent/codex"),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        root: PathBuf::from("/tmp"),
        allowed_directories: Vec::new(),
        allowed_git_metadata_roots: Vec::new(),
        system_account: None,
    }));
}

// ---------- Real Codex 0.179.0 verification (ignored: requires local login) ----------

fn which_codex() -> PathBuf {
    if let Some(binary) = std::env::var_os("CODEX_BIN") {
        return PathBuf::from(binary);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("codex");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("codex")
}

fn host_auth_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".codex").join("auth.json"))
        .expect("HOME must be set for the real login gate")
}

fn real_config(
    work: &TempDir,
    auth: &Path,
    approval_policy: &str,
    server_request_policy: ApprovalFailClosedPolicy,
) -> CodexInstanceConfig {
    let base_root = work.path().join("real-root");
    std::fs::create_dir_all(&base_root).unwrap();
    let base_root = std::fs::canonicalize(base_root).unwrap();
    let session_root = base_root.join(format!("session-real-{}", unique_suffix()));
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let mut config = CodexInstanceConfig::new(
        "codex-real",
        which_codex(),
        base_root,
        session_root,
        vec![allowed],
        Some(auth.to_path_buf()),
    );
    config.approval_policy = approval_policy.to_owned();
    config.server_request_policy = server_request_policy;
    config.request_timeout = Duration::from_secs(90);
    config.turn_timeout = Duration::from_secs(240);
    config
}

fn metadata_fingerprint(path: &Path) -> (u64, u32, Option<std::time::SystemTime>) {
    let meta = std::fs::metadata(path).expect("auth metadata");
    (
        meta.len(),
        meta.permissions().mode() & 0o777,
        meta.modified().ok(),
    )
}

#[tokio::test]
#[ignore = "requires local codex-cli 0.179.0 and host ChatGPT login"]
async fn codex_real_0_179_0_initialize_thread_turn_pagination_and_isolated_home() {
    let work = TempDir::new().unwrap();
    let project = make_project(&work);
    let auth = host_auth_path();
    assert!(
        auth.is_file(),
        "host auth.json is required for the login gate"
    );
    let auth_before = metadata_fingerprint(&auth);
    let config = real_config(
        &work,
        &auth,
        CODEX_APPROVAL_POLICY_DEFAULT,
        ApprovalFailClosedPolicy::Decline,
    );
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let env = adapter.session_environment();
    assert!(
        std::fs::symlink_metadata(&env.auth_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_link(&env.auth_link).unwrap(), auth);

    let probe = adapter.probe_directory(&project).await.unwrap();
    assert!(!probe.models.is_empty());
    assert_eq!(probe.capabilities, Some(expected_codex_capabilities()));
    let model = probe
        .models
        .iter()
        .find(|model| model.variants.iter().any(|variant| variant == "low"))
        .or_else(|| probe.models.first())
        .expect("real model catalog");
    assert_eq!(model.provider_id, "codex");
    let variant = if model.variants.iter().any(|item| item == "low") {
        "low"
    } else {
        CODEX_DEFAULT_VARIANT
    };
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", model.id.clone(), variant),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    assert!(session.info.id.starts_with("thr_") || !session.info.id.is_empty());
    assert_eq!(
        session.info.location_directory.as_deref(),
        Some(project.to_string_lossy().as_ref())
    );

    let mut turn_ids = Vec::new();
    for (prompt, expected) in [
        (
            "Reply with exactly the word alpha and nothing else. Do not use tools.",
            "alpha",
        ),
        (
            "Reply with exactly the word beta and nothing else. Do not use tools.",
            "beta",
        ),
        (
            "Reply with exactly the word gamma and nothing else. Do not use tools.",
            "gamma",
        ),
    ] {
        let run = run_turn(
            &adapter,
            &session.info.id,
            &model.id,
            variant,
            (variant != CODEX_DEFAULT_VARIANT).then_some("low"),
            prompt,
        )
        .await;
        assert!(
            matches!(run.status, TurnStatus::Succeeded),
            "real turn must complete successfully"
        );
        let final_text = run.final_text.unwrap_or_default().to_lowercase();
        assert!(
            final_text.contains(expected),
            "real turn reply did not contain the expected token"
        );
        turn_ids.push(run.turn_id);
    }

    let desc = ThreadTurnsListParams::new(2, ThreadTurnsSort::Desc).with_items_view("summary");
    let desc_first = adapter
        .list_thread_turns(&session.info.id, desc.clone())
        .await
        .unwrap();
    assert!(desc_first.next_cursor.is_some());
    let desc_second = adapter
        .list_thread_turns(
            &session.info.id,
            desc.with_cursor(desc_first.next_cursor.clone().unwrap()),
        )
        .await
        .unwrap();
    assert!(desc_second.next_cursor.is_none());
    let mut desc_ids: Vec<String> = desc_first
        .turns
        .iter()
        .chain(desc_second.turns.iter())
        .map(|turn| turn.id.clone())
        .collect();
    let mut expected_desc = turn_ids.clone();
    expected_desc.reverse();
    assert_eq!(desc_ids, expected_desc);
    desc_ids.sort();
    desc_ids.dedup();
    assert_eq!(
        desc_ids.len(),
        3,
        "real desc pages must not duplicate turns"
    );

    let asc = ThreadTurnsListParams::new(2, ThreadTurnsSort::Asc).with_items_view("summary");
    let asc_first = adapter
        .list_thread_turns(&session.info.id, asc.clone())
        .await
        .unwrap();
    assert!(asc_first.next_cursor.is_some());
    let asc_second = adapter
        .list_thread_turns(
            &session.info.id,
            asc.with_cursor(asc_first.next_cursor.clone().unwrap()),
        )
        .await
        .unwrap();
    assert!(asc_second.next_cursor.is_none());
    let asc_ids: Vec<String> = asc_first
        .turns
        .iter()
        .chain(asc_second.turns.iter())
        .map(|turn| turn.id.clone())
        .collect();
    assert_eq!(asc_ids, turn_ids);

    let pid = adapter.child_pid();
    adapter.shutdown().await;
    assert!(adapter.process_exited());
    if let Some(pid) = pid {
        assert!(!pid_alive(pid));
    }
    assert!(!env.session_root.exists());
    assert_eq!(metadata_fingerprint(&auth), auth_before);
}

async fn real_approval_scenario(
    work: &TempDir,
    decision: PermissionDecision,
    marker_name: &str,
    expect_executed: bool,
) {
    let project = make_project(work);
    let auth = host_auth_path();
    let config = real_config(
        work,
        &auth,
        "untrusted",
        ApprovalFailClosedPolicy::MethodNotFound,
    );
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let probe = adapter.probe_directory(&project).await.unwrap();
    assert_capability_matrix_105(
        probe
            .capabilities
            .as_ref()
            .expect("real probe capabilities"),
    );
    let model = probe
        .models
        .iter()
        .find(|model| model.variants.iter().any(|variant| variant == "low"))
        .or_else(|| probe.models.first())
        .expect("real model catalog");
    let variant = if model.variants.iter().any(|item| item == "low") {
        "low"
    } else {
        CODEX_DEFAULT_VARIANT
    };
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", model.id.clone(), variant),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let prompt = format!(
        "Call the shell tool exactly once to run this command in the current directory: touch {marker_name}\nIf the tool is declined or fails, do not retry or call any other tool; immediately reply done."
    );
    let mut turn = adapter
        .open_turn(
            &session.info.id,
            TurnRequest {
                bot_prompt: None,
                text: prompt,
                model: ModelSelection::new("codex", model.id.clone(), variant),
                effort: (variant != CODEX_DEFAULT_VARIANT).then_some("low".to_owned()),
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    let mut events = Vec::new();
    let mut permission_seen = false;
    loop {
        let next = tokio::time::timeout(Duration::from_secs(120), turn.next_event())
            .await
            .expect("real approval turn event timeout")
            .expect("real approval turn event error");
        match next {
            Some(AdapterEvent::PermissionAsked(request)) => {
                permission_seen = true;
                assert!(request.id.starts_with("codex-permission-"));
                assert!(!request.id.contains(&session.info.id));
                assert!(!request.id.contains("turn_"));
                let verified = adapter
                    .get_permission(&session.info.id, &request.id)
                    .await
                    .expect("real pending approval must verify by public id");
                assert_eq!(verified.id, request.id);
                adapter
                    .reply_permission(&session.info.id, &request.id, decision, None)
                    .await
                    .expect("real interactive approval reply");
            }
            Some(event) => events.push(event),
            None => break,
        }
    }
    let status = turn.terminal().cloned().expect("real approval terminal");
    let run = turn.finish(None);
    assert!(permission_seen, "real approval server request must surface");
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(matches!(run.status, TurnStatus::Succeeded));
    if expect_executed {
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. })),
            "accepted real approval must complete the command item"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::ToolFailed { .. })),
            "accepted real approval must not fail the command item"
        );
        assert!(
            project.join(marker_name).exists(),
            "accepted real approval must execute the command"
        );
    } else {
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::ToolFailed { error, .. }
                    if error.category == SafeErrorCategory::PermissionRejected
            )),
            "real rejected approval must surface the command item as PermissionRejected ToolFailed"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AdapterEvent::ToolSuccess { .. })),
            "rejected approval must not succeed the command item"
        );
        assert!(
            !project.join(marker_name).exists(),
            "rejected approval must not create the marker"
        );
    }
    adapter.shutdown().await;
}

fn assert_capability_matrix_105(caps: &AdapterCapabilities) {
    assert_eq!(caps.interactions, vec!["permission".to_owned()]);
    assert!(!caps.interactions.iter().any(|kind| kind == "question"));
    assert!(!caps.supports_permission_reject_message);
    assert!(!caps.supports_steer);
    assert!(!caps.supports_config_options);
    assert!(caps.supports_interrupt);
    assert!(caps.supports_history_replay);
}

#[tokio::test]
#[ignore = "requires local codex-cli 0.179.0 and host ChatGPT login"]
async fn codex_real_decline_and_minus_32601_are_fail_closed() {
    let work = TempDir::new().unwrap();
    let auth = host_auth_path();
    assert!(auth.is_file());
    let before = metadata_fingerprint(&auth);
    // #105: command approval is interactive; legal Reject sends wire
    // `decline` and leaves the command item declined with no marker side
    // effect. The legacy `-32601` fail-closed path is covered by the required
    // fake-transport test `codex_approval_minus_32601_is_failed_closed`.
    real_approval_scenario(
        &work,
        PermissionDecision::Reject,
        "codex-marker-decline.txt",
        false,
    )
    .await;
    real_approval_scenario(
        &work,
        PermissionDecision::Once,
        "codex-marker-accept.txt",
        true,
    )
    .await;
    assert_eq!(metadata_fingerprint(&auth), before);
}

#[tokio::test]
#[ignore = "requires local codex-cli 0.179.0 and host ChatGPT login"]
async fn codex_real_read_only_sandbox_denial_has_no_marker_side_effect() {
    let work = TempDir::new().unwrap();
    let project = make_project(&work);
    let auth = host_auth_path();
    let before = metadata_fingerprint(&auth);
    let config = real_config(&work, &auth, "never", ApprovalFailClosedPolicy::Decline);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let probe = adapter.probe_directory(&project).await.unwrap();
    let model = probe
        .models
        .iter()
        .find(|model| model.variants.iter().any(|variant| variant == "low"))
        .or_else(|| probe.models.first())
        .expect("real model catalog");
    let variant = if model.variants.iter().any(|item| item == "low") {
        "low"
    } else {
        CODEX_DEFAULT_VARIANT
    };
    let session = adapter
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", model.id.clone(), variant),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let marker_name = "codex-marker-sandbox-deny.txt";
    let prompt = format!(
        "Run exactly this shell command in the current directory: touch {marker_name}\nThen reply done. Do not use any other tools."
    );
    let run = run_turn(
        &adapter,
        &session.info.id,
        &model.id,
        variant,
        (variant != CODEX_DEFAULT_VARIANT).then_some("low"),
        &prompt,
    )
    .await;
    assert!(matches!(run.status, TurnStatus::Succeeded));
    assert!(
        !project.join(marker_name).exists(),
        "read-only sandbox must block the real marker side effect"
    );
    assert!(
        run.events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ToolFailed { .. })),
        "sandbox-denied real command should surface a failed tool"
    );
    adapter.shutdown().await;
    assert_eq!(metadata_fingerprint(&auth), before);
}
