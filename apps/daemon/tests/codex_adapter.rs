//! Tests for the Codex 0.179.0 app-server adapter (#96).
//!
//! Deterministic protocol tests use the in-memory fake transport or a local
//! fake executable that imitates the bounded stdio boundary. Real `codex-cli
//! 0.179.0` verification lives in ignored tests at the bottom and requires a
//! local ChatGPT login and read-only host `auth.json`.

use std::collections::{HashSet, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use clowder_daemon::adapter::{
    AdapterCapabilities, AdapterFactory, AdapterFuture, AdapterLaunchOptions, AdapterLaunchRequest,
    AdapterRegistry, AdapterTurn, AgentAdapter, BoundedStdioProcess, McpInjection,
    NativeTurnHandle, ProcessLifecyclePolicy, SessionAdoptRequest, SessionCreateRequest,
    StdioShutdownPolicy, TurnRequest,
};
use clowder_daemon::chat::ChatService;
use clowder_daemon::codex::fake_transport::{FakeHandle, FakeTransport};
use clowder_daemon::codex::recovery::{FileRecoveryExpectationStore, RecoveryExpectationStore};
use clowder_daemon::codex::{
    ApprovalFailClosedPolicy, CODEX_APPROVAL_POLICY_DEFAULT, CODEX_DEFAULT_VARIANT,
    CODEX_SANDBOX_READ_ONLY, CodexAdapter, CodexClient, CodexClientError, CodexInstanceConfig,
    CodexSessionEnvironment, CodexTransport, EXPECTED_CODEX_VERSION, ProgressTestBarrier,
    StdioTransport, ThreadTurnsListParams, ThreadTurnsSort, codex_capabilities,
};
use clowder_daemon::opencode::{
    AdapterError, AdapterEvent, InstanceConfig, ModelSelection, OpenCodeAdapter,
    PermissionDecision, SafeErrorCategory, ToolState, TurnStatus,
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
import array
import fcntl
import json
import os
import sys
import time

VERSION_LINE = __VERSION_LINE__

if "--version" in sys.argv:
    print(VERSION_LINE)
    sys.exit(0)

behavior = "text"
signal_path = None
for arg in sys.argv:
    if arg.startswith("--fake-behavior="):
        behavior = arg.split("=", 1)[1]
    elif arg.startswith("--fake-signal="):
        signal_path = arg.split("=", 1)[1]

if behavior in ("ignore-sigterm-silent-turn", "ignore-sigterm-hang-turn-start", "missing-codex-home-slow-stop"):
    import signal
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
if (behavior.startswith("ignore-sigterm") or behavior == "missing-codex-home-slow-stop") and signal_path:
    try:
        with open(signal_path + ".ready", "w") as handle:
            handle.write("ready")
    except Exception:
        pass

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
        if behavior == "missing-codex-home-slow-stop":
            emit({"jsonrpc": "2.0", "id": rid, "result": {"userAgent": "clowder/" + VERSION_LINE}})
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
        if behavior == "stall-before-large-turn":
            try:
                pipe_size = fcntl.fcntl(0, 1032)
            except Exception:
                pipe_size = 65536
            if pipe_size <= 0:
                pipe_size = 65536
            last = -1
            stable = 0
            while True:
                pending = 0
                try:
                    probe = array.array("i", [0])
                    fcntl.ioctl(0, 0x541B, probe)
                    pending = probe[0]
                except Exception:
                    pending = 0
                if pending >= pipe_size and pending == last:
                    stable += 1
                    if stable >= 2:
                        if signal_path:
                            with open(signal_path + ".blocked", "w") as handle:
                                handle.write(str(pending))
                        break
                else:
                    stable = 0
                last = pending
                time.sleep(0.01)
            while True:
                time.sleep(1)
    elif method == "turn/start":
        if behavior == "bot":
            with open(os.path.join(os.path.dirname(__file__), "turns.jsonl"), "a") as f:
                print(json.dumps(params), file=f)
        if behavior == "hang-turn-start":
            continue
        if behavior == "ignore-sigterm-hang-turn-start":
            if signal_path:
                try:
                    with open(signal_path + ".turn-entered", "w") as handle:
                        handle.write("entered")
                except Exception:
                    pass
            while True:
                time.sleep(1)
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
if behavior == "missing-codex-home-slow-stop":
    if signal_path:
        with open(signal_path + ".eof", "w") as handle:
            handle.write("eof")
    while True:
        time.sleep(1)
"#;
    let body = body.replace("__VERSION_LINE__", &format!("{version_line:?}"));
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn pid_file_value(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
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
        bot_memory: None,
        delegation_generation: None,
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
        bot_memory: None,
        delegation_generation: None,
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

#[cfg(unix)]
fn child_waitpid_reaped(pid: u32) -> bool {
    let mut status = 0;
    let rc = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
}

struct KillPidOnDrop {
    pid: u32,
}

impl Drop for KillPidOnDrop {
    fn drop(&mut self) {
        if pid_alive(self.pid) {
            unsafe {
                let _ = libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

fn write_approval_gate_script(dir: &Path) -> PathBuf {
    let path = dir.join(format!("approval-gate-{}.py", unique_suffix()));
    let body = r#"#!/usr/bin/python3
import json
import os
import select
import sys
import time

stdin_log = sys.argv[1]
trigger = sys.argv[2]
emitted = sys.argv[3]

def emit(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

log = open(stdin_log, "ab", buffering=0)
buffer = b""
trigger_sent = False
while True:
    if not trigger_sent and os.path.exists(trigger):
        trigger_sent = True
        emit({"jsonrpc": "2.0", "id": 99, "method": "item/commandExecution/requestApproval", "params": {}})
        with open(emitted, "w") as handle:
            handle.write("sent")
    ready, _, _ = select.select([0], [], [], 0.02)
    if not ready:
        continue
    chunk = os.read(0, 65536)
    if not chunk:
        time.sleep(0.05)
        continue
    log.write(chunk)
    buffer += chunk
    while b"\n" in buffer:
        line, buffer = buffer.split(b"\n", 1)
        if not line.strip():
            continue
        try:
            frame = json.loads(line)
        except Exception:
            continue
        method = frame.get("method")
        rid = frame.get("id")
        if method == "initialize":
            emit({"jsonrpc": "2.0", "id": rid, "result": {"codexHome": os.environ.get("CODEX_HOME", "")}})
"#;
    // Open the script only in the writer process. Concurrent forks of the test
    // process can otherwise inherit a writable fd and block exec with ETXTBSY.
    let status = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$1" > "$2""#, "sh"])
        .arg(body)
        .arg(&path)
        .status()
        .expect("start approval script writer");
    assert!(status.success(), "writing approval script failed: {status}");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_hanging_stdio_script(dir: &Path) -> PathBuf {
    let path = dir.join(format!("hanging-stdio-{}.py", unique_suffix()));
    let body = r#"#!/usr/bin/python3
import json
import os
import signal
import sys
import time

signal.signal(signal.SIGTERM, signal.SIG_IGN)

def emit(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        frame = json.loads(line)
    except Exception:
        continue
    if frame.get("method") == "initialize":
        emit({"jsonrpc": "2.0", "id": frame.get("id"), "result": {"codexHome": os.environ.get("CODEX_HOME", "")}})
while True:
    time.sleep(1)
"#;
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

struct ApprovalGateTransport {
    inner: Arc<StdioTransport>,
    block_method: &'static str,
    send_entered: Arc<(Mutex<bool>, Condvar)>,
    send_release: Arc<(Mutex<bool>, Condvar)>,
    stop_gate: Arc<StopGate>,
}

impl CodexTransport for ApprovalGateTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        if method == self.block_method {
            {
                let (lock, ready) = &*self.send_entered;
                *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
                ready.notify_all();
            }
            {
                let (lock, ready) = &*self.send_release;
                let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                while !*guard {
                    guard = ready
                        .wait(guard)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
        }
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn stop_blocking(&self) {
        {
            let mut state = self
                .stop_gate
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.entered = true;
            self.stop_gate.ready.notify_all();
            while !state.released {
                state = self
                    .stop_gate
                    .ready
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
        self.inner.stop_blocking();
        {
            let mut state = self
                .stop_gate
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.completed = true;
            self.stop_gate.ready.notify_all();
        }
    }
}

struct PersistentStopGateTransport {
    inner: Arc<StdioTransport>,
    stop_gate: Arc<StopGate>,
}

impl CodexTransport for PersistentStopGateTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn stop_blocking(&self) {
        {
            let mut state = self
                .stop_gate
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.entered = true;
            self.stop_gate.ready.notify_all();
            while !state.released {
                state = self
                    .stop_gate
                    .ready
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
        self.inner.stop_blocking();
        {
            let mut state = self
                .stop_gate
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.completed = true;
            self.stop_gate.ready.notify_all();
        }
    }
}

struct GatedTransport {
    inner: Arc<GatedTransportInner>,
}

struct GatedTransportInner {
    state: Mutex<GatedTransportState>,
    ready: Condvar,
}

struct GatedTransportState {
    block_method: String,
    panic_method: Option<String>,
    block_entered: bool,
    released: bool,
    closed: bool,
    attempts: Vec<String>,
    sent: Vec<String>,
    inbound: VecDeque<Value>,
}

#[derive(Clone)]
struct GatedHandle {
    inner: Arc<GatedTransportInner>,
}

impl GatedTransport {
    fn new(block_method: &str) -> (Arc<Self>, GatedHandle) {
        Self::new_configured(block_method, None)
    }

    fn new_panicking(panic_method: &str) -> (Arc<Self>, GatedHandle) {
        Self::new_configured("never", Some(panic_method))
    }

    fn new_configured(block_method: &str, panic_method: Option<&str>) -> (Arc<Self>, GatedHandle) {
        let inner = Arc::new(GatedTransportInner {
            state: Mutex::new(GatedTransportState {
                block_method: block_method.to_owned(),
                panic_method: panic_method.map(str::to_owned),
                block_entered: false,
                released: false,
                closed: false,
                attempts: Vec::new(),
                sent: Vec::new(),
                inbound: VecDeque::new(),
            }),
            ready: Condvar::new(),
        });
        let handle = GatedHandle {
            inner: Arc::clone(&inner),
        };
        (Arc::new(Self { inner }), handle)
    }
}

impl GatedHandle {
    fn block_entered(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .block_entered
    }

    fn is_closed(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
    }

    fn release(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.released = true;
        self.inner.ready.notify_all();
    }

    fn attempts(&self) -> Vec<String> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .attempts
            .clone()
    }

    fn sent(&self) -> Vec<String> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sent
            .clone()
    }

    fn push_inbound(&self, frame: Value) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.inbound.push_back(frame);
        self.inner.ready.notify_all();
    }
}

impl CodexTransport for GatedTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        let method = frame
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("<response>")
            .to_owned();
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.attempts.push(method.clone());
        if state.panic_method.as_deref() == Some(method.as_str()) {
            panic!("controlled transport send panic");
        }
        let should_block = method == state.block_method && !state.released;
        if should_block {
            state.block_entered = true;
            self.inner.ready.notify_all();
            while !state.released && !state.closed {
                state = self
                    .inner
                    .ready
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
        if state.closed {
            return Err(CodexClientError::Closed);
        }
        state.sent.push(method);
        self.inner.ready.notify_all();
        Ok(())
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(frame) = state.inbound.pop_front() {
                return Ok(Some(frame));
            }
            if state.closed {
                return Ok(None);
            }
            state = self
                .inner
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn is_exited(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        Box::pin(async move {
            self.stop_blocking();
        })
    }

    fn stop_blocking(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        self.inner.ready.notify_all();
    }
}

struct StdioProbeTransport {
    inner: Arc<StdioTransport>,
    send_entered: Arc<(Mutex<bool>, Condvar)>,
}

impl CodexTransport for StdioProbeTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        {
            let (lock, ready) = &*self.send_entered;
            *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
            ready.notify_all();
        }
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn stop_blocking(&self) {
        self.inner.stop_blocking();
    }
}

struct ProductionStopGatedTransport {
    inner: Arc<StdioTransport>,
    send_entered: Arc<(Mutex<bool>, Condvar)>,
    send_release: Arc<(Mutex<bool>, Condvar)>,
}

impl CodexTransport for ProductionStopGatedTransport {
    fn send(&self, _frame: Value) -> Result<(), CodexClientError> {
        {
            let (lock, ready) = &*self.send_entered;
            *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
            ready.notify_all();
        }
        let (lock, ready) = &*self.send_release;
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while !*guard {
            guard = ready
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        Err(CodexClientError::Closed)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn stop_blocking(&self) {
        self.inner.stop_blocking();
    }
}

struct GateOpenOnDrop {
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for GateOpenOnDrop {
    fn drop(&mut self) {
        let (lock, ready) = &*self.gate;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        ready.notify_all();
    }
}

struct StopGateState {
    entered: bool,
    released: bool,
    completed: bool,
}

struct StopGate {
    state: Mutex<StopGateState>,
    ready: Condvar,
}

impl StopGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(StopGateState {
                entered: false,
                released: false,
                completed: false,
            }),
            ready: Condvar::new(),
        })
    }

    fn entered(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entered
    }

    fn completed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .completed
    }

    fn release(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .released = true;
        self.ready.notify_all();
    }
}

struct StopGateReleaseOnDrop {
    gate: Arc<StopGate>,
}

impl Drop for StopGateReleaseOnDrop {
    fn drop(&mut self) {
        self.gate.release();
    }
}

/// Controlled stop gate around a GatedTransport: `stop_blocking` publishes
/// entry and waits for explicit release before closing the inner transport.
struct StopGatedTransport {
    inner: Arc<GatedTransport>,
    stop_gate: Arc<StopGate>,
}

impl CodexTransport for StopGatedTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        Box::pin(async move {
            self.stop_blocking();
        })
    }

    fn stop_blocking(&self) {
        {
            let mut state = self
                .stop_gate
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.entered = true;
            self.stop_gate.ready.notify_all();
            while !state.released {
                state = self
                    .stop_gate
                    .ready
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
        self.inner.stop_blocking();
        {
            let mut state = self
                .stop_gate
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.completed = true;
            self.stop_gate.ready.notify_all();
        }
    }
}

/// Tracks when the production shutdown future is first polled, so tests can
/// interleave cancellation strictly after graceful reclamation has begun.
struct ShutdownTrackingTransport {
    inner: Arc<dyn CodexTransport>,
    shutdown_started: Arc<AtomicBool>,
}

impl CodexTransport for ShutdownTrackingTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        let inner = Arc::clone(&self.inner);
        let shutdown_started = Arc::clone(&self.shutdown_started);
        Box::pin(async move {
            shutdown_started.store(true, Ordering::SeqCst);
            inner.shutdown().await;
        })
    }

    fn stop_blocking(&self) {
        self.inner.stop_blocking();
    }
}

async fn wait_for_condition(timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(Instant::now() < deadline, "condition timed out");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn condition_within(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    true
}

fn single_blocking_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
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

#[cfg(target_os = "linux")]
#[tokio::test]
async fn codex_stdio_transport_stop_blocking_and_shutdown_preempt_blocked_large_send() {
    let work = TempDir::new().unwrap();
    let script = work.path().join("non-reading-codex-stdio.py");
    std::fs::write(
        &script,
        r#"#!/usr/bin/python3
import array
import fcntl
import sys
import time

marker = sys.argv[1]
try:
    pipe_size = fcntl.fcntl(0, 1032)
except Exception:
    pipe_size = 65536
if pipe_size <= 0:
    pipe_size = 65536
last = -1
stable = 0
while True:
    pending = 0
    try:
        probe = array.array("i", [0])
        fcntl.ioctl(0, 0x541B, probe)
        pending = probe[0]
    except Exception:
        pending = 0
    if pending >= pipe_size:
        if pending == last:
            stable += 1
        else:
            stable = 0
        last = pending
        if stable >= 2:
            with open(marker, "w") as handle:
                handle.write(str(pending))
                handle.flush()
            break
    else:
        last = -1
        stable = 0
    time.sleep(0.005)
while True:
    time.sleep(1)
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(40),
        term_grace: Duration::from_millis(120),
        poll_interval: Duration::from_millis(10),
    };
    let large_frame = || {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "turn/start",
            "params": {"input": [{"type": "text", "text": "a".repeat(512 * 1024)}]}
        })
    };

    // Scenario A: stop_blocking preempts a large send blocked on the full pipe.
    let marker_a = work.path().join("full-a.marker");
    let mut command = Command::new(&script);
    command.arg(&marker_a);
    let transport = Arc::new(StdioTransport::spawn(command, policy).unwrap());
    let child_pid = transport.pid().expect("spawned pid");
    let sender = Arc::clone(&transport);
    let frame = large_frame();
    let send_thread = std::thread::spawn(move || sender.send(frame));
    wait_for_condition(Duration::from_secs(2), || marker_a.exists()).await;
    let probe_started = Instant::now();
    assert_eq!(transport.pid(), Some(child_pid));
    assert!(!transport.is_exited());
    assert!(
        probe_started.elapsed() < Duration::from_millis(200),
        "pid()/is_exited() must not block behind a blocked send"
    );
    let stop_started = Instant::now();
    transport.stop_blocking();
    let send_result = send_thread.join().expect("sender thread must finish");
    assert!(
        matches!(send_result, Err(CodexClientError::WriteFailed)),
        "preempted send must map to WriteFailed: {send_result:?}"
    );
    assert!(
        stop_started.elapsed() < Duration::from_secs(1),
        "stop_blocking must preempt the blocked send within 1s; elapsed={:?}",
        stop_started.elapsed()
    );
    assert!(
        !pid_alive(child_pid),
        "stop_blocking must SIGKILL and reap child"
    );
    assert!(transport.is_exited());
    assert_eq!(transport.pid(), None);

    // Scenario B: async shutdown preempts a large send blocked on the full pipe.
    let marker_b = work.path().join("full-b.marker");
    let mut command = Command::new(&script);
    command.arg(&marker_b);
    let transport = Arc::new(StdioTransport::spawn(command, policy).unwrap());
    let child_pid = transport.pid().expect("spawned pid");
    let sender = Arc::clone(&transport);
    let frame = large_frame();
    let send_thread = std::thread::spawn(move || sender.send(frame));
    wait_for_condition(Duration::from_secs(2), || marker_b.exists()).await;
    let probe_started = Instant::now();
    assert_eq!(transport.pid(), Some(child_pid));
    assert!(!transport.is_exited());
    assert!(
        probe_started.elapsed() < Duration::from_millis(200),
        "pid()/is_exited() must not block behind a blocked send"
    );
    let shutdown_started = Instant::now();
    transport.shutdown().await;
    let send_result = send_thread.join().expect("sender thread must finish");
    assert!(
        matches!(send_result, Err(CodexClientError::WriteFailed)),
        "preempted send must map to WriteFailed: {send_result:?}"
    );
    assert!(
        shutdown_started.elapsed() < Duration::from_secs(1),
        "shutdown must preempt the blocked send within 1s; elapsed={:?}",
        shutdown_started.elapsed()
    );
    assert!(
        !pid_alive(child_pid),
        "shutdown must SIGKILL and reap child"
    );
    assert!(transport.is_exited());
    assert_eq!(transport.pid(), None);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn codex_adapter_stalled_large_turn_cleans_production_session_root() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let signal = work.path().join("stall-signal");
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let mut config = base_config(
        &work,
        script,
        auth,
        vec![
            "--fake-behavior=stall-before-large-turn".into(),
            format!("--fake-signal={}", signal.display()),
        ],
    );
    config.request_timeout = Duration::from_millis(1200);
    let adapter = CodexAdapter::launch(config).await.unwrap();
    let pid = adapter.child_pid().expect("child pid");
    let env = adapter.session_environment().clone();
    assert!(env.session_root.exists());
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

    let open_adapter = Arc::clone(&adapter);
    let native_session_id = session.info.id.clone();
    let open = tokio::spawn(async move {
        open_adapter
            .open_turn(
                &native_session_id,
                TurnRequest {
                    text: "a".repeat(512 * 1024),
                    model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                    effort: Some("low".into()),
                    config_options: Vec::new(),
                    bot_prompt: None,
                },
            )
            .await
    });
    wait_for_condition(Duration::from_secs(5), || {
        signal.with_extension("blocked").exists()
    })
    .await;
    assert!(
        signal.with_extension("blocked").exists(),
        "controlled child must signal when the large turn/start write is blocked"
    );
    assert!(
        env.session_root.exists(),
        "production-managed session_root must be live before cleanup"
    );

    let error = match open.await.unwrap() {
        Err(error) => error,
        Ok(_) => panic!("blocked large turn/start must time out fail-closed"),
    };
    match &error {
        AdapterError::Protocol(detail) => assert!(
            detail.contains("timed out"),
            "stalled large turn/start must close specifically as timeout, got {detail}"
        ),
        other => panic!("unexpected timeout error: {other:?}"),
    }
    assert!(
        !env.session_root.exists(),
        "production lifecycle must automatically remove its session_root"
    );
    assert!(adapter.process_exited());
    wait_pid_gone(pid);
    adapter.shutdown().await;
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

#[test]
fn codex_client_send_timeout_skips_queued_turn_start_after_worker_frees() {
    let runtime = single_blocking_runtime();
    runtime.block_on(async {
        let (transport, handle) = GatedTransport::new("never");
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_millis(150),
            ApprovalFailClosedPolicy::Decline,
        ));
        let gate_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_release = Arc::new((Mutex::new(false), Condvar::new()));
        let blocker_entered = Arc::clone(&gate_entered);
        let blocker_release = Arc::clone(&gate_release);
        let blocker = tokio::task::spawn_blocking(move || {
            {
                let (lock, ready) = &*blocker_entered;
                *lock.lock().unwrap() = true;
                ready.notify_all();
            }
            let (lock, ready) = &*blocker_release;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = ready.wait(guard).unwrap();
            }
        });
        wait_for_condition(Duration::from_secs(2), || *gate_entered.0.lock().unwrap()).await;
        let _release_guard = GateOpenOnDrop {
            gate: Arc::clone(&gate_release),
        };

        let request_client = Arc::clone(&client);
        let request = tokio::spawn(async move {
            request_client
                .request("turn/start", Some(json!({"input": "late"})))
                .await
        });
        wait_for_condition(Duration::from_secs(2), || {
            client.pending_request_count() == 1
        })
        .await;
        let request_error = request.await.unwrap().unwrap_err();
        let pending_after_timeout = client.pending_request_count();

        {
            let (lock, ready) = &*gate_release;
            *lock.lock().unwrap() = true;
            ready.notify_all();
        }
        blocker.await.unwrap();
        // The marker runs after any queued blocking send closure has run.
        tokio::task::spawn_blocking(|| ()).await.unwrap();

        assert_eq!(request_error, CodexClientError::Timeout);
        assert_eq!(
            pending_after_timeout, 0,
            "timed-out request must unregister its pending entry"
        );
        assert!(
            handle.attempts().is_empty(),
            "queued turn/start must never reach transport.send after caller Timeout: {:?}",
            handle.attempts()
        );
        assert!(handle.sent().is_empty());
        assert_eq!(client.pending_request_count(), 0);
        // A send that timed out before acquiring the write permit must not
        // close the healthy transport: a later notification still sends.
        client
            .send_notification("after-timeout", None)
            .await
            .expect("queued timeout must keep the transport healthy");
        assert_eq!(handle.sent(), vec!["after-timeout".to_owned()]);
    });
}

#[test]
fn codex_client_inflight_send_timeout_closes_stream_and_clears_pending() {
    let runtime = single_blocking_runtime();
    runtime.block_on(async {
        let (transport, handle) = GatedTransport::new("turn/start");
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_millis(150),
            ApprovalFailClosedPolicy::Decline,
        ));
        let request_client = Arc::clone(&client);
        let request = tokio::spawn(async move {
            request_client
                .request("turn/start", Some(json!({"input": "timed-out"})))
                .await
        });
        wait_for_condition(Duration::from_secs(2), || handle.block_entered()).await;
        wait_for_condition(Duration::from_secs(2), || {
            client.pending_request_count() == 1
        })
        .await;

        let request_error = request.await.unwrap().unwrap_err();
        let closed_after_timeout =
            condition_within(Duration::from_secs(1), || handle.is_closed()).await;
        let pending_after_timeout = client.pending_request_count();
        // Release the gate before assertions so the pre-fix implementation's
        // detached blocking task cannot keep the runtime alive.
        handle.release();
        tokio::task::spawn_blocking(|| ()).await.unwrap();

        assert_eq!(request_error, CodexClientError::Timeout);
        assert_eq!(pending_after_timeout, 0);
        assert!(
            closed_after_timeout,
            "in-flight timed-out write must wake the writer and close the stream"
        );
        assert_eq!(handle.attempts(), vec!["turn/start".to_owned()]);
        assert!(
            handle.sent().is_empty(),
            "timed-out in-flight frame must not complete as a sent frame"
        );
        assert_eq!(client.pending_request_count(), 0);
    });
}

#[test]
fn codex_client_cancelled_queued_request_clears_pending_without_late_send() {
    let runtime = single_blocking_runtime();
    runtime.block_on(async {
        let (transport, handle) = GatedTransport::new("blocker");
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_secs(5),
            ApprovalFailClosedPolicy::Decline,
        ));
        let blocker_client = Arc::clone(&client);
        let blocker =
            tokio::spawn(async move { blocker_client.send_notification("blocker", None).await });
        wait_for_condition(Duration::from_secs(2), || handle.block_entered()).await;

        let request_client = Arc::clone(&client);
        let request = tokio::spawn(async move {
            request_client
                .request("turn/start", Some(json!({"input": "cancelled"})))
                .await
        });
        let _release_guard = GatedHandleReleaseOnDrop {
            handle: handle.clone(),
        };
        // Single worker + single blocking thread: once the pending entry is
        // visible the request task has polled through to the queued send await.
        tokio::time::timeout(Duration::from_secs(2), async {
            while client.pending_request_count() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        request.abort();
        let cancelled = request.await;
        let pending_after_cancel = client.pending_request_count();

        handle.release();
        let blocker_result = blocker.await.unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();

        assert!(cancelled.is_err(), "request task must be cancelled");
        assert_eq!(
            pending_after_cancel, 0,
            "cancelling the request future must remove its pending registration"
        );
        assert!(
            blocker_result.is_ok(),
            "unrelated in-flight send must finish"
        );
        assert_eq!(
            handle.attempts(),
            vec!["blocker".to_owned()],
            "cancelled queued request must not execute after the gate opens"
        );
        assert_eq!(handle.sent(), vec!["blocker".to_owned()]);
        assert_eq!(client.pending_request_count(), 0);
    });
}

struct GatedHandleReleaseOnDrop {
    handle: GatedHandle,
}

impl Drop for GatedHandleReleaseOnDrop {
    fn drop(&mut self) {
        self.handle.release();
    }
}

#[test]
fn codex_client_cancelled_inflight_write_clears_pending_and_closes_stream() {
    let runtime = single_blocking_runtime();
    runtime.block_on(async {
        let (transport, handle) = GatedTransport::new("turn/start");
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_secs(5),
            ApprovalFailClosedPolicy::Decline,
        ));
        let request_client = Arc::clone(&client);
        let request = tokio::spawn(async move {
            request_client
                .request("turn/start", Some(json!({"input": "cancelled"})))
                .await
        });
        let _release_guard = GatedHandleReleaseOnDrop {
            handle: handle.clone(),
        };
        wait_for_condition(Duration::from_secs(2), || handle.block_entered()).await;
        wait_for_condition(Duration::from_secs(2), || {
            client.pending_request_count() == 1
        })
        .await;

        request.abort();
        assert!(request.await.is_err(), "request task must be cancelled");
        let closed = condition_within(Duration::from_secs(1), || handle.is_closed()).await;
        let pending_after_cancel = client.pending_request_count();
        handle.release();
        tokio::task::spawn_blocking(|| ()).await.unwrap();

        assert!(
            closed,
            "cancelling an in-flight write must wake the writer and close the stream"
        );
        assert_eq!(
            pending_after_cancel, 0,
            "in-flight cancellation must remove the pending registration"
        );
        assert_eq!(handle.attempts(), vec!["turn/start".to_owned()]);
        assert!(
            handle.sent().is_empty(),
            "cancelled in-flight frame must not complete as a sent frame"
        );
        assert_eq!(client.pending_request_count(), 0);
    });
}

#[test]
fn codex_client_panicked_send_closes_stream_and_clears_pending() {
    let runtime = single_blocking_runtime();
    runtime.block_on(async {
        let (transport, handle) = GatedTransport::new_panicking("turn/start");
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_secs(5),
            ApprovalFailClosedPolicy::Decline,
        ));
        let error = client
            .request("turn/start", Some(json!({"input": "panic"})))
            .await
            .expect_err("panicked send closure must fail closed");
        let closed = condition_within(Duration::from_secs(1), || handle.is_closed()).await;
        let pending_after = client.pending_request_count();

        assert_eq!(error, CodexClientError::Closed);
        assert_eq!(pending_after, 0);
        assert_eq!(handle.attempts(), vec!["turn/start".to_owned()]);
        assert!(handle.sent().is_empty());
        assert!(
            closed,
            "panicked in-flight send must trigger cancellation cleanup and close the stream"
        );
        assert_eq!(client.pending_request_count(), 0);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn codex_client_expired_request_waiting_stdin_lock_writes_zero_bytes() {
    let work = TempDir::new().unwrap();
    let full = work.path().join("stdin-full.marker");
    let release = work.path().join("child-release.marker");
    let recorded = work.path().join("recorded-stdin.bin");
    let script = work.path().join("locked-stdin-codex.py");
    std::fs::write(
        &script,
        r#"#!/usr/bin/python3
import array
import fcntl
import os
import sys
import time

full_path, release_path, output_path = sys.argv[1:4]
try:
    pipe_size = fcntl.fcntl(0, 1032)
except Exception:
    pipe_size = 65536
if pipe_size <= 0:
    pipe_size = 65536
last = -1
stable = 0
while not os.path.exists(release_path):
    pending = 0
    try:
        probe = array.array("i", [0])
        fcntl.ioctl(0, 0x541B, probe)
        pending = probe[0]
    except Exception:
        pending = 0
    if pending >= pipe_size:
        if pending == last:
            stable += 1
        else:
            stable = 0
        last = pending
        if stable >= 2:
            with open(full_path, "w") as handle:
                handle.write(str(pending))
                handle.flush()
            break
    else:
        last = -1
        stable = 0
    time.sleep(0.005)
while not os.path.exists(release_path):
    time.sleep(0.005)
with open(output_path, "wb") as handle:
    while True:
        chunk = os.read(0, 4096)
        if not chunk:
            break
        handle.write(chunk)
        handle.flush()
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut cmd = Command::new(&script);
        cmd.arg(&full).arg(&release).arg(&recorded);
        let inner = Arc::new(
            StdioTransport::spawn(
                cmd,
                StdioShutdownPolicy {
                    eof_grace: Duration::from_millis(40),
                    term_grace: Duration::from_millis(200),
                    poll_interval: Duration::from_millis(10),
                },
            )
            .unwrap(),
        );
        let first_inner = Arc::clone(&inner);
        let prime = json!({
            "jsonrpc": "2.0",
            "id": 101,
            "method": "prime",
            "params": {"blob": "a".repeat(512 * 1024)}
        });
        let mut prime_bytes = serde_json::to_vec(&prime).unwrap();
        prime_bytes.push(b'\n');
        let first_writer = std::thread::spawn(move || first_inner.send(prime));
        wait_for_condition(Duration::from_secs(2), || full.exists()).await;

        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let transport: Arc<dyn CodexTransport> = Arc::new(StdioProbeTransport {
            inner: Arc::clone(&inner),
            send_entered: Arc::clone(&entered),
        });
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_millis(200),
            ApprovalFailClosedPolicy::Decline,
        ));
        let request_client = Arc::clone(&client);
        let request = tokio::spawn(async move {
            request_client
                .request("turn/start", Some(json!({"input": "expired"})))
                .await
        });
        wait_for_condition(Duration::from_secs(2), || *entered.0.lock().unwrap()).await;
        // Let the client's blocking sender enter transport.send and queue on
        // the stdin lock well before its 200ms request deadline.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let release_path = release.clone();
        let release_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            std::fs::write(release_path, "go").unwrap();
        });
        // Simulate scheduler delay on the only Tokio worker so the timeout
        // branch cannot wake up before the stdin lock is released, the request
        // deadline has passed, and the child has consumed the expired frame.
        tokio::spawn(async {
            std::thread::sleep(Duration::from_millis(900));
        })
        .await
        .unwrap();
        let error = request
            .await
            .unwrap()
            .expect_err("expired request must time out");
        release_thread.join().unwrap();
        assert_eq!(error, CodexClientError::Timeout);
        // A queued timeout fail-closes the shared stdin stream: the active
        // prime writer may be preempted with BrokenPipe in the fixed path,
        // while the expired request must still have written zero bytes.
        let _prime_result = first_writer
            .join()
            .expect("prime writer thread must finish");
        client.shutdown().await;
        let bytes = std::fs::read(&recorded).expect("recorded stdin must be readable");
        assert!(
            !bytes.is_empty(),
            "prime writer must have written part of the full-pipe frame"
        );
        assert!(
            prime_bytes.starts_with(&bytes),
            "recorded stdin must be only a prefix of the prime frame; expired request wrote extra bytes: {} recorded vs {} prime bytes",
            bytes.len(),
            prime_bytes.len()
        );
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("\"method\":\"turn/start\""),
            "expired request must write zero bytes after waiting on stdin lock"
        );
    });
}

#[test]
fn codex_client_close_invalidates_queued_send_before_stop_runs() {
    let runtime = single_blocking_runtime();
    runtime.block_on(async {
        let (transport, handle) = GatedTransport::new("never");
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_secs(5),
            ApprovalFailClosedPolicy::Decline,
        ));
        let gate_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_release = Arc::new((Mutex::new(false), Condvar::new()));
        let blocker_entered = Arc::clone(&gate_entered);
        let blocker_release = Arc::clone(&gate_release);
        let blocker = tokio::task::spawn_blocking(move || {
            {
                let (lock, ready) = &*blocker_entered;
                *lock.lock().unwrap() = true;
                ready.notify_all();
            }
            let (lock, ready) = &*blocker_release;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = ready.wait(guard).unwrap();
            }
        });
        wait_for_condition(Duration::from_secs(2), || *gate_entered.0.lock().unwrap()).await;
        let _release_guard = GateOpenOnDrop {
            gate: Arc::clone(&gate_release),
        };

        let request_client = Arc::clone(&client);
        let request = tokio::spawn(async move {
            request_client
                .request("turn/start", Some(json!({"input": "queued-before-close"})))
                .await
        });
        wait_for_condition(Duration::from_secs(2), || {
            client.pending_request_count() == 1
        })
        .await;
        handle.push_inbound(json!(["malformed"]));
        wait_for_condition(Duration::from_secs(2), || {
            client.pending_request_count() == 0
        })
        .await;

        {
            let (lock, ready) = &*gate_release;
            *lock.lock().unwrap() = true;
            ready.notify_all();
        }
        blocker.await.unwrap();
        let request_error = request
            .await
            .unwrap()
            .expect_err("closed connection must fail queued request");
        // Runs after the queued old send closure and the follow-up stop task.
        tokio::task::spawn_blocking(|| ()).await.unwrap();

        assert_eq!(request_error, CodexClientError::Malformed);
        assert_eq!(client.pending_request_count(), 0);
        assert!(
            handle.attempts().is_empty(),
            "queued send must be invalidated before transport.send: {:?}",
            handle.attempts()
        );
        assert!(
            handle.sent().is_empty(),
            "closed connection must not write any late frames"
        );
        assert!(
            handle.is_closed(),
            "stop_blocking must still run after the invalidated send"
        );
    });
}

#[test]
fn codex_client_inflight_cancel_keeps_timer_progress_during_production_stop() {
    let work = TempDir::new().unwrap();
    let script = work.path().join("ignore-term-stop-codex.py");
    let ready = work.path().join("ignore-term-stop.ready");
    std::fs::write(
        &script,
        "#!/usr/bin/python3\nimport sys\nimport signal\nimport time\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\nwith open(sys.argv[1], \"w\") as handle:\n    handle.write(\"ready\")\n    handle.flush()\nwhile True:\n    time.sleep(0.05)\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let runtime = single_blocking_runtime();
    runtime.block_on(async {
        let mut cmd = Command::new(&script);
        cmd.arg(&ready);
        let inner = Arc::new(
            StdioTransport::spawn(
                cmd,
                StdioShutdownPolicy {
                    eof_grace: Duration::from_millis(40),
                    term_grace: Duration::from_millis(700),
                    poll_interval: Duration::from_millis(10),
                },
            )
            .unwrap(),
        );
        wait_for_condition(Duration::from_secs(2), || ready.exists()).await;
        let pid = inner.pid().expect("spawned pid");
        let send_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let send_release = Arc::new((Mutex::new(false), Condvar::new()));
        let transport: Arc<dyn CodexTransport> = Arc::new(ProductionStopGatedTransport {
            inner: Arc::clone(&inner),
            send_entered: Arc::clone(&send_entered),
            send_release: Arc::clone(&send_release),
        });
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_millis(100),
            ApprovalFailClosedPolicy::Decline,
        ));
        let timer_state = Arc::new(Mutex::new((Instant::now(), Duration::ZERO)));
        let timer_tick = Arc::clone(&timer_state);
        let timer = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let now = Instant::now();
                let mut state = timer_tick.lock().unwrap();
                let gap = now.saturating_duration_since(state.0);
                state.0 = now;
                if gap > state.1 {
                    state.1 = gap;
                }
            }
        });

        let shutdown_inner = Arc::clone(&inner);
        let shutdown_task = tokio::spawn(async move {
            shutdown_inner.shutdown().await;
        });
        wait_for_condition(Duration::from_secs(1), || inner.pid().is_none()).await;
        assert!(
            !inner.is_exited(),
            "shutdown must still be in its graceful production stop window"
        );
        let request_client = Arc::clone(&client);
        let request = tokio::spawn(async move {
            request_client
                .request("turn/start", Some(json!({"input": "cancelled-in-flight"})))
                .await
        });
        wait_for_condition(Duration::from_secs(1), || *send_entered.0.lock().unwrap()).await;
        let error = request
            .await
            .unwrap()
            .expect_err("in-flight request cancellation must time out");
        {
            let (lock, ready) = &*send_release;
            *lock.lock().unwrap() = true;
            ready.notify_all();
        }
        shutdown_task.await.unwrap();
        // Let the timer observe the gap between its last pre-block tick and
        // the first tick after the runtime worker becomes responsive again.
        tokio::time::sleep(Duration::from_millis(40)).await;
        timer.abort();
        let max_gap = timer_state.lock().unwrap().1;

        assert_eq!(error, CodexClientError::Timeout);
        assert!(inner.is_exited());
        assert!(!pid_alive(pid), "shutdown must reap the child process");
        assert!(
            max_gap < Duration::from_millis(250),
            "in-flight cancel must not block the only Tokio worker during production stop; max timer gap={max_gap:?}"
        );
        client.shutdown().await;
    });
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

#[test]
fn codex_client_inflight_cancel_join_error_closes_send_gate_before_stop_runs() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (inner, handle) = GatedTransport::new_panicking("turn/start");
        let stop_gate = StopGate::new();
        let transport: Arc<dyn CodexTransport> = Arc::new(StopGatedTransport {
            inner: Arc::clone(&inner),
            stop_gate: Arc::clone(&stop_gate),
        });
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_secs(5),
            ApprovalFailClosedPolicy::Decline,
        ));
        let _release_guard = StopGateReleaseOnDrop {
            gate: Arc::clone(&stop_gate),
        };
        let error = client
            .request("turn/start", Some(json!({"input": "panicked"})))
            .await
            .expect_err("panicked in-flight send must fail closed");
        assert_eq!(error, CodexClientError::Closed);
        wait_for_condition(Duration::from_secs(2), || stop_gate.entered()).await;
        assert!(
            !stop_gate.completed(),
            "controlled stop gate must still be pending after cancellation returned"
        );

        let second = client.send_notification("probe", None).await;
        assert!(
            matches!(second, Err(CodexClientError::Closed)),
            "a second send submitted after cancel returned must be rejected before transport: {second:?}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(handle.attempts(), vec!["turn/start".to_owned()]);
        assert!(
            handle.sent().is_empty(),
            "second sender must not write any frame after cancel returned"
        );
        assert_eq!(client.pending_request_count(), 0);

        stop_gate.release();
        wait_for_condition(Duration::from_secs(2), || stop_gate.completed()).await;
        assert!(
            handle.is_closed(),
            "releasing the stop gate must confirm transport closure"
        );
        assert!(handle.sent().is_empty());
    });
}

#[test]
fn codex_client_inflight_cancel_drop_closes_send_gate_before_stop_runs() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (inner, handle) = GatedTransport::new("turn/start");
        let stop_gate = StopGate::new();
        let transport: Arc<dyn CodexTransport> = Arc::new(StopGatedTransport {
            inner: Arc::clone(&inner),
            stop_gate: Arc::clone(&stop_gate),
        });
        let client = Arc::new(CodexClient::new(
            transport,
            Duration::from_secs(5),
            ApprovalFailClosedPolicy::Decline,
        ));
        let _release_guard = StopGateReleaseOnDrop {
            gate: Arc::clone(&stop_gate),
        };
        let request_client = Arc::clone(&client);
        let request = tokio::spawn(async move {
            request_client
                .request("turn/start", Some(json!({"input": "dropped"})))
                .await
        });
        wait_for_condition(Duration::from_secs(2), || handle.block_entered()).await;
        wait_for_condition(Duration::from_secs(2), || {
            client.pending_request_count() == 1
        })
        .await;

        request.abort();
        let cancelled = request.await;
        let error = cancelled.expect_err("in-flight request future must be dropped");
        assert!(error.is_cancelled(), "in-flight request must be cancelled");
        wait_for_condition(Duration::from_secs(2), || stop_gate.entered()).await;
        assert!(
            !stop_gate.completed(),
            "controlled stop gate must still be pending after future drop"
        );

        let second = client.send_notification("probe", None).await;
        assert!(
            matches!(second, Err(CodexClientError::Closed)),
            "a second send submitted after future-drop cancel must be rejected before transport: {second:?}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(handle.attempts(), vec!["turn/start".to_owned()]);
        assert!(
            handle.sent().is_empty(),
            "second sender must not write any frame after future-drop cancel"
        );
        assert_eq!(client.pending_request_count(), 0);

        stop_gate.release();
        wait_for_condition(Duration::from_secs(2), || stop_gate.completed()).await;
        assert!(
            handle.is_closed(),
            "releasing the stop gate must confirm transport closure and reap"
        );
        assert!(handle.sent().is_empty());
    });
}

#[test]
fn codex_adapter_open_turn_cancel_interleaved_with_shutdown_keeps_worker_timer_progress() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let signal = work.path().join("cancel-signal");
    let mut config = base_config(&work, script.clone(), auth, Vec::new());
    config.request_timeout = Duration::from_secs(5);
    config.turn_timeout = Duration::from_secs(60);
    let mut cmd = Command::new(&script);
    cmd.arg("--fake-behavior=ignore-sigterm-hang-turn-start")
        .arg(format!("--fake-signal={}", signal.display()))
        .env("CODEX_HOME", config.session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(700),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let shutdown_started = Arc::new(AtomicBool::new(false));
    let inner_transport: Arc<dyn CodexTransport> = inner.clone();
    let transport: Arc<dyn CodexTransport> = Arc::new(ShutdownTrackingTransport {
        inner: inner_transport,
        shutdown_started: Arc::clone(&shutdown_started),
    });
    let runtime = single_blocking_runtime();
    runtime.block_on(async {
        let adapter = CodexAdapter::with_transport(config, transport)
            .await
            .unwrap();
        let env = adapter.session_environment().clone();
        wait_for_condition(Duration::from_secs(2), || {
            signal.with_extension("ready").exists()
        })
        .await;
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
        let open_adapter = Arc::clone(&adapter);
        let native_session_id = session.info.id.clone();
        let open_task = tokio::spawn(async move {
            open_adapter
                .open_turn(
                    &native_session_id,
                    TurnRequest {
                        text: "cancel with interleaved shutdown".into(),
                        model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                        effort: Some("low".into()),
                        config_options: Vec::new(),
                        bot_prompt: None,
                    },
                )
                .await
        });
        wait_for_condition(Duration::from_secs(2), || {
            signal.with_extension("turn-entered").exists()
        })
        .await;

        let timer_state = Arc::new(Mutex::new((Instant::now(), Duration::ZERO, 0u64)));
        let timer_tick = Arc::clone(&timer_state);
        let timer = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let now = Instant::now();
                let mut state = timer_tick.lock().unwrap();
                let gap = now.saturating_duration_since(state.0);
                state.0 = now;
                if gap > state.1 {
                    state.1 = gap;
                }
                state.2 += 1;
            }
        });

        let shutdown_adapter = Arc::clone(&adapter);
        let shutdown_task = tokio::spawn(async move {
            shutdown_adapter.shutdown().await;
        });
        wait_for_condition(Duration::from_secs(2), || {
            shutdown_started.load(Ordering::SeqCst)
        })
        .await;
        assert!(
            pid_alive(pid) && !inner.is_exited(),
            "graceful shutdown must still be in its controlled window before cancel"
        );

        let ticks_before_cancel = timer_state.lock().unwrap().2;
        let cancel_started = Instant::now();
        open_task.abort();
        let cancelled = open_task.await;
        let cancel_elapsed = cancel_started.elapsed();
        let cancel_error = cancelled.err().expect("open_turn task must be cancelled");
        assert!(
            cancel_error.is_cancelled(),
            "aborted open_turn must report a cancelled JoinError"
        );
        assert!(
            cancel_elapsed < Duration::from_millis(250),
            "production open_turn cancellation must not wait for worker/stop/reap; elapsed={cancel_elapsed:?}"
        );
        assert!(
            pid_alive(pid) && !inner.is_exited(),
            "cancellation must return while the background graceful stop/reap is still in progress"
        );
        assert!(
            env.session_root.exists(),
            "session_root must remain until the process is actually reclaimed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        timer.abort();
        let (_, max_gap, ticks_after_cancel) = {
            let state = timer_state.lock().unwrap();
            (state.0, state.1, state.2)
        };
        assert!(
            max_gap < Duration::from_millis(250),
            "production open_turn cancellation must keep the only Tokio worker free; max timer gap={max_gap:?}"
        );
        assert!(
            ticks_after_cancel >= ticks_before_cancel + 2,
            "timer task must keep ticking on the single Tokio worker across cancellation; ticks before={ticks_before_cancel} after={ticks_after_cancel}"
        );

        shutdown_task.await.unwrap();
        wait_for_condition(Duration::from_secs(2), || !pid_alive(pid)).await;
        wait_for_condition(Duration::from_secs(2), || !env.session_root.exists()).await;
        assert!(
            !env.session_root.exists(),
            "confirmed reclamation must delete session_root automatically"
        );
        assert!(inner.is_exited() && adapter.process_exited());
    });
}

#[tokio::test]
async fn codex_adapter_delayed_reap_past_wait_budget_keeps_session_root_until_reclaimed() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let signal = work.path().join("delayed-reap-signal");
    let mut config = base_config(&work, script.clone(), auth, Vec::new());
    config.request_timeout = Duration::from_secs(5);
    config.turn_timeout = Duration::from_secs(60);
    let mut cmd = Command::new(&script);
    cmd.arg("--fake-behavior=ignore-sigterm-silent-turn")
        .arg(format!("--fake-signal={}", signal.display()))
        .env("CODEX_HOME", config.session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(100),
                term_grace: Duration::from_secs(4),
                poll_interval: Duration::from_millis(20),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let shutdown_started = Arc::new(AtomicBool::new(false));
    let inner_transport: Arc<dyn CodexTransport> = inner.clone();
    let transport: Arc<dyn CodexTransport> = Arc::new(ShutdownTrackingTransport {
        inner: inner_transport,
        shutdown_started: Arc::clone(&shutdown_started),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    let env = adapter.session_environment().clone();
    wait_for_condition(Duration::from_secs(2), || {
        signal.with_extension("ready").exists()
    })
    .await;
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
                text: "delayed reap".into(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", "low"),
                effort: Some("low".into()),
                config_options: Vec::new(),
                bot_prompt: None,
            },
        )
        .await
        .unwrap();

    let shutdown_adapter = Arc::clone(&adapter);
    let shutdown_task = tokio::spawn(async move {
        shutdown_adapter.shutdown().await;
    });
    wait_for_condition(Duration::from_secs(2), || {
        shutdown_started.load(Ordering::SeqCst)
    })
    .await;
    assert!(pid_alive(pid));

    let finish_started = Instant::now();
    // Exercise the synchronous finish contract outside the daemon runtime.
    let result = std::thread::spawn(move || turn.finish(None))
        .join()
        .unwrap();
    let finish_elapsed = finish_started.elapsed();
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert!(
        finish_elapsed < Duration::from_secs(5),
        "bounded finish wait must return without waiting indefinitely; elapsed={finish_elapsed:?}"
    );
    assert!(
        finish_elapsed >= Duration::from_millis(2700),
        "finish must exhaust the bounded 3s cleanup wait budget while graceful reclamation is still running; elapsed={finish_elapsed:?}"
    );
    assert!(
        pid_alive(pid),
        "controlled graceful reclamation must still be running past the wait budget"
    );
    assert!(
        pid_alive(pid) && !inner.is_exited(),
        "process must still be alive after the cleanup wait budget is exhausted"
    );
    assert!(
        env.session_root.exists(),
        "session_root must stay live while the process has not been reclaimed"
    );
    assert!(
        !shutdown_task.is_finished(),
        "unconfirmed reclamation must not finalize shutdown_done/cleanup"
    );

    shutdown_task.await.unwrap();
    wait_pid_gone(pid);
    assert!(
        !env.session_root.exists(),
        "the cleanup executor must delete session_root automatically after confirmed reclamation"
    );
    assert!(inner.is_exited() && adapter.process_exited());
    adapter.shutdown().await;
}

#[tokio::test]
async fn codex_adapter_cancel_blocks_approval_response_stdin_before_stop_runs() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_approval_gate_script(work.path());
    let stdin_log = work.path().join("child-stdin.log");
    let trigger = work.path().join("trigger-approval");
    let emitted = work.path().join("approval-emitted");
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let mut cmd = Command::new(&script);
    cmd.arg(&stdin_log)
        .arg(&trigger)
        .arg(&emitted)
        .env("CODEX_HOME", config.session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(700),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let send_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let send_release = Arc::new((Mutex::new(false), Condvar::new()));
    let stop_gate = StopGate::new();
    let _stop_release_guard = StopGateReleaseOnDrop {
        gate: Arc::clone(&stop_gate),
    };
    let _send_release_guard = GateOpenOnDrop {
        gate: Arc::clone(&send_release),
    };
    let transport: Arc<dyn CodexTransport> = Arc::new(ApprovalGateTransport {
        inner: Arc::clone(&inner),
        block_method: "model/list",
        send_entered: Arc::clone(&send_entered),
        send_release: Arc::clone(&send_release),
        stop_gate: Arc::clone(&stop_gate),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    wait_for_condition(Duration::from_secs(2), || {
        std::fs::read(&stdin_log)
            .map(|bytes| String::from_utf8_lossy(&bytes).contains("\"initialized\""))
            .unwrap_or(false)
    })
    .await;

    let probe_adapter = Arc::clone(&adapter);
    let probe_project = project.clone();
    let probe = tokio::spawn(async move { probe_adapter.probe_directory(&probe_project).await });
    wait_for_condition(Duration::from_secs(2), || {
        *send_entered
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    })
    .await;
    probe.abort();
    let error = probe
        .await
        .expect_err("probe request future must be dropped on cancel");
    assert!(error.is_cancelled(), "probe request must be cancelled");
    wait_for_condition(Duration::from_secs(2), || stop_gate.entered()).await;
    assert!(
        !stop_gate.completed(),
        "controlled stop gate must still hold the stop worker after cancellation returned"
    );

    let before = std::fs::read(&stdin_log).expect("child stdin log must exist");
    std::fs::write(&trigger, b"go").unwrap();
    wait_for_condition(Duration::from_secs(2), || emitted.exists()).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let after = std::fs::read(&stdin_log).expect("child stdin log must remain readable");
    let text = String::from_utf8_lossy(&after);
    assert_eq!(
        before,
        after,
        "no approval/fail-closed response frame may reach child stdin after cancellation returned while stop is gated; before={} after={}",
        String::from_utf8_lossy(&before),
        text
    );
    assert!(
        !text.contains("-32601") && !text.contains("\"id\":99"),
        "approval response must never be written after cancellation"
    );

    drop(_send_release_guard);
    stop_gate.release();
    wait_for_condition(Duration::from_secs(2), || stop_gate.completed()).await;
    adapter.shutdown().await;
    wait_pid_gone(pid);
    assert!(
        !adapter.session_environment().session_root.exists(),
        "confirmed stop must clean the temporary session root"
    );
}

#[test]
fn codex_adapter_abnormal_reap_fallback_confirms_reap_before_directory_cleanup() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_hanging_stdio_script(work.path());
    let runtime = single_blocking_runtime();
    runtime.block_on(async {
        let config = base_config(&work, script.clone(), auth, Vec::new());
        let mut cmd = Command::new(&script);
        cmd.env("CODEX_HOME", config.session_root.join("codex-home"));
        let inner: Arc<StdioTransport> = Arc::new(
            StdioTransport::spawn(
                cmd,
                StdioShutdownPolicy {
                    eof_grace: Duration::MAX,
                    term_grace: Duration::from_millis(100),
                    poll_interval: Duration::from_millis(10),
                },
            )
            .unwrap(),
        );
        let pid = inner.pid().expect("spawned pid");
        let _kill_guard = KillPidOnDrop { pid };
        let transport: Arc<dyn CodexTransport> = inner.clone();
        let adapter = CodexAdapter::with_transport(config, transport)
            .await
            .unwrap();
        let env = adapter.session_environment().clone();
        assert!(env.session_root.exists());
        assert!(pid_alive(pid) && !inner.is_exited());

        adapter.shutdown().await;

        assert!(
            !pid_alive(pid),
            "abnormal graceful-shutdown task must fall back to verified reap before returning"
        );
        assert!(
            child_waitpid_reaped(pid),
            "child pid must be reaped, not left live/unreaped after abnormal reclamation"
        );
        assert!(
            !env.session_root.exists(),
            "temporary session_root cleanup is valid only after confirmed fallback reap"
        );
        assert!(inner.is_exited() && adapter.process_exited());
    });
}

#[tokio::test]
async fn codex_adapter_cancelled_persistent_launch_rollback_preserves_reopened_directory() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let first_signal = work.path().join("persistent-first-cancel");
    let mut config = base_config(&work, script.clone(), auth, Vec::new());
    config.persistent_session = true;
    config.request_timeout = Duration::from_secs(5);
    config.turn_timeout = Duration::from_secs(60);
    let session_root = config.session_root.clone();

    let mut first_cmd = Command::new(&script);
    first_cmd
        .arg("--fake-behavior=missing-codex-home-slow-stop")
        .arg(format!("--fake-signal={}", first_signal.display()))
        .env("CODEX_HOME", session_root.join("codex-home"));
    let inner1: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            first_cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(1200),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid1 = inner1.pid().expect("first pid");
    let _kill_first_guard = KillPidOnDrop { pid: pid1 };
    let stop_gate = StopGate::new();
    let _stop_release_guard = StopGateReleaseOnDrop {
        gate: Arc::clone(&stop_gate),
    };
    let transport1: Arc<dyn CodexTransport> = Arc::new(PersistentStopGateTransport {
        inner: Arc::clone(&inner1),
        stop_gate: Arc::clone(&stop_gate),
    });
    let first_config = config.clone();
    let launch_task =
        tokio::spawn(async move { CodexAdapter::with_transport(first_config, transport1).await });
    wait_for_condition(Duration::from_secs(2), || {
        first_signal.with_extension("ready").exists()
    })
    .await;
    wait_for_condition(Duration::from_secs(2), || {
        first_signal.with_extension("eof").exists()
    })
    .await;
    assert!(
        pid_alive(pid1),
        "first process must still be alive when cancelled"
    );

    let cancel_started = Instant::now();
    launch_task.abort();
    let cancelled = launch_task.await;
    let cancel_elapsed = cancel_started.elapsed();
    let cancel_error = cancelled.expect_err("aborted first persistent launch must be cancelled");
    assert!(cancel_error.is_cancelled());
    assert!(
        cancel_elapsed < Duration::from_millis(250),
        "cancelling a persistent launch must stay non-blocking; elapsed={cancel_elapsed:?}"
    );
    wait_for_condition(Duration::from_secs(2), || stop_gate.entered()).await;
    assert!(
        !stop_gate.completed(),
        "first launch rollback must be held at the stop gate while the second launch reopens"
    );
    assert!(
        session_root.exists(),
        "first launch created persistent root"
    );

    let recovery_dir = session_root.join("recovery");
    std::fs::create_dir(&recovery_dir).unwrap();
    std::fs::set_permissions(&recovery_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let marker = recovery_dir.join("recovery-metadata.json");
    std::fs::write(&marker, b"{\"keep\":\"recovery\"}\n").unwrap();

    let mut second_cmd = Command::new(&script);
    second_cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner2: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            second_cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(700),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid2 = inner2.pid().expect("second pid");
    let _kill_second_guard = KillPidOnDrop { pid: pid2 };
    let transport2: Arc<dyn CodexTransport> = inner2.clone();
    let adapter2 = CodexAdapter::with_transport(config.clone(), transport2)
        .await
        .unwrap();
    let env2 = adapter2.session_environment();
    assert!(env2.persistent && !env2.created);
    assert_eq!(env2.session_root, session_root);
    assert!(pid_alive(pid2) && !inner2.is_exited());
    assert!(
        marker.exists(),
        "reopened session must retain recovery metadata"
    );
    assert!(session_root.join(".clowder-session.json").exists());

    stop_gate.release();
    wait_for_condition(Duration::from_secs(4), || stop_gate.completed()).await;
    wait_for_condition(Duration::from_secs(4), || !pid_alive(pid1)).await;
    assert!(child_waitpid_reaped(pid1));
    tokio::time::sleep(Duration::from_millis(250)).await;

    assert!(
        session_root.exists(),
        "old launch rollback must not delete persistent root taken over by the new launch"
    );
    assert_eq!(
        std::fs::read(&marker).unwrap(),
        b"{\"keep\":\"recovery\"}\n",
        "recovery metadata must be preserved after old rollback"
    );
    assert!(
        session_root.join(".clowder-session.json").exists(),
        "persistent session metadata must remain intact"
    );
    assert!(
        pid_alive(pid2) && !inner2.is_exited(),
        "second process must remain running after old rollback cleanup"
    );
    adapter2.probe_directory(&project).await.unwrap();
    adapter2.shutdown().await;
    assert!(
        session_root.exists(),
        "persistent session directory must survive confirmed shutdown"
    );
}

fn build_test_inject_library(dir: &Path) -> PathBuf {
    let source = dir.join("clowder-test-inject.c");
    let library = dir.join("libclowder_test_inject.so");
    let body = r#"#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <linux/futex.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static pthread_once_t resolve_once = PTHREAD_ONCE_INIT;
static int (*real_clock_gettime)(clockid_t, struct timespec *);
static int (*real_pthread_create)(pthread_t *, const pthread_attr_t *, void *(*)(void *), void *);
static int (*real_unlink)(const char *);
static int (*real_unlinkat)(int, const char *, int);
static int (*real_fcntl)(int, int, ...);
static int (*real_fcntl64)(int, int, ...);
static pid_t (*real_waitpid)(pid_t, int *, int);
static int (*real_waitid)(idtype_t, id_t, siginfo_t *, int);
static pid_t (*real_wait4)(pid_t, int *, int, struct rusage *);
static int (*real_kill)(pid_t, int);
static long (*real_syscall)(long, ...);

__attribute__((constructor)) static void init_real_syscall(void) {
    real_syscall = dlsym(RTLD_NEXT, "syscall");
}
static _Thread_local int reader_clock_count;
static _Thread_local int reader_jump_active;
static _Thread_local int reader_jump_after_wait;
static _Thread_local long long reader_jump_ns;
static atomic_int unlink_delay_consumed;
static atomic_int waitpid_hold_consumed;
static _Thread_local int pthread_create_call_count;
_Thread_local unsigned int clowder_test_pthread_fail_remaining;

static void resolve_real(void) {
    real_clock_gettime = dlsym(RTLD_NEXT, "clock_gettime");
    real_pthread_create = dlsym(RTLD_NEXT, "pthread_create");
    real_unlink = dlsym(RTLD_NEXT, "unlink");
    real_unlinkat = dlsym(RTLD_NEXT, "unlinkat");
    real_fcntl = dlsym(RTLD_NEXT, "fcntl");
    real_fcntl64 = dlsym(RTLD_NEXT, "fcntl64");
    real_waitpid = dlsym(RTLD_NEXT, "waitpid");
    real_waitid = dlsym(RTLD_NEXT, "waitid");
    real_wait4 = dlsym(RTLD_NEXT, "wait4");
    real_kill = dlsym(RTLD_NEXT, "kill");
}

static int path_exists(const char *path) {
    struct stat st;
    return stat(path, &st) == 0;
}

static void make_marker(const char *dir, const char *name) {
    char path[4096];
    snprintf(path, sizeof(path), "%s/%s", dir, name);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) close(fd);
}

static int current_thread_name(char *name, size_t size) {
    memset(name, 0, size);
    return pthread_getname_np(pthread_self(), name, size) == 0;
}

static int thread_matches_prefix(const char *env_name, const char *default_prefix) {
    char name[64];
    if (!current_thread_name(name, sizeof(name))) return 0;
    const char *prefix = getenv(env_name);
    if (prefix == NULL) prefix = default_prefix;
    if (prefix == NULL) return 0;
    size_t len = strlen(prefix);
    return len > 0 && strncmp(name, prefix, len) == 0;
}

static void consume_fail_file(const char *path);

static int thread_matches_prefix_key(const char *key, const char *default_prefix) {
    char name[64];
    if (!current_thread_name(name, sizeof(name))) return 0;
    const char *prefix = getenv(key);
    if (prefix == NULL) prefix = default_prefix;
    if (prefix == NULL) return 0;
    size_t len = strlen(prefix);
    return len > 0 && strncmp(name, prefix, len) == 0;
}

static int maybe_fail_pthread_rule(const char *suffix) {
    char file_key[128];
    char prefix_key[128];
    char trigger_key[128];
    snprintf(file_key, sizeof(file_key), "CLOWDER_TEST_PTHREAD_FAIL_FILE%s", suffix);
    const char *fail_file = getenv(file_key);
    if (fail_file == NULL) return 0;
    snprintf(prefix_key, sizeof(prefix_key), "CLOWDER_TEST_PTHREAD_FAIL_PREFIX%s", suffix);
    if (!thread_matches_prefix_key(prefix_key, "clowder-codex-s") || !path_exists(fail_file)) {
        return 0;
    }
    snprintf(trigger_key, sizeof(trigger_key), "CLOWDER_TEST_PTHREAD_FAIL_TRIGGER_FILE%s", suffix);
    const char *trigger = getenv(trigger_key);
    if (trigger != NULL) {
        while (path_exists(fail_file) && !path_exists(trigger)) usleep(1000);
    }
    if (path_exists(fail_file)) {
        consume_fail_file(fail_file);
        return 1;
    }
    return 0;
}

struct start_gate_args {
    void *(*start)(void *);
    void *arg;
};

static void *start_gate_trampoline(void *raw) {
    struct start_gate_args *gate = (struct start_gate_args *)raw;
    const char *dir = getenv("CLOWDER_TEST_PTHREAD_START_GATE_DIR");
    if (dir != NULL) {
        make_marker(dir, "gate-entered");
        const char *arm = getenv("CLOWDER_TEST_PTHREAD_START_GATE_ARM");
        if (arm != NULL) {
            int fd = open(arm, O_WRONLY | O_CREAT | O_TRUNC, 0644);
            if (fd >= 0) close(fd);
        }
        char release[4096];
        snprintf(release, sizeof(release), "%s/gate-release", dir);
        while (!path_exists(release)) usleep(1000);
    }
    void *(*start)(void *) = gate->start;
    void *arg = gate->arg;
    free(gate);
    return start(arg);
}

static void maybe_hold_futex_after_wait(long result, long futex_op) {
    if (real_syscall == NULL || result != 0) return;
    const char *dir = getenv("CLOWDER_TEST_FUTEX_HOLD_DIR");
    if (dir == NULL) return;
    if (!thread_matches_prefix("CLOWDER_TEST_FUTEX_HOLD_PREFIX", NULL)) return;
    int opcode = (int)(futex_op & 0x7f);
    if (opcode != FUTEX_WAIT && opcode != FUTEX_WAIT_BITSET) return;
    char marker[4096];
    snprintf(marker, sizeof(marker), "%s/futex-paused", dir);
    if (path_exists(marker)) return;
    make_marker(dir, "futex-paused");
    char release[4096];
    snprintf(release, sizeof(release), "%s/futex-release", dir);
    while (!path_exists(release)) usleep(1000);
    make_marker(dir, "futex-released");
}

static void maybe_hold_pthread_create(void) {
    if (!thread_matches_prefix("CLOWDER_TEST_PTHREAD_HOLD_PREFIX", NULL)) return;
    pthread_create_call_count += 1;
    const char *index_env = getenv("CLOWDER_TEST_PTHREAD_HOLD_INDEX");
    if (index_env == NULL) return;
    int hold_index = atoi(index_env);
    if (hold_index <= 0 || pthread_create_call_count != hold_index) return;
    const char *dir = getenv("CLOWDER_TEST_PTHREAD_HOLD_DIR");
    if (dir == NULL) return;
    make_marker(dir, "hold-entered");
    char release[4096];
    snprintf(release, sizeof(release), "%s/hold-release", dir);
    while (!path_exists(release)) usleep(1000);
    make_marker(dir, "hold-released");
}

static void consume_fail_file(const char *path) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        real_unlink(path);
        return;
    }
    char buf[64];
    memset(buf, 0, sizeof(buf));
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    long count = 1;
    if (n > 0) {
        char *end = NULL;
        long parsed = strtol(buf, &end, 10);
        if (end != buf && parsed > 0) count = parsed;
    }
    if (count <= 1) {
        real_unlink(path);
        return;
    }
    int out = open(path, O_WRONLY | O_TRUNC);
    if (out >= 0) {
        char text[32];
        int len = snprintf(text, sizeof(text), "%ld\n", count - 1);
        if (len > 0) {
            ssize_t ignored = write(out, text, (size_t)len);
            (void)ignored;
        }
        close(out);
    } else {
        real_unlink(path);
    }
}

int clock_gettime(clockid_t clk, struct timespec *ts) {
    pthread_once(&resolve_once, resolve_real);
    const char *pause_dir = getenv("CLOWDER_TEST_CLOCK_PAUSE_DIR");
    if (pause_dir != NULL) {
        char name[64];
        const char *thread_prefix = getenv("CLOWDER_TEST_CLOCK_THREAD_PREFIX");
        if (thread_prefix == NULL) thread_prefix = "clv-r-";
        size_t thread_prefix_len = strlen(thread_prefix);
        if (thread_prefix_len > 0 && current_thread_name(name, sizeof(name)) &&
            strncmp(name, thread_prefix, thread_prefix_len) == 0) {
            char arm[4096];
            snprintf(arm, sizeof(arm), "%s/arm", pause_dir);
            if (path_exists(arm)) {
                reader_clock_count += 1;
                const char *count_env = getenv("CLOWDER_TEST_CLOCK_PAUSE_COUNT");
                int pause_count = count_env != NULL ? atoi(count_env) : 7;
                if (pause_count <= 0) pause_count = 7;
                if (reader_clock_count == pause_count) {
                    make_marker(pause_dir, "paused");
                    char release[4096];
                    snprintf(release, sizeof(release), "%s/release", pause_dir);
                    while (!path_exists(release)) usleep(1000);
                    const char *jump_env = getenv("CLOWDER_TEST_CLOCK_JUMP_NS");
                    if (jump_env != NULL) {
                        reader_jump_ns = atoll(jump_env);
                        reader_jump_after_wait = getenv("CLOWDER_TEST_CLOCK_AFTER_WAIT") != NULL;
                        reader_jump_active = !reader_jump_after_wait;
                    }
                }
            }
        }
    }
    int rc = real_clock_gettime(clk, ts);
    if (rc == 0 && reader_jump_active && reader_jump_ns > 0) {
        long long total = (long long)ts->tv_nsec + reader_jump_ns;
        ts->tv_sec += (time_t)(total / 1000000000LL);
        ts->tv_nsec = (long)(total % 1000000000LL);
    }
    return rc;
}

long syscall(long number, ...) {
    pthread_once(&resolve_once, resolve_real);
    if (real_syscall == NULL) real_syscall = dlsym(RTLD_NEXT, "syscall");
    va_list ap;
    va_start(ap, number);
    long a1 = va_arg(ap, long);
    long a2 = va_arg(ap, long);
    long a3 = va_arg(ap, long);
    long a4 = va_arg(ap, long);
    long a5 = va_arg(ap, long);
    long a6 = va_arg(ap, long);
    va_end(ap);
    long result = real_syscall(number, a1, a2, a3, a4, a5, a6);
    if (number == SYS_futex) {
        // Do not shift the absolute kernel deadline of recv_timeout. Advance
        // the checker clock only when a real timed wait has just finished.
        if (reader_jump_after_wait && result == -1 && errno == ETIMEDOUT &&
            ((a2 & FUTEX_CMD_MASK) == FUTEX_WAIT_BITSET || (a2 & FUTEX_CMD_MASK) == FUTEX_WAIT)) {
            reader_jump_after_wait = 0;
            reader_jump_active = 1;
        }
        maybe_hold_futex_after_wait(result, a2);
    }
    return result;
}

int pthread_create(pthread_t *thread, const pthread_attr_t *attr,
                   void *(*start_routine)(void *), void *arg) {
    pthread_once(&resolve_once, resolve_real);
    if (clowder_test_pthread_fail_remaining > 0) {
        --clowder_test_pthread_fail_remaining;
        errno = EAGAIN;
        return EAGAIN;
    }
    const char *always_fail = "CLOWDER_TEST_PTHREAD_ALWAYS_FAIL_PREFIX";
    if ((getenv(always_fail) && thread_matches_prefix(always_fail, NULL)) ||
        maybe_fail_pthread_rule("") || maybe_fail_pthread_rule("_2") ||
        maybe_fail_pthread_rule("_3") || maybe_fail_pthread_rule("_4")) {
        errno = EAGAIN;
        return EAGAIN;
    }
    int rc;
    const char *enable = getenv("CLOWDER_TEST_PTHREAD_START_GATE_ENABLE_FILE");
    if (thread_matches_prefix("CLOWDER_TEST_PTHREAD_START_GATE_PREFIX", NULL) &&
        (enable == NULL || path_exists(enable))) {
        struct start_gate_args *gate = (struct start_gate_args *)malloc(sizeof(*gate));
        if (gate == NULL) {
            rc = real_pthread_create(thread, attr, start_routine, arg);
        } else {
            gate->start = start_routine;
            gate->arg = arg;
            rc = real_pthread_create(thread, attr, start_gate_trampoline, gate);
            if (rc != 0) {
                free(gate);
            } else {
                const char *dir = getenv("CLOWDER_TEST_PTHREAD_START_GATE_DIR");
                if (dir != NULL) {
                    char entered[4096];
                    snprintf(entered, sizeof(entered), "%s/gate-entered", dir);
                    while (!path_exists(entered)) usleep(1000);
                }
            }
        }
    } else {
        rc = real_pthread_create(thread, attr, start_routine, arg);
    }
    if (rc == 0) maybe_hold_pthread_create();
    return rc;
}

static int maybe_fail_fcntl(int fd, int cmd, long arg, int is_64) {
    const char *fail_file = getenv("CLOWDER_TEST_FCNTL_FAIL_FILE");
    if (fail_file != NULL && cmd == F_SETFL && (arg & O_NONBLOCK) != 0) {
        if (thread_matches_prefix("CLOWDER_TEST_FCNTL_FAIL_PREFIX", NULL) &&
            path_exists(fail_file)) {
            const char *trigger = getenv("CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE");
            if (trigger != NULL) {
                while (path_exists(fail_file) && !path_exists(trigger)) usleep(1000);
            }
            if (path_exists(fail_file)) {
                consume_fail_file(fail_file);
                errno = EINVAL;
                return -1;
            }
        }
    }
    if (is_64 && real_fcntl64 != NULL) {
        return real_fcntl64(fd, cmd, arg);
    }
    return real_fcntl(fd, cmd, arg);
}

int fcntl(int fd, int cmd, ...) {
    pthread_once(&resolve_once, resolve_real);
    if (cmd == F_GETFL || cmd == F_GETFD || cmd == F_GETOWN || cmd == F_GETSIG) {
        return real_fcntl(fd, cmd);
    }
    va_list ap;
    va_start(ap, cmd);
    long arg = va_arg(ap, long);
    va_end(ap);
    return maybe_fail_fcntl(fd, cmd, arg, 0);
}

int fcntl64(int fd, int cmd, ...) {
    pthread_once(&resolve_once, resolve_real);
    if (cmd == F_GETFL || cmd == F_GETFD || cmd == F_GETOWN || cmd == F_GETSIG) {
        return real_fcntl64 != NULL ? real_fcntl64(fd, cmd) : real_fcntl(fd, cmd);
    }
    va_list ap;
    va_start(ap, cmd);
    long arg = va_arg(ap, long);
    va_end(ap);
    return maybe_fail_fcntl(fd, cmd, arg, 1);
}

static int waitpid_should_fail(pid_t pid) {
    const char *fail_file = getenv("CLOWDER_TEST_WAITPID_FAIL_FILE");
    if (fail_file == NULL || !path_exists(fail_file)) return 0;
    const char *target_file = getenv("CLOWDER_TEST_WAITPID_TARGET_FILE");
    if (target_file != NULL) {
        if (!path_exists(target_file)) {
            if (!thread_matches_prefix("CLOWDER_TEST_WAITPID_WAIT_PREFIX", NULL)) return 0;
            int spins = 0;
            while (!path_exists(target_file) && spins < 2000) {
                usleep(1000);
                spins++;
            }
            if (!path_exists(target_file)) return 0;
        }
        int fd = open(target_file, O_RDONLY);
        if (fd >= 0) {
            char buf[64];
            memset(buf, 0, sizeof(buf));
            ssize_t n = read(fd, buf, sizeof(buf) - 1);
            close(fd);
            if (n > 0) {
                long target = strtol(buf, NULL, 10);
                if (target > 0 && (pid_t)target != pid) return 0;
            }
        }
    }
    if (!path_exists(fail_file)) return 0;
    consume_fail_file(fail_file);
    return 1;
}

static void maybe_hold_waitpid(pid_t pid, int options) {
    if ((options & WNOHANG) && getenv("CLOWDER_TEST_WAITPID_BLOCKING_ONLY")) return;
    const char *dir = getenv("CLOWDER_TEST_WAITPID_HOLD_DIR");
    if (dir == NULL) return;
    if (!thread_matches_prefix("CLOWDER_TEST_WAITPID_HOLD_PREFIX", NULL) &&
        !thread_matches_prefix("CLOWDER_TEST_WAITPID_HOLD_PREFIX_2", NULL)) return;
    const char *target_file = getenv("CLOWDER_TEST_WAITPID_HOLD_TARGET_FILE");
    if (target_file != NULL) {
        int fd = open(target_file, O_RDONLY);
        if (fd < 0) return;
        char buf[64];
        memset(buf, 0, sizeof(buf));
        ssize_t n = read(fd, buf, sizeof(buf) - 1);
        close(fd);
        if (n <= 0) return;
        long target = strtol(buf, NULL, 10);
        if (target <= 0 || (pid_t)target != pid) return;
    }
    if (atomic_exchange(&waitpid_hold_consumed, 1) != 0) return;
    make_marker(dir, "waitpid-hold-entered");
    char release[4096];
    snprintf(release, sizeof(release), "%s/waitpid-hold-release", dir);
    while (!path_exists(release)) usleep(1000);
    make_marker(dir, "waitpid-hold-done");
}

// Hold the non-reaping ownership check independently of the final wait.
int waitid(idtype_t type, id_t id, siginfo_t *info, int options) {
    pthread_once(&resolve_once, resolve_real);
    if (getenv("CLOWDER_TEST_WAITID_ONLY") && type == P_PID &&
        (options & WNOHANG) && (options & WNOWAIT)) {
        maybe_hold_waitpid((pid_t)id, options);
    }
    return real_waitid(type, id, info, options);
}

pid_t waitpid(pid_t pid, int *status, int options) {
    pthread_once(&resolve_once, resolve_real);
    if (!getenv("CLOWDER_TEST_WAITID_ONLY")) maybe_hold_waitpid(pid, options);
    if (waitpid_should_fail(pid)) {
        errno = ECHILD;
        return -1;
    }
    return real_waitpid(pid, status, options);
}

pid_t wait4(pid_t pid, int *status, int options, struct rusage *rusage) {
    pthread_once(&resolve_once, resolve_real);
    if (!getenv("CLOWDER_TEST_WAITID_ONLY")) maybe_hold_waitpid(pid, options);
    if (waitpid_should_fail(pid)) {
        errno = ECHILD;
        return -1;
    }
    return real_wait4(pid, status, options, rusage);
}

int kill(pid_t pid, int sig) {
    pthread_once(&resolve_once, resolve_real);
    const char *log_file = getenv("CLOWDER_TEST_KILL_LOG_FILE");
    const char *target_file = getenv("CLOWDER_TEST_KILL_TARGET_PID_FILE");
    if (sig != 0 && log_file != NULL && target_file != NULL && path_exists(target_file)) {
        int fd = open(target_file, O_RDONLY);
        if (fd >= 0) {
            char buf[64];
            memset(buf, 0, sizeof(buf));
            ssize_t n = read(fd, buf, sizeof(buf) - 1);
            close(fd);
            if (n > 0) {
                long target = strtol(buf, NULL, 10);
                if (target > 0 && (pid == (pid_t)target || pid == -(pid_t)target)) {
                    int out = open(log_file, O_WRONLY | O_CREAT | O_APPEND, 0644);
                    if (out >= 0) {
                        char line[64];
                        int len = snprintf(line, sizeof(line), "%ld:%d\n", (long)pid, sig);
                        if (len > 0) {
                            ssize_t ignored = write(out, line, (size_t)len);
                            (void)ignored;
                        }
                        close(out);
                    }
                }
            }
        }
    }
    return real_kill(pid, sig);
}

static void maybe_delay_unlink(const char *path) {
    const char *delay_name = getenv("CLOWDER_TEST_UNLINK_DELAY_NAME");
    if (delay_name == NULL || path == NULL) return;
    const char *base = strrchr(path, '/');
    base = base == NULL ? path : base + 1;
    if (strcmp(base, delay_name) != 0) return;
    if (atomic_exchange(&unlink_delay_consumed, 1) != 0) return;
    const char *dir = getenv("CLOWDER_TEST_EVIDENCE_DIR");
    if (dir != NULL) make_marker(dir, "delay-entered");
    const char *release = getenv("CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE");
    if (release != NULL) {
        while (!path_exists(release)) usleep(1000);
    } else {
        usleep(700000);
    }
    if (dir != NULL) make_marker(dir, "delay-done");
}

int unlink(const char *path) {
    pthread_once(&resolve_once, resolve_real);
    maybe_delay_unlink(path);
    return real_unlink(path);
}

int unlinkat(int dirfd, const char *path, int flags) {
    pthread_once(&resolve_once, resolve_real);
    maybe_delay_unlink(path);
    return real_unlinkat(dirfd, path, flags);
}
"#;
    std::fs::write(&source, body).unwrap();
    let status = Command::new("cc")
        .arg("-shared")
        .arg("-fPIC")
        .arg("-O2")
        .arg("-o")
        .arg(&library)
        .arg(&source)
        .arg("-ldl")
        .arg("-lpthread")
        .status()
        .expect("cc must be available for the injected regression harness");
    assert!(status.success(), "test injection library must compile");
    library
}

fn approval_evidence_dir() -> TempDir {
    // The Linux loader splits LD_PRELOAD on spaces, even inside a library path.
    if cfg!(target_os = "linux") && std::env::temp_dir().to_string_lossy().contains(' ') {
        return tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .expect("create private approval test directory in /tmp");
    }
    TempDir::new().unwrap()
}

fn run_injected_child_test(test_name: &str, evidence_dir: &Path, extra_env: &[(&str, String)]) {
    let library = build_test_inject_library(evidence_dir);
    let stdout_path = evidence_dir.join("child.stdout");
    let stderr_path = evidence_dir.join("child.stderr");
    let stdout_file = std::fs::File::create(&stdout_path).unwrap();
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut command = Command::new(exe);
    command
        .arg("--exact")
        .arg(test_name)
        .arg("--nocapture")
        .env("LD_PRELOAD", &library)
        .env("CLOWDER_TEST_CHILD_ACTIVE", "1")
        .env("CLOWDER_TEST_EVIDENCE_DIR", evidence_dir)
        .stdout(std::process::Stdio::from(stdout_file))
        .stderr(std::process::Stdio::from(stderr_file));
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("injected child test must start");
    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        match child.try_wait().expect("wait injected child") {
            Some(status) => break Some(status),
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = std::fs::read_to_string(&stdout_path).unwrap_or_default();
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let Some(status) = status else {
        panic!(
            "injected child test `{test_name}` exceeded bounded wait\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
        );
    };
    assert!(
        status.success() && stdout.contains("1 passed; 0 failed"),
        "injected child test `{test_name}` failed; status={status:?}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
}

fn write_hang_initialize_script(dir: &Path, pid_path: &Path) -> PathBuf {
    let path = dir.join(format!("hang-init-{}.py", unique_suffix()));
    let pid_literal = format!("{:?}", pid_path.to_string_lossy().to_string());
    let body = format!(
        r#"#!/usr/bin/python3
import os
import time

PID_PATH = {pid_literal}
with open(PID_PATH, "w") as handle:
    handle.write(str(os.getpid()))
time.sleep(60)
"#
    );
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_hanging_version_script(dir: &Path, pid_path: &Path) -> PathBuf {
    let path = dir.join(format!("hanging-version-{}.py", unique_suffix()));
    let pid_literal = format!("{:?}", pid_path.to_string_lossy().to_string());
    let body = format!(
        r#"#!/usr/bin/python3
import os
import sys
import time

PID_PATH = {pid_literal}

if "--version" in sys.argv:
    with open(PID_PATH, "w") as handle:
        handle.write(str(os.getpid()))
    time.sleep(30)
    sys.exit(0)
time.sleep(30)
"#
    );
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_version_descendant_script(
    dir: &Path,
    main_pid_path: &Path,
    descendant_pid_path: &Path,
) -> PathBuf {
    let path = dir.join(format!("version-descendant-{}.py", unique_suffix()));
    let main_literal = format!("{:?}", main_pid_path.to_string_lossy().to_string());
    let descendant_literal = format!("{:?}", descendant_pid_path.to_string_lossy().to_string());
    let body = format!(
        r#"#!/usr/bin/python3
import os
import subprocess
import sys

MAIN_PID = {main_literal}
DESCENDANT_PID = {descendant_literal}

if "--version" in sys.argv:
    with open(MAIN_PID, "w") as handle:
        handle.write(str(os.getpid()))
    session_root = os.path.dirname(os.environ.get("CODEX_HOME", ""))
    with open(os.path.join(session_root, "session-marker"), "wb") as handle:
        handle.write(b"marker")
    child = subprocess.Popen(["/bin/sleep", "30"])
    with open(DESCENDANT_PID, "w") as handle:
        handle.write(str(child.pid))
    print("codex-cli 0.179.0", flush=True)
    sys.exit(0)
"#
    );
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_version_detached_descendant_script(
    dir: &Path,
    main_pid_path: &Path,
    descendant_pid_path: &Path,
    marker_path: &Path,
) -> PathBuf {
    let path = dir.join(format!("version-detached-{}.py", unique_suffix()));
    let main_literal = format!("{:?}", main_pid_path.to_string_lossy().to_string());
    let descendant_literal = format!("{:?}", descendant_pid_path.to_string_lossy().to_string());
    let marker_literal = format!("{:?}", marker_path.to_string_lossy().to_string());
    let body = format!(
        r#"#!/usr/bin/python3
import os
import subprocess
import sys

MAIN_PID = {main_literal}
DESCENDANT_PID = {descendant_literal}
MARKER = {marker_literal}

if "--version" in sys.argv:
    with open(MAIN_PID, "w") as handle:
        handle.write(str(os.getpid()))
    session_root = os.path.dirname(os.environ.get("CODEX_HOME", ""))
    with open(os.path.join(session_root, "version-timeout-marker"), "wb") as handle:
        handle.write(b"marker")
    child = subprocess.Popen(
        ["/bin/sleep", "30"], start_new_session=True, cwd="/"
    )
    with open(DESCENDANT_PID, "w") as handle:
        handle.write(str(child.pid))
    print("codex-cli 0.179.0", flush=True)
    sys.exit(0)
"#
    );
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_opencode_idle_script(dir: &Path, pid_path: &Path) -> PathBuf {
    let path = dir.join(format!("opencode-idle-{}.py", unique_suffix()));
    let pid_literal = format!("{:?}", pid_path.to_string_lossy().to_string());
    let body = format!(
        r#"#!/usr/bin/python3
import os
import time

PID_PATH = {pid_literal}
with open(PID_PATH, "w") as handle:
    handle.write(str(os.getpid()))
time.sleep(60)
"#
    );
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_r3_spawn_script(
    dir: &Path,
    pid_path: &Path,
    target_pid_path: Option<&Path>,
    version_marker: Option<(&Path, &Path)>,
) -> PathBuf {
    let path = dir.join(format!("r3-spawn-{}.py", unique_suffix()));
    let pid_literal = format!("{:?}", pid_path.to_string_lossy().to_string());
    let gate = match version_marker {
        Some((marker, release)) => format!(
            r#"
if "--version" in sys.argv:
    with open({marker:?}, "w") as handle:
        handle.write("ready")
    while not os.path.exists({release:?}):
        time.sleep(0.005)
    print("codex-cli 0.179.0", flush=True)
    sys.exit(0)
"#,
            marker = marker.to_string_lossy().to_string(),
            release = release.to_string_lossy().to_string(),
        ),
        None => r#"
if "--version" in sys.argv:
    print("codex-cli 0.179.0", flush=True)
    sys.exit(0)
"#
        .to_owned(),
    };
    let target_write = match target_pid_path {
        Some(path) => format!(
            r#"
with open({path:?}, "w") as handle:
    handle.write(str(os.getpid()))
"#,
            path = path.to_string_lossy().to_string(),
        ),
        None => String::new(),
    };
    let body = format!(
        r#"#!/usr/bin/python3
import os
import sys
import time

PID_PATH = {pid_literal}

{gate}
with open(PID_PATH, "w") as handle:
    handle.write(str(os.getpid()))
{target_write}time.sleep(60)
"#
    );
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_init_wait_script(dir: &Path, pid_path: &Path, init_marker: &Path) -> PathBuf {
    let path = dir.join(format!("init-wait-{}.py", unique_suffix()));
    let pid_literal = format!("{:?}", pid_path.to_string_lossy().to_string());
    let marker_literal = format!("{:?}", init_marker.to_string_lossy().to_string());
    let body = format!(
        r#"#!/usr/bin/python3
import os
import sys
import time

PID_PATH = {pid_literal}
INIT_MARKER = {marker_literal}

if "--version" in sys.argv:
    print("codex-cli 0.179.0", flush=True)
    sys.exit(0)
with open(PID_PATH, "w") as handle:
    handle.write(str(os.getpid()))
line = sys.stdin.readline()
if line:
    with open(INIT_MARKER, "w") as handle:
        handle.write("initialize-received")
while True:
    time.sleep(1)
"#
    );
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

// The exited leader pins the PGID while descendants still own stdout.
// Verify waitable exit here and ECHILD after the owned group sweep.
fn version_leader_waitable(pid: u32) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    assert_eq!(result, 0, "version leader must remain our child");
    unsafe { info.assume_init().si_pid() == pid as i32 }
}

fn pid_running(pid: u32) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => {
            let state = text
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .unwrap_or("");
            !matches!(state, "Z" | "X")
        }
        Err(_) => false,
    }
}

fn named_thread_present(name: &str) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
        return false;
    };
    for entry in entries.flatten() {
        let comm = entry.path().join("comm");
        if let Ok(text) = std::fs::read_to_string(comm)
            && text.trim() == name
        {
            return true;
        }
    }
    false
}

struct ApprovalPauseStopState {
    calls: usize,
    completed: usize,
    released: bool,
}

struct ApprovalPauseTransport {
    inner: Arc<StdioTransport>,
    block_method: &'static str,
    send_entered: Arc<(Mutex<bool>, Condvar)>,
    send_release: Arc<(Mutex<bool>, Condvar)>,
    stop_state: Arc<(Mutex<ApprovalPauseStopState>, Condvar)>,
}

impl ApprovalPauseTransport {
    fn stop_gate(&self) {
        let (lock, ready) = &*self.stop_state;
        {
            let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls += 1;
            ready.notify_all();
            while !state.released {
                state = ready
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
    }
}

impl CodexTransport for ApprovalPauseTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        if method == self.block_method {
            {
                let (lock, ready) = &*self.send_entered;
                *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
                ready.notify_all();
            }
            {
                let (lock, ready) = &*self.send_release;
                let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                while !*guard {
                    guard = ready
                        .wait(guard)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
        }
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        self.inner.shutdown_confirmed()
    }

    fn stop_blocking(&self) {
        self.stop_gate();
        let status = self.inner.stop_blocking_confirmed();
        let (lock, ready) = &*self.stop_state;
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if status {
            state.completed += 1;
        }
        ready.notify_all();
    }

    fn stop_blocking_confirmed(&self) -> bool {
        self.stop_gate();
        let status = self.inner.stop_blocking_confirmed();
        let (lock, ready) = &*self.stop_state;
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if status {
            state.completed += 1;
        }
        ready.notify_all();
        status
    }
}

#[tokio::test]
async fn codex_adapter_cancel_after_approval_permit_blocks_final_stdin_write() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = approval_evidence_dir();
        run_injected_child_test(
            "codex_adapter_cancel_after_approval_permit_blocks_final_stdin_write",
            evidence.path(),
            &[(
                "CLOWDER_TEST_CLOCK_PAUSE_DIR",
                evidence.path().to_string_lossy().to_string(),
            )],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let arm = evidence.join("arm");
    let paused = evidence.join("paused");
    let release = evidence.join("release");

    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let project = make_project(&work);
    let script = write_approval_gate_script(work.path());
    let stdin_log = work.path().join("child-stdin.log");
    let trigger = work.path().join("trigger-approval");
    let emitted = work.path().join("approval-emitted");
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let mut cmd = Command::new(&script);
    cmd.arg(&stdin_log)
        .arg(&trigger)
        .arg(&emitted)
        .env("CODEX_HOME", config.session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(700),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let send_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let send_release = Arc::new((Mutex::new(false), Condvar::new()));
    let stop_state = Arc::new((
        Mutex::new(ApprovalPauseStopState {
            calls: 0,
            completed: 0,
            released: false,
        }),
        Condvar::new(),
    ));
    struct ReleaseStopAndSend {
        stop_state: Arc<(Mutex<ApprovalPauseStopState>, Condvar)>,
        send_release: Arc<(Mutex<bool>, Condvar)>,
    }
    impl Drop for ReleaseStopAndSend {
        fn drop(&mut self) {
            let (lock, ready) = &*self.stop_state;
            lock.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .released = true;
            ready.notify_all();
            let (lock, ready) = &*self.send_release;
            *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
            ready.notify_all();
        }
    }
    let _release_guard = ReleaseStopAndSend {
        stop_state: Arc::clone(&stop_state),
        send_release: Arc::clone(&send_release),
    };
    let transport: Arc<dyn CodexTransport> = Arc::new(ApprovalPauseTransport {
        inner: Arc::clone(&inner),
        block_method: "model/list",
        send_entered: Arc::clone(&send_entered),
        send_release: Arc::clone(&send_release),
        stop_state: Arc::clone(&stop_state),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    wait_for_condition(Duration::from_secs(2), || {
        std::fs::read(&stdin_log)
            .map(|bytes| String::from_utf8_lossy(&bytes).contains("\"initialized\""))
            .unwrap_or(false)
    })
    .await;

    let probe_adapter = Arc::clone(&adapter);
    let probe_project = project.clone();
    let probe = tokio::spawn(async move { probe_adapter.probe_directory(&probe_project).await });
    wait_for_condition(Duration::from_secs(2), || {
        *send_entered
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    })
    .await;
    let before = std::fs::read(&stdin_log).expect("stdin log readable");
    std::fs::write(&arm, b"arm").unwrap();
    std::fs::write(&trigger, b"go").unwrap();
    wait_for_condition(Duration::from_secs(2), || paused.exists()).await;

    let cancel_started = Instant::now();
    probe.abort();
    let error = probe
        .await
        .expect_err("probe request future must be dropped on cancel");
    assert!(error.is_cancelled(), "probe request must be cancelled");
    let cancel_elapsed = cancel_started.elapsed();
    assert!(
        cancel_elapsed < Duration::from_millis(250),
        "explicit abort cancel must not wait for a paused pre-write reader; elapsed={cancel_elapsed:?}"
    );
    assert!(
        paused.exists(),
        "approval response writer must still be paused before its final write"
    );
    wait_for_condition(Duration::from_secs(2), || {
        let stop_state = stop_state
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stop_state.calls >= 1
    })
    .await;

    std::fs::write(&release, b"release").unwrap();
    wait_for_condition(Duration::from_secs(2), || {
        let stop_state = stop_state
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stop_state.calls >= 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let after = std::fs::read(&stdin_log).expect("stdin log readable");
    let text = String::from_utf8_lossy(&after);
    assert_eq!(
        before,
        after,
        "approval response that had permission but was cancelled before the final write must not reach stdin; before={} after={}",
        String::from_utf8_lossy(&before),
        text
    );
    assert!(
        !text.contains("-32601") && !text.contains("\"id\":99"),
        "approval fail-closed response must never be written after cancellation"
    );

    let (lock, ready) = &*stop_state;
    lock.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .released = true;
    ready.notify_all();
    let (lock, ready) = &*send_release;
    *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
    ready.notify_all();
    wait_pid_gone(pid);
    adapter.shutdown().await;
    assert!(!adapter.session_environment().session_root.exists());
}

struct UnconfirmedStopTransport {
    inner: Arc<StdioTransport>,
    confirm: Arc<AtomicBool>,
    stop_calls: Arc<AtomicU64>,
}

impl CodexTransport for UnconfirmedStopTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        let inner = Arc::clone(&self.inner);
        let confirm = Arc::clone(&self.confirm);
        Box::pin(async move {
            if confirm.load(Ordering::SeqCst) {
                inner.shutdown_confirmed().await
            } else {
                false
            }
        })
    }

    fn stop_blocking(&self) {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
        if self.confirm.load(Ordering::SeqCst) {
            self.inner.stop_blocking();
        }
    }

    fn stop_blocking_confirmed(&self) -> bool {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
        if self.confirm.load(Ordering::SeqCst) {
            self.inner.stop_blocking_confirmed()
        } else {
            false
        }
    }
}

#[tokio::test]
async fn codex_adapter_launch_failure_unconfirmed_stop_retains_directory_until_retry() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.arg("--fake-behavior=missing-codex-home-slow-stop")
        .env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(700),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let confirm = Arc::new(AtomicBool::new(false));
    let stop_calls = Arc::new(AtomicU64::new(0));
    let transport: Arc<dyn CodexTransport> = Arc::new(UnconfirmedStopTransport {
        inner: Arc::clone(&inner),
        confirm: Arc::clone(&confirm),
        stop_calls: Arc::clone(&stop_calls),
    });
    let error = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::Protocol(_)), "{error:?}");
    assert!(
        pid_alive(pid),
        "unconfirmed initialize failure must not report the process stopped"
    );
    assert!(
        session_root.exists(),
        "unconfirmed stop/reap must retain the session directory for retry"
    );
    assert!(!adapter_reaped(pid));

    confirm.store(true, Ordering::SeqCst);
    wait_for_condition(Duration::from_secs(3), || {
        !pid_alive(pid) && !session_root.exists()
    })
    .await;
    assert!(child_waitpid_reaped(pid));
    assert!(
        stop_calls.load(Ordering::SeqCst) >= 2,
        "retry must call the confirmation-returning stop path again"
    );
}

fn adapter_reaped(pid: u32) -> bool {
    child_waitpid_reaped(pid)
}

#[tokio::test]
async fn codex_adapter_cancelled_launch_unconfirmed_stop_retains_directory_until_retry() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let pid_path = work.path().join("hang-init.pid");
    let script = write_hang_initialize_script(work.path(), &pid_path);
    let mut config = base_config(&work, script.clone(), auth, Vec::new());
    config.request_timeout = Duration::from_secs(30);
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(700),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let confirm = Arc::new(AtomicBool::new(false));
    let stop_calls = Arc::new(AtomicU64::new(0));
    let transport: Arc<dyn CodexTransport> = Arc::new(UnconfirmedStopTransport {
        inner: Arc::clone(&inner),
        confirm: Arc::clone(&confirm),
        stop_calls: Arc::clone(&stop_calls),
    });
    let launch_task = tokio::spawn(CodexAdapter::with_transport(config, transport));
    wait_for_condition(Duration::from_secs(3), || {
        pid_file_value(&pid_path).is_some()
    })
    .await;
    let cancel_started = Instant::now();
    launch_task.abort();
    let cancelled = launch_task.await;
    assert!(cancelled.is_err(), "launch task must be cancelled");
    assert!(
        cancel_started.elapsed() < Duration::from_millis(250),
        "cancellation must hand off unconfirmed rollback without blocking"
    );
    wait_for_condition(Duration::from_secs(2), || {
        stop_calls.load(Ordering::SeqCst) >= 2
    })
    .await;
    std::thread::sleep(Duration::from_millis(100));
    assert!(pid_alive(pid), "unconfirmed child must remain owned/alive");
    assert!(
        session_root.exists(),
        "unconfirmed cancellation rollback must preserve the session directory"
    );

    confirm.store(true, Ordering::SeqCst);
    wait_for_condition(Duration::from_secs(3), || {
        !pid_alive(pid) && !session_root.exists()
    })
    .await;
    assert!(child_waitpid_reaped(pid));
}

struct FailOnceCleanupTransport {
    inner: Arc<StdioTransport>,
    fail_next_stop: Arc<AtomicBool>,
}

impl FailOnceCleanupTransport {
    fn consume_failure(&self) -> bool {
        self.fail_next_stop.swap(false, Ordering::SeqCst)
    }
}

impl CodexTransport for FailOnceCleanupTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        let inner = Arc::clone(&self.inner);
        let fail = self.consume_failure();
        Box::pin(async move {
            if !fail {
                inner.shutdown().await;
            }
        })
    }

    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        let inner = Arc::clone(&self.inner);
        let fail = self.consume_failure();
        Box::pin(async move {
            if fail {
                false
            } else {
                inner.shutdown_confirmed().await
            }
        })
    }

    fn stop_blocking(&self) {
        if !self.consume_failure() {
            self.inner.stop_blocking();
        }
    }

    fn stop_blocking_confirmed(&self) -> bool {
        if self.consume_failure() {
            false
        } else {
            self.inner.stop_blocking_confirmed()
        }
    }
}

#[tokio::test]
async fn codex_adapter_cleanup_retry_after_unconfirmed_stop_reaps_and_removes_directory() {
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_hanging_stdio_script(work.path());
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let transport: Arc<dyn CodexTransport> = Arc::new(FailOnceCleanupTransport {
        inner: Arc::clone(&inner),
        fail_next_stop: Arc::new(AtomicBool::new(true)),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();

    adapter.shutdown().await;
    assert!(
        pid_alive(pid),
        "first failed stop must leave the real child alive"
    );
    assert!(
        session_root.exists(),
        "first failed stop must retain the session directory"
    );
    assert!(
        !adapter.process_exited(),
        "retired adapter must not report the still-live process as exited"
    );

    adapter.shutdown().await;
    assert!(
        !pid_alive(pid),
        "later shutdown call after failure must retry and reap the child"
    );
    assert!(child_waitpid_reaped(pid));
    assert!(
        !session_root.exists(),
        "successful retry must complete directory cleanup"
    );
    assert!(adapter.process_exited());
}

#[tokio::test]
async fn codex_adapter_shutdown_worker_creation_panic_recovers_waiters() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-pthread-once");
        std::fs::write(&fail_file, b"fail").unwrap();
        run_injected_child_test(
            "codex_adapter_shutdown_worker_creation_panic_recovers_waiters",
            evidence.path(),
            &[(
                "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                fail_file.to_string_lossy().to_string(),
            )],
        );
        return;
    }
    let fail_file = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_hanging_stdio_script(work.path());
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let transport: Arc<dyn CodexTransport> = Arc::new(GatedShutdownTransport {
        inner,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    let async_waiter = tokio::spawn({
        let adapter = Arc::clone(&adapter);
        async move { adapter.shutdown().await }
    });
    wait_for_condition(Duration::from_secs(2), || entered.load(Ordering::SeqCst)).await;
    let sync_adapter = Arc::clone(&adapter);
    let sync_waiter = std::thread::spawn(move || {
        sync_adapter.shutdown_and_wait_bounded_for_test(Duration::from_secs(2))
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = Instant::now();
    release.store(true, Ordering::SeqCst);
    let async_result = tokio::time::timeout(Duration::from_secs(2), async_waiter).await;
    let sync_result = tokio::task::spawn_blocking(move || sync_waiter.join())
        .await
        .expect("sync waiter join task must not panic")
        .expect("sync waiter thread must not panic");
    assert!(
        sync_result,
        "synchronous waiter must observe recovered confirmed cleanup"
    );
    let async_result = async_result.expect("shutdown waiter must not time out");
    assert!(
        async_result.is_ok(),
        "shutdown waiter task must complete cleanly after scheduling panic: {async_result:?}; elapsed={:?}",
        started.elapsed()
    );
    assert!(
        !fail_file.exists(),
        "pthread failure injection must have been consumed by the shared cleanup attempt"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "recovered shutdown waiters must stay bounded"
    );
    assert!(!pid_alive(pid));
    assert!(child_waitpid_reaped(pid));
    assert!(!session_root.exists());
    assert!(adapter.process_exited());
}

struct GatedShutdownTransport {
    inner: Arc<StdioTransport>,
    entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
}

impl CodexTransport for GatedShutdownTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        let inner = Arc::clone(&self.inner);
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.store(true, Ordering::SeqCst);
            while !release.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            inner.shutdown_confirmed().await
        })
    }

    fn stop_blocking(&self) {
        self.inner.stop_blocking();
    }

    fn stop_blocking_confirmed(&self) -> bool {
        self.inner.stop_blocking_confirmed()
    }
}
struct RetryFailureTransport {
    inner: Arc<StdioTransport>,
    confirm: Arc<AtomicBool>,
    entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    attempts: Arc<AtomicU64>,
}

impl CodexTransport for RetryFailureTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        let inner = Arc::clone(&self.inner);
        let confirm = Arc::clone(&self.confirm);
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        let attempts = Arc::clone(&self.attempts);
        Box::pin(async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            if confirm.load(Ordering::SeqCst) {
                inner.shutdown_confirmed().await
            } else {
                entered.store(true, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                false
            }
        })
    }

    fn stop_blocking(&self) {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.confirm.load(Ordering::SeqCst) {
            self.inner.stop_blocking();
        }
    }

    fn stop_blocking_confirmed(&self) -> bool {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.confirm.load(Ordering::SeqCst) {
            self.inner.stop_blocking_confirmed()
        } else {
            false
        }
    }
}

#[tokio::test]
async fn codex_adapter_cleanup_retry_thread_creation_failure_preserves_retry_eligibility() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-cleanup-retry");
        std::fs::write(&fail_file, b"fail").unwrap();
        run_injected_child_test(
            "codex_adapter_cleanup_retry_thread_creation_failure_preserves_retry_eligibility",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX",
                    "clowder-codex-c".to_owned(),
                ),
            ],
        );
        return;
    }
    let fail_file = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_hanging_stdio_script(work.path());
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let confirm = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicU64::new(0));
    let transport: Arc<dyn CodexTransport> = Arc::new(RetryFailureTransport {
        inner,
        confirm: Arc::clone(&confirm),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        attempts: Arc::clone(&attempts),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();

    let waiter1 = tokio::spawn({
        let adapter = Arc::clone(&adapter);
        async move { adapter.shutdown().await }
    });
    wait_for_condition(Duration::from_secs(2), || entered.load(Ordering::SeqCst)).await;
    let waiter2 = tokio::spawn({
        let adapter = Arc::clone(&adapter);
        async move { adapter.shutdown().await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = Instant::now();
    release.store(true, Ordering::SeqCst);
    let (first, second) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(2), waiter1),
        tokio::time::timeout(Duration::from_secs(2), waiter2),
    );
    assert!(first.is_ok(), "first waiter must return within bound");
    assert!(second.is_ok(), "second waiter must return within bound");
    assert!(first.unwrap().is_ok(), "first task must complete cleanly");
    assert!(second.unwrap().is_ok(), "second task must complete cleanly");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "both concurrent waiters must be woken after retry scheduling failure; elapsed={:?}",
        started.elapsed()
    );
    wait_for_condition(Duration::from_secs(2), || !fail_file.exists()).await;
    assert!(
        !fail_file.exists(),
        "cleanup retry thread-creation injection must have been consumed"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "concurrent shutdown calls must join the same attempt generation"
    );
    assert!(pid_alive(pid), "failed stop must retain the live child");
    assert!(
        session_root.exists(),
        "failed stop must retain the session directory"
    );

    confirm.store(true, Ordering::SeqCst);
    let retry = tokio::time::timeout(Duration::from_secs(3), adapter.shutdown()).await;
    assert!(
        retry.is_ok(),
        "later shutdown call must re-claim and finish"
    );
    assert!(
        !pid_alive(pid),
        "re-claimed attempt after fault clearing must reap the child"
    );
    assert!(child_waitpid_reaped(pid));
    assert!(
        !session_root.exists(),
        "re-claimed attempt must remove the session directory"
    );
    assert!(attempts.load(Ordering::SeqCst) >= 2);
    assert!(adapter.process_exited());
}

fn run_with_gated_rollback_retry(test_name: &str, evidence: &Path, failures: &[(&str, String)]) {
    let mut env = failures.to_vec();
    env.extend([
        (
            "CLOWDER_TEST_PTHREAD_START_GATE_PREFIX",
            "clw-recovery".into(),
        ),
        (
            "CLOWDER_TEST_PTHREAD_START_GATE_DIR",
            evidence.display().to_string(),
        ),
        (
            "CLOWDER_TEST_PTHREAD_START_GATE_ENABLE_FILE",
            evidence.join("enable").display().to_string(),
        ),
    ]);
    run_injected_child_test(test_name, evidence, &env);
}

fn arm_rollback_retry_gate() -> PathBuf {
    // Arm only after the version child starts. The launch thread's failures
    // do not stop the independent recovery driver from starting a retry.
    let evidence = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").unwrap());
    std::fs::write(evidence.join("enable"), b"").unwrap();
    evidence
}

#[tokio::test]
async fn codex_adapter_launch_version_cancel_scheduling_failure_recovers() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_with_gated_rollback_retry(
            "codex_adapter_launch_version_cancel_scheduling_failure_recovers",
            evidence.path(),
            &[],
        );
        return;
    }
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let pid_path = work.path().join("version-child.pid");
    let script = write_hanging_version_script(work.path(), &pid_path);
    let mut config = base_config(&work, script, auth, Vec::new());
    config.request_timeout = Duration::from_secs(30);
    let session_root = config.session_root.clone();
    let pid_path_thread = pid_path.clone();
    let session_root_thread = session_root.clone();
    std::thread::Builder::new()
        .name("clowder-test-la".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let launch_task = tokio::spawn(CodexAdapter::launch(config));
                wait_for_condition(Duration::from_secs(3), || {
                    pid_file_value(&pid_path_thread).is_some()
                })
                .await;
                let pid: u32 = std::fs::read_to_string(&pid_path_thread)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let _kill_guard = KillPidOnDrop { pid };
                let evidence = arm_rollback_retry_gate();
                // Zero blocking workers exist, so Tokio turns the second
                // EAGAIN into a NoThreads worker-creation panic absorbed by
                // the scheduling guard (distinct from the saturated-pool
                // queue fallback exercised by the initialize scenario).
                // Keep fault-count file I/O out of the cancellation budget.
                // SAFETY: the preloaded fixture owns this unsigned int in the
                // caller's TLS. The current-thread runtime stays on this thread.
                let remaining_failures = unsafe {
                    libc::dlsym(
                        libc::RTLD_DEFAULT,
                        c"clowder_test_pthread_fail_remaining".as_ptr(),
                    )
                    .cast::<std::cell::Cell<libc::c_uint>>()
                    .as_ref()
                }
                .expect("rollback fault counter must be available");
                remaining_failures.set(2);
                let started = Instant::now();
                launch_task.abort();
                let cancelled = launch_task.await;
                let elapsed = started.elapsed();
                let error = cancelled.expect_err("launch task must be cancelled");
                assert!(
                    error.is_cancelled(),
                    "launch task must be cancelled rather than panicking: {error:?}"
                );
                assert!(
                    !error.is_panic(),
                    "scheduling failures must not panic the launch task: {error:?}"
                );
                assert!(
                    elapsed < Duration::from_millis(250),
                    "cancellation with rollback scheduling failure must stay bounded; elapsed={elapsed:?}"
                );
                assert_eq!(
                    remaining_failures.get(),
                    0,
                    "dedicated-thread and zero-worker blocking creation failures must be consumed"
                );
                // Count the retry rendezvous against the original cleanup budget.
                let deadline = Instant::now() + Duration::from_secs(4);
                let remaining = || deadline.saturating_duration_since(Instant::now());
                let entered = evidence.join("gate-entered");
                wait_for_condition(remaining(), || entered.exists()).await;
                assert!(
                    session_root_thread.exists(),
                    "scheduling failure must retain the unconfirmed session directory"
                );
                assert!(pid_alive(pid), "unstarted rollback must retain the version child");

                // Let the already scheduled retry run without a new submission.
                std::fs::write(evidence.join("gate-release"), b"go").unwrap();
                wait_for_condition(remaining(), || {
                    !pid_alive(pid) && !session_root_thread.exists()
                })
                .await;
                assert!(!pid_alive(pid));
                assert!(child_waitpid_reaped(pid));
                assert!(!session_root_thread.exists());
            });
        })
        .unwrap()
        .join()
        .expect("version scheduling-failure scenario must not panic");
}

#[tokio::test]
async fn codex_adapter_launch_initialize_cancel_scheduling_failure_recovers() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            "codex_adapter_launch_initialize_cancel_scheduling_failure_recovers",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_PREFIX",
                    "clw-recovery".into(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_DIR",
                    evidence.path().display().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_ENABLE_FILE",
                    evidence.path().join("enable").display().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").unwrap());
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let pid_path = work.path().join("init-child.pid");
    let init_marker = work.path().join("init-received");
    let script = write_init_wait_script(work.path(), &pid_path, &init_marker);
    let mut config = base_config(&work, script, auth, Vec::new());
    config.request_timeout = Duration::from_secs(30);
    let session_root = config.session_root.clone();
    let pid_path_thread = pid_path.clone();
    let init_marker_thread = init_marker.clone();
    let session_root_thread = session_root.clone();
    std::thread::Builder::new()
        .name("clowder-test-la".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let launch_task = tokio::spawn(CodexAdapter::launch(config));
                wait_for_condition(Duration::from_secs(3), || {
                    pid_file_value(&pid_path_thread).is_some() && init_marker_thread.exists()
                })
                .await;
                let pid: u32 = std::fs::read_to_string(&pid_path_thread)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let _kill_guard = KillPidOnDrop { pid };
                // Occupy every existing blocking worker before arming the
                // failure so the rollback fallback must attempt worker
                // creation and hit the injected EAGAIN instead of reusing an
                // idle worker.
                let hold_entered = Arc::new(AtomicUsize::new(0));
                // Also wake the workers on assertion failure so runtime shutdown
                // cannot obscure the original panic with the child timeout.
                let hold_release = GateOpenOnDrop {
                    gate: Arc::new((Mutex::new(false), Condvar::new())),
                };
                let mut holds = Vec::new();
                for _ in 0..8 {
                    let entered = Arc::clone(&hold_entered);
                    let release = Arc::clone(&hold_release.gate);
                    holds.push(tokio::task::spawn_blocking(move || {
                        entered.fetch_add(1, Ordering::SeqCst);
                        let (lock, ready) = &*release;
                        drop(ready.wait_while(lock.lock().unwrap(), |open| !*open).unwrap());
                    }));
                }
                wait_for_condition(Duration::from_secs(3), || {
                    hold_entered.load(Ordering::SeqCst) >= 8
                })
                .await;
                // Let recovery prestart its reserve, then gate every new retry
                // worker before cancellation publishes the stop and rollback jobs.
                std::fs::write(evidence.join("enable"), b"").unwrap();
                // Count both scheduling attempts for stop and rollback without
                // synchronous fixture file I/O inside the cancellation budget.
                // SAFETY: the test fixture owns this unsigned int in the caller's
                // TLS. The current-thread runtime stays on this thread.
                let remaining_failures = unsafe {
                    libc::dlsym(
                        libc::RTLD_DEFAULT,
                        c"clowder_test_pthread_fail_remaining".as_ptr(),
                    )
                    .cast::<std::cell::Cell<libc::c_uint>>()
                    .as_ref()
                }
                .expect("scheduling fault counter must be available");
                remaining_failures.set(4);
                let started = Instant::now();
                launch_task.abort();
                let cancelled = launch_task.await;
                let elapsed = started.elapsed();
                let error = cancelled.expect_err("launch task must be cancelled");
                assert!(
                    error.is_cancelled(),
                    "launch task must be cancelled rather than panicking: {error:?}"
                );
                assert!(
                    elapsed < Duration::from_millis(250),
                    "initialize cancellation with scheduling failure must stay bounded; elapsed={elapsed:?}"
                );
                assert_eq!(
                    remaining_failures.get(),
                    0,
                    "dedicated-thread and saturated blocking-pool queue fallback must be consumed"
                );
                // Include the rendezvous in the original recovery budget.
                let deadline = Instant::now() + Duration::from_secs(4);
                let remaining = || deadline.saturating_duration_since(Instant::now());
                let gate_entered = evidence.join("gate-entered");
                wait_for_condition(remaining(), || gate_entered.exists()).await;
                assert!(
                    session_root_thread.exists(),
                    "scheduling failure must retain the session directory until retry cleanup"
                );

                // With existing blocking workers down to zero idle, Tokio turns
                // the EAGAIN worker-create into a queued fallback rather than a
                // NoThreads panic; keep every worker occupied while asserting
                // production recovery completes without that queue.
                std::fs::write(evidence.join("gate-release"), b"go").unwrap();
                wait_for_condition(remaining(), || {
                    !pid_alive(pid) && !session_root_thread.exists()
                })
                .await;
                assert!(!pid_alive(pid));
                assert!(child_waitpid_reaped(pid));
                assert!(!session_root_thread.exists());
                drop(hold_release);
                for hold in holds {
                    let _ = hold.await;
                }
            });
        })
        .unwrap()
        .join()
        .expect("initialize scheduling-failure scenario must not panic");
}

#[tokio::test]
async fn codex_adapter_spawn_stdin_config_failure_retains_and_reaps() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fcntl_fail = evidence.path().join("fcntl-fail");
        std::fs::write(&fcntl_fail, b"fail").unwrap();
        let trigger = evidence.path().join("fcntl-trigger");
        let waitpid_fail = evidence.path().join("waitpid-fail");
        std::fs::write(&waitpid_fail, b"100000\n").unwrap();
        let target = evidence.path().join("waitpid-target");
        run_injected_child_test(
            "codex_adapter_spawn_stdin_config_failure_retains_and_reaps",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_FCNTL_FAIL_FILE",
                    fcntl_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_FCNTL_FAIL_PREFIX",
                    "clowder-test-r3".to_owned(),
                ),
                (
                    "CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE",
                    trigger.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_FAIL_FILE",
                    waitpid_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_TARGET_FILE",
                    target.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_WAIT_PREFIX",
                    "clowder-test-r3".to_owned(),
                ),
            ],
        );
        return;
    }
    let fcntl_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_FCNTL_FAIL_FILE").expect("fcntl fail file"));
    let trigger = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE").expect("fcntl trigger file"),
    );
    let waitpid_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_WAITPID_FAIL_FILE").expect("waitpid fail file"),
    );
    let target = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_WAITPID_TARGET_FILE").expect("waitpid target file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let pid_path = work.path().join("r3-config.pid");
    let script = write_r3_spawn_script(work.path(), &pid_path, Some(&target), None);
    let config = base_config(&work, script, auth, Vec::new());
    let session_root = config.session_root.clone();
    let launch = std::thread::Builder::new()
        .name("clowder-test-r3".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move { CodexAdapter::launch(config).await.map(|_| ()) })
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(3), || {
        pid_file_value(&pid_path).is_some()
    })
    .await;
    let pid: u32 = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _kill_guard = KillPidOnDrop { pid };
    std::fs::write(&target, format!("{pid}\n")).unwrap();
    std::fs::write(&trigger, b"go").unwrap();
    let outcome = launch.join().expect("launch thread must not panic");
    let _ = outcome.expect_err("stdin nonblocking configuration failure must fail launch");
    assert!(
        !fcntl_fail.exists(),
        "fcntl injection must have been consumed"
    );
    assert!(
        waitpid_fail.exists(),
        "waitpid fault must remain active while observing retained ownership"
    );
    assert!(
        session_root.exists(),
        "unconfirmed wait failure after nonblocking config failure must retain the directory"
    );
    assert!(
        pid_alive(pid),
        "unconfirmed wait failure must retain the unreaped child"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(session_root.exists());
    std::fs::remove_file(&waitpid_fail).unwrap();
    wait_for_condition(Duration::from_secs(3), || {
        !session_root.exists() && !pid_alive(pid)
    })
    .await;
    assert!(!session_root.exists());
    assert!(!pid_alive(pid));
    assert!(child_waitpid_reaped(pid));
}

#[tokio::test]
async fn codex_adapter_spawn_stderr_drain_failure_retains_and_reaps() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let pthread_fail = evidence.path().join("pthread-fail");
        let pthread_trigger = evidence.path().join("pthread-trigger");
        let waitpid_fail = evidence.path().join("waitpid-fail");
        std::fs::write(&waitpid_fail, b"100000\n").unwrap();
        let target = evidence.path().join("waitpid-target");
        run_injected_child_test(
            "codex_adapter_spawn_stderr_drain_failure_retains_and_reaps",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    pthread_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX",
                    "clowder-test-r3".to_owned(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_TRIGGER_FILE",
                    pthread_trigger.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_FAIL_FILE",
                    waitpid_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_TARGET_FILE",
                    target.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_WAIT_PREFIX",
                    "clowder-test-r3".to_owned(),
                ),
            ],
        );
        return;
    }
    let pthread_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail file"),
    );
    let pthread_trigger = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_TRIGGER_FILE").expect("pthread trigger"),
    );
    let waitpid_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_WAITPID_FAIL_FILE").expect("waitpid fail file"),
    );
    let target = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_WAITPID_TARGET_FILE").expect("waitpid target file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let pid_path = work.path().join("r3-stderr.pid");
    let version_marker = work.path().join("version-ready");
    let version_release = work.path().join("version-release");
    let script = write_r3_spawn_script(
        work.path(),
        &pid_path,
        Some(&target),
        Some((&version_marker, &version_release)),
    );
    let mut config = base_config(&work, script, auth, Vec::new());
    config.request_timeout = Duration::from_secs(30);
    let session_root = config.session_root.clone();
    let pthread_fail_thread = pthread_fail.clone();
    let launch = std::thread::Builder::new()
        .name("clowder-test-r3".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let launch_task = tokio::spawn(async move { CodexAdapter::launch(config).await });
                wait_for_condition(Duration::from_secs(3), || version_marker.exists()).await;
                std::fs::write(&pthread_fail_thread, b"fail").unwrap();
                std::fs::write(&version_release, b"go").unwrap();
                wait_for_condition(Duration::from_secs(3), || {
                    pid_file_value(&pid_path).is_some()
                })
                .await;
                let pid: u32 = std::fs::read_to_string(&pid_path)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let _kill_guard = KillPidOnDrop { pid };
                let outcome = launch_task.await.expect("launch task must not panic");
                assert!(
                    outcome.is_err(),
                    "stderr drain thread failure must fail launch"
                );
                assert!(
                    !pthread_fail_thread.exists(),
                    "stderr drain pthread injection must be consumed"
                );
                assert!(
                    session_root.exists(),
                    "unconfirmed wait failure after stderr drain failure must retain the directory"
                );
                assert!(
                    pid_alive(pid),
                    "unconfirmed wait failure must retain the app-server child"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(session_root.exists());
                std::fs::remove_file(&waitpid_fail).unwrap();
                wait_for_condition(Duration::from_secs(3), || {
                    !session_root.exists() && !pid_alive(pid)
                })
                .await;
                assert!(!session_root.exists());
                assert!(!pid_alive(pid));
                assert!(child_waitpid_reaped(pid));
            });
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(3), || target.exists()).await;
    std::fs::write(&pthread_trigger, b"go").unwrap();
    launch
        .join()
        .expect("stderr failure scenario must not panic");
}

#[tokio::test]
async fn codex_adapter_sync_approval_deadline_checked_inside_commit_lock() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = approval_evidence_dir();
        run_injected_child_test(
            "codex_adapter_sync_approval_deadline_checked_inside_commit_lock",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_CLOCK_PAUSE_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_CLOCK_PAUSE_COUNT", "8".to_owned()),
                ("CLOWDER_TEST_CLOCK_JUMP_NS", "10000000000".to_owned()),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let arm = evidence.join("arm");
    let paused = evidence.join("paused");
    let release = evidence.join("release");

    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_approval_gate_script(work.path());
    let stdin_log = work.path().join("child-stdin.log");
    let trigger = work.path().join("trigger-approval");
    let emitted = work.path().join("approval-emitted");
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let mut cmd = Command::new(&script);
    cmd.arg(&stdin_log)
        .arg(&trigger)
        .arg(&emitted)
        .env("CODEX_HOME", config.session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(700),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let _adapter = CodexAdapter::with_transport(config, inner.clone())
        .await
        .unwrap();
    wait_for_condition(Duration::from_secs(2), || {
        std::fs::read(&stdin_log)
            .map(|bytes| String::from_utf8_lossy(&bytes).contains("\"initialized\""))
            .unwrap_or(false)
    })
    .await;
    let before = std::fs::read(&stdin_log).expect("stdin log readable");
    std::fs::write(&arm, b"arm").unwrap();
    std::fs::write(&trigger, b"go").unwrap();
    wait_for_condition(Duration::from_secs(3), || paused.exists()).await;
    assert!(
        paused.exists(),
        "sync approval sender must pause at inner deadline check"
    );
    std::fs::write(&release, b"release").unwrap();
    wait_for_condition(Duration::from_secs(2), || !pid_alive(pid)).await;
    let after = std::fs::read(&stdin_log).expect("stdin log readable");
    let text = String::from_utf8_lossy(&after);
    assert_eq!(
        before,
        after,
        "sync approval response whose absolute deadline elapsed inside the commit lock must write zero additional stdin bytes; before={} after={}",
        String::from_utf8_lossy(&before),
        text
    );
    assert!(
        !text.contains("-32601") && !text.contains("\"id\":99"),
        "expired approval fail-closed response must never be written"
    );
}

#[tokio::test]
async fn codex_adapter_version_cancel_kills_descendant_and_joins_reader_before_cleanup() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let release = evidence.path().join("release");
        run_injected_child_test(
            "codex_adapter_version_cancel_kills_descendant_and_joins_reader_before_cleanup",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_UNLINK_DELAY_NAME",
                    "session-marker".to_owned(),
                ),
                (
                    "CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE",
                    release.to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let delay_entered = evidence.join("delay-entered");
    let delay_done = evidence.join("delay-done");
    let release = evidence.join("release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let main_pid_path = work.path().join("version-main.pid");
    let desc_pid_path = work.path().join("version-desc.pid");
    let script = write_version_descendant_script(work.path(), &main_pid_path, &desc_pid_path);
    let mut config = base_config(&work, script, auth, Vec::new());
    config.request_timeout = Duration::from_secs(30);
    let session_root = config.session_root.clone();
    let launch_task = tokio::spawn(CodexAdapter::launch(config));
    wait_for_condition(Duration::from_secs(3), || {
        pid_file_value(&main_pid_path).is_some() && pid_file_value(&desc_pid_path).is_some()
    })
    .await;
    let main_pid: u32 = std::fs::read_to_string(&main_pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let desc_pid: u32 = std::fs::read_to_string(&desc_pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _kill_guard = KillPidOnDrop { pid: desc_pid };
    wait_for_condition(Duration::from_secs(3), || version_leader_waitable(main_pid)).await;
    assert!(version_leader_waitable(main_pid) && !pid_running(main_pid));
    assert!(
        pid_running(desc_pid),
        "descendant holding stdout must still be alive before cancellation"
    );
    assert!(
        session_root.join("session-marker").exists(),
        "descendant scenario must have created the session marker"
    );
    assert!(session_root.exists());
    wait_for_condition(Duration::from_millis(500), || {
        named_thread_present("clowder-vread")
    })
    .await;
    assert!(
        named_thread_present("clowder-vread"),
        "version stdout reader must be observable and alive while descendant holds stdout"
    );

    let started = Instant::now();
    launch_task.abort();
    let cancelled = launch_task
        .await
        .expect_err("launch task must be cancelled");
    assert!(
        cancelled.is_cancelled(),
        "launch task must be cancelled: {cancelled:?}"
    );
    assert!(
        !cancelled.is_panic(),
        "launch task must not panic: {cancelled:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "version cancellation with descendant must stay bounded"
    );

    wait_for_condition(Duration::from_secs(3), || delay_entered.exists()).await;
    assert!(
        delay_entered.exists(),
        "rollback cleanup must reach session directory removal only after stop and reader join"
    );
    assert!(
        !pid_running(desc_pid),
        "descendant process must be killed as part of version process-group cleanup"
    );
    assert!(
        child_waitpid_reaped(main_pid),
        "version direct child must be reaped"
    );
    wait_for_condition(Duration::from_millis(500), || {
        !named_thread_present("clowder-vread")
    })
    .await;
    assert!(
        !named_thread_present("clowder-vread"),
        "short-lived version stdout reader must have finished before directory cleanup"
    );
    assert!(
        session_root.exists(),
        "session directory must remain until confirmed resource cleanup"
    );
    assert!(!delay_done.exists());
    std::fs::write(&release, b"release").unwrap();
    wait_for_condition(Duration::from_secs(3), || delay_done.exists()).await;
    wait_for_condition(Duration::from_secs(3), || !session_root.exists()).await;
    assert!(!session_root.exists());
}

#[tokio::test]
async fn codex_adapter_real_launch_version_cancel_handoff_confirms_before_cleanup() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let release = evidence.path().join("release");
        run_injected_child_test(
            "codex_adapter_real_launch_version_cancel_handoff_confirms_before_cleanup",
            evidence.path(),
            &[
                ("CLOWDER_TEST_UNLINK_DELAY_NAME", "delay-marker".to_owned()),
                (
                    "CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE",
                    release.to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let delay_entered = evidence.join("delay-entered");
    let delay_done = evidence.join("delay-done");
    let release = evidence.join("release");

    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let pid_path = work.path().join("version-child.pid");
    let script = write_hanging_version_script(work.path(), &pid_path);
    let mut config = base_config(&work, script.clone(), auth.clone(), Vec::new());
    config.persistent_session = true;
    let session_root = config.session_root.clone();

    let launch_task = tokio::spawn(CodexAdapter::launch(config));
    wait_for_condition(Duration::from_secs(3), || {
        std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .is_some()
    })
    .await;
    let version_pid: u32 = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _kill_guard = KillPidOnDrop { pid: version_pid };
    assert!(pid_alive(version_pid));
    assert!(session_root.exists());

    // Start the competing session's deletion only after the target version
    // child is already suspended, so its global ownership lock is held during
    // the target cancellation rather than before launch even began.
    let other_config = base_config(&work, script, auth, Vec::new());
    let other_env = CodexSessionEnvironment::prepare(&other_config).unwrap();
    std::fs::write(other_env.session_root.join("delay-marker"), b"delay").unwrap();
    let other_finished = Arc::new(AtomicBool::new(false));
    let other_finished_thread = Arc::clone(&other_finished);
    let cleanup_thread = std::thread::spawn(move || {
        other_env.cleanup_after_shutdown();
        other_finished_thread.store(true, Ordering::SeqCst);
    });
    wait_for_condition(Duration::from_secs(3), || delay_entered.exists()).await;
    assert!(delay_entered.exists());
    assert!(
        !delay_done.exists(),
        "other session deletion must still be held in its deletion phase"
    );
    assert!(!other_finished.load(Ordering::SeqCst));

    let cancel_started = Instant::now();
    launch_task.abort();
    let cancelled = launch_task.await;
    let cancel_elapsed = cancel_started.elapsed();
    assert!(cancelled.is_err(), "launch task must be cancelled");
    assert!(
        cancel_elapsed < Duration::from_millis(250),
        "version-phase cancellation must not wait on another session's filesystem deletion; elapsed={cancel_elapsed:?}"
    );
    assert!(
        session_root.exists(),
        "version-phase cancellation must not delete the session directory while another session still holds the ownership lock in its deletion phase"
    );
    assert!(
        !delay_done.exists() && !other_finished.load(Ordering::SeqCst),
        "cancellation must complete while the other session is still deleting"
    );

    std::fs::write(&release, b"release").unwrap();
    wait_for_condition(Duration::from_secs(3), || delay_done.exists()).await;
    cleanup_thread.join().expect("other cleanup thread");
    assert!(other_finished.load(Ordering::SeqCst));
    wait_for_condition(Duration::from_secs(3), || !pid_alive(version_pid)).await;
    assert!(child_waitpid_reaped(version_pid));
    wait_for_condition(Duration::from_secs(3), || !session_root.exists()).await;
    assert!(
        !session_root.exists(),
        "rollback must remove the session directory after confirmed version child exit and ownership lock availability"
    );
}

struct SustainedFailureTransport {
    inner: Arc<StdioTransport>,
    confirm: Arc<AtomicBool>,
    attempts: Arc<AtomicU64>,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
    threads: Arc<Mutex<HashSet<std::thread::ThreadId>>>,
}

impl SustainedFailureTransport {
    fn begin(&self) -> bool {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        self.threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(std::thread::current().id());
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        true
    }

    fn finish(&self) -> bool {
        let result = if self.confirm.load(Ordering::SeqCst) {
            self.inner.stop_blocking_confirmed()
        } else {
            false
        };
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

impl CodexTransport for SustainedFailureTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        let inner = Arc::clone(&self.inner);
        let confirm = Arc::clone(&self.confirm);
        let attempts = Arc::clone(&self.attempts);
        let threads = Arc::clone(&self.threads);
        Box::pin(async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(std::thread::current().id());
            if confirm.load(Ordering::SeqCst) {
                inner.shutdown_confirmed().await
            } else {
                false
            }
        })
    }

    fn stop_blocking(&self) {
        self.begin();
        std::thread::sleep(Duration::from_millis(20));
        if self.confirm.load(Ordering::SeqCst) {
            self.inner.stop_blocking();
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
    }

    fn stop_blocking_confirmed(&self) -> bool {
        self.begin();
        std::thread::sleep(Duration::from_millis(20));
        self.finish()
    }
}

#[tokio::test]
async fn codex_adapter_last_drop_cleanup_retry_thread_failure_recovers() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-cleanup-retry-drop");
        std::fs::write(&fail_file, b"fail").unwrap();
        run_injected_child_test(
            "codex_adapter_last_drop_cleanup_retry_thread_failure_recovers",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX",
                    "clowder-codex-c".to_owned(),
                ),
            ],
        );
        return;
    }
    let fail_file = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_hanging_stdio_script(work.path());
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let transport: Arc<dyn CodexTransport> = Arc::new(FailOnceCleanupTransport {
        inner,
        fail_next_stop: Arc::new(AtomicBool::new(true)),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    std::fs::write(&fail_file, b"fail").unwrap();
    drop(adapter);
    wait_for_condition(Duration::from_secs(3), || !fail_file.exists()).await;
    assert!(
        !fail_file.exists(),
        "cleanup retry thread-creation EAGAIN injection must be consumed"
    );
    wait_for_condition(Duration::from_secs(4), || {
        !pid_alive(pid) && !session_root.exists()
    })
    .await;
    assert!(!pid_alive(pid));
    assert!(child_waitpid_reaped(pid));
    assert!(!session_root.exists());
}

#[tokio::test]
async fn codex_adapter_no_runtime_cleanup_thread_failure_bounded_by_cross_session_lock() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let release = evidence.path().join("release");
        let fail_file = evidence.path().join("fail-no-runtime");
        run_injected_child_test(
            "codex_adapter_no_runtime_cleanup_thread_failure_bounded_by_cross_session_lock",
            evidence.path(),
            &[
                ("CLOWDER_TEST_UNLINK_DELAY_NAME", "delay-marker".to_owned()),
                (
                    "CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE",
                    release.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX",
                    "clowder-test-b".to_owned(),
                ),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let delay_entered = evidence.join("delay-entered");
    let delay_done = evidence.join("delay-done");
    let release = evidence.join("release");
    let fail_file = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_hanging_stdio_script(work.path());
    let config = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let transport: Arc<dyn CodexTransport> = inner.clone();
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();

    let other_config = base_config(&work, script, auth, Vec::new());
    let other_env = CodexSessionEnvironment::prepare(&other_config).unwrap();
    std::fs::write(other_env.session_root.join("delay-marker"), b"delay").unwrap();
    let other_finished = Arc::new(AtomicBool::new(false));
    let other_finished_thread = Arc::clone(&other_finished);
    let cleanup_thread = std::thread::spawn(move || {
        other_env.cleanup_after_shutdown();
        other_finished_thread.store(true, Ordering::SeqCst);
    });
    wait_for_condition(Duration::from_secs(3), || delay_entered.exists()).await;
    assert!(delay_entered.exists());
    assert!(!delay_done.exists());
    assert!(!other_finished.load(Ordering::SeqCst));

    std::fs::write(&fail_file, b"fail").unwrap();
    let adapter_thread = Arc::clone(&adapter);
    let bounded = std::thread::Builder::new()
        .name("clowder-test-b".to_owned())
        .spawn(move || {
            let started = Instant::now();
            let outcome =
                adapter_thread.shutdown_and_wait_bounded_for_test(Duration::from_millis(250));
            (outcome, started.elapsed())
        })
        .unwrap()
        .join()
        .expect("bounded finish thread must not panic");
    assert!(
        !bounded.0,
        "cross-session deletion lock must exhaust the bounded wait"
    );
    assert!(
        bounded.1 < Duration::from_millis(750),
        "no-runtime cleanup fallback must stay bounded by the caller budget; elapsed={:?}",
        bounded.1
    );
    assert!(
        !fail_file.exists(),
        "dedicated cleanup thread-creation EAGAIN must be consumed on the named caller"
    );
    assert!(
        session_root.exists(),
        "cross-session lock must retain the session directory until released"
    );
    std::fs::write(&release, b"release").unwrap();
    cleanup_thread.join().expect("other cleanup thread");
    assert!(other_finished.load(Ordering::SeqCst));
    wait_for_condition(Duration::from_secs(3), || {
        !session_root.exists() && !pid_alive(pid)
    })
    .await;
    assert!(!session_root.exists());
    assert!(!pid_alive(pid));
    assert!(child_waitpid_reaped(pid));
}

#[tokio::test]
async fn codex_adapter_blocking_pool_saturated_cleanup_does_not_stall_shutdown() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-saturated");
        run_injected_child_test(
            "codex_adapter_blocking_pool_saturated_cleanup_does_not_stall_shutdown",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX",
                    "clowder-test-b".to_owned(),
                ),
            ],
        );
        return;
    }
    let fail_file = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail file"),
    );
    let handle = std::thread::Builder::new()
        .name("clowder-test-b".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            runtime.block_on(async move {
                let work = TempDir::new().unwrap();
                let (_auth_source, auth) = make_auth_file(&work);
                let script = write_hanging_stdio_script(work.path());
                let config = base_config(&work, script.clone(), auth, Vec::new());
                let session_root = config.session_root.clone();
                let mut cmd = Command::new(&script);
                cmd.env("CODEX_HOME", session_root.join("codex-home"));
                let inner: Arc<StdioTransport> = Arc::new(
                    StdioTransport::spawn(
                        cmd,
                        StdioShutdownPolicy {
                            eof_grace: Duration::from_millis(40),
                            term_grace: Duration::from_millis(100),
                            poll_interval: Duration::from_millis(10),
                        },
                    )
                    .unwrap(),
                );
                let pid = inner.pid().expect("spawned pid");
                let _kill_guard = KillPidOnDrop { pid };
                let transport: Arc<dyn CodexTransport> = inner;
                let adapter = CodexAdapter::with_transport(config, transport)
                    .await
                    .unwrap();
                let entered = Arc::new(AtomicBool::new(false));
                let release = Arc::new(AtomicBool::new(false));
                let entered_worker = Arc::clone(&entered);
                let release_worker = Arc::clone(&release);
                let worker = tokio::task::spawn_blocking(move || {
                    entered_worker.store(true, Ordering::SeqCst);
                    while !release_worker.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
                wait_for_condition(Duration::from_secs(2), || entered.load(Ordering::SeqCst)).await;
                std::fs::write(&fail_file, b"fail").unwrap();
                let started = Instant::now();
                tokio::time::timeout(Duration::from_secs(2), adapter.shutdown())
                    .await
                    .expect("saturated blocking pool must not stall cleanup");
                assert!(
                    started.elapsed() < Duration::from_millis(1500),
                    "cleanup must recover without waiting for the saturated worker; elapsed={:?}",
                    started.elapsed()
                );
                assert!(
                    !fail_file.exists(),
                    "cleanup thread-creation EAGAIN injection must be consumed"
                );
                assert!(
                    !release.load(Ordering::SeqCst),
                    "the single blocking worker must remain occupied while cleanup completes"
                );
                assert!(!pid_alive(pid));
                assert!(child_waitpid_reaped(pid));
                assert!(!session_root.exists());
                release.store(true, Ordering::SeqCst);
                let _ = worker.await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            });
        })
        .unwrap();
    handle
        .join()
        .expect("saturated blocking-pool scenario must not panic");
}

#[tokio::test]
async fn codex_adapter_continuous_failure_plus_thread_failure_single_retry_loop() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-continuous");
        std::fs::write(&fail_file, b"100000\n").unwrap();
        run_injected_child_test(
            "codex_adapter_continuous_failure_plus_thread_failure_single_retry_loop",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX",
                    "clowder-codex-c".to_owned(),
                ),
            ],
        );
        return;
    }
    let fail_file = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_hanging_stdio_script(work.path());
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let initial_fail_count = fail_file_count(&fail_file);
    let confirm = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicU64::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let threads = Arc::new(Mutex::new(HashSet::new()));
    let transport: Arc<dyn CodexTransport> = Arc::new(SustainedFailureTransport {
        inner,
        confirm: Arc::clone(&confirm),
        attempts: Arc::clone(&attempts),
        active: Arc::clone(&active),
        max_active: Arc::clone(&max_active),
        threads: Arc::clone(&threads),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    let first = adapter.shutdown_and_wait_bounded_for_test(Duration::from_millis(250));
    assert!(
        !first,
        "first bounded finish must report the failed stop attempt"
    );
    wait_for_condition(Duration::from_secs(3), || {
        attempts.load(Ordering::SeqCst) >= 3
    })
    .await;
    assert_eq!(
        max_active.load(Ordering::SeqCst),
        1,
        "continuous failures with retry-thread creation failure must keep at most one loop"
    );
    assert!(
        fail_file_count(&fail_file) < initial_fail_count,
        "persistent thread-creation injection must actually have been hit"
    );
    assert_eq!(
        threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len(),
        1,
        "sustained retries must run on one actual cleanup driver thread"
    );
    assert!(
        fail_file.exists(),
        "persistent thread-creation fault must remain armed during sustained retries"
    );
    assert!(
        pid_alive(pid),
        "continuous failed stops must retain the live child"
    );
    assert!(
        session_root.exists(),
        "continuous failed stops must retain the session directory"
    );
    std::fs::remove_file(&fail_file).unwrap();
    confirm.store(true, Ordering::SeqCst);
    wait_for_condition(Duration::from_secs(3), || {
        !pid_alive(pid) && !session_root.exists()
    })
    .await;
    assert!(!pid_alive(pid));
    assert!(child_waitpid_reaped(pid));
    assert!(!session_root.exists());
}

#[tokio::test]
async fn codex_adapter_continuous_delete_failure_thread_failure_single_retry_loop() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-delete-continuous");
        std::fs::write(&fail_file, b"100000\n").unwrap();
        run_injected_child_test(
            "codex_adapter_continuous_delete_failure_thread_failure_single_retry_loop",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX",
                    "clowder-codex-c".to_owned(),
                ),
            ],
        );
        return;
    }
    let fail_file = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_hanging_stdio_script(work.path());
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let initial_fail_count = fail_file_count(&fail_file);
    let confirm = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicU64::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let threads = Arc::new(Mutex::new(HashSet::new()));
    let transport: Arc<dyn CodexTransport> = Arc::new(SustainedFailureTransport {
        inner,
        confirm,
        attempts: Arc::clone(&attempts),
        active: Arc::clone(&active),
        max_active: Arc::clone(&max_active),
        threads: Arc::clone(&threads),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    // Keep restarting attempts after confirmed reclamation but make the
    // directory removal itself fail continuously until permissions recover.
    std::fs::set_permissions(&session_root, std::fs::Permissions::from_mode(0o500)).unwrap();
    let first = adapter.shutdown_and_wait_bounded_for_test(Duration::from_millis(250));
    assert!(
        !first,
        "failing directory cleanup must not report completion"
    );
    wait_for_condition(Duration::from_secs(3), || {
        attempts.load(Ordering::SeqCst) >= 3
    })
    .await;
    assert_eq!(
        max_active.load(Ordering::SeqCst),
        1,
        "continuous delete failures with retry-thread failure must keep at most one loop"
    );
    assert!(
        fail_file_count(&fail_file) < initial_fail_count,
        "persistent thread-creation injection must actually have been hit"
    );
    assert_eq!(
        threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len(),
        1,
        "sustained delete retries must run on one actual cleanup driver thread"
    );
    assert!(
        fail_file.exists(),
        "persistent thread-creation fault must remain armed during sustained delete retries"
    );
    assert!(
        session_root.exists(),
        "failed delete must retain the session directory"
    );
    assert!(
        child_waitpid_reaped(pid),
        "the stopped child must stay reaped while only directory cleanup retries"
    );
    std::fs::set_permissions(&session_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_file(&fail_file).unwrap();
    wait_for_condition(Duration::from_secs(3), || !session_root.exists()).await;
    assert!(!session_root.exists());
    assert!(child_waitpid_reaped(pid));
}

#[tokio::test]
async fn codex_adapter_version_timeout_with_detached_group_stdout_exits_reader() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            "codex_adapter_version_timeout_with_detached_group_stdout_exits_reader",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_CLOCK_PAUSE_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_CLOCK_THREAD_PREFIX",
                    "clowder-vcheck".to_owned(),
                ),
                ("CLOWDER_TEST_CLOCK_PAUSE_COUNT", "1".to_owned()),
                ("CLOWDER_TEST_CLOCK_AFTER_WAIT", "1".to_owned()),
                ("CLOWDER_TEST_CLOCK_JUMP_NS", "10000000000".to_owned()),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let arm = evidence.join("arm");
    let paused = evidence.join("paused");
    let release = evidence.join("release");
    std::fs::write(&release, b"release").unwrap();
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let main_pid_path = work.path().join("version-main.pid");
    let desc_pid_path = work.path().join("version-detached-desc.pid");
    let marker_path = work.path().join("version-timeout-marker");
    let script = write_version_detached_descendant_script(
        work.path(),
        &main_pid_path,
        &desc_pid_path,
        &marker_path,
    );
    let mut config = base_config(&work, script, auth, Vec::new());
    config.request_timeout = Duration::from_secs(30);
    let session_root = config.session_root.clone();
    let launch_task = tokio::spawn(CodexAdapter::launch(config));
    wait_for_condition(Duration::from_secs(3), || {
        pid_file_value(&main_pid_path).is_some() && pid_file_value(&desc_pid_path).is_some()
    })
    .await;
    let main_pid: u32 = std::fs::read_to_string(&main_pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let desc_pid: u32 = std::fs::read_to_string(&desc_pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _kill_guard = KillPidOnDrop { pid: desc_pid };
    wait_for_condition(Duration::from_secs(3), || version_leader_waitable(main_pid)).await;
    wait_for_condition(Duration::from_millis(500), || {
        named_thread_present("clowder-vread")
    })
    .await;
    assert!(
        named_thread_present("clowder-vread"),
        "version stdout reader must be provably alive before the output deadline"
    );
    std::fs::write(&arm, b"arm").unwrap();
    let launch = tokio::time::timeout(Duration::from_secs(2), launch_task)
        .await
        .expect("version timeout must not wait for a detached-group descendant holding stdout");
    let launch = launch.expect("version launch task must not panic");
    let error = launch.expect_err("detached stdout descendant must trigger version timeout");
    assert!(
        paused.exists(),
        "injected clock jump must have fired on the version-check thread"
    );
    assert!(
        matches!(&error, AdapterError::StartFailed(detail) if detail.contains("version output timed out")),
        "unexpected version timeout error: {error:?}"
    );
    wait_for_condition(Duration::from_millis(500), || {
        !named_thread_present("clowder-vread")
    })
    .await;
    assert!(
        !named_thread_present("clowder-vread"),
        "bounded version stdout reader must finish after timeout"
    );
    assert!(
        pid_running(desc_pid),
        "detached process group must not be falsely assumed dead"
    );
    assert!(!pid_alive(main_pid));
    assert!(child_waitpid_reaped(main_pid));
    wait_for_condition(Duration::from_secs(3), || !session_root.exists()).await;
    assert!(!session_root.exists());
}

#[tokio::test]
async fn opencode_launch_stderr_drain_thread_failure_does_not_continue_silently() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-opencode-stderr");
        run_injected_child_test(
            "opencode_launch_stderr_drain_thread_failure_does_not_continue_silently",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX",
                    "clowder-test-r7".to_owned(),
                ),
            ],
        );
        return;
    }
    let fail_file = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail file"),
    );
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let fail_file_closure = fail_file.clone();
    let outcome = std::thread::Builder::new()
        .name("clowder-test-r7".to_owned())
        .spawn(move || {
            let work = TempDir::new().unwrap();
            let pid_path = work.path().join("opencode-idle.pid");
            let script = write_opencode_idle_script(work.path(), &pid_path);
            let allowed = std::fs::canonicalize(work.path()).unwrap();
            let mut config = InstanceConfig::new(
                "r7",
                script,
                work.path().join("oc-root"),
                vec![allowed],
                ModelSelection::new("litellm", "test-model", "default"),
            );
            config.launch_timeout = Duration::from_secs(2);
            std::fs::write(&fail_file_closure, b"fail").unwrap();
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let adapter = OpenCodeAdapter::new(config);
                    let _ = adapter.launch().await;
                });
            }));
            let payload = caught.expect_err(
                "shared stderr drain thread-creation failure must not silently continue OpenCode launch",
            );
            let message = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("");
            assert!(
                message.contains("bounded stderr drain thread could not start"),
                "unexpected stderr drain panic payload: {message}"
            );
            (pid_path, work)
        })
        .unwrap()
        .join()
        .expect("OpenCode stderr-drain scenario thread must not panic");
    let (pid_path, _work) = outcome;
    assert!(
        !fail_file.exists(),
        "shared stderr drain pthread failure injection must be consumed"
    );
    let _ = evidence;
    if let Ok(text) = std::fs::read_to_string(&pid_path)
        && let Ok(pid) = text.trim().parse::<u32>()
    {
        assert!(
            !pid_alive(pid),
            "ChildGuard must reclaim the OpenCode child when stderr drain creation fails"
        );
    }
}

fn fail_file_count(path: &Path) -> i64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

fn current_thread_id() -> i32 {
    unsafe { libc::syscall(libc::SYS_gettid) as i32 }
}

fn thread_state(tid: i32) -> Option<char> {
    let text = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")).ok()?;
    let end = text.rfind(')')?;
    text[end + 1..].trim_start().chars().next()
}

struct SendRecordingState {
    sent: Vec<Value>,
    inbound: VecDeque<Value>,
    closed: bool,
}

struct SendRecordingTransport {
    state: Mutex<SendRecordingState>,
    ready: Condvar,
}

impl SendRecordingTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SendRecordingState {
                sent: Vec::new(),
                inbound: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
        })
    }

    fn sent_frames(&self) -> Vec<Value> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sent
            .clone()
    }

    fn push_inbound(&self, frame: Value) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.inbound.push_back(frame);
        self.ready.notify_all();
    }
}

impl CodexTransport for SendRecordingTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return Err(CodexClientError::Closed);
        }
        state.sent.push(frame);
        Ok(())
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(frame) = state.inbound.pop_front() {
                return Ok(Some(frame));
            }
            if state.closed {
                return Ok(None);
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn is_exited(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        Box::pin(async move {
            self.stop_blocking();
        })
    }

    fn stop_blocking(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        self.ready.notify_all();
    }
}

struct GenTestTransport {
    inner: Arc<FakeTransport>,
    attempts: Arc<AtomicU64>,
    allow_success: Arc<AtomicBool>,
    block_second: Arc<AtomicBool>,
    block_entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
}

impl GenTestTransport {
    fn next_attempt(&self) -> u64 {
        self.attempts.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn finish_sync(&self, attempt: u64) -> bool {
        if attempt <= 1 {
            return false;
        }
        if self.block_second.load(Ordering::SeqCst) {
            self.block_entered.store(true, Ordering::SeqCst);
            while !self.release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        self.allow_success.load(Ordering::SeqCst)
    }

    async fn finish_async(&self, attempt: u64) -> bool {
        if attempt <= 1 {
            return false;
        }
        if self.block_second.load(Ordering::SeqCst) {
            self.block_entered.store(true, Ordering::SeqCst);
            while !self.release.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        self.allow_success.load(Ordering::SeqCst)
    }
}

impl CodexTransport for GenTestTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.inner.recv()
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        let attempt = self.next_attempt();
        Box::pin(async move {
            let _ = self.finish_async(attempt).await;
        })
    }

    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        let attempt = self.next_attempt();
        Box::pin(async move { self.finish_async(attempt).await })
    }

    fn stop_blocking(&self) {
        let attempt = self.next_attempt();
        let _ = self.finish_sync(attempt);
    }

    fn stop_blocking_confirmed(&self) -> bool {
        let attempt = self.next_attempt();
        self.finish_sync(attempt)
    }
}

type GenTestTransportParts = (
    Arc<dyn CodexTransport>,
    Arc<AtomicU64>,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
);

fn install_gen_test_transport(
    config: &CodexInstanceConfig,
    allow_success: bool,
    block_second: bool,
) -> GenTestTransportParts {
    let (inner, _handle, _state) = fake_pair(config, FakeTurnMode::Text);
    let attempts = Arc::new(AtomicU64::new(0));
    let allow_success_flag = Arc::new(AtomicBool::new(allow_success));
    let block_second_flag = Arc::new(AtomicBool::new(block_second));
    let block_entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let transport: Arc<dyn CodexTransport> = Arc::new(GenTestTransport {
        inner,
        attempts: Arc::clone(&attempts),
        allow_success: Arc::clone(&allow_success_flag),
        block_second: Arc::clone(&block_second_flag),
        block_entered: Arc::clone(&block_entered),
        release: Arc::clone(&release),
    });
    (
        transport,
        attempts,
        allow_success_flag,
        block_entered,
        release,
    )
}

#[tokio::test]
async fn codex_adapter_recovery_failure_and_last_drop_cleanup_failure_recovers() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let recovery_fail = evidence.path().join("fail-recovery");
        let cleanup_fail = evidence.path().join("fail-cleanup");
        std::fs::write(&recovery_fail, b"fail").unwrap();
        std::fs::write(&cleanup_fail, b"2\n").unwrap();
        run_injected_child_test(
            "codex_adapter_recovery_failure_and_last_drop_cleanup_failure_recovers",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    recovery_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-init".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_2",
                    cleanup_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX_2", "clw-drop".to_owned()),
            ],
        );
        return;
    }
    let recovery_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("recovery fail file"),
    );
    let cleanup_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE_2").expect("cleanup fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let transport: Arc<dyn CodexTransport> = inner;

    let (adapter_tx, adapter_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let init_thread = std::thread::Builder::new()
        .name("clw-init".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let adapter = CodexAdapter::with_transport(config, transport)
                    .await
                    .unwrap();
                let _ = adapter_tx.send(adapter);
                let _ = stop_rx.await;
            });
        })
        .unwrap();
    let adapter = adapter_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("adapter launch must complete despite first recovery failure");
    assert!(
        !recovery_fail.exists(),
        "first recovery thread-creation failure injection must be consumed"
    );
    let drop_thread = std::thread::Builder::new()
        .name("clw-drop".to_owned())
        .spawn(move || {
            drop(adapter);
        })
        .unwrap();
    drop_thread.join().expect("drop thread must not panic");
    assert!(
        fail_file_count(&cleanup_fail) < 2,
        "last-drop cleanup thread-creation failure injection must be consumed"
    );
    wait_for_condition(Duration::from_secs(4), || {
        !pid_alive(pid) && !session_root.exists()
    })
    .await;
    assert!(!pid_alive(pid));
    assert!(child_waitpid_reaped(pid));
    assert!(!session_root.exists());
    let _ = stop_tx.send(());
    init_thread.join().expect("init thread must not panic");
}

#[tokio::test]
async fn codex_adapter_recovery_and_rollback_executor_failure_recovers() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let recovery_fail = evidence.path().join("fail-recovery-la");
        std::fs::write(&recovery_fail, b"fail").unwrap();
        run_with_gated_rollback_retry(
            "codex_adapter_recovery_and_rollback_executor_failure_recovers",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    recovery_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-la1".to_owned()),
            ],
        );
        return;
    }
    let recovery_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("recovery fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let pid_path = work.path().join("version-child.pid");
    let script = write_hanging_version_script(work.path(), &pid_path);
    let mut config = base_config(&work, script, auth, Vec::new());
    config.request_timeout = Duration::from_secs(30);
    let session_root = config.session_root.clone();
    let handle =
        std::thread::Builder::new()
            .name("clw-la1".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                let launch_task = tokio::spawn(CodexAdapter::launch(config));
                wait_for_condition(Duration::from_secs(3), || {
                    pid_file_value(&pid_path).is_some()
                })
                .await;
                let pid: u32 = std::fs::read_to_string(&pid_path)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let _kill_guard = KillPidOnDrop { pid };
                let evidence = arm_rollback_retry_gate();
                // Count failures without synchronous fixture file I/O during cancellation.
                // SAFETY: the preloaded fixture owns this unsigned int in the calling
                // thread's TLS. This current-thread runtime stays on that thread.
                let remaining_failures = unsafe {
                    libc::dlsym(
                        libc::RTLD_DEFAULT,
                        c"clowder_test_pthread_fail_remaining".as_ptr(),
                    )
                    .cast::<std::cell::Cell<libc::c_uint>>()
                    .as_ref()
                }
                .expect("rollback fault counter must be available");
                remaining_failures.set(100_000);
                let started = Instant::now();
                launch_task.abort();
                let cancelled = launch_task.await.expect_err("launch task must be cancelled");
                assert!(cancelled.is_cancelled(), "launch task must be cancelled: {cancelled:?}");
                assert!(!cancelled.is_panic(), "launch task must not panic: {cancelled:?}");
                assert!(
                    started.elapsed() < Duration::from_millis(250),
                    "cancellation with rollback scheduling failure must stay bounded; elapsed={:?}",
                    started.elapsed()
                );
                assert_eq!(
                    remaining_failures.get(),
                    99_998,
                    "dedicated rollback and Tokio blocking worker creation must both fail"
                );
                // Count the retry rendezvous against the original cleanup budget.
                let deadline = Instant::now() + Duration::from_secs(4);
                let remaining = || deadline.saturating_duration_since(Instant::now());
                let entered = evidence.join("gate-entered");
                wait_for_condition(remaining(), || entered.exists()).await;
                assert!(
                    session_root.exists(),
                    "scheduling failure must retain the unconfirmed session directory"
                );
                assert!(pid_alive(pid), "unstarted rollback must retain the version child");
                remaining_failures.set(0);
                std::fs::write(evidence.join("gate-release"), b"go").unwrap();
                wait_for_condition(remaining(), || {
                    !pid_alive(pid) && !session_root.exists()
                })
                .await;
                assert!(!pid_alive(pid));
                assert!(child_waitpid_reaped(pid));
                assert!(!session_root.exists());
            });
            })
            .unwrap();
    handle
        .join()
        .expect("recovery plus rollback failure scenario must not panic");
    assert!(
        !recovery_fail.exists(),
        "initial recovery thread-creation failure injection must be consumed"
    );
}

#[tokio::test]
async fn codex_adapter_blocking_fallback_bounded_runtime_exit_and_independent_recovery() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let dedicated_fail = evidence.path().join("fail-b2-dedicated");
        let worker_fail = evidence.path().join("fail-b2-worker");
        let recovery_spawn_fail = evidence.path().join("fail-b2-recovery-spawn");
        run_injected_child_test(
            "codex_adapter_blocking_fallback_bounded_runtime_exit_and_independent_recovery",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    dedicated_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-b2".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_2",
                    worker_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX_2",
                    "tokio-rt-worke".to_owned(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_3",
                    recovery_spawn_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX_3",
                    "clw-recovery".to_owned(),
                ),
            ],
        );
        return;
    }
    let dedicated_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("dedicated fail file"),
    );
    let worker_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE_2").expect("worker fail file"),
    );
    let recovery_spawn_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE_3").expect("recovery spawn fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let attempt_threads = Arc::new(Mutex::new(HashSet::new()));
    let confirm = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicU64::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let transport: Arc<dyn CodexTransport> = Arc::new(SustainedFailureTransport {
        inner,
        confirm,
        attempts: Arc::clone(&attempts),
        active: Arc::clone(&active),
        max_active: Arc::clone(&max_active),
        threads: Arc::clone(&attempt_threads),
    });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    std::fs::set_permissions(&session_root, std::fs::Permissions::from_mode(0o500)).unwrap();
    std::fs::write(&dedicated_fail, b"fail").unwrap();
    std::fs::write(&worker_fail, b"100000\n").unwrap();
    std::fs::write(&recovery_spawn_fail, b"100000\n").unwrap();
    let adapter = Arc::new(adapter);
    let adapter_for_thread = Arc::clone(&adapter);
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let runtime_thread = std::thread::Builder::new()
        .name("clw-b2".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            runtime.block_on(async move {
                let result = adapter_for_thread
                    .shutdown_and_wait_bounded_for_test(Duration::from_millis(500));
                assert!(
                    !result,
                    "failed first cleanup attempt must report failure, not false completion"
                );
            });
            let attempts_before_drop = attempts.load(Ordering::SeqCst);
            let drop_started = Instant::now();
            drop(runtime);
            let drop_elapsed = drop_started.elapsed();
            let _ = result_tx.send((attempts_before_drop, drop_elapsed));
        })
        .unwrap();
    let (attempts_before_drop, drop_elapsed) = result_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("runtime shutdown must exit within bound while cleanup fails");
    assert!(
        attempts_before_drop >= 1,
        "blocking fallback attempt must have started"
    );
    assert!(
        drop_elapsed < Duration::from_millis(1500),
        "runtime shutdown must stay bounded by the finite blocking fallback; elapsed={drop_elapsed:?}"
    );
    assert!(
        !dedicated_fail.exists(),
        "first dedicated cleanup thread-creation failure must be consumed"
    );
    assert_eq!(
        fail_file_count(&worker_fail),
        100000,
        "finite blocking fallback must not attempt to spawn a retry thread from the worker"
    );
    assert_eq!(max_active.load(Ordering::SeqCst), 1);
    assert!(child_waitpid_reaped(pid));
    assert!(
        session_root.exists(),
        "failed directory deletion must retain the session directory"
    );
    runtime_thread
        .join()
        .expect("runtime thread must not panic");
    std::fs::set_permissions(&session_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _ = std::fs::remove_file(&worker_fail);
    let _ = std::fs::remove_file(&recovery_spawn_fail);
    wait_for_condition(Duration::from_secs(4), || !session_root.exists()).await;
    assert!(!session_root.exists());
    assert!(child_waitpid_reaped(pid));
}

#[tokio::test]
async fn codex_adapter_sync_waiter_target_generation_before_attempt_failure() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            "codex_adapter_sync_waiter_target_generation_before_attempt_failure",
            evidence.path(),
            &[
                ("CLOWDER_TEST_PTHREAD_HOLD_PREFIX", "clw-b3s".to_owned()),
                ("CLOWDER_TEST_PTHREAD_HOLD_INDEX", "1".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_HOLD_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let hold_entered = evidence.join("hold-entered");
    let hold_release = evidence.join("hold-release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script, auth, Vec::new());
    let session_root = config.session_root.clone();
    let (transport, attempts, _allow_success, _entered, _release) =
        install_gen_test_transport(&config, true, false);
    let adapter = Arc::new(
        CodexAdapter::with_transport(config, transport)
            .await
            .unwrap(),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let caller = std::thread::Builder::new()
        .name("clw-b3s".to_owned())
        .spawn(move || {
            let result = adapter.shutdown_and_wait_bounded_for_test(Duration::from_secs(2));
            let _ = tx.send(result);
        })
        .unwrap();
    // The pthread hook pauses the caller after thread creation, before
    // the new worker is guaranteed to have reached the transport.
    let started = condition_within(Duration::from_secs(2), || {
        hold_entered.exists() && attempts.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert!(
        started,
        "first cleanup generation must have run while caller is held; held={}, attempts={}",
        hold_entered.exists(),
        attempts.load(Ordering::SeqCst)
    );
    wait_for_condition(Duration::from_secs(2), || {
        attempts.load(Ordering::SeqCst) >= 2 && !session_root.exists()
    })
    .await;
    std::fs::write(&hold_release, b"go").unwrap();
    let result = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("held sync caller must resume");
    assert!(
        !result,
        "sync waiter must observe its target generation failure, not later success"
    );
    caller.join().expect("caller thread must not panic");
}

#[tokio::test]
async fn codex_adapter_sync_waiter_paused_after_target_observes_only_target_generation() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            "codex_adapter_sync_waiter_paused_after_target_observes_only_target_generation",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_PREFIX",
                    "clw-b3s2".to_owned(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_FUTEX_HOLD_PREFIX", "clw-b3s2".to_owned()),
                (
                    "CLOWDER_TEST_FUTEX_HOLD_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let gate_entered = evidence.join("gate-entered");
    let gate_release = evidence.join("gate-release");
    let futex_paused = evidence.join("futex-paused");
    let futex_release = evidence.join("futex-release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script, auth, Vec::new());
    let session_root = config.session_root.clone();
    let (transport, attempts, _allow_success, _entered, _release) =
        install_gen_test_transport(&config, true, false);
    let adapter = Arc::new(
        CodexAdapter::with_transport(config, transport)
            .await
            .unwrap(),
    );
    let tid_slot = Arc::new(std::sync::atomic::AtomicI32::new(0));
    let (tx, rx) = std::sync::mpsc::channel();
    let tid_thread = Arc::clone(&tid_slot);
    let caller = std::thread::Builder::new()
        .name("clw-b3s2".to_owned())
        .spawn(move || {
            tid_thread.store(current_thread_id(), Ordering::SeqCst);
            let result = adapter.shutdown_and_wait_bounded_for_test(Duration::from_secs(3));
            let _ = tx.send(result);
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(2), || gate_entered.exists()).await;
    let tid = tid_slot.load(Ordering::SeqCst);
    assert!(tid > 0, "sync waiter tid must be published");
    let deadline = Instant::now() + Duration::from_secs(2);
    while thread_state(tid) != Some('S') {
        assert!(
            Instant::now() < deadline,
            "sync waiter must enter wait state"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    std::fs::write(&gate_release, b"go").unwrap();
    wait_for_condition(Duration::from_secs(2), || futex_paused.exists()).await;
    assert!(
        futex_paused.exists(),
        "sync waiter must pause after its wait is woken but before observing later generation"
    );
    wait_for_condition(Duration::from_secs(3), || {
        attempts.load(Ordering::SeqCst) >= 2 && !session_root.exists()
    })
    .await;
    std::fs::write(&futex_release, b"go").unwrap();
    let result = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("paused sync waiter must resume");
    assert!(
        !result,
        "paused sync waiter must observe only its target generation failure"
    );
    caller.join().expect("caller thread must not panic");
}

#[tokio::test]
async fn codex_adapter_async_waiter_target_generation_before_attempt_failure() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            "codex_adapter_async_waiter_target_generation_before_attempt_failure",
            evidence.path(),
            &[
                ("CLOWDER_TEST_PTHREAD_HOLD_PREFIX", "clw-b3a".to_owned()),
                ("CLOWDER_TEST_PTHREAD_HOLD_INDEX", "1".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_HOLD_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let hold_entered = evidence.join("hold-entered");
    let hold_release = evidence.join("hold-release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script, auth, Vec::new());
    let (transport, attempts, allow_success, block_entered, release) =
        install_gen_test_transport(&config, false, true);
    let adapter = Arc::new(
        CodexAdapter::with_transport(config, transport)
            .await
            .unwrap(),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let caller = std::thread::Builder::new()
        .name("clw-b3a".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let started = Instant::now();
            runtime.block_on(async move {
                adapter.shutdown().await;
            });
            let _ = tx.send(started.elapsed());
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(2), || {
        hold_entered.exists() && block_entered.load(Ordering::SeqCst)
    })
    .await;
    assert!(attempts.load(Ordering::SeqCst) >= 2);
    std::fs::write(&hold_release, b"go").unwrap();
    let elapsed = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("async waiter must return after observing its target generation failure");
    assert!(
        elapsed < Duration::from_secs(2),
        "async waiter must not wait for the stuck later generation; elapsed={elapsed:?}"
    );
    allow_success.store(true, Ordering::SeqCst);
    release.store(true, Ordering::SeqCst);
    caller.join().expect("caller thread must not panic");
}

#[tokio::test]
async fn codex_adapter_async_waiter_paused_after_target_observes_only_target_generation() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            "codex_adapter_async_waiter_paused_after_target_observes_only_target_generation",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_PREFIX",
                    "clw-b3a2".to_owned(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_ARM",
                    evidence.path().join("arm").to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_CLOCK_PAUSE_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_CLOCK_THREAD_PREFIX", "clw-b3a2".to_owned()),
                ("CLOWDER_TEST_CLOCK_PAUSE_COUNT", "1".to_owned()),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let gate_entered = evidence.join("gate-entered");
    let gate_release = evidence.join("gate-release");
    let paused = evidence.join("paused");
    let release_clock = evidence.join("release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script, auth, Vec::new());
    let (transport, attempts, allow_success, block_entered, release) =
        install_gen_test_transport(&config, false, true);
    let adapter = Arc::new(
        CodexAdapter::with_transport(config, transport)
            .await
            .unwrap(),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let caller = std::thread::Builder::new()
        .name("clw-b3a2".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let started = Instant::now();
            runtime.block_on(async move {
                adapter.shutdown().await;
            });
            let _ = tx.send(started.elapsed());
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(2), || {
        gate_entered.exists() && paused.exists()
    })
    .await;
    assert!(
        paused.exists(),
        "async waiter must pause after target selection and before observing later generation"
    );
    std::fs::write(&gate_release, b"go").unwrap();
    wait_for_condition(Duration::from_secs(3), || {
        attempts.load(Ordering::SeqCst) >= 2 && block_entered.load(Ordering::SeqCst)
    })
    .await;
    std::fs::write(&release_clock, b"go").unwrap();
    let elapsed = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("paused async waiter must return after observing target generation");
    assert!(
        elapsed < Duration::from_secs(2),
        "paused async waiter must not wait for the stuck later generation; elapsed={elapsed:?}"
    );
    allow_success.store(true, Ordering::SeqCst);
    release.store(true, Ordering::SeqCst);
    caller.join().expect("caller thread must not panic");
}

#[tokio::test]
async fn codex_adapter_async_shutdown_bounded_during_directory_lock_does_not_block_later_adapters()
{
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let release = evidence.path().join("release");
        run_injected_child_test(
            "codex_adapter_async_shutdown_bounded_during_directory_lock_does_not_block_later_adapters",
            evidence.path(),
            &[
                ("CLOWDER_TEST_UNLINK_DELAY_NAME", "delay-marker".to_owned()),
                (
                    "CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE",
                    release.to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let delay_entered = evidence.join("delay-entered");
    let delay_done = evidence.join("delay-done");
    let release = evidence.join("release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let make_adapter = |config: CodexInstanceConfig| {
        let session_root = config.session_root.clone();
        let mut cmd = Command::new(&script);
        cmd.env("CODEX_HOME", session_root.join("codex-home"));
        let inner: Arc<StdioTransport> = Arc::new(
            StdioTransport::spawn(
                cmd,
                StdioShutdownPolicy {
                    eof_grace: Duration::from_millis(40),
                    term_grace: Duration::from_millis(100),
                    poll_interval: Duration::from_millis(10),
                },
            )
            .unwrap(),
        );
        let pid = inner.pid().expect("spawned pid");
        (config, inner, session_root, pid)
    };
    let config1 = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let (config1, inner1, session_root1, pid1) = make_adapter(config1);
    let config2 = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let (config2, inner2, session_root2, pid2) = make_adapter(config2);
    let _kill1 = KillPidOnDrop { pid: pid1 };
    let _kill2 = KillPidOnDrop { pid: pid2 };
    let adapter1 = CodexAdapter::with_transport(config1, inner1.clone())
        .await
        .unwrap();
    let adapter2 = CodexAdapter::with_transport(config2, inner2.clone())
        .await
        .unwrap();

    let other_config = base_config(&work, script, auth, Vec::new());
    let other_env = CodexSessionEnvironment::prepare(&other_config).unwrap();
    std::fs::write(other_env.session_root.join("delay-marker"), b"delay").unwrap();
    let other_finished = Arc::new(AtomicBool::new(false));
    let other_finished_thread = Arc::clone(&other_finished);
    let cleanup_thread = std::thread::spawn(move || {
        other_env.cleanup_after_shutdown();
        other_finished_thread.store(true, Ordering::SeqCst);
    });
    wait_for_condition(Duration::from_secs(3), || delay_entered.exists()).await;
    assert!(delay_entered.exists());
    assert!(!delay_done.exists());
    assert!(!other_finished.load(Ordering::SeqCst));

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), adapter1.shutdown())
        .await
        .expect("async shutdown must not wait indefinitely for another session's directory lock");
    let elapsed1 = started.elapsed();
    assert!(
        elapsed1 < Duration::from_secs(2),
        "async shutdown must return at the process-reclaim confirmation boundary; elapsed={elapsed1:?}"
    );
    assert!(
        child_waitpid_reaped(pid1),
        "target PID must already be reclaimed"
    );
    assert!(
        session_root1.exists(),
        "held cross-session directory lock must not delete the directory early"
    );
    assert!(
        !delay_done.exists() && !other_finished.load(Ordering::SeqCst),
        "other session must still hold the deletion lock"
    );

    let started2 = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), adapter2.shutdown())
        .await
        .expect("a directory-locked adapter must not block stopping a later adapter");
    assert!(
        started2.elapsed() < Duration::from_secs(2),
        "later adapter shutdown must stay bounded while the lock is held; elapsed={:?}",
        started2.elapsed()
    );
    assert!(child_waitpid_reaped(pid2));
    assert!(session_root2.exists());
    assert!(!delay_done.exists() && !other_finished.load(Ordering::SeqCst));

    std::fs::write(&release, b"release").unwrap();
    cleanup_thread.join().expect("other cleanup thread");
    assert!(other_finished.load(Ordering::SeqCst));
    wait_for_condition(Duration::from_secs(4), || {
        !session_root1.exists() && !session_root2.exists()
    })
    .await;
    assert!(!session_root1.exists());
    assert!(!session_root2.exists());
}

#[tokio::test]
async fn codex_client_send_submission_failure_returns_business_error_without_late_write() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-b5-client");
        run_injected_child_test(
            "codex_client_send_submission_failure_returns_business_error_without_late_write",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-b5c".to_owned()),
            ],
        );
        return;
    }
    let fail_file =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("fail file"));
    let handle = std::thread::Builder::new()
        .name("clw-b5c".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let transport = SendRecordingTransport::new();
                let transport_trait: Arc<dyn CodexTransport> = transport.clone();
                let client = CodexClient::new(
                    transport_trait,
                    Duration::from_secs(2),
                    ApprovalFailClosedPolicy::Decline,
                );
                std::fs::write(&fail_file, b"fail").unwrap();
                let error = client
                    .request("probe1", None)
                    .await
                    .expect_err("first send submission must return business error");
                assert!(matches!(error, CodexClientError::Closed), "{error:?}");
                assert_eq!(client.pending_request_count(), 0);
                assert!(
                    !fail_file.exists(),
                    "blocking worker creation EAGAIN injection must be consumed"
                );
                assert!(transport.sent_frames().is_empty());

                std::fs::write(&fail_file, b"fail").unwrap();
                let error = client
                    .send_notification("late-note", None)
                    .await
                    .expect_err("notification send submission must return business error");
                assert!(matches!(error, CodexClientError::Closed), "{error:?}");
                assert!(!fail_file.exists());
                assert!(transport.sent_frames().is_empty());

                let respond_transport = transport.clone();
                let responder = tokio::spawn(async move {
                    loop {
                        if let Some(frame) =
                            respond_transport.sent_frames().into_iter().find(|frame| {
                                frame.get("method").and_then(Value::as_str) == Some("probe2")
                            })
                        {
                            let id = frame.get("id").cloned().unwrap_or(Value::Null);
                            respond_transport.push_inbound(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {"ok": true}
                            }));
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                });
                let result = client
                    .request_result("probe2", None)
                    .await
                    .expect("recovered worker must allow a later request");
                assert!(result.get("ok").is_some());
                responder.await.unwrap();
                let sent = transport.sent_frames();
                assert_eq!(
                    sent.len(),
                    1,
                    "only the recovered request may be written; late queued closures must not write"
                );
                assert_eq!(
                    sent[0].get("method").and_then(Value::as_str),
                    Some("probe2")
                );
                client.shutdown().await;
            });
        })
        .unwrap();
    handle
        .join()
        .expect("client submission scenario must not panic");
}

#[tokio::test]
async fn codex_adapter_launch_initialize_send_submission_failure_reaps_and_cleans() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-b5-launch");
        run_injected_child_test(
            "codex_adapter_launch_initialize_send_submission_failure_reaps_and_cleans",
            evidence.path(),
            &[
                ("CLOWDER_TEST_PTHREAD_HOLD_PREFIX", "clw-b5l".to_owned()),
                // Call sequence on `clw-b5l`: 1–2=clowder-stdio-orphan,
                // 3=stderr drain, 4=clw-recovery, 5=reserved cleanup,
                // 6=clw-prepare, 7=clv-r-<pid> -> hold after #7 so
                // #8 is the Tokio blocking worker creation for `initialize`.
                ("CLOWDER_TEST_PTHREAD_HOLD_INDEX", "7".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_HOLD_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-b5l".to_owned()),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let hold_entered = evidence.join("hold-entered");
    let hold_release = evidence.join("hold-release");
    let fail_file =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("fail file"));
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let pid_path = work.path().join("b5-init-child.pid");
    let script = write_hanging_stdio_script(work.path());
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let fail_file_thread = fail_file.clone();
    let pid_path_thread = pid_path.clone();
    let session_root_thread = session_root.clone();
    let handle = std::thread::Builder::new()
        .name("clw-b5l".to_owned())
        .spawn(move || {
            let mut cmd = Command::new(&script);
            cmd.env("CODEX_HOME", session_root_thread.join("codex-home"));
            let inner: Arc<StdioTransport> = Arc::new(
                StdioTransport::spawn(
                    cmd,
                    StdioShutdownPolicy {
                        eof_grace: Duration::from_millis(40),
                        term_grace: Duration::from_millis(100),
                        poll_interval: Duration::from_millis(10),
                    },
                )
                .unwrap(),
            );
            let pid = inner.pid().expect("spawned pid");
            let transport: Arc<dyn CodexTransport> = inner.clone();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let outcome = runtime.block_on(async move {
                let task = tokio::spawn(CodexAdapter::with_transport(config, transport));
                task.await
            });
            let _ = tx.send((outcome, pid));
            let _ = (&fail_file_thread, &pid_path_thread);
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(3), || hold_entered.exists()).await;
    std::fs::write(&fail_file, b"fail").unwrap();
    std::fs::write(&hold_release, b"go").unwrap();
    let (outcome, pid) = rx
        .recv_timeout(Duration::from_secs(4))
        .expect("held launch task must resume after failure injection");
    let _kill_guard = KillPidOnDrop { pid };
    let joined = outcome.expect("launch task must not panic with a JoinError");
    let error = joined.expect_err("initialize send submission failure must fail launch cleanly");
    assert!(
        matches!(error, AdapterError::Protocol(_)),
        "unexpected launch error: {error:?}"
    );
    assert!(
        !fail_file.exists(),
        "initialize send worker creation EAGAIN injection must be consumed"
    );
    assert!(
        !session_root.exists(),
        "failed launch must remove the session directory"
    );
    wait_pid_gone(pid);
    assert!(child_waitpid_reaped(pid));
    handle
        .join()
        .expect("launch submission scenario must not panic");
}

fn write_ignore_term_ready_script(dir: &Path, ready: &Path) -> PathBuf {
    let path = dir.join(format!("ignore-term-ready-{}.py", unique_suffix()));
    let body = format!(
        r#"#!/usr/bin/python3
import os
import signal
import sys
import time

signal.signal(signal.SIGTERM, signal.SIG_IGN)
with open({ready:?}, "w") as handle:
    handle.write(str(os.getpid()))
    handle.flush()
sys.stdin.read()
while True:
    time.sleep(0.05)
"#,
        ready = ready.to_string_lossy().to_string()
    );
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

async fn child_pid_published(ready: &Path, pid: u32) -> bool {
    let expected = pid.to_string();
    condition_within(Duration::from_secs(3), || {
        std::fs::read(ready).is_ok_and(|bytes| bytes == expected.as_bytes())
    })
    .await
}

async fn wait_for_ignore_term_ready(inner: &StdioTransport, ready: &Path) -> KillPidOnDrop {
    // The file can be empty or contain a numeric prefix. Only the transport
    // knows which child we own, including when publication times out.
    let pid = inner.pid().expect("spawned helper must have a PID");
    let guard = KillPidOnDrop { pid };
    if !child_pid_published(ready, pid).await {
        drop(guard);
        assert!(
            inner.shutdown_confirmed().await,
            "timed out helper must be reaped"
        );
        assert!(child_waitpid_reaped(pid));
        panic!("helper did not publish its complete PID within 3 seconds");
    }
    guard
}

#[tokio::test(start_paused = true)]
async fn codex_stop_waits_for_complete_child_pid_after_ready_file_creation() {
    let work = TempDir::new().unwrap();
    let ready = work.path().join("child.ready");
    let mut wait = std::pin::pin!(child_pid_published(&ready, 12345));
    for incomplete in ["", "123", "12346"] {
        std::fs::write(&ready, incomplete).unwrap();
        assert!(futures_util::poll!(&mut wait).is_pending());
        tokio::time::advance(Duration::from_millis(10)).await;
    }
    std::fs::write(&ready, "12345").unwrap();
    assert!(wait.await);
}

struct InjectMalformedTransport {
    inner: Arc<StdioTransport>,
    recv_state: Arc<(Mutex<(bool, bool)>, Condvar)>,
    stop_calls: Arc<AtomicU64>,
}

impl CodexTransport for InjectMalformedTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.inner.send(frame)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        let (lock, ready) = &*self.recv_state;
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while !guard.0 {
            guard = ready
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if guard.1 {
            return Ok(None);
        }
        guard.1 = true;
        Ok(Some(json!(["malformed-injected-frame"])))
    }

    fn is_exited(&self) -> bool {
        self.inner.is_exited()
    }

    fn pid(&self) -> Option<u32> {
        self.inner.pid()
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        self.inner.shutdown()
    }

    fn shutdown_confirmed<'a>(&'a self) -> AdapterFuture<'a, bool> {
        self.inner.shutdown_confirmed()
    }

    fn stop_blocking(&self) {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.stop_blocking();
    }

    fn stop_blocking_confirmed(&self) -> bool {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.stop_blocking_confirmed()
    }
}

#[tokio::test]
async fn codex_adapter_shared_spawn_orphan_recovery_converges_without_next_spawn() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fcntl_fail = evidence.path().join("fcntl-fail");
        let trigger = evidence.path().join("fcntl-trigger");
        let waitpid_fail = evidence.path().join("waitpid-fail");
        let target = evidence.path().join("waitpid-target");
        std::fs::write(&fcntl_fail, b"fail").unwrap();
        std::fs::write(&waitpid_fail, b"100000\n").unwrap();
        run_injected_child_test(
            "codex_adapter_shared_spawn_orphan_recovery_converges_without_next_spawn",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_FCNTL_FAIL_FILE",
                    fcntl_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_FCNTL_FAIL_PREFIX", "clw-b1s".to_owned()),
                (
                    "CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE",
                    trigger.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_FAIL_FILE",
                    waitpid_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_TARGET_FILE",
                    target.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_WAITPID_WAIT_PREFIX", "clw-b1s".to_owned()),
            ],
        );
        return;
    }
    let fcntl_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_FCNTL_FAIL_FILE").expect("fcntl fail file"));
    let trigger = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE").expect("fcntl trigger file"),
    );
    let waitpid_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_WAITPID_FAIL_FILE").expect("waitpid fail file"),
    );
    let target = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_WAITPID_TARGET_FILE").expect("waitpid target file"),
    );
    let work = TempDir::new().unwrap();
    let pid_path = work.path().join("shared-spawn.pid");
    let script = write_r3_spawn_script(work.path(), &pid_path, Some(&target), None);
    let home = work.path().join("codex-home");
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("clw-b1s".to_owned())
        .spawn(move || {
            let mut cmd = Command::new(&script);
            cmd.env("CODEX_HOME", home);
            let result = BoundedStdioProcess::spawn(
                cmd,
                StdioShutdownPolicy {
                    eof_grace: Duration::from_millis(40),
                    term_grace: Duration::from_millis(100),
                    poll_interval: Duration::from_millis(10),
                },
            );
            let _ = tx.send(result.map(|_| ()));
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(3), || target.exists()).await;
    assert!(
        target.exists(),
        "spawned script must publish its pid target"
    );
    std::fs::write(&trigger, b"go").unwrap();
    let result = rx
        .recv_timeout(Duration::from_secs(4))
        .expect("shared helper spawn must return");
    let error = result.expect_err("stdin configuration failure must fail public spawn");
    assert!(
        matches!(error, AdapterError::StartFailed(_)),
        "unexpected shared helper spawn error: {error:?}"
    );
    spawned.join().expect("spawn thread must not panic");
    let pid: u32 = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _kill_guard = KillPidOnDrop { pid };
    assert!(
        !fcntl_fail.exists(),
        "fcntl failure injection must be consumed"
    );
    assert!(
        waitpid_fail.exists(),
        "waitpid fault must remain active while orphaned ownership is retained"
    );
    assert!(
        pid_alive(pid),
        "failed reclamation must leave the unreaped child owned by the helper"
    );
    std::fs::remove_file(&waitpid_fail).unwrap();
    wait_for_condition(Duration::from_secs(4), || {
        !pid_alive(pid) && child_waitpid_reaped(pid)
    })
    .await;
    assert!(
        !pid_alive(pid),
        "shared helper orphan recovery must converge without another spawn"
    );
    assert!(child_waitpid_reaped(pid));
}

#[tokio::test]
async fn codex_adapter_recovery_unavailable_does_not_accept_environment_and_resets_schedule() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-b1-unavail");
        std::fs::write(&fail_file, b"100000\n").unwrap();
        run_injected_child_test(
            "codex_adapter_recovery_unavailable_does_not_accept_environment_and_resets_schedule",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-b1m".to_owned()),
            ],
        );
        return;
    }
    let fail_file =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("fail file"));
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script, auth, Vec::new());
    let session_root = config.session_root.clone();
    let initial_fail_count = fail_file_count(&fail_file);
    let (tx, rx) = std::sync::mpsc::channel();
    let fail_file_thread = fail_file.clone();
    let session_root_thread = session_root.clone();
    let handle = std::thread::Builder::new()
        .name("clw-b1m".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let (transport, _handle, _state) = fake_pair(&config, FakeTurnMode::Text);
                let started = Instant::now();
                let first = tokio::time::timeout(
                    Duration::from_secs(3),
                    CodexAdapter::with_transport(config.clone(), transport),
                )
                .await
                .expect("recovery startup attempt must be bounded");
                assert!(
                    started.elapsed() < Duration::from_millis(2000),
                    "unavailable recovery must fail within the bounded window; elapsed={:?}",
                    started.elapsed()
                );
                let error = first.expect_err("recovery unavailable must not accept an adapter");
                assert!(
                    matches!(error, AdapterError::StartFailed(_)),
                    "unexpected unavailable recovery error: {error:?}"
                );
                assert!(
                    !session_root_thread.exists(),
                    "failed recovery guarantee must not create or accept a session directory"
                );
                assert!(
                    fail_file_count(&fail_file_thread) < initial_fail_count,
                    "recovery thread-creation injection must have been hit"
                );
                std::fs::remove_file(&fail_file_thread).unwrap();
                let (transport2, _handle2, _state2) = fake_pair(&config, FakeTurnMode::Text);
                let second = tokio::time::timeout(
                    Duration::from_millis(1500),
                    CodexAdapter::with_transport(config.clone(), transport2),
                )
                .await
                .expect("later healthy launch must not inherit a stuck recovery schedule")
                .expect("fault-cleared launch must establish recovery and succeed");
                let weak = std::sync::Arc::downgrade(&second.client());
                second.shutdown().await;
                drop(second);
                wait_for_condition(Duration::from_secs(3), || weak.upgrade().is_none()).await;
                let _ = tx.send(true);
            });
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(6))
        .expect("recovery availability scenario must finish");
    handle
        .join()
        .expect("recovery availability thread must not panic");
    assert!(
        !fail_file.exists(),
        "recovery failure file must be cleared before healthy retry"
    );
    assert!(
        !session_root.exists(),
        "healthy launch shutdown must remove the temporary session directory"
    );
}

#[tokio::test]
async fn codex_adapter_async_recovery_retry_cancel_and_runtime_exit_reset_schedule() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-b1-cancel");
        std::fs::write(&fail_file, b"100000\n").unwrap();
        run_injected_child_test(
            "codex_adapter_async_recovery_retry_cancel_and_runtime_exit_reset_schedule",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-b1c".to_owned()),
            ],
        );
        return;
    }
    let fail_file =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("fail file"));
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script, auth, Vec::new());
    let session_root = config.session_root.clone();
    let initial_fail_count = fail_file_count(&fail_file);
    let fail_file_thread = fail_file.clone();
    let session_root_thread = session_root.clone();
    let handle = std::thread::Builder::new()
        .name("clw-b1c".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let (transport, _handle, _state) = fake_pair(&config, FakeTurnMode::Text);
                let launch = tokio::spawn(CodexAdapter::with_transport(config, transport));
                wait_for_condition(Duration::from_secs(2), || {
                    fail_file_count(&fail_file_thread) < initial_fail_count
                })
                .await;
                assert!(
                    fail_file_count(&fail_file_thread) < initial_fail_count,
                    "first recovery thread-creation failure must run before cancellation"
                );
                let started = Instant::now();
                launch.abort();
                let cancelled = launch.await.expect_err("pending launch must be cancelled");
                assert!(cancelled.is_cancelled());
                assert!(
                    started.elapsed() < Duration::from_millis(500),
                    "cancelling a runtime retry waiter must be bounded; elapsed={:?}",
                    started.elapsed()
                );
                assert!(
                    !session_root_thread.exists(),
                    "cancelled recovery wait must not accept a session directory"
                );
            });
            // Dropping the runtime drops the retry task (and its lease guard)
            // even if it was never polled after scheduling; ensure no process
            // resource was retained and runtime shutdown stays bounded.
            let started = Instant::now();
            drop(runtime);
            assert!(
                started.elapsed() < Duration::from_millis(1500),
                "runtime exit with a pending recovery retry must stay bounded; elapsed={:?}",
                started.elapsed()
            );
        })
        .unwrap();
    handle
        .join()
        .expect("async recovery cancellation scenario must not panic");
    assert!(
        fail_file.exists(),
        "persistent recovery fault must stay armed"
    );
    assert!(
        !session_root.exists(),
        "runtime exit must not leave an accepted session directory"
    );
}

#[tokio::test]
async fn codex_adapter_recovery_first_failure_runtime_destroy_last_drop_recovers() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let recovery_fail = evidence.path().join("fail-b1-runtime");
        let cleanup_fail = evidence.path().join("fail-b1-drop");
        std::fs::write(&recovery_fail, b"fail").unwrap();
        std::fs::write(&cleanup_fail, b"2\n").unwrap();
        run_injected_child_test(
            "codex_adapter_recovery_first_failure_runtime_destroy_last_drop_recovers",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    recovery_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-init".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_2",
                    cleanup_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX_2", "clw-drop".to_owned()),
            ],
        );
        return;
    }
    let recovery_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("recovery fail file"),
    );
    let cleanup_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE_2").expect("cleanup fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_hanging_stdio_script(work.path());
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let (adapter_tx, adapter_rx) = std::sync::mpsc::channel();
    let init_thread = std::thread::Builder::new()
        .name("clw-init".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let adapter = runtime
                .block_on(CodexAdapter::with_transport(config, inner))
                .expect("launch must establish the independent recovery executor");
            drop(runtime);
            let _ = adapter_tx.send(adapter);
        })
        .unwrap();
    let adapter = adapter_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("adapter must launch before the init runtime is dropped");
    init_thread.join().expect("init thread must not panic");
    assert!(
        !recovery_fail.exists(),
        "initial recovery thread-creation failure injection must be consumed"
    );
    let weak_client = {
        let client = adapter.client();
        std::sync::Arc::downgrade(&client)
    };
    let drop_thread = std::thread::Builder::new()
        .name("clw-drop".to_owned())
        .spawn(move || {
            drop(adapter);
        })
        .unwrap();
    drop_thread.join().expect("drop thread must not panic");
    assert!(
        fail_file_count(&cleanup_fail) < 2,
        "last-drop cleanup thread-creation failure injection must be consumed"
    );
    wait_for_condition(Duration::from_secs(4), || {
        !pid_alive(pid) && !session_root.exists() && weak_client.upgrade().is_none()
    })
    .await;
    assert!(!pid_alive(pid));
    assert!(child_waitpid_reaped(pid));
    assert!(!session_root.exists());
    assert!(
        weak_client.upgrade().is_none(),
        "completed durable cleanup job must release the last client reference"
    );
}

#[tokio::test]
async fn codex_adapter_blocking_fallback_directory_lock_cleanup_runtime_exit_bounded() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let release = evidence.path().join("release");
        let dedicated_fail = evidence.path().join("fail-b2b4-dedicated");
        std::fs::write(&dedicated_fail, b"fail").unwrap();
        run_injected_child_test(
            "codex_adapter_blocking_fallback_directory_lock_cleanup_runtime_exit_bounded",
            evidence.path(),
            &[
                ("CLOWDER_TEST_UNLINK_DELAY_NAME", "delay-marker".to_owned()),
                (
                    "CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE",
                    release.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    dedicated_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-b2n".to_owned()),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let delay_entered = evidence.join("delay-entered");
    let delay_done = evidence.join("delay-done");
    let release = evidence.join("release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(400),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let attempts = Arc::new(AtomicU64::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let threads = Arc::new(Mutex::new(HashSet::new()));
    let transport: Arc<dyn CodexTransport> = Arc::new(SustainedFailureTransport {
        inner,
        confirm: Arc::new(AtomicBool::new(true)),
        attempts: Arc::clone(&attempts),
        active: Arc::clone(&active),
        max_active: Arc::clone(&max_active),
        threads: Arc::clone(&threads),
    });
    let adapter = Arc::new(
        CodexAdapter::with_transport(config, transport)
            .await
            .unwrap(),
    );
    let other_config = base_config(&work, script, auth, Vec::new());
    let other_env = CodexSessionEnvironment::prepare(&other_config).unwrap();
    std::fs::write(other_env.session_root.join("delay-marker"), b"delay").unwrap();
    let other_finished = Arc::new(AtomicBool::new(false));
    let other_finished_thread = Arc::clone(&other_finished);
    let cleanup_thread = std::thread::spawn(move || {
        other_env.cleanup_after_shutdown();
        other_finished_thread.store(true, Ordering::SeqCst);
    });
    wait_for_condition(Duration::from_secs(3), || delay_entered.exists()).await;
    assert!(!delay_done.exists() && !other_finished.load(Ordering::SeqCst));
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let runtime_thread = std::thread::Builder::new()
        .name("clw-b2n".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            runtime.block_on(async move {
                let _ = tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    adapter.shutdown(),
                )
                .await;
            });
            let attempts_before_drop = attempts.load(Ordering::SeqCst);
            let started = Instant::now();
            drop(runtime);
            let drop_elapsed = started.elapsed();
            let _ = result_tx.send((attempts_before_drop, drop_elapsed));
        })
        .unwrap();
    let (attempts_before_drop, drop_elapsed) = result_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("runtime exit must be bounded while another session holds the directory lock");
    assert!(
        attempts_before_drop >= 1,
        "blocking fallback must start process reclamation"
    );
    assert!(
        drop_elapsed < Duration::from_millis(1500),
        "runtime shutdown must not wait for the directory lock; elapsed={drop_elapsed:?}"
    );
    runtime_thread
        .join()
        .expect("blocking fallback runtime thread must not panic");
    assert!(
        child_waitpid_reaped(pid),
        "blocking fallback must confirm real process reclamation"
    );
    assert!(
        session_root.exists(),
        "directory lock must keep the session directory retained"
    );
    assert!(!delay_done.exists() && !other_finished.load(Ordering::SeqCst));
    std::fs::write(&release, b"release").unwrap();
    cleanup_thread.join().expect("other cleanup thread");
    assert!(other_finished.load(Ordering::SeqCst));
    wait_for_condition(Duration::from_secs(4), || !session_root.exists()).await;
    assert!(
        !session_root.exists(),
        "independent recovery executor must finish directory cleanup after lock release"
    );
}

#[tokio::test]
async fn codex_adapter_blocking_rollback_directory_lock_runtime_exit_bounded() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let release = evidence.path().join("release");
        let rollback_fail = evidence.path().join("fail-b2b4-rollback");
        run_injected_child_test(
            "codex_adapter_blocking_rollback_directory_lock_runtime_exit_bounded",
            evidence.path(),
            &[
                ("CLOWDER_TEST_UNLINK_DELAY_NAME", "delay-marker".to_owned()),
                (
                    "CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE",
                    release.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    rollback_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-b2r".to_owned()),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let delay_entered = evidence.join("delay-entered");
    let delay_done = evidence.join("delay-done");
    let release = evidence.join("release");
    let rollback_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("rollback fail file"),
    );
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let pid_path = work.path().join("b2r-version.pid");
    let script = write_hanging_version_script(work.path(), &pid_path);
    let mut config = base_config(&work, script, auth.clone(), Vec::new());
    config.request_timeout = Duration::from_secs(30);
    let session_root = config.session_root.clone();
    let other_config = base_config(
        &work,
        write_fake_codex_script(work.path(), "codex-cli 0.179.0"),
        auth,
        Vec::new(),
    );
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let runtime_thread = std::thread::Builder::new()
        .name("clw-b2r".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            let pid = runtime.block_on(async move {
                let launch_task = tokio::spawn(CodexAdapter::launch(config));
                wait_for_condition(Duration::from_secs(3), || {
                    pid_file_value(&pid_path).is_some()
                })
                .await;
                let pid: u32 = std::fs::read_to_string(&pid_path)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let _kill_guard = KillPidOnDrop { pid };
                let other_env = CodexSessionEnvironment::prepare(&other_config).unwrap();
                std::fs::write(other_env.session_root.join("delay-marker"), b"delay").unwrap();
                std::thread::spawn(move || {
                    other_env.cleanup_after_shutdown();
                });
                wait_for_condition(Duration::from_secs(3), || delay_entered.exists()).await;
                std::fs::write(&rollback_fail, b"fail").unwrap();
                launch_task.abort();
                let cancelled = launch_task.await.expect_err("launch must be cancelled");
                assert!(cancelled.is_cancelled());
                wait_for_condition(Duration::from_secs(3), || {
                    !pid_alive(pid) && child_waitpid_reaped(pid)
                })
                .await;
                (pid, _kill_guard)
            });
            let started = Instant::now();
            drop(runtime);
            let drop_elapsed = started.elapsed();
            let _ = result_tx.send((pid.0, drop_elapsed, pid.1));
        })
        .unwrap();
    let (pid, drop_elapsed, _kill_guard) = result_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("rollback runtime exit must be bounded while directory lock is held");
    assert!(
        drop_elapsed < Duration::from_millis(1500),
        "rollback blocking fallback must not wait for the directory lock; elapsed={drop_elapsed:?}"
    );
    runtime_thread
        .join()
        .expect("rollback runtime thread must not panic");
    assert!(
        session_root.exists(),
        "directory lock must keep the rollback directory retained"
    );
    assert!(!delay_done.exists());
    std::fs::write(&release, b"release").unwrap();
    wait_for_condition(Duration::from_secs(4), || !session_root.exists()).await;
    assert!(
        !session_root.exists(),
        "independent rollback executor must finish cleanup after lock release"
    );
    assert!(child_waitpid_reaped(pid));
}

#[tokio::test(flavor = "current_thread")]
async fn codex_adapter_current_thread_runtime_launch_does_not_block_under_directory_lock() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let release = evidence.path().join("release");
        run_injected_child_test(
            "codex_adapter_current_thread_runtime_launch_does_not_block_under_directory_lock",
            evidence.path(),
            &[
                ("CLOWDER_TEST_UNLINK_DELAY_NAME", "delay-marker".to_owned()),
                (
                    "CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE",
                    release.to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let delay_entered = evidence.join("delay-entered");
    let delay_done = evidence.join("delay-done");
    let release = evidence.join("release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config1 = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let session_root1 = config1.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root1.join("codex-home"));
    let inner1: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid1 = inner1.pid().expect("spawned pid");
    let _kill1 = KillPidOnDrop { pid: pid1 };
    let adapter1 = CodexAdapter::with_transport(config1, inner1.clone())
        .await
        .unwrap();
    let mut persistent_config = base_config(&work, script.clone(), auth.clone(), Vec::new());
    persistent_config.persistent_session = true;
    let persistent_root = persistent_config.session_root.clone();
    let preexisting = CodexSessionEnvironment::prepare_or_reopen(&persistent_config).unwrap();
    drop(preexisting);
    assert!(persistent_root.exists());

    let other_config = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let other_env = CodexSessionEnvironment::prepare(&other_config).unwrap();
    std::fs::write(other_env.session_root.join("delay-marker"), b"delay").unwrap();
    let other_finished = Arc::new(AtomicBool::new(false));
    let other_finished_thread = Arc::clone(&other_finished);
    let cleanup_thread = std::thread::spawn(move || {
        other_env.cleanup_after_shutdown();
        other_finished_thread.store(true, Ordering::SeqCst);
    });
    wait_for_condition(Duration::from_secs(3), || delay_entered.exists()).await;
    assert!(!delay_done.exists() && !other_finished.load(Ordering::SeqCst));

    let timer_state = Arc::new(Mutex::new((Instant::now(), Duration::ZERO, 0u64)));
    let timer_tick = Arc::clone(&timer_state);
    let timer = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let now = Instant::now();
            let mut state = timer_tick.lock().unwrap();
            let gap = now.saturating_duration_since(state.0);
            state.0 = now;
            if gap > state.1 {
                state.1 = gap;
            }
            state.2 += 1;
        }
    });
    let (launch_b_transport, _hb, _sb) = fake_pair(&persistent_config, FakeTurnMode::Text);
    let launch_b = tokio::spawn(CodexAdapter::with_transport(
        persistent_config.clone(),
        launch_b_transport,
    ));
    let ticks_before = timer_state.lock().unwrap().2;
    tokio::time::sleep(Duration::from_millis(200)).await;
    {
        let state = timer_state.lock().unwrap();
        assert!(
            state.2 >= ticks_before + 3,
            "timer task must keep advancing while the new launch waits on the held directory lock; before={ticks_before} after={}",
            state.2
        );
        assert!(
            state.1 < Duration::from_millis(250),
            "directory-lock-blocked launch must not stall the single Tokio worker; max gap={:?}",
            state.1
        );
    }
    assert!(
        !launch_b.is_finished(),
        "new launch must wait off the runtime while another session holds the ownership lock"
    );

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), adapter1.shutdown())
        .await
        .expect("existing adapter shutdown must stay bounded under held directory lock");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "existing adapter shutdown elapsed={:?}",
        started.elapsed()
    );
    assert!(child_waitpid_reaped(pid1));
    assert!(
        session_root1.exists(),
        "existing adapter directory stays retained while the cross-session lock is held"
    );
    assert!(!delay_done.exists() && !other_finished.load(Ordering::SeqCst));

    let cancel_started = Instant::now();
    launch_b.abort();
    let cancelled = launch_b
        .await
        .expect_err("locked new launch must be cancellable");
    assert!(cancelled.is_cancelled());
    assert!(
        cancel_started.elapsed() < Duration::from_millis(500),
        "cancelling a directory-lock-blocked launch must be bounded; elapsed={:?}",
        cancel_started.elapsed()
    );
    let (launch_c_transport, _hc, _sc) = fake_pair(&persistent_config, FakeTurnMode::Text);
    let launch_c = tokio::spawn(CodexAdapter::with_transport(
        persistent_config.clone(),
        launch_c_transport,
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !launch_c.is_finished(),
        "takeover launch also waits off the runtime while the lock is held"
    );

    std::fs::write(&release, b"release").unwrap();
    cleanup_thread.join().expect("other cleanup thread");
    assert!(other_finished.load(Ordering::SeqCst));
    let adapter_c = tokio::time::timeout(Duration::from_secs(4), launch_c)
        .await
        .expect("takeover launch must complete after lock release")
        .expect("takeover launch task must not panic")
        .expect("takeover launch must establish the adapter");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        persistent_root.exists(),
        "cancelled old launch rollback must not delete the directory taken over by the newer launch"
    );
    adapter_c.shutdown().await;
    assert!(
        persistent_root.exists(),
        "persistent session directory must survive confirmed shutdown"
    );
    wait_for_condition(Duration::from_secs(4), || {
        !session_root1.exists() && delay_done.exists()
    })
    .await;
    assert!(!session_root1.exists());
    assert!(delay_done.exists());
    timer.abort();
    let (_, max_gap, ticks) = {
        let state = timer_state.lock().unwrap();
        (state.0, state.1, state.2)
    };
    assert!(
        max_gap < Duration::from_millis(250),
        "heartbeat/timer must advance across launch wait, shutdown and cancellation; max gap={max_gap:?}, ticks={ticks}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn codex_client_send_submission_panic_hook_barrier_prevents_late_write() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-b5b4");
        run_injected_child_test(
            "codex_client_send_submission_panic_hook_barrier_prevents_late_write",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-b5p".to_owned()),
            ],
        );
        return;
    }
    let evidence = std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR")
        .map(PathBuf::from)
        .expect("child evidence dir");
    let hook_entered = evidence.join("hook-entered");
    let hook_release = evidence.join("hook-release");
    let worker_ready = evidence.join("worker-ready");
    let client_ready = evidence.join("client-ready");
    let start_request = evidence.join("start-request");
    let fail_file =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("fail file"));
    let transport = SendRecordingTransport::new();
    let transport_trait: Arc<dyn CodexTransport> = transport.clone();
    let hook_entered_hook = hook_entered.clone();
    let hook_release_hook = hook_release.clone();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("");
        if message.contains("spawn worker thread")
            || message.contains("Resource temporarily unavailable")
            || message.contains("os error 11")
        {
            let _ = std::fs::write(&hook_entered_hook, b"hook");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !hook_release_hook.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            return;
        }
        eprintln!("panic: {message}");
    }));
    let (handle_tx, handle_rx) = std::sync::mpsc::channel::<tokio::runtime::Handle>();
    let (result_tx, result_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let ready_thread = client_ready.clone();
    let start_thread = start_request.clone();
    let transport_thread = Arc::clone(&transport_trait);
    let transport_async = transport.clone();
    let runtime_thread = std::thread::Builder::new()
        .name("clw-b5p".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(2)
                .build()
                .unwrap();
            let _ = handle_tx.send(runtime.handle().clone());
            let outcome = runtime.block_on(async move {
                let client = CodexClient::new(
                    transport_thread,
                    Duration::from_secs(2),
                    ApprovalFailClosedPolicy::Decline,
                );
                let _ = std::fs::write(&ready_thread, b"ready");
                wait_for_condition(Duration::from_secs(2), || start_thread.exists()).await;
                let error = client
                    .request("probe1", None)
                    .await
                    .expect_err("submission failure must return a business error");
                if !matches!(error, CodexClientError::Closed) {
                    return Err(format!("unexpected submission error: {error:?}"));
                }
                if client.pending_request_count() != 0 {
                    return Err(format!(
                        "pending request must be rolled back; remaining={}",
                        client.pending_request_count()
                    ));
                }
                client
                    .send_notification("health-note", None)
                    .await
                    .map_err(|error| format!("healthy notification failed: {error:?}"))?;
                let respond_transport = transport_async.clone();
                let responder = tokio::spawn(async move {
                    loop {
                        if let Some(frame) =
                            respond_transport.sent_frames().into_iter().find(|frame| {
                                frame.get("method").and_then(Value::as_str) == Some("probe2")
                            })
                        {
                            let id = frame.get("id").cloned().unwrap_or(Value::Null);
                            respond_transport.push_inbound(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {"ok": true}
                            }));
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                });
                let result = client
                    .request_result("probe2", None)
                    .await
                    .map_err(|error| format!("healthy follow-up request failed: {error:?}"))?;
                if result.get("ok").is_none() {
                    return Err("healthy follow-up request returned unexpected result".into());
                }
                responder
                    .await
                    .map_err(|error| format!("responder failed: {error:?}"))?;
                client.shutdown().await;
                Ok(())
            });
            let _ = result_tx.send(outcome);
        })
        .unwrap();
    let handle = handle_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("runtime handle must be published");
    wait_for_condition(Duration::from_secs(2), || client_ready.exists()).await;
    std::fs::write(&fail_file, b"fail").unwrap();
    std::fs::write(&start_request, b"go").unwrap();
    wait_for_condition(Duration::from_secs(3), || hook_entered.exists()).await;
    assert!(
        hook_entered.exists(),
        "first worker-creation panic must pause the submitter in the panic hook"
    );
    assert!(
        transport.sent_frames().is_empty(),
        "queued send closure must not write before submission confirmation"
    );
    let worker_handle = handle.clone();
    let worker_marker = worker_ready.clone();
    let _worker_handle = worker_handle.spawn_blocking(move || {
        let _ = std::fs::write(&worker_marker, b"worker");
    });
    let second_handle = handle.clone();
    let _second_handle = second_handle.spawn_blocking(|| {});
    wait_for_condition(Duration::from_secs(2), || worker_ready.exists()).await;
    assert!(
        worker_ready.exists(),
        "another thread must be able to restore the blocking worker"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        transport.sent_frames().is_empty(),
        "restored worker must not execute the original queued send while submission is unconfirmed"
    );
    std::fs::write(&hook_release, b"go").unwrap();
    result_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("client scenario must finish after the panic barrier releases")
        .expect("client scenario assertions passed");
    runtime_thread
        .join()
        .expect("client submission scenario thread must not panic");
    assert!(
        !fail_file.exists(),
        "worker-creation failure injection must be consumed"
    );
    let sent = transport.sent_frames();
    assert!(
        sent.iter()
            .all(|frame| frame.get("method").and_then(Value::as_str) != Some("probe1")),
        "original queued send must never write after submission failure"
    );
    assert_eq!(
        sent.len(),
        2,
        "only healthy notification and follow-up request may be written: {:?}",
        sent.iter()
            .map(|frame| frame.get("method").and_then(Value::as_str))
            .collect::<Vec<_>>()
    );
}

#[test]
fn codex_client_stop_scheduling_failure_hands_off_without_blocking_current_thread_runtime() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let recovery_fail = evidence.path().join("fail-b5-recovery");
        run_injected_child_test(
            "codex_client_stop_scheduling_failure_hands_off_without_blocking_current_thread_runtime",
            evidence.path(),
            &[
                // Exercise slow fault removal while the runtime must keep ticking.
                (
                    "CLOWDER_TEST_UNLINK_DELAY_NAME",
                    "fail-b5-recovery".to_owned(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    recovery_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX",
                    "clw-recovery".to_owned(),
                ),
            ],
        );
        assert!(evidence.path().join("delay-entered").exists());
        assert!(evidence.path().join("delay-done").exists());
        return;
    }
    let recovery_fail = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("recovery fail file"),
    );
    let work = TempDir::new().unwrap();
    let ready = work.path().join("ignore-term.ready");
    let script = write_ignore_term_ready_script(work.path(), &ready);
    let script_thread = script.clone();
    let ready_thread = ready.clone();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let recovery_fail_thread = recovery_fail.clone();
    let handle = std::thread::Builder::new()
        .name("clw-b5s".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            runtime.block_on(async move {
                let mut cmd = Command::new(&script_thread);
                cmd.env("CODEX_HOME", TempDir::new().unwrap().path().join("codex-home"));
                let inner: Arc<StdioTransport> = Arc::new(
                    StdioTransport::spawn(
                        cmd,
                        StdioShutdownPolicy {
                            eof_grace: Duration::from_millis(40),
                            term_grace: Duration::from_millis(2500),
                            poll_interval: Duration::from_millis(10),
                        },
                    )
                    .unwrap(),
                );
                let guard = wait_for_ignore_term_ready(&inner, &ready_thread).await;
                let pid = guard.pid;
                let recv_state = Arc::new((Mutex::new((false, false)), Condvar::new()));
                let stop_calls = Arc::new(AtomicU64::new(0));
                let transport: Arc<dyn CodexTransport> = Arc::new(InjectMalformedTransport {
                    inner: Arc::clone(&inner),
                    recv_state: Arc::clone(&recv_state),
                    stop_calls: Arc::clone(&stop_calls),
                });
                let client = CodexClient::new(
                    transport,
                    Duration::from_secs(2),
                    ApprovalFailClosedPolicy::Decline,
                );
                let inner_shutdown: Arc<dyn CodexTransport> = inner.clone();
                let shutdown_task = tokio::spawn(async move {
                    inner_shutdown.shutdown_confirmed().await
                });
                wait_for_condition(Duration::from_secs(2), || {
                    inner.pid().is_none() && !inner.is_exited()
                })
                .await;
                assert!(
                    inner.pid().is_none() && !inner.is_exited(),
                    "existing stop task must be paused in Stopping before real reclaim"
                );
                // Keep the injector's synchronous counter I/O off the timed runtime.
                // SAFETY: the preloaded fixture owns this unsigned int in the
                // calling thread's TLS. block_on stays on that thread throughout.
                let remaining = unsafe {
                    libc::dlsym(
                        libc::RTLD_DEFAULT,
                        c"clowder_test_pthread_fail_remaining".as_ptr(),
                    )
                    .cast::<std::cell::Cell<libc::c_uint>>()
                    .as_ref()
                }
                .expect("dispatcher fault counter must be available");
                remaining.set(100_000);
                std::fs::write(&recovery_fail_thread, b"100000\n").unwrap();
                let timer_state = Arc::new(Mutex::new((Instant::now(), Duration::ZERO, 0u64)));
                let timer_tick = Arc::clone(&timer_state);
                let timer = tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        let now = Instant::now();
                        let mut state = timer_tick.lock().unwrap();
                        let gap = now.saturating_duration_since(state.0);
                        state.0 = now;
                        if gap > state.1 {
                            state.1 = gap;
                        }
                        state.2 += 1;
                    }
                });
                {
                    let (lock, ready) = &*recv_state;
                    lock.lock().unwrap().0 = true;
                    ready.notify_all();
                }
                wait_for_condition(Duration::from_secs(2), || remaining.get() <= 99_997).await;
                assert!(
                    remaining.get() <= 99_997,
                    "first blocking submission, dedicated stop thread and second blocking submission must all fail"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
                {
                    let state = timer_state.lock().unwrap();
                    assert!(
                        state.1 < Duration::from_millis(250),
                        "stop scheduling failure must not block the current-thread runtime; max gap={:?}",
                        state.1
                    );
                    assert!(state.2 >= 5, "timer must keep ticking while stop is pending");
                }
                assert!(
                    !shutdown_task.is_finished(),
                    "existing stop task must still be paused before real reclaim"
                );
                let before_drop = remaining.get();
                let drop_started = Instant::now();
                drop(client);
                assert!(
                    drop_started.elapsed() < Duration::from_millis(250),
                    "client drop under stop scheduling failure must stay bounded; elapsed={:?}",
                    drop_started.elapsed()
                );
                assert!(
                    stop_calls.load(Ordering::SeqCst) == 0,
                    "no stop task may execute synchronously on the runtime thread; calls={}, dispatcher_count={}, recovery_count={}",
                    stop_calls.load(Ordering::SeqCst),
                    remaining.get(),
                    fail_file_count(&recovery_fail_thread)
                );
                assert!(
                    remaining.replace(0) + 2 <= before_drop,
                    "drop must also fail both dedicated and blocking submissions"
                );
                let ticks_at_release = timer_state.lock().unwrap().2;
                release_tx.send(()).expect("recovery gate must be listening");
                wait_for_condition(Duration::from_secs(5), || {
                    stop_calls.load(Ordering::SeqCst) >= 2
                })
                .await;
                assert!(
                    stop_calls.load(Ordering::SeqCst) == 2,
                    "queued close and drop must each execute their idempotent stop once; calls={}",
                    stop_calls.load(Ordering::SeqCst)
                );
                assert!(
                    timer_state.lock().unwrap().2 > ticks_at_release,
                    "timer must advance while recovery waits for fault removal"
                );
                let stopped = tokio::time::timeout(Duration::from_secs(5), shutdown_task)
                    .await
                    .expect("existing stop task must finish after real reclaim")
                    .expect("existing stop task must not panic");
                assert!(stopped, "existing stop task must confirm reclamation");
                assert!(!pid_alive(pid));
                assert!(child_waitpid_reaped(pid));
                assert!(inner.is_exited());
                assert_eq!(remaining.get(), 0, "dispatcher faults must be disarmed");
                assert_eq!(stop_calls.load(Ordering::SeqCst), 2);
                timer.abort();
                let state = timer_state.lock().unwrap();
                assert!(
                    state.1 < Duration::from_millis(250),
                    "timer must stay responsive through fault recovery; max gap={:?}",
                    state.1
                );
            });
            let started = Instant::now();
            drop(runtime);
            assert!(
                started.elapsed() < Duration::from_millis(1500),
                "runtime shutdown after recovered stop must stay bounded; elapsed={:?}",
                started.elapsed()
            );
        })
        .unwrap();
    // Unlink on the supervising thread so even a slow filesystem cannot
    // interrupt heartbeat sampling or extend the five-second stop deadline.
    let release = release_rx.recv();
    if release.is_ok() {
        std::fs::remove_file(&recovery_fail).unwrap();
    }
    handle
        .join()
        .expect("stop scheduling failure scenario must not panic");
    release.expect("runtime must release the recovery gate");
    assert!(!recovery_fail.exists());
}

#[tokio::test]
async fn codex_adapter_recovery_submission_drop_resets_schedule_and_recovers() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-b1-submit");
        std::fs::write(&fail_file, b"100000\n").unwrap();
        run_injected_child_test(
            "codex_adapter_recovery_submission_drop_resets_schedule_and_recovers",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-b1f".to_owned()),
            ],
        );
        return;
    }
    let fail_file =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("fail file"));
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script, auth, Vec::new());
    let session_root = config.session_root.clone();
    let initial = fail_file_count(&fail_file);
    let fail_thread = fail_file.clone();
    let dead_thread = std::thread::Builder::new()
        .name("clw-b1f".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let handle = runtime.handle().clone();
            runtime.shutdown_background();
            let _enter = handle.enter();
            let transport: Arc<dyn CodexTransport> = SendRecordingTransport::new();
            let client = CodexClient::new(
                transport,
                Duration::from_secs(2),
                ApprovalFailClosedPolicy::Decline,
            );
            assert!(
                fail_file_count(&fail_thread) < initial,
                "dead-runtime submission attempt must hit the recovery thread fault"
            );
            // The dead runtime drops the spawned retry future synchronously
            // before its first poll; the pre-constructed lease guard must
            // reset the scheduling marker here.
            std::mem::forget(client);
        })
        .unwrap();
    dead_thread
        .join()
        .expect("dead-runtime thread must not panic");
    let after_dead = fail_file_count(&fail_file);
    assert!(after_dead < initial);
    let (adapter_tx, adapter_rx) = std::sync::mpsc::channel();
    let config_thread = config.clone();
    let fail_file_thread = fail_file.clone();
    let active_thread = std::thread::Builder::new()
        .name("clw-b1f2".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let adapter = runtime
                .block_on(async move {
                    let (transport, _handle, _state) =
                        fake_pair(&config_thread, FakeTurnMode::Text);
                    tokio::time::timeout(
                        Duration::from_secs(3),
                        CodexAdapter::with_transport(config_thread, transport),
                    )
                    .await
                })
                .expect("bounded recovery wait must finish");
            let _ = (adapter_tx.send(adapter), fail_file_thread);
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(2), || {
        fail_file_count(&fail_file) < after_dead
    })
    .await;
    assert!(
        fail_file_count(&fail_file) < after_dead,
        "active launch recovery attempt must hit the still-armed fault"
    );
    std::fs::remove_file(&fail_file).unwrap();
    let adapter = adapter_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("active launch handler must finish")
        .expect("submission-dropped schedule lease must allow a fresh retry after fault clear");
    active_thread
        .join()
        .expect("active launch thread must not panic");
    assert!(
        session_root.exists(),
        "recovered launch must accept and prepare its session directory"
    );
    adapter.shutdown().await;
    wait_for_condition(Duration::from_secs(3), || !session_root.exists()).await;
    assert!(!session_root.exists());
    assert!(!fail_file.exists());
}

fn count_threads_named(expected: &str) -> usize {
    let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .map(|name| name.trim() == expected)
                .unwrap_or(false)
        })
        .count()
}

struct TrackingSendTransport {
    sent: Arc<Mutex<Vec<Value>>>,
    closed: Arc<(Mutex<bool>, Condvar)>,
}

impl TrackingSendTransport {
    fn new(sent: Arc<Mutex<Vec<Value>>>) -> Arc<Self> {
        Arc::new(Self {
            sent,
            closed: Arc::new((Mutex::new(false), Condvar::new())),
        })
    }

    fn close(&self) {
        let (lock, ready) = &*self.closed;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        ready.notify_all();
    }
}

impl CodexTransport for TrackingSendTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        let (lock, _) = &*self.closed;
        if *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) {
            return Err(CodexClientError::Closed);
        }
        self.sent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(frame);
        Ok(())
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        let (lock, ready) = &*self.closed;
        let mut closed = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while !*closed {
            closed = ready
                .wait(closed)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        Ok(None)
    }

    fn is_exited(&self) -> bool {
        let (lock, _) = &*self.closed;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn shutdown<'a>(&'a self) -> clowder_daemon::adapter::AdapterFuture<'a, ()> {
        self.close();
        Box::pin(async {})
    }

    fn stop_blocking(&self) {
        self.close();
    }
}

struct PausedInitFailTransport {
    entered: Arc<AtomicBool>,
    release: Arc<(Mutex<bool>, Condvar)>,
    closed: AtomicBool,
}

impl PausedInitFailTransport {
    fn new(entered: Arc<AtomicBool>, release: Arc<(Mutex<bool>, Condvar)>) -> Arc<Self> {
        Arc::new(Self {
            entered,
            release,
            closed: AtomicBool::new(false),
        })
    }
}

impl CodexTransport for PausedInitFailTransport {
    fn send(&self, _frame: Value) -> Result<(), CodexClientError> {
        self.entered.store(true, Ordering::SeqCst);
        let (lock, ready) = &*self.release;
        let mut released = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while !*released {
            released = ready
                .wait(released)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        Err(CodexClientError::Closed)
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        while !self.closed.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(None)
    }

    fn is_exited(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn shutdown<'a>(&'a self) -> clowder_daemon::adapter::AdapterFuture<'a, ()> {
        self.closed.store(true, Ordering::SeqCst);
        Box::pin(async {})
    }

    fn stop_blocking(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[test]
fn codex_transport_public_spawn_requires_orphan_recovery_without_runtime() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let pthread_fail = evidence.path().join("fail-n1a-pthread");
        let fcntl_fail = evidence.path().join("fail-n1a-fcntl");
        let fcntl_trigger = evidence.path().join("trigger-n1a-fcntl");
        let waitpid_fail = evidence.path().join("fail-n1a-waitpid");
        let target = evidence.path().join("target-n1a-pid");
        std::fs::write(&pthread_fail, b"100000\n").unwrap();
        std::fs::write(&fcntl_fail, b"1\n").unwrap();
        std::fs::write(&waitpid_fail, b"100000\n").unwrap();
        run_injected_child_test(
            "codex_transport_public_spawn_requires_orphan_recovery_without_runtime",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    pthread_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-n1a".to_owned()),
                (
                    "CLOWDER_TEST_FCNTL_FAIL_FILE",
                    fcntl_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_FCNTL_FAIL_PREFIX", "clw-n1a".to_owned()),
                (
                    "CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE",
                    fcntl_trigger.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_FAIL_FILE",
                    waitpid_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_TARGET_FILE",
                    target.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_WAITPID_WAIT_PREFIX", "clw-n1a".to_owned()),
            ],
        );
        return;
    }
    let pthread_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("pthread fail"));
    let fcntl_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_FCNTL_FAIL_FILE").expect("fcntl fail"));
    let fcntl_trigger = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE").expect("fcntl trigger"),
    );
    let waitpid_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_WAITPID_FAIL_FILE").expect("waitpid fail"));
    let target =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_WAITPID_TARGET_FILE").expect("target"));
    let work = TempDir::new().unwrap();
    let pid_path = work.path().join("n1a-phase1.pid");
    let script1 = write_r3_spawn_script(work.path(), &pid_path, Some(&target), None);
    let home = work.path().join("codex-home");

    // Phase 1: no Tokio runtime, orphan recovery thread creation fails.
    // Public `StdioTransport::spawn` must fail before spawning any OS child.
    let initial_pthread = fail_file_count(&pthread_fail);
    let script1_thread = script1.clone();
    let home_thread = home.clone();
    let (tx1, rx1) = std::sync::mpsc::channel();
    let t1 = std::thread::Builder::new()
        .name("clw-n1a".to_owned())
        .spawn(move || {
            let mut cmd = Command::new(&script1_thread);
            cmd.env("CODEX_HOME", home_thread);
            let res = StdioTransport::spawn(cmd, StdioShutdownPolicy::default());
            let _ = tx1.send(res.map(|_| ()));
        })
        .unwrap();
    // Unblock fcntl trigger if the buggy old code bypassed the prerequisite
    // and spawned the child anyway.
    std::fs::write(&fcntl_trigger, b"go").unwrap();
    let res1 = rx1
        .recv_timeout(Duration::from_secs(3))
        .expect("public StdioTransport::spawn must return promptly");
    t1.join().expect("phase 1 thread must not panic");
    let err1 =
        res1.expect_err("public StdioTransport::spawn must fail when orphan recovery cannot start");
    assert!(
        matches!(err1, AdapterError::StartFailed(_)),
        "unexpected error: {err1:?}"
    );
    assert!(
        fail_file_count(&pthread_fail) < initial_pthread,
        "orphan recovery thread creation must be attempted before spawning child"
    );
    assert!(
        !pid_path.exists() && fcntl_fail.exists(),
        "public StdioTransport::spawn must NOT spawn a child when orphan recovery thread cannot start"
    );

    // Phase 2: clear orphan thread failure (still NO Tokio runtime), inject
    // mid-spawn fcntl + waitpid failure, then clear waitpid failure and verify
    // convergence without any runtime or future spawn.
    std::fs::remove_file(&pthread_fail).unwrap();
    let _ = std::fs::remove_file(&fcntl_trigger);
    let _ = std::fs::remove_file(&target);
    let pid_path2 = work.path().join("n1a-phase2.pid");
    let script2 = write_r3_spawn_script(work.path(), &pid_path2, Some(&target), None);
    let (tx2, rx2) = std::sync::mpsc::channel();
    let t2 = std::thread::Builder::new()
        .name("clw-n1a".to_owned())
        .spawn(move || {
            let mut cmd = Command::new(&script2);
            cmd.env("CODEX_HOME", home);
            let res = StdioTransport::spawn(cmd, StdioShutdownPolicy::default());
            let _ = tx2.send(res.map(|_| ()));
        })
        .unwrap();
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while !target.exists() && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(target.exists(), "phase 2 child must publish its pid");
    std::fs::write(&fcntl_trigger, b"go").unwrap();
    let res2 = rx2
        .recv_timeout(Duration::from_secs(3))
        .expect("phase 2 spawn must return");
    t2.join().expect("phase 2 thread must not panic");
    assert!(res2.is_err());
    let pid: u32 = std::fs::read_to_string(&pid_path2)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _kill_guard = KillPidOnDrop { pid };
    assert!(
        pid_alive(pid),
        "child must stay unreaped while waitpid fails"
    );
    std::fs::remove_file(&waitpid_fail).unwrap();
    let converge_deadline = Instant::now() + Duration::from_secs(4);
    while (pid_alive(pid) || !child_waitpid_reaped(pid)) && Instant::now() < converge_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !pid_alive(pid),
        "no-runtime orphan must be reaped without next spawn"
    );
    assert!(child_waitpid_reaped(pid));
}

fn thread_usage() -> (Duration, libc::c_long, libc::c_long) {
    let mut usage = std::mem::MaybeUninit::uninit();
    // SAFETY: getrusage initializes the entire output on success.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) },
        0
    );
    let usage = unsafe { usage.assume_init() };
    let duration = |time: libc::timeval| {
        Duration::from_secs(time.tv_sec as u64) + Duration::from_micros(time.tv_usec as u64)
    };
    (
        duration(usage.ru_utime) + duration(usage.ru_stime),
        usage.ru_nvcsw,
        usage.ru_nivcsw,
    )
}

#[test]
fn codex_transport_standalone_no_runtime_last_drop_recovers_on_stop_and_recovery_thread_failure() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        // The orphan hook can race Drop for the queued stop slot. Deny its
        // retry spawns too, so only direct handoff to an existing worker can reap.
        run_injected_child_test(
            "codex_transport_standalone_no_runtime_last_drop_recovers_on_stop_and_recovery_thread_failure",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_ALWAYS_FAIL_PREFIX",
                    "clowder-stdio-o".into(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_HOLD_DIR",
                    evidence.path().display().to_string(),
                ),
                ("CLOWDER_TEST_WAITPID_HOLD_PREFIX", "clowder-stdio-o".into()),
                (
                    "CLOWDER_TEST_WAITPID_HOLD_TARGET_FILE",
                    evidence.path().join("pid").display().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").unwrap());
    let work = TempDir::new().unwrap();
    let script = write_hanging_stdio_script(work.path());
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", work.path().join("codex-home"));
    let transport = StdioTransport::spawn(
        cmd,
        StdioShutdownPolicy {
            eof_grace: Duration::from_millis(40),
            term_grace: Duration::from_millis(100),
            poll_interval: Duration::from_millis(10),
        },
    )
    .expect("standalone StdioTransport::spawn must succeed");
    let pid = transport.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    std::fs::write(evidence.join("pid"), pid.to_string()).unwrap();

    // Drop the standalone transport on a thread with NO Tokio runtime while
    // both `clowder-codex-stop` and `clw-recovery` thread creation fail.
    let drop_thread = std::thread::Builder::new()
        .name("clw-n1b".to_owned())
        .spawn(move || {
            // Arm only this creator. Keep the injector's file I/O out of the
            // measured path, even on a slow filesystem.
            let remaining = unsafe {
                libc::dlsym(
                    libc::RTLD_DEFAULT,
                    c"clowder_test_pthread_fail_remaining".as_ptr(),
                )
                .cast::<libc::c_uint>()
            };
            assert!(!remaining.is_null());
            // SAFETY: the preloaded test library defines this unsigned int
            // in the calling thread's TLS and stays loaded for its lifetime.
            unsafe { remaining.write(100_000) };
            let (cpu_start, waits, preemptions) = thread_usage();
            let started = Instant::now();
            drop(transport);
            let elapsed = started.elapsed();
            let (cpu_end, waits_end, preemptions_end) = thread_usage();
            assert_eq!(
                unsafe { remaining.read() },
                99_998,
                "both stop and recovery thread creation must fail exactly once"
            );
            let cpu = cpu_end - cpu_start;
            let only_preempted = waits == waits_end && preemptions_end > preemptions;
            let budget = Duration::from_millis(250);
            // A runnable thread can be preempted for the entire budget. Keep
            // the wall bound for any voluntary wait and the CPU bound for spins.
            assert!(
                cpu < budget && (elapsed < budget || only_preempted),
                "standalone transport drop must stay bounded; elapsed={elapsed:?}, cpu={cpu:?}, \
                 waits={waits}..{waits_end}, preemptions={preemptions}..{preemptions_end}"
            );
        })
        .unwrap();
    drop_thread.join().expect("drop thread must not panic");

    // Even with NO runtime and NO new spawn, the pre-established orphan
    // recovery driver must reclaim the child.
    let deadline = Instant::now() + Duration::from_secs(4);
    let entered = evidence.join("waitpid-hold-entered");
    while !entered.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        entered.exists(),
        "orphan worker must claim the dropped child"
    );
    assert!(pid_alive(pid), "Drop must return before the worker reaps");
    std::fs::write(evidence.join("waitpid-hold-release"), b"go").unwrap();
    while (pid_alive(pid) || !child_waitpid_reaped(pid)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !pid_alive(pid),
        "standalone no-runtime last drop must converge without runtime or next spawn"
    );
    assert!(child_waitpid_reaped(pid));
}

#[test]
fn codex_transport_last_drop_unconfirmed_wait_failure_retains_and_reaps_without_new_spawn() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let waitpid_fail = evidence.path().join("fail-n1c-waitpid");
        let target = evidence.path().join("target-n1c-pid");
        run_injected_child_test(
            "codex_transport_last_drop_unconfirmed_wait_failure_retains_and_reaps_without_new_spawn",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_WAITPID_FAIL_FILE",
                    waitpid_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_TARGET_FILE",
                    target.to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let waitpid_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_WAITPID_FAIL_FILE").expect("waitpid fail"));
    let target =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_WAITPID_TARGET_FILE").expect("target"));
    let work = TempDir::new().unwrap();
    let script = write_hanging_stdio_script(work.path());

    // Part A: standalone `StdioTransport` (no runtime) whose last drop stop
    // executes but hits persistent `wait` failure.
    let mut cmd1 = Command::new(&script);
    cmd1.env("CODEX_HOME", work.path().join("codex-home-1"));
    let transport1 = StdioTransport::spawn(cmd1, StdioShutdownPolicy::default()).unwrap();
    let pid1 = transport1.pid().expect("pid1");
    let _kill1 = KillPidOnDrop { pid: pid1 };
    std::fs::write(&target, format!("{pid1}\n")).unwrap();
    std::fs::write(&waitpid_fail, b"100000\n").unwrap();
    drop(transport1);
    let wait_hit = Instant::now() + Duration::from_secs(3);
    while fail_file_count(&waitpid_fail) == 100_000 && Instant::now() < wait_hit {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        fail_file_count(&waitpid_fail) < 100_000,
        "stop slot must have executed and hit waitpid failure"
    );
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        pid_alive(pid1),
        "child must remain unconfirmed while waitpid fails"
    );
    std::fs::remove_file(&waitpid_fail).unwrap();
    let deadline1 = Instant::now() + Duration::from_secs(4);
    while (pid_alive(pid1) || !child_waitpid_reaped(pid1)) && Instant::now() < deadline1 {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !pid_alive(pid1) && child_waitpid_reaped(pid1),
        "unconfirmed standalone transport drop must retain ownership and confirm ECHILD after fault clears"
    );

    // Part B: standalone `CodexClient` owning `Arc<StdioTransport>` where last
    // drop hits persistent `wait` failure; verify both ECHILD and Weak release.
    let mut cmd2 = Command::new(&script);
    cmd2.env("CODEX_HOME", work.path().join("codex-home-2"));
    let transport2 = Arc::new(StdioTransport::spawn(cmd2, StdioShutdownPolicy::default()).unwrap());
    let pid2 = transport2.pid().expect("pid2");
    let _kill2 = KillPidOnDrop { pid: pid2 };
    let weak_transport2 = Arc::downgrade(&transport2);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client2 = runtime.block_on(async {
        CodexClient::new(
            transport2.clone(),
            Duration::from_secs(2),
            ApprovalFailClosedPolicy::Decline,
        )
    });
    drop(transport2);
    drop(runtime);
    std::fs::write(&target, format!("{pid2}\n")).unwrap();
    std::fs::write(&waitpid_fail, b"100000\n").unwrap();
    drop(client2);
    let wait_hit2 = Instant::now() + Duration::from_secs(3);
    while fail_file_count(&waitpid_fail) == 100_000 && Instant::now() < wait_hit2 {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(fail_file_count(&waitpid_fail) < 100_000);
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        weak_transport2.upgrade().is_some(),
        "unconfirmed client drop must retain transport ownership while wait fails"
    );
    std::fs::remove_file(&waitpid_fail).unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(4);
    while (pid_alive(pid2) || !child_waitpid_reaped(pid2) || weak_transport2.upgrade().is_some())
        && Instant::now() < deadline2
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!pid_alive(pid2));
    assert!(child_waitpid_reaped(pid2));
    assert!(
        weak_transport2.upgrade().is_none(),
        "last transport reference must be released once wait confirms ECHILD"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn codex_adapter_hung_orphan_recovery_does_not_block_spawn_registration_or_heartbeat() {
    check_hung_orphan(
        "codex_adapter_hung_orphan_recovery_does_not_block_spawn_registration_or_heartbeat",
        false,
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn codex_hung_orphan_allows_other_reaps_and_stop_slots_before_release() {
    check_hung_orphan(
        "codex_hung_orphan_allows_other_reaps_and_stop_slots_before_release",
        true,
    )
    .await;
}

async fn check_hung_orphan(name: &str, independent: bool) {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fcntl_fail = evidence.path().join("fail-n2a-fcntl");
        let fcntl_trigger = evidence.path().join("trigger-n2a-fcntl");
        let waitpid_fail = evidence.path().join("fail-n2a-waitpid");
        let target = evidence.path().join("target-n2a-pid");
        std::fs::write(&fcntl_fail, b"2\n").unwrap();
        std::fs::write(&waitpid_fail, b"100000\n").unwrap();
        run_injected_child_test(
            name,
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    evidence.path().join("custom").display().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-custom".into()),
                (
                    "CLOWDER_TEST_FCNTL_FAIL_FILE",
                    fcntl_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_FCNTL_FAIL_PREFIX", "clw-n2a".to_owned()),
                (
                    "CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE",
                    fcntl_trigger.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_FAIL_FILE",
                    waitpid_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_TARGET_FILE",
                    target.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_WAITPID_WAIT_PREFIX", "clw-n2a".to_owned()),
                (
                    "CLOWDER_TEST_WAITPID_HOLD_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_HOLD_TARGET_FILE",
                    target.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_HOLD_PREFIX",
                    "clowder-stdio-o".to_owned(),
                ),
            ],
        );
        return;
    }
    let evidence = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").expect("evidence"));
    let fcntl_trigger = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE").expect("fcntl trigger"),
    );
    let waitpid_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_WAITPID_FAIL_FILE").expect("waitpid fail"));
    let target =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_WAITPID_TARGET_FILE").expect("target"));
    let hold_entered = evidence.join("waitpid-hold-entered");
    let hold_release = evidence.join("waitpid-hold-release");
    let work = TempDir::new().unwrap();

    // 1. Register orphan A and hang its reclamation inside `clowder-stdio-orphan`.
    let pid_a_path = work.path().join("n2a-orphan-a.pid");
    let script_a = write_r3_spawn_script(work.path(), &pid_a_path, Some(&target), None);
    let home_a = work.path().join("home-a");
    let t_a = std::thread::Builder::new()
        .name("clw-n2a".to_owned())
        .spawn(move || {
            let mut cmd = Command::new(&script_a);
            cmd.env("CODEX_HOME", home_a);
            let _ = BoundedStdioProcess::spawn(cmd, StdioShutdownPolicy::default());
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(3), || target.exists()).await;
    std::fs::write(&fcntl_trigger, b"go").unwrap();
    t_a.join().expect("orphan A thread");
    let pid_a: u32 = std::fs::read_to_string(&pid_a_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _kill_a = KillPidOnDrop { pid: pid_a };
    wait_for_condition(Duration::from_secs(3), || hold_entered.exists()).await;
    assert!(
        hold_entered.exists(),
        "orphan recovery thread must be hung inside waitpid for orphan A"
    );

    // 2. While orphan A's waitpid is hung, verify:
    //    (a) current-thread Tokio heartbeat keeps advancing,
    //    (b) another spawn on the current-thread runtime succeeds promptly,
    //    (c) another orphan registration succeeds without waiting for orphan A.
    let healthy_script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let pid_b_path = work.path().join("n2a-orphan-b.pid");
    let script_b = write_r3_spawn_script(work.path(), &pid_b_path, None, None);
    let timer_state = Arc::new(Mutex::new((Instant::now(), Duration::ZERO, 0u64)));
    let timer_tick = Arc::clone(&timer_state);
    let timer = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let now = Instant::now();
            let mut state = timer_tick.lock().unwrap();
            let gap = now.saturating_duration_since(state.0);
            state.0 = now;
            if gap > state.1 {
                state.1 = gap;
            }
            state.2 += 1;
        }
    });

    let spawn_started = Instant::now();
    let mut healthy_cmd = Command::new(&healthy_script);
    healthy_cmd.env("CODEX_HOME", work.path().join("home-healthy"));
    let healthy = StdioTransport::spawn(healthy_cmd, StdioShutdownPolicy::default())
        .expect("healthy spawn must not block on hung orphan recovery");
    assert!(
        spawn_started.elapsed() < Duration::from_millis(500),
        "healthy spawn must stay non-blocking while orphan recovery is hung; elapsed={:?}",
        spawn_started.elapsed()
    );
    let healthy_pid = healthy.pid().expect("healthy pid");
    let _kill_healthy = KillPidOnDrop { pid: healthy_pid };

    // Register orphan B while orphan A is still hung in waitpid.
    let _ = std::fs::remove_file(&fcntl_trigger);
    let home_b = work.path().join("home-b");
    let t_b = std::thread::Builder::new()
        .name("clw-n2a".to_owned())
        .spawn(move || {
            let mut cmd = Command::new(&script_b);
            cmd.env("CODEX_HOME", home_b);
            let res = BoundedStdioProcess::spawn(cmd, StdioShutdownPolicy::default());
            res.is_err()
        })
        .unwrap();
    wait_for_condition(Duration::from_secs(3), || {
        pid_file_value(&pid_b_path).is_some()
    })
    .await;
    if independent {
        std::fs::copy(&pid_b_path, &target).unwrap();
    }
    let reg_started = Instant::now();
    std::fs::write(&fcntl_trigger, b"go").unwrap();
    // Joining B must not block the single runtime thread driving the heartbeat.
    let b_failed = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || t_b.join().expect("orphan B thread")),
    )
    .await
    .expect("orphan B registration must not block behind hung orphan A")
    .expect("join orphan B");
    assert!(b_failed);
    assert!(
        reg_started.elapsed() < Duration::from_secs(1),
        "orphan registration must stay bounded; elapsed={:?}",
        reg_started.elapsed()
    );
    let pid_b: u32 = std::fs::read_to_string(&pid_b_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _kill_b = KillPidOnDrop { pid: pid_b };

    tokio::time::sleep(Duration::from_millis(120)).await;
    {
        let state = timer_state.lock().unwrap();
        assert!(state.2 >= 4, "current-thread heartbeat must keep ticking");
        assert!(
            state.1 < Duration::from_millis(250),
            "hung orphan recovery must not stall current-thread heartbeat; max gap={:?}",
            state.1
        );
    }

    // 3. Release orphan A's waitpid hold and waitpid fault; verify convergence.
    if independent {
        assert!(pid_alive(pid_b), "B must be registered unreaped");
    }
    std::fs::remove_file(&waitpid_fail).unwrap();
    if independent {
        let (guard, weak) = drop_custom_without_runtime(&evidence.join("custom"));
        let progressed = condition_within(Duration::from_secs(2), || {
            !pid_alive(pid_b) && weak.upgrade().is_none()
        })
        .await;
        assert!(
            progressed,
            "blocked behind A: B alive={}, stop pending={}",
            pid_alive(pid_b),
            weak.upgrade().is_some()
        );
        assert!(child_waitpid_reaped(pid_b) && child_waitpid_reaped(guard.pid));
        assert!(!evidence.join("waitpid-hold-done").exists());
    }
    std::fs::write(&hold_release, b"go").unwrap();
    healthy.shutdown().await;
    drop(healthy);
    wait_for_condition(Duration::from_secs(4), || {
        !pid_alive(pid_a)
            && child_waitpid_reaped(pid_a)
            && !pid_alive(pid_b)
            && child_waitpid_reaped(pid_b)
            && child_waitpid_reaped(healthy_pid)
    })
    .await;
    timer.abort();
    assert!(child_waitpid_reaped(pid_a));
    assert!(child_waitpid_reaped(pid_b));
}

#[test]
fn codex_adapter_orphan_real_echild_identity_lost_does_not_signal_old_pid() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let kill_log = evidence.path().join("kill-n2b.log");
        let kill_target = evidence.path().join("kill-n2b.target");
        let fcntl_fail = evidence.path().join("fail-n2b-fcntl");
        let fcntl_trigger = evidence.path().join("trigger-n2b-fcntl");
        let waitpid_fail = evidence.path().join("fail-n2b-waitpid");
        let waitpid_target = evidence.path().join("target-n2b-waitpid");
        run_injected_child_test(
            "codex_adapter_orphan_real_echild_identity_lost_does_not_signal_old_pid",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_KILL_LOG_FILE",
                    kill_log.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_KILL_TARGET_PID_FILE",
                    kill_target.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_FCNTL_FAIL_FILE",
                    fcntl_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_FCNTL_FAIL_PREFIX", "clw-n2b".to_owned()),
                (
                    "CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE",
                    fcntl_trigger.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_FAIL_FILE",
                    waitpid_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_WAITPID_TARGET_FILE",
                    waitpid_target.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_WAITPID_WAIT_PREFIX", "clw-n2b".to_owned()),
            ],
        );
        return;
    }
    let kill_log = PathBuf::from(std::env::var_os("CLOWDER_TEST_KILL_LOG_FILE").expect("kill log"));
    let kill_target =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_KILL_TARGET_PID_FILE").expect("kill target"));
    let fcntl_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_FCNTL_FAIL_FILE").expect("fcntl fail"));
    let fcntl_trigger = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE").expect("fcntl trigger"),
    );
    let waitpid_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_WAITPID_FAIL_FILE").expect("waitpid fail"));
    let waitpid_target = PathBuf::from(
        std::env::var_os("CLOWDER_TEST_WAITPID_TARGET_FILE").expect("waitpid target"),
    );
    let work = TempDir::new().unwrap();
    let script = write_hanging_stdio_script(work.path());

    // Part A: real child externally reaped -> kernel returns real ECHILD.
    // `force_kill_blocking()` and `Drop` must detect identity loss and send
    // ZERO signals to the old numeric PID/PGID.
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", work.path().join("home-a"));
    let process = BoundedStdioProcess::spawn(cmd, StdioShutdownPolicy::default()).unwrap();
    let pid = process.pid().expect("spawned pid");
    unsafe {
        let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
        let mut status: libc::c_int = 0;
        let rc = libc::waitpid(pid as libc::pid_t, &mut status, 0);
        assert_eq!(rc, pid as libc::pid_t, "external reap must succeed");
    }
    assert!(child_waitpid_reaped(pid));
    std::fs::write(&kill_target, format!("{pid}\n")).unwrap();
    process.force_kill_blocking();
    assert!(
        process.pid().is_none() && process.has_exited(),
        "identity-lost process must transition to terminal state"
    );
    drop(process);
    std::thread::sleep(Duration::from_millis(200));
    let logged_a = std::fs::read_to_string(&kill_log).unwrap_or_default();
    assert!(
        logged_a.is_empty(),
        "real ECHILD / identity-lost process must never receive signals to old PID/PGID; logged={logged_a:?}"
    );

    // Part B: orphaned process in `clowder-stdio-orphan` whose child is
    // externally reaped before the orphan loop succeeds. Once waitpid fault
    // clears, `clowder-stdio-orphan` observes real ECHILD + missing /proc
    // identity, stops retrying, and sends ZERO signals to the old PID/PGID.
    let _ = std::fs::remove_file(&kill_target);
    let _ = std::fs::remove_file(&kill_log);
    let pid_b_path = work.path().join("n2b-orphan.pid");
    let script_b = write_r3_spawn_script(work.path(), &pid_b_path, Some(&waitpid_target), None);
    std::fs::write(&fcntl_fail, b"1\n").unwrap();
    std::fs::write(&waitpid_fail, b"100000\n").unwrap();
    let home_b = work.path().join("home-b");
    let t_b = std::thread::Builder::new()
        .name("clw-n2b".to_owned())
        .spawn(move || {
            let mut cmd = Command::new(&script_b);
            cmd.env("CODEX_HOME", home_b);
            let _ = BoundedStdioProcess::spawn(cmd, StdioShutdownPolicy::default());
        })
        .unwrap();
    let pid_wait_deadline = Instant::now() + Duration::from_secs(3);
    while !waitpid_target.exists() && Instant::now() < pid_wait_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(waitpid_target.exists(), "orphan B must publish its pid");
    std::fs::write(&fcntl_trigger, b"go").unwrap();
    t_b.join().expect("orphan B thread");
    let pid_b: u32 = std::fs::read_to_string(&pid_b_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Clear waitpid fault, externally reap pid_b first, then arm kill logger
    // and let `clowder-stdio-orphan` run several 50ms ticks.
    std::fs::remove_file(&waitpid_fail).unwrap();
    unsafe {
        let _ = libc::kill(pid_b as libc::pid_t, libc::SIGKILL);
        let mut status: libc::c_int = 0;
        let _ = libc::waitpid(pid_b as libc::pid_t, &mut status, 0);
    }
    std::fs::write(&kill_target, format!("{pid_b}\n")).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    let logged_b = std::fs::read_to_string(&kill_log).unwrap_or_default();
    assert!(
        logged_b.is_empty(),
        "orphan loop must stop retrying and never signal an externally reaped/invalid PID; logged={logged_b:?}"
    );
}

#[tokio::test]
async fn codex_adapter_blocking_fallback_process_stop_scheduling_failure_is_bounded_and_recovers() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let caller_fail = evidence.path().join("fail-n3-caller");
        let worker_fail = evidence.path().join("fail-n3-worker");
        let recovery_fail = evidence.path().join("fail-n3-recovery");
        run_injected_child_test(
            "codex_adapter_blocking_fallback_process_stop_scheduling_failure_is_bounded_and_recovers",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    caller_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-n3c".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_2",
                    worker_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX_2", "clw-n3b".to_owned()),
                // Cover both the Tokio worker and its independent reap worker.
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_4",
                    worker_fail.display().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX_4", "clw-reap".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_3",
                    recovery_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX_3",
                    "clw-recovery".to_owned(),
                ),
            ],
        );
        return;
    }
    let caller_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("caller fail"));
    let worker_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE_2").expect("worker fail"));
    let recovery_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE_3").expect("recovery fail"));
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> = Arc::new(
        StdioTransport::spawn(
            cmd,
            StdioShutdownPolicy {
                eof_grace: Duration::from_millis(40),
                term_grace: Duration::from_millis(100),
                poll_interval: Duration::from_millis(10),
            },
        )
        .unwrap(),
    );
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let adapter = CodexAdapter::with_transport(config, inner).await.unwrap();
    let weak_client = Arc::downgrade(&adapter.client());

    let caller_fail_t = caller_fail.clone();
    let worker_fail_t = worker_fail.clone();
    let recovery_fail_t = recovery_fail.clone();
    let (res_tx, res_rx) = std::sync::mpsc::channel();
    let runner = std::thread::Builder::new()
        .name("clw-n3c".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .thread_name("clw-n3b")
                .build()
                .unwrap();
            // Pre-create the single blocking worker before arming faults so
            // `start_cleanup_driver` falls back onto it when dedicated cleanup
            // thread creation fails.
            runtime.block_on(async {
                tokio::task::spawn_blocking(|| ()).await.unwrap();
            });
            std::fs::write(&caller_fail_t, b"100000\n").unwrap();
            std::fs::write(&worker_fail_t, b"100000\n").unwrap();
            std::fs::write(&recovery_fail_t, b"100000\n").unwrap();
            let shutdown_started = Instant::now();
            runtime.block_on(async move {
                adapter.shutdown().await;
            });
            let shutdown_elapsed = shutdown_started.elapsed();
            let drop_started = Instant::now();
            drop(runtime);
            let drop_elapsed = drop_started.elapsed();
            let _ = res_tx.send((shutdown_elapsed, drop_elapsed));
        })
        .unwrap();

    let (shutdown_elapsed, drop_elapsed) = res_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("shutdown and runtime exit must remain bounded when all stop executors fail");
    runner.join().expect("runner thread must not panic");
    assert!(
        shutdown_elapsed < Duration::from_millis(2000),
        "shutdown under blocking-fallback stop scheduling failure must be bounded; elapsed={shutdown_elapsed:?}"
    );
    assert!(
        drop_elapsed < Duration::from_millis(1500),
        "runtime exit must be bounded; elapsed={drop_elapsed:?}"
    );
    assert!(
        fail_file_count(&caller_fail) < 100_000,
        "dedicated cleanup thread creation must have failed"
    );
    assert!(
        fail_file_count(&worker_fail) <= 99_998,
        "blocking fallback must have run and hit background shutdown + stop scheduling failures; remaining={}",
        fail_file_count(&worker_fail)
    );
    assert!(
        session_root.exists(),
        "directory must stay retained while process stop is still unconfirmed"
    );

    // Clear all faults: independent recovery must finish stop, reap,
    // directory deletion, and release the last client reference.
    std::fs::remove_file(&caller_fail).unwrap();
    std::fs::remove_file(&worker_fail).unwrap();
    std::fs::remove_file(&recovery_fail).unwrap();
    wait_for_condition(Duration::from_secs(4), || {
        !pid_alive(pid)
            && child_waitpid_reaped(pid)
            && !session_root.exists()
            && weak_client.upgrade().is_none()
    })
    .await;
    assert!(!pid_alive(pid));
    assert!(child_waitpid_reaped(pid));
    assert!(!session_root.exists());
    assert!(weak_client.upgrade().is_none());
}

#[tokio::test]
async fn codex_adapter_blocking_fallback_force_stopping_wait_is_bounded_and_recovers() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let caller_fail = evidence.path().join("fail-n3f-caller");
        let recovery_fail = evidence.path().join("fail-n3f-recovery");
        run_injected_child_test(
            "codex_adapter_blocking_fallback_force_stopping_wait_is_bounded_and_recovers",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    caller_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-n3f".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_2",
                    recovery_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX_2",
                    "clw-recovery".to_owned(),
                ),
            ],
        );
        return;
    }
    let caller_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("caller fail"));
    let recovery_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE_2").expect("recovery fail"));
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let session_root = config.session_root.clone();
    let mut cmd = Command::new(&script);
    cmd.env("CODEX_HOME", session_root.join("codex-home"));
    let inner: Arc<StdioTransport> =
        Arc::new(StdioTransport::spawn(cmd, StdioShutdownPolicy::default()).unwrap());
    let pid = inner.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid };
    let adapter =
        CodexAdapter::with_transport(config, Arc::clone(&inner) as Arc<dyn CodexTransport>)
            .await
            .unwrap();
    let weak_client = Arc::downgrade(&adapter.client());

    // Put the transport into `StopPhase::Stopping` with an unexecuted StopSlot
    // (shutdown thread + stop thread + blocking worker all fail on `clw-n3f`).
    let caller_fail_t = caller_fail.clone();
    let recovery_fail_t = recovery_fail.clone();
    let (res_tx, res_rx) = std::sync::mpsc::channel();
    let runner = std::thread::Builder::new()
        .name("clw-n3f".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            // Warm up the blocking worker so `drop(adapter)`'s Force cleanup
            // fallback runs on it while `inner` is already `Stopping`.
            runtime.block_on(async {
                tokio::task::spawn_blocking(|| ()).await.unwrap();
            });
            std::fs::write(&caller_fail_t, b"100000\n").unwrap();
            std::fs::write(&recovery_fail_t, b"100000\n").unwrap();
            // Trigger `Stopping` with unexecuted `StopSlot` by polling
            // `inner.shutdown_confirmed()` once on a separate no-worker runtime
            // or cancelling after spawn_background_shutdown fails.
            let inner_clone = Arc::clone(&inner);
            let sub_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            sub_rt.block_on(async move {
                let _ = tokio::time::timeout(
                    Duration::from_millis(20),
                    inner_clone.shutdown_confirmed(),
                )
                .await;
            });
            drop(sub_rt);
            // Now `inner` is in `StopPhase::Stopping` with an unexecuted
            // `StopSlot`. Dropping `adapter` inside `runtime` triggers Force
            // cleanup whose dedicated thread fails and falls back to the
            // blocking worker (`stop_and_finalize_blocking_until`).
            runtime.block_on(async move {
                drop(adapter);
                tokio::time::sleep(Duration::from_millis(50)).await;
            });
            let drop_started = Instant::now();
            drop(runtime);
            let _ = res_tx.send(drop_started.elapsed());
        })
        .unwrap();

    let drop_elapsed = res_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("force blocking fallback on Stopping transport must exit runtime within budget");
    runner.join().expect("runner thread must not panic");
    assert!(
        drop_elapsed < Duration::from_millis(1500),
        "runtime exit on Force-Stopping blocking fallback must be bounded; elapsed={drop_elapsed:?}"
    );
    assert!(session_root.exists());

    std::fs::remove_file(&caller_fail).unwrap();
    std::fs::remove_file(&recovery_fail).unwrap();
    wait_for_condition(Duration::from_secs(4), || {
        !pid_alive(pid)
            && child_waitpid_reaped(pid)
            && !session_root.exists()
            && weak_client.upgrade().is_none()
    })
    .await;
    assert!(!pid_alive(pid));
    assert!(child_waitpid_reaped(pid));
    assert!(!session_root.exists());
    assert!(weak_client.upgrade().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn codex_adapter_prepare_threads_bounded_under_repeated_launch_abort_while_locked() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let release = evidence.path().join("release");
        run_injected_child_test(
            "codex_adapter_prepare_threads_bounded_under_repeated_launch_abort_while_locked",
            evidence.path(),
            &[
                ("CLOWDER_TEST_UNLINK_DELAY_NAME", "delay-marker".to_owned()),
                (
                    "CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE",
                    release.to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").expect("evidence"));
    let delay_entered = evidence.join("delay-entered");
    let release = evidence.join("release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");

    // Hold global `ownership_table` lock via another session's cleanup.
    let other_config = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let other_env = CodexSessionEnvironment::prepare(&other_config).unwrap();
    std::fs::write(other_env.session_root.join("delay-marker"), b"delay").unwrap();
    let cleanup_thread = std::thread::spawn(move || {
        other_env.cleanup_after_shutdown();
    });
    wait_for_condition(Duration::from_secs(3), || delay_entered.exists()).await;

    let mut cancelled_roots = Vec::new();
    let mut peak_prepare_threads = 0usize;
    for _ in 0..24 {
        let cfg = base_config(&work, script.clone(), auth.clone(), Vec::new());
        cancelled_roots.push(cfg.session_root.clone());
        let (transport, _h, _s) = fake_pair(&cfg, FakeTurnMode::Text);
        let task = tokio::spawn(CodexAdapter::with_transport(cfg, transport));
        tokio::time::sleep(Duration::from_millis(5)).await;
        peak_prepare_threads = peak_prepare_threads.max(count_threads_named("clw-prepare"));
        task.abort();
        let err = task.await.expect_err("launch must be cancelled");
        assert!(err.is_cancelled());
    }
    let active_while_locked = count_threads_named("clw-prepare");
    peak_prepare_threads = peak_prepare_threads.max(active_while_locked);
    assert!(
        peak_prepare_threads <= 4,
        "clw-prepare OS threads must stay bounded under repeated launch/abort while locked; peak={peak_prepare_threads} active={active_while_locked}"
    );

    // Release the ownership lock: blocked prepare threads must exit cleanly
    // without creating any of the 24 cancelled directories.
    std::fs::write(&release, b"release").unwrap();
    cleanup_thread.join().expect("other cleanup thread");
    wait_for_condition(Duration::from_secs(3), || {
        count_threads_named("clw-prepare") == 0
    })
    .await;
    assert_eq!(count_threads_named("clw-prepare"), 0);
    for root in &cancelled_roots {
        assert!(
            !root.exists(),
            "cancelled launch must not create directory after lock release: {}",
            root.display()
        );
    }

    // Subsequent healthy launch must succeed immediately.
    let healthy_cfg = base_config(&work, script, auth, Vec::new());
    let healthy_root = healthy_cfg.session_root.clone();
    let (healthy_transport, _h, _s) = fake_pair(&healthy_cfg, FakeTurnMode::Text);
    let adapter = CodexAdapter::with_transport(healthy_cfg, healthy_transport)
        .await
        .expect("healthy launch must succeed after bounded prepare cancellations");
    adapter.shutdown().await;
    wait_for_condition(Duration::from_secs(3), || !healthy_root.exists()).await;
    assert!(!healthy_root.exists());
}

#[tokio::test]
async fn codex_adapter_cancelled_late_prepare_does_not_steal_new_launch_generation_on_init_failure()
{
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            "codex_adapter_cancelled_late_prepare_does_not_steal_new_launch_generation_on_init_failure",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_PREFIX",
                    "clw-b4old".to_owned(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_START_GATE_DIR",
                    evidence.path().to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").expect("evidence"));
    let gate_entered = evidence.join("gate-entered");
    let gate_release = evidence.join("gate-release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");

    // Warm up `clw-recovery` first on the main thread so `clw-b4old`'s first
    // spawned thread is `clw-prepare` (paused at the start gate).
    let warmup_cfg = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let (wt, _wh, _ws) = fake_pair(&warmup_cfg, FakeTurnMode::Text);
    let warmup = CodexAdapter::with_transport(warmup_cfg, wt).await.unwrap();
    warmup.shutdown().await;

    // Persistent session directory `P` does NOT exist yet!
    let mut persistent_cfg = base_config(&work, script, auth, Vec::new());
    persistent_cfg.persistent_session = true;
    let persistent_root = persistent_cfg.session_root.clone();
    assert!(!persistent_root.exists());

    // 1. Start old launch B on `clw-b4old`; its `clw-prepare` thread pauses
    //    at the start gate before acquiring `ownership_table`.
    let old_cfg = persistent_cfg.clone();
    let (old_done_tx, old_done_rx) = std::sync::mpsc::channel();
    let gate_entered_t = gate_entered.clone();
    let old_thread = std::thread::Builder::new()
        .name("clw-b4old".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let (tb, _hb, _sb) = fake_pair(&old_cfg, FakeTurnMode::Text);
                let launch_b = tokio::spawn(CodexAdapter::with_transport(old_cfg, tb));
                wait_for_condition(Duration::from_secs(3), || gate_entered_t.exists()).await;
                assert!(
                    gate_entered_t.exists(),
                    "old prepare thread must be paused at start gate"
                );
                launch_b.abort();
                let cancelled = launch_b.await.expect_err("old launch B must be cancelled");
                assert!(cancelled.is_cancelled());
            });
            let _ = old_done_tx.send(());
        })
        .unwrap();
    old_done_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("old launch B cancellation must complete while prepare is paused");
    old_thread.join().expect("old thread must not panic");
    assert!(
        !persistent_root.exists(),
        "paused cancelled launch B must not have created persistent directory"
    );

    // 2. New launch C creates `P` (`created=true`, owns `G_C`) and pauses
    //    inside `initialize` (before failing).
    let init_entered = Arc::new(AtomicBool::new(false));
    let init_release = Arc::new((Mutex::new(false), Condvar::new()));
    let transport_c: Arc<dyn CodexTransport> =
        PausedInitFailTransport::new(Arc::clone(&init_entered), Arc::clone(&init_release));
    let launch_c = tokio::spawn(CodexAdapter::with_transport(persistent_cfg, transport_c));
    wait_for_condition(Duration::from_secs(3), || {
        init_entered.load(Ordering::SeqCst)
    })
    .await;
    assert!(
        init_entered.load(Ordering::SeqCst),
        "new launch C must reach initialize"
    );
    assert!(
        persistent_root.exists(),
        "new launch C must have newly created the persistent directory"
    );

    // 3. Release old cancelled launch B's late `clw-prepare` thread while C is
    //    still in `initialize`. B must observe cancellation after acquiring
    //    `ownership_table` and MUST NOT reopen `P` or overwrite C's generation.
    std::fs::write(&gate_release, b"go").unwrap();
    wait_for_condition(Duration::from_secs(3), || {
        count_threads_named("clw-prepare") == 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        persistent_root.exists(),
        "late cancelled B must not delete active launch C's directory"
    );

    // 4. Now let new launch C fail `initialize`: because C newly created `P`
    //    and still owns `G_C`, C's rollback MUST delete `P`.
    {
        let (lock, ready) = &*init_release;
        *lock.lock().unwrap() = true;
        ready.notify_all();
    }
    let c_outcome = tokio::time::timeout(Duration::from_secs(3), launch_c)
        .await
        .expect("launch C must finish")
        .expect("launch C task must not panic");
    assert!(
        c_outcome.is_err(),
        "launch C must fail after injected initialize error"
    );
    wait_for_condition(Duration::from_secs(3), || !persistent_root.exists()).await;
    assert!(
        !persistent_root.exists(),
        "new launch C's newly created persistent directory must roll back cleanly after late cancelled B"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn codex_adapter_prepare_thread_failure_and_both_cancel_windows() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let prepare_fail = evidence.path().join("fail-n4c-prepare");
        let release = evidence.path().join("release");
        run_injected_child_test(
            "codex_adapter_prepare_thread_failure_and_both_cancel_windows",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    prepare_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-n4c".to_owned()),
                ("CLOWDER_TEST_UNLINK_DELAY_NAME", "delay-marker".to_owned()),
                (
                    "CLOWDER_TEST_UNLINK_DELAY_RELEASE_FILE",
                    release.to_string_lossy().to_string(),
                ),
            ],
        );
        return;
    }
    let evidence = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").expect("evidence"));
    let prepare_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("prepare fail"));
    let delay_entered = evidence.join("delay-entered");
    let release = evidence.join("release");
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");

    // Warm up `clw-recovery` first so `clw-n4c` hits `clw-prepare` directly.
    let warmup_cfg = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let (wt, _wh, _ws) = fake_pair(&warmup_cfg, FakeTurnMode::Text);
    let warmup = CodexAdapter::with_transport(warmup_cfg, wt).await.unwrap();
    warmup.shutdown().await;

    // Sub-case A: `clw-prepare` thread creation fails -> StartFailed, no dir,
    // permit released for later launch.
    let fail_cfg = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let fail_root = fail_cfg.session_root.clone();
    std::fs::write(&prepare_fail, b"1\n").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let t = std::thread::Builder::new()
        .name("clw-n4c".to_owned())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let res = rt.block_on(async move {
                let (tr, _h, _s) = fake_pair(&fail_cfg, FakeTurnMode::Text);
                CodexAdapter::with_transport(fail_cfg, tr).await.map(|_| ())
            });
            let _ = tx.send(res);
        })
        .unwrap();
    let err = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("prepare failure must return")
        .expect_err("prepare thread creation failure must return error");
    t.join().expect("thread must not panic");
    assert!(matches!(err, AdapterError::StartFailed(_)));
    assert!(
        !prepare_fail.exists(),
        "prepare thread fault must be consumed"
    );
    assert!(
        !fail_root.exists(),
        "failed prepare must not create directory"
    );

    // Sub-case B: cancel BEFORE environment is produced (prepare thread is
    // already spawned and waiting on `ownership_table`).
    let other_cfg = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let other_env = CodexSessionEnvironment::prepare(&other_cfg).unwrap();
    std::fs::write(other_env.session_root.join("delay-marker"), b"delay").unwrap();
    let other_thread = std::thread::spawn(move || {
        other_env.cleanup_after_shutdown();
    });
    wait_for_condition(Duration::from_secs(3), || delay_entered.exists()).await;

    let before_cfg = base_config(&work, script.clone(), auth.clone(), Vec::new());
    let before_root = before_cfg.session_root.clone();
    let (bt, _bh, _bs) = fake_pair(&before_cfg, FakeTurnMode::Text);
    let before_task = tokio::spawn(CodexAdapter::with_transport(before_cfg, bt));
    wait_for_condition(Duration::from_secs(2), || {
        count_threads_named("clw-prepare") >= 1
    })
    .await;
    before_task.abort();
    assert!(before_task.await.unwrap_err().is_cancelled());
    std::fs::write(&release, b"go").unwrap();
    other_thread.join().expect("other cleanup thread");
    wait_for_condition(Duration::from_secs(3), || {
        count_threads_named("clw-prepare") == 0
    })
    .await;
    assert!(
        !before_root.exists(),
        "cancel before env production must not leave directory"
    );

    // Sub-case C: cancel AFTER environment is produced (directory exists on
    // disk while initialize is in flight) -> durable rollback removes dir.
    let after_cfg = base_config(&work, script, auth, Vec::new());
    let after_root = after_cfg.session_root.clone();
    let entered = Arc::new(AtomicBool::new(false));
    let rel = Arc::new((Mutex::new(false), Condvar::new()));
    let tr_after: Arc<dyn CodexTransport> =
        PausedInitFailTransport::new(Arc::clone(&entered), Arc::clone(&rel));
    let after_task = tokio::spawn(CodexAdapter::with_transport(after_cfg, tr_after));
    wait_for_condition(Duration::from_secs(3), || {
        entered.load(Ordering::SeqCst) && after_root.exists()
    })
    .await;
    assert!(after_root.exists());
    after_task.abort();
    assert!(after_task.await.unwrap_err().is_cancelled());
    {
        let (lock, ready) = &*rel;
        *lock.lock().unwrap() = true;
        ready.notify_all();
    }
    wait_for_condition(Duration::from_secs(4), || !after_root.exists()).await;
    assert!(
        !after_root.exists(),
        "cancel after env production must roll back newly created directory"
    );
}

#[test]
fn codex_client_send_submission_failure_releases_frame_and_transport_without_worker_recovery() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let fail_file = evidence.path().join("fail-n5-worker");
        run_injected_child_test(
            "codex_client_send_submission_failure_releases_frame_and_transport_without_worker_recovery",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    fail_file.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-n5".to_owned()),
            ],
        );
        return;
    }
    let fail_file =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("fail file"));
    let fail_thread = fail_file.clone();
    let handle = std::thread::Builder::new()
        .name("clw-n5".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            runtime.block_on(async move {
                let sent_log = Arc::new(Mutex::new(Vec::new()));
                let transport = TrackingSendTransport::new(Arc::clone(&sent_log));
                let weak_transport = Arc::downgrade(&transport);
                let client = CodexClient::new(
                    transport,
                    Duration::from_secs(2),
                    ApprovalFailClosedPolicy::Decline,
                );
                // Continuously fail first blocking worker creation and keep
                // the runtime alive WITHOUT restoring workers yet.
                std::fs::write(&fail_thread, b"100000\n").unwrap();
                for idx in 0..3 {
                    let payload = json!({"idx": idx, "blob": "x".repeat(65536)});
                    let req_err = client
                        .request("req-fail", Some(payload.clone()))
                        .await
                        .expect_err("request must return business error on submission failure");
                    assert!(
                        matches!(req_err, CodexClientError::Closed),
                        "unexpected request error: {req_err:?}"
                    );
                    assert_eq!(
                        client.pending_request_count(),
                        0,
                        "pending requests must stay zero after submission failure"
                    );
                    let note_err = client
                        .send_notification("note-fail", Some(payload))
                        .await
                        .expect_err("notification must return business error on submission failure");
                    assert!(
                        matches!(note_err, CodexClientError::Closed),
                        "unexpected notification error: {note_err:?}"
                    );
                }
                assert!(
                    fail_file_count(&fail_thread) <= 99_994,
                    "all 6 submissions must have hit worker creation failure; remaining={}",
                    fail_file_count(&fail_thread)
                );
                assert!(sent_log.lock().unwrap().is_empty());

                // Shut down and drop the client WHILE the runtime stays alive
                // and blocking workers are STILL unavailable. Unrun queued
                // closures must NOT retain SendControl, frame, or transport!
                client.shutdown().await;
                drop(client);
                wait_for_condition(Duration::from_secs(1), || {
                    weak_transport.upgrade().is_none()
                })
                .await;
                assert!(
                    weak_transport.upgrade().is_none(),
                    "last transport reference must be released immediately after submission failure even while runtime stays alive with unrun queued closures"
                );

                // Now restore worker creation and drain all 6 queued closures
                // through a barrier on the SAME runtime: zero late writes!
                std::fs::remove_file(&fail_thread).unwrap();
                tokio::task::spawn_blocking(|| ())
                    .await
                    .expect("barrier task must drain all previously queued send closures");
                assert!(
                    sent_log.lock().unwrap().is_empty(),
                    "restored worker must not execute any late writes from failed submissions; sent={}",
                    sent_log.lock().unwrap().len()
                );
            });
            let started = Instant::now();
            drop(runtime);
            assert!(started.elapsed() < Duration::from_millis(1500));
        })
        .unwrap();
    handle.join().expect("send release scenario must not panic");
    assert!(!fail_file.exists());
}

#[test]
fn codex_client_stop_scheduling_failure_late_worker_drain_deduplicates_close_slot() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let dispatcher_fail = evidence.path().join("fail-n6-dispatch");
        let recovery_fail = evidence.path().join("fail-n6-recovery");
        run_injected_child_test(
            "codex_client_stop_scheduling_failure_late_worker_drain_deduplicates_close_slot",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    dispatcher_fail.to_string_lossy().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-n6s".to_owned()),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_2",
                    recovery_fail.to_string_lossy().to_string(),
                ),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_PREFIX_2",
                    "clw-recovery".to_owned(),
                ),
            ],
        );
        return;
    }
    let dispatcher_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE").expect("dispatcher fail"));
    let recovery_fail =
        PathBuf::from(std::env::var_os("CLOWDER_TEST_PTHREAD_FAIL_FILE_2").expect("recovery fail"));
    let work = TempDir::new().unwrap();
    let ready = work.path().join("ignore-term-n6.ready");
    let script = write_ignore_term_ready_script(work.path(), &ready);
    let script_thread = script.clone();
    let ready_thread = ready.clone();
    let dispatcher_fail_thread = dispatcher_fail.clone();
    let recovery_fail_thread = recovery_fail.clone();
    let handle = std::thread::Builder::new()
        .name("clw-n6s".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            runtime.block_on(async move {
                let mut cmd = Command::new(&script_thread);
                cmd.env("CODEX_HOME", TempDir::new().unwrap().path().join("codex-home"));
                let inner: Arc<StdioTransport> = Arc::new(
                    StdioTransport::spawn(
                        cmd,
                        StdioShutdownPolicy {
                            eof_grace: Duration::from_millis(40),
                            term_grace: Duration::from_millis(2500),
                            poll_interval: Duration::from_millis(10),
                        },
                    )
                    .unwrap(),
                );
                let guard = wait_for_ignore_term_ready(&inner, &ready_thread).await;
                let pid = guard.pid;
                let recv_state = Arc::new((Mutex::new((false, false)), Condvar::new()));
                let stop_calls = Arc::new(AtomicU64::new(0));
                let transport_concrete = Arc::new(InjectMalformedTransport {
                    inner: Arc::clone(&inner),
                    recv_state: Arc::clone(&recv_state),
                    stop_calls: Arc::clone(&stop_calls),
                });
                let weak_transport = Arc::downgrade(&transport_concrete);
                let weak_inner = Arc::downgrade(&inner);
                let client = CodexClient::new(
                    transport_concrete,
                    Duration::from_secs(2),
                    ApprovalFailClosedPolicy::Decline,
                );
                let inner_shutdown: Arc<dyn CodexTransport> = Arc::clone(&inner) as Arc<dyn CodexTransport>;
                let shutdown_task =
                    tokio::spawn(async move { inner_shutdown.shutdown_confirmed().await });
                wait_for_condition(Duration::from_secs(2), || {
                    inner.pid().is_none() && !inner.is_exited()
                })
                .await;
                std::fs::write(&dispatcher_fail_thread, b"100000\n").unwrap();
                std::fs::write(&recovery_fail_thread, b"100000\n").unwrap();
                {
                    let (lock, ready) = &*recv_state;
                    lock.lock().unwrap().0 = true;
                    ready.notify_all();
                }
                wait_for_condition(Duration::from_secs(2), || {
                    fail_file_count(&dispatcher_fail_thread) <= 99_997
                })
                .await;
                drop(client);
                assert_eq!(stop_calls.load(Ordering::SeqCst), 0);

                // Clear faults so `clw-recovery` executes the close slot and
                // drop slot once each.
                std::fs::remove_file(&dispatcher_fail_thread).unwrap();
                std::fs::remove_file(&recovery_fail_thread).unwrap();
                wait_for_condition(Duration::from_secs(5), || {
                    stop_calls.load(Ordering::SeqCst) >= 2
                })
                .await;
                let stopped = tokio::time::timeout(Duration::from_secs(5), shutdown_task)
                    .await
                    .expect("existing shutdown must finish")
                    .expect("existing shutdown must not panic");
                assert!(stopped);
                assert!(inner.is_exited());
                drop(inner);

                // Actively create a blocking worker on the ORIGINAL runtime
                // and drain its FIFO blocking queue with a barrier. Any late
                // closure from `close_connection`'s first submission MUST see
                // the shared StopSlot already claimed and NOT call stop again.
                tokio::task::spawn_blocking(|| ())
                    .await
                    .expect("barrier must drain all late queued blocking closures");
                assert_eq!(
                    stop_calls.load(Ordering::SeqCst),
                    2,
                    "draining original runtime blocking queue must not re-execute close_connection stop; calls={}",
                    stop_calls.load(Ordering::SeqCst)
                );
                wait_for_condition(Duration::from_secs(3), || {
                    weak_transport.upgrade().is_none() && weak_inner.upgrade().is_none()
                })
                .await;
                assert!(!pid_alive(pid));
                assert!(child_waitpid_reaped(pid));
                assert!(weak_transport.upgrade().is_none());
                assert!(weak_inner.upgrade().is_none());
            });
            let started = Instant::now();
            drop(runtime);
            assert!(started.elapsed() < Duration::from_millis(1500));
        })
        .unwrap();
    handle.join().expect("late drain scenario must not panic");
    assert!(!dispatcher_fail.exists());
    assert!(!recovery_fail.exists());
}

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

#[derive(Clone, Copy, PartialEq)]
enum ReapCase {
    VersionLost,
    VersionWaitLost,
    Version,
    Raw,
    RawLost,
    Force,
    Custom,
}

fn check_paused_reap(name: &str, case: ReapCase) {
    let identity_lost = matches!(
        case,
        ReapCase::VersionLost | ReapCase::VersionWaitLost | ReapCase::RawLost
    );
    let raw = matches!(case, ReapCase::Raw | ReapCase::RawLost);
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        let path = |file: &str| evidence.path().join(file).display().to_string();
        let mut faults = vec![
            ("CLOWDER_TEST_PTHREAD_FAIL_FILE", path("fail")),
            ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-budget".into()),
            ("CLOWDER_TEST_PTHREAD_FAIL_FILE_2", path("fail-retry")),
            ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX_2", "clw-recovery".into()),
            ("CLOWDER_TEST_WAITPID_HOLD_DIR", path("")),
            (
                "CLOWDER_TEST_WAITPID_HOLD_PREFIX",
                if case == ReapCase::RawLost {
                    "clw-budget"
                } else {
                    "tokio-rt-worke"
                }
                .into(),
            ),
            ("CLOWDER_TEST_WAITPID_HOLD_PREFIX_2", "clw-reap".into()),
            ("CLOWDER_TEST_WAITPID_HOLD_TARGET_FILE", path("pid")),
            ("CLOWDER_TEST_KILL_LOG_FILE", path("signals")),
            ("CLOWDER_TEST_KILL_TARGET_PID_FILE", path("lost")),
            ("CLOWDER_TEST_FCNTL_FAIL_FILE", path("fcntl")),
            ("CLOWDER_TEST_FCNTL_FAIL_PREFIX", "clw-budget".into()),
            ("CLOWDER_TEST_FCNTL_FAIL_TRIGGER_FILE", path("fail")),
            ("CLOWDER_TEST_WAITPID_FAIL_FILE", path("first-wait")),
            ("CLOWDER_TEST_WAITPID_TARGET_FILE", path("pid")),
        ];
        if case == ReapCase::VersionLost {
            faults.push(("CLOWDER_TEST_WAITID_ONLY", "1".into()));
        } else if case == ReapCase::VersionWaitLost {
            faults.push(("CLOWDER_TEST_WAITPID_BLOCKING_ONLY", "1".into()));
        }
        run_injected_child_test(name, evidence.path(), &faults);
        return;
    }
    let dir = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").unwrap());
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let target = dir.join("pid");
    let script = match case {
        ReapCase::Version | ReapCase::VersionLost | ReapCase::VersionWaitLost => {
            write_hanging_version_script(work.path(), &target)
        }
        ReapCase::Raw | ReapCase::RawLost => {
            std::fs::write(dir.join("fcntl"), b"1").unwrap();
            write_r3_spawn_script(work.path(), &target, None, None)
        }
        _ => write_fake_codex_script(work.path(), "codex-cli 0.179.0"),
    };
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let root = config.session_root.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let entered = dir.join("waitpid-hold-entered");
    let runner = std::thread::Builder::new()
        .name("clw-budget".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            let weak = rt.block_on(async move {
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                if !matches!(case, ReapCase::Force | ReapCase::Custom) {
                    let launch = tokio::spawn(CodexAdapter::launch(config));
                    if raw {
                        assert!(launch.await.unwrap().is_err());
                    } else {
                        wait_for_condition(Duration::from_secs(2), || {
                            target.with_file_name("fail").exists()
                        })
                        .await;
                        launch.abort();
                        assert!(launch.await.unwrap_err().is_cancelled());
                    }
                    None
                } else {
                    let mut cmd = Command::new(script);
                    cmd.env("CODEX_HOME", config.session_root.join("codex-home"));
                    let inner = Arc::new(
                        StdioTransport::spawn(cmd, StdioShutdownPolicy::default()).unwrap(),
                    );
                    let pid = inner.pid().unwrap();
                    let transport: Arc<dyn CodexTransport> = if case == ReapCase::Custom {
                        Arc::new(SustainedFailureTransport {
                            inner,
                            confirm: Arc::new(AtomicBool::new(true)),
                            attempts: Arc::default(),
                            active: Arc::default(),
                            max_active: Arc::default(),
                            threads: Arc::default(),
                        })
                    } else {
                        inner
                    };
                    let adapter = CodexAdapter::with_transport(config, transport)
                        .await
                        .unwrap();
                    let weak = Arc::downgrade(&adapter.client());
                    std::fs::write(&target, pid.to_string()).unwrap();
                    wait_for_condition(Duration::from_secs(2), || {
                        target.with_file_name("fail").exists()
                    })
                    .await;
                    drop(adapter);
                    Some(weak)
                }
            });
            // Exercise an active blocking fallback. Dropping the runtime
            // earlier can discard a queued task before it ever starts.
            rt.block_on(wait_for_condition(Duration::from_secs(3), || {
                entered.exists()
            }));
            let started = Instant::now();
            drop(rt);
            tx.send((started.elapsed(), weak)).unwrap();
        })
        .unwrap();
    let wait = |file: &str| {
        let start = Instant::now();
        while !dir.join(file).exists()
            || (file == "pid" && pid_file_value(&dir.join(file)).is_none())
        {
            assert!(start.elapsed() < Duration::from_secs(3), "missing {file}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait("pid");
    let pid = std::fs::read_to_string(dir.join("pid"))
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    let _kill = KillPidOnDrop { pid };
    if case == ReapCase::Raw {
        std::fs::write(dir.join("first-wait"), b"1").unwrap();
    }
    std::fs::write(dir.join("fail-retry"), b"100000").unwrap();
    std::fs::write(dir.join("fail"), b"1").unwrap();
    wait("waitpid-hold-entered");
    assert!(root.exists());
    if identity_lost {
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
            assert_eq!(
                libc::waitpid(pid as i32, std::ptr::null_mut(), 0),
                pid as i32
            );
        }
        assert!(!pid_alive(pid));
        std::fs::write(dir.join("lost"), pid.to_string()).unwrap();
    }
    let early = (!identity_lost)
        .then(|| rx.recv_timeout(Duration::from_millis(2250)).ok())
        .flatten();
    assert!(root.exists());
    std::fs::write(dir.join("waitpid-hold-release"), b"go").unwrap();
    wait("waitpid-hold-done");
    let exited_while_paused = early.is_some();
    let (elapsed, weak) = early.unwrap_or_else(|| rx.recv_timeout(Duration::from_secs(1)).unwrap());
    runner.join().unwrap();
    std::fs::remove_file(dir.join("fail-retry")).unwrap();
    if identity_lost {
        std::thread::sleep(Duration::from_millis(800));
        let signals = std::fs::read_to_string(dir.join("signals")).unwrap_or_default();
        assert!(signals.is_empty(), "stale signals: {signals}");
        assert!(!named_thread_present("clowder-codex-l"));
        assert!(!named_thread_present("clowder-vcheck"));
        assert!(root.exists());
    } else {
        assert!(
            exited_while_paused && elapsed < Duration::from_millis(1500),
            "runtime exit during waitpid pause took {elapsed:?}"
        );
        let start = Instant::now();
        while root.exists()
            || weak
                .as_ref()
                .is_some_and(|client| client.upgrade().is_some())
        {
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "recovery did not finish"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!pid_alive(pid) && child_waitpid_reaped(pid));
    }
}

#[test]
fn codex_version_real_echild_ends_rollback_without_stale_signals() {
    check_paused_reap(
        "codex_version_real_echild_ends_rollback_without_stale_signals",
        ReapCase::VersionLost,
    );
}

#[test]
fn codex_version_echild_during_blocking_wait_never_resignals() {
    check_paused_reap(
        "codex_version_echild_during_blocking_wait_never_resignals",
        ReapCase::VersionWaitLost,
    );
}

#[test]
fn codex_spawn_config_real_echild_preserves_session_directory() {
    check_paused_reap(
        "codex_spawn_config_real_echild_preserves_session_directory",
        ReapCase::RawLost,
    );
}

#[test]
fn codex_version_paused_reap_releases_blocking_runtime() {
    check_paused_reap(
        "codex_version_paused_reap_releases_blocking_runtime",
        ReapCase::Version,
    );
}

#[test]
fn codex_raw_stdio_paused_reap_releases_blocking_runtime() {
    check_paused_reap(
        "codex_raw_stdio_paused_reap_releases_blocking_runtime",
        ReapCase::Raw,
    );
}

#[test]
fn codex_force_paused_reap_releases_blocking_runtime() {
    check_paused_reap(
        "codex_force_paused_reap_releases_blocking_runtime",
        ReapCase::Force,
    );
}

#[test]
fn codex_custom_paused_reap_releases_blocking_runtime() {
    check_paused_reap(
        "codex_custom_paused_reap_releases_blocking_runtime",
        ReapCase::Custom,
    );
}

async fn check_lost_transport(name: &str, initialize: bool, shutdown: bool) {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            name,
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_KILL_LOG_FILE",
                    evidence.path().join("signals").display().to_string(),
                ),
                (
                    "CLOWDER_TEST_KILL_TARGET_PID_FILE",
                    evidence.path().join("lost").display().to_string(),
                ),
            ],
        );
        return;
    }
    let dir = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").unwrap());
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = if initialize {
        write_hang_initialize_script(work.path(), &dir.join("running"))
    } else {
        write_fake_codex_script(work.path(), "codex-cli 0.179.0")
    };
    let config = base_config(&work, script.clone(), auth, Vec::new());
    let root = config.session_root.clone();
    let mut cmd = Command::new(script);
    cmd.env("CODEX_HOME", root.join("codex-home"));
    let transport = Arc::new(StdioTransport::spawn(cmd, StdioShutdownPolicy::default()).unwrap());
    let weak = Arc::downgrade(&transport);
    let pid = transport.pid().unwrap();
    let _guard = KillPidOnDrop { pid };
    let mut launch = tokio::spawn(CodexAdapter::with_transport(config, transport));
    let mut adapter = None;
    if initialize {
        wait_for_condition(Duration::from_secs(2), || {
            dir.join("running").exists() && root.exists()
        })
        .await;
    } else {
        adapter = Some((&mut launch).await.unwrap().unwrap());
    }
    unsafe {
        assert_eq!(libc::kill(pid as i32, libc::SIGKILL), 0);
        assert_eq!(
            libc::waitpid(pid as i32, std::ptr::null_mut(), 0),
            pid as i32
        );
    }
    std::fs::write(dir.join("lost"), pid.to_string()).unwrap();
    if let Some(adapter) = adapter {
        let client = Arc::downgrade(&adapter.client());
        if shutdown {
            adapter.shutdown().await;
            assert!(!adapter.shutdown_and_wait_bounded_for_test(Duration::from_millis(100)));
        }
        drop(adapter);
        assert!(
            condition_within(Duration::from_secs(2), || client.upgrade().is_none()).await,
            "cleanup retained client"
        );
    } else {
        assert!(launch.await.unwrap().is_err());
    }
    assert!(
        condition_within(Duration::from_secs(2), || weak.upgrade().is_none()).await,
        "rollback retained transport"
    );
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(root.exists());
    assert!(!dir.join("signals").exists());
    assert!(!named_thread_present("clowder-codex-l"));
    assert!(!named_thread_present("clowder-codex-c"));
}

#[tokio::test]
async fn codex_shutdown_identity_lost_preserves_directory_and_releases_client() {
    check_lost_transport(
        "codex_shutdown_identity_lost_preserves_directory_and_releases_client",
        false,
        true,
    )
    .await;
}

#[tokio::test]
async fn codex_drop_identity_lost_preserves_directory_and_releases_client() {
    check_lost_transport(
        "codex_drop_identity_lost_preserves_directory_and_releases_client",
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn codex_initialize_identity_lost_preserves_directory_and_releases_transport() {
    check_lost_transport(
        "codex_initialize_identity_lost_preserves_directory_and_releases_transport",
        true,
        false,
    )
    .await;
}

#[tokio::test]
async fn codex_started_cleanup_unavailable_stop_does_not_block_later_shutdown() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            "codex_started_cleanup_unavailable_stop_does_not_block_later_shutdown",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    evidence.path().join("stop").display().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clowder-codex-c".into()),
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE_2",
                    evidence.path().join("retry").display().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX_2", "clw-recovery".into()),
            ],
        );
        return;
    }
    let dir = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").unwrap());
    let work = TempDir::new().unwrap();
    let (_auth_source, auth) = make_auth_file(&work);
    let script = write_fake_codex_script(work.path(), "codex-cli 0.179.0");
    let first = CodexAdapter::launch(base_config(&work, script.clone(), auth.clone(), Vec::new()))
        .await
        .unwrap();
    let later = CodexAdapter::launch(base_config(&work, script, auth, Vec::new()))
        .await
        .unwrap();
    let first_pid = first.client().pid().unwrap();
    let later_pid = later.client().pid().unwrap();
    let _guards = [
        KillPidOnDrop { pid: first_pid },
        KillPidOnDrop { pid: later_pid },
    ];
    let root = first.session_environment().session_root.clone();
    let weak = Arc::downgrade(&first.client());
    std::fs::write(dir.join("stop"), b"100000").unwrap();
    std::fs::write(dir.join("retry"), b"100000").unwrap();
    tokio::time::timeout(Duration::from_millis(5500), first.shutdown())
        .await
        .expect("started cleanup blocked shutdown");
    assert!(fail_file_count(&dir.join("stop")) <= 99997);
    assert!(root.exists() && pid_alive(first_pid));
    drop(first);
    std::fs::remove_file(dir.join("stop")).unwrap();
    later.shutdown().await;
    assert!(child_waitpid_reaped(later_pid));
    std::fs::remove_file(dir.join("retry")).unwrap();
    wait_for_condition(Duration::from_secs(2), || {
        !root.exists() && weak.upgrade().is_none()
    })
    .await;
    assert!(child_waitpid_reaped(first_pid));
}

struct CustomChild {
    fail_once: Arc<Mutex<bool>>,
    child: Mutex<std::process::Child>,
    io: Arc<TrackingSendTransport>,
}

impl CodexTransport for CustomChild {
    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        self.io.recv()
    }
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        self.io.send(frame)
    }
    fn is_exited(&self) -> bool {
        self.io.is_exited()
    }
    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async { self.stop_blocking() })
    }
    fn stop_blocking_confirmed(&self) -> bool {
        if std::mem::take(&mut *self.fail_once.lock().unwrap()) {
            return false;
        }
        self.stop_blocking();
        true
    }

    fn stop_blocking(&self) {
        let mut child = self.child.lock().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        self.io.close();
    }
}

fn drop_custom_without_runtime(fail: &Path) -> (KillPidOnDrop, std::sync::Weak<CustomChild>) {
    let child = Command::new("sleep").arg("30").spawn().unwrap();
    let guard = KillPidOnDrop { pid: child.id() };
    let transport = Arc::new(CustomChild {
        fail_once: Arc::new(Mutex::new(true)),
        child: Mutex::new(child),
        io: TrackingSendTransport::new(Arc::default()),
    });
    let weak = Arc::downgrade(&transport);
    let fail_once = Arc::clone(&transport.fail_once);
    let fail = fail.to_owned();
    std::thread::Builder::new()
        .name("clw-custom".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            std::fs::write(&fail, b"1").unwrap();
            let client = rt.block_on(async {
                CodexClient::new(
                    transport,
                    Duration::from_secs(1),
                    ApprovalFailClosedPolicy::Decline,
                )
            });
            assert!(!fail.exists());
            drop(rt);
            std::fs::write(&fail, b"100000").unwrap();
            // An orphan worker can claim the queued stop before drop finishes.
            // Hold its first failure until the caller has tried both thread
            // starts, or the retry could start the recovery driver first.
            let first_stop = fail_once.lock().unwrap();
            drop(client);
            let remaining = fail_file_count(&fail);
            assert!(
                (1..=99_998).contains(&remaining),
                "expected at least two failed thread starts and a valid counter, got {remaining}"
            );
            std::fs::remove_file(fail).unwrap();
            drop(first_stop);
        })
        .unwrap()
        .join()
        .unwrap();
    (guard, weak)
}

#[tokio::test]
async fn codex_custom_child_last_drop_recovers_without_runtime_or_stdio_spawn() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        run_injected_child_test(
            "codex_custom_child_last_drop_recovers_without_runtime_or_stdio_spawn",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    evidence.path().join("fail").display().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-custom".into()),
            ],
        );
        return;
    }
    let dir = PathBuf::from(std::env::var_os("CLOWDER_TEST_EVIDENCE_DIR").unwrap());
    let (guard, weak) = drop_custom_without_runtime(&dir.join("fail"));
    assert!(
        condition_within(Duration::from_secs(2), || weak.upgrade().is_none()).await,
        "custom child stranded"
    );
    assert!(!pid_alive(guard.pid) && child_waitpid_reaped(guard.pid));
}

#[test]
fn codex_custom_child_rejected_when_both_drivers_unavailable() {
    if std::env::var_os("CLOWDER_TEST_CHILD_ACTIVE").is_none() {
        let evidence = TempDir::new().unwrap();
        std::fs::write(evidence.path().join("fail"), b"100000").unwrap();
        run_injected_child_test(
            "codex_custom_child_rejected_when_both_drivers_unavailable",
            evidence.path(),
            &[
                (
                    "CLOWDER_TEST_PTHREAD_FAIL_FILE",
                    evidence.path().join("fail").display().to_string(),
                ),
                ("CLOWDER_TEST_PTHREAD_FAIL_PREFIX", "clw-reject".into()),
            ],
        );
        return;
    }
    let child = Command::new("sleep").arg("30").spawn().unwrap();
    let guard = KillPidOnDrop { pid: child.id() };
    let transport = Arc::new(CustomChild {
        fail_once: Arc::new(Mutex::new(true)),
        child: Mutex::new(child),
        io: TrackingSendTransport::new(Arc::default()),
    });
    let weak = Arc::downgrade(&transport);
    std::thread::Builder::new()
        .name("clw-reject".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let client = rt.block_on(async {
                CodexClient::new(
                    transport,
                    Duration::from_secs(1),
                    ApprovalFailClosedPolicy::Decline,
                )
            });
            drop(rt);
            assert!(
                client.process_exited(),
                "rejected transport must be stopped before returning"
            );
            drop(client);
        })
        .unwrap()
        .join()
        .unwrap();
    assert!(weak.upgrade().is_none());
    assert!(!pid_alive(guard.pid) && child_waitpid_reaped(guard.pid));
}

#[path = "support/bot_prompt.rs"]
mod bot_prompt;

#[tokio::test]
async fn codex_bot_prompt_reaches_turn_start_once() {
    let work = TempDir::new().unwrap();
    let project = make_project(&work);
    let def = InstanceDef {
        id: "codex-work".into(),
        tool: "codex".into(),
        binary: write_fake_codex_script(work.path(), "codex-cli 0.179.0"),
        args: vec!["--fake-behavior=bot".into()],
        env_allowlist: Vec::new(),
        config_sources: vec![ConfigSource {
            kind: ConfigSourceKind::CodexAuthReadOnlyMount,
            path: Some(make_auth_file(&work).1),
            endpoint: None,
        }],
        root: work.path().join("instance-root"),
        allowed_directories: vec![project.clone()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(current_system_account().unwrap()),
    };
    bot_prompt::exercise(def, &project, "gpt-6.3-astra", "low").await;
    let capture = std::fs::read_to_string(work.path().join("turns.jsonl")).unwrap();
    bot_prompt::assert_inputs(
        capture
            .lines()
            .map(|line| {
                let params: Value = serde_json::from_str(line).unwrap();
                assert_eq!(params["input"].as_array().unwrap().len(), 1);
                assert_eq!(params["effort"], "low");
                params["input"][0]["text"].clone()
            })
            .collect(),
    );
}
