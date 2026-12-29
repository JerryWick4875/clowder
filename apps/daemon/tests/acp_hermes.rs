//! #97 integration tests: ACP v1 core + Hermes new/two-turn/basic recovery.
//!
//! All tests except the explicitly `#[ignore]` real Hermes test use isolated
//! temporary directories and a local fake ACP stdio script. No real credential
//! is read, written, logged or asserted in non-ignored tests.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use clowder_daemon::acp::{
    ACP_MAX_FRAME_BYTES, AcpClient, AcpError, AcpIncompleteReason, HERMES_DUMMY_API_KEY,
    HERMES_SESSIONS_DIR, HermesBroker, cleanup_hermes_home_processes, find_hermes_home_processes,
};
use clowder_daemon::adapter::{
    AdapterFactory, AdapterLaunchOptions, AdapterLaunchRequest, AdapterPurpose, AgentAdapter,
    BoundedStdioProcess, SessionAdoptRequest, SessionCreateRequest, StdioShutdownPolicy,
    TurnRequest,
};
use clowder_daemon::opencode::{AdapterError, AdapterEvent, ModelSelection, TurnStatus};
use clowder_daemon::targets::{
    ConfigSource, ConfigSourceKind, InstanceDef, current_system_account,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static COUNTER: AtomicU64 = AtomicU64::new(1);

// A concurrent fork can keep the script open for writing until exec, even
// with CLOEXEC. Execute the installed interpreter and read the script as data.
const PYTHON: &str = "/usr/bin/python3";
const FAKE_SCRIPT: &str = "fake-hermes-acp";
const FAKE_HERMES: &str = r#"import json
import os
import pathlib
import signal
import stat
import subprocess
import sys
import time

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
SCENARIO = json.loads((SCRIPT_DIR / "fake-scenario.json").read_text())
LOG_PATH = SCRIPT_DIR / "fake-requests.log"

DEFAULT_MODELS = {
    "availableModels": [
        {"modelId": "custom:fake-model", "name": "Fake Model"},
    ],
    "currentModelId": "custom:fake-model",
}
DEFAULT_CONFIG_OPTIONS = [
    {
        "id": "model",
        "name": "Model",
        "type": "select",
        "category": "model",
        "currentValue": "custom:fake-model",
        "options": [{"value": "custom:fake-model", "name": "Fake Model"}],
    },
    {
        "id": "reasoning_effort",
        "name": "Reasoning effort",
        "type": "select",
        "category": "thought_level",
        "currentValue": "default",
        "options": [
            {"value": "default", "name": "default"},
            {"value": "high", "name": "high"},
        ],
    },
]

STATE = {
    "session_id": SCENARIO.get("session_id", "fake-session-1"),
    "models": SCENARIO["models"] if "models" in SCENARIO else DEFAULT_MODELS,
    "config_options": SCENARIO["config_options"] if "config_options" in SCENARIO else DEFAULT_CONFIG_OPTIONS,
    "turn": 0,
    "list_calls": 0,
}


def log(event):
    with open(LOG_PATH, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(event, separators=(",", ":")) + "\n")


def send_raw(data):
    try:
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()
    except Exception:
        pass


def send(obj):
    send_raw((json.dumps(obj, separators=(",", ":")) + "\n").encode())


def notify(method, params=None):
    msg = {"jsonrpc": "2.0", "method": method}
    if params is not None:
        msg["params"] = params
    send(msg)


def respond(rid, result=None, error=None):
    msg = {"jsonrpc": "2.0", "id": rid}
    if error is not None:
        msg["error"] = error
    else:
        msg["result"] = result if result is not None else {}
    send(msg)


def write_layout_report():
    path = SCENARIO.get("report_path")
    if not path:
        return
    env = dict(os.environ)
    hermes_home = pathlib.Path(env["HERMES_HOME"])
    config = hermes_home / "config.yaml"
    symlinks = sorted(
        name for name in os.listdir(hermes_home)
        if (hermes_home / name).is_symlink()
    )
    dirs = {}
    for rel in ["", "home", "home/.hermes", "xdg", "xdg/config", "xdg/data", "xdg/cache", "xdg/state", "xdg/run", "tmp", "work"]:
        p = pathlib.Path(env["HERMES_HOME"]).parent.parent if rel == "" else pathlib.Path(env["HERMES_HOME"]).parent.parent / rel
        try:
            dirs[rel or "."] = oct(stat.S_IMODE(p.lstat().st_mode) & 0o777)
        except OSError:
            dirs[rel or "."] = None
    report = {
        "env_keys": sorted(env.keys()),
        "env": env,
        "cwd": os.getcwd(),
        "hermes_home": env["HERMES_HOME"],
        "config_text": config.read_text(errors="replace") if config.exists() else None,
        "config_mode": oct(stat.S_IMODE(config.lstat().st_mode) & 0o777) if config.exists() else None,
        "installs_link": os.readlink(hermes_home / "installs") if (hermes_home / "installs").is_symlink() else None,
        "symlinks": symlinks,
        "dirs": dirs,
        "gateway_links": [
            name for name in ("gateway.lock", "gateway.pid", "gateway.sock")
            if (hermes_home / name).is_symlink()
        ],
    }
    pathlib.Path(path).write_text(json.dumps(report))


def spawn_children():
    configs = SCENARIO.get("children")
    pids_path = SCENARIO.get("pids_path")
    grandchild_pids_path = SCENARIO.get("grandchild_pids_path")
    if not configs:
        return
    pids = []
    for item in configs:
        if item.get("ignore_sigterm"):
            code = "import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(120)"
            proc = subprocess.Popen(
                [sys.executable, "-c", code],
                env=os.environ.copy(),
                start_new_session=True,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            pids.append(proc.pid)
        elif item.get("grandchild"):
            if not grandchild_pids_path:
                continue
            code = (
                "import subprocess,sys,time\n"
                "g = subprocess.Popen(['/usr/bin/env','-i',sys.executable,'-c','import time;time.sleep(120)'],"
                "env={},start_new_session=True,stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)\n"
                "open(sys.argv[1],'w').write(str(g.pid))\n"
                "time.sleep(120)"
            )
            proc = subprocess.Popen(
                [sys.executable, "-c", code, grandchild_pids_path],
                env=os.environ.copy(),
                start_new_session=True,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            pids.append(proc.pid)
        else:
            code = "import time; time.sleep(120)"
            proc = subprocess.Popen(
                [sys.executable, "-c", code],
                env=os.environ.copy(),
                start_new_session=True,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            pids.append(proc.pid)
    if pids_path:
        tmp = pathlib.Path(pids_path).with_suffix(".tmp")
        tmp.write_text(json.dumps(pids))
        tmp.replace(pids_path)


def session_new_result():
    result = {
        "_meta": {"hermes": {"sessionProvenance": {
            "acpSessionId": STATE["session_id"],
            "currentHermesSessionId": STATE["session_id"],
            "rootHermesSessionId": STATE["session_id"],
            "parentHermesSessionId": None,
            "sessionKind": "root",
            "compressionDepth": 0,
        }}},
        "modes": {"availableModes": [{"id": "default", "name": "Default"}]},
    }
    if SCENARIO.get("session_id") != "__omit__":
        result["sessionId"] = STATE["session_id"]
    if STATE["models"] != "__omit__":
        result["models"] = STATE["models"]
    if STATE["config_options"] != "__omit__":
        result["configOptions"] = STATE["config_options"]
    return result


def maybe_reject_unknown_request(rid):
    if SCENARIO.get("unknown_request_on") == "initialize":
        return True
    return False


def reject_probe_once(method):
    if SCENARIO.get("unknown_server_request_on") != method:
        return
    if STATE.get("unknown_probe_done"):
        return
    STATE["unknown_probe_done"] = True
    send({"jsonrpc": "2.0", "id": 777, "method": "foo/bar", "params": {"x": 1}})
    raw = sys.stdin.buffer.readline()
    try:
        msg = json.loads(raw)
    except Exception:
        msg = {}
    error = msg.get("error") if isinstance(msg, dict) else None
    log({
        "event": "client_error_response",
        "id": msg.get("id") if isinstance(msg, dict) else None,
        "code": error.get("code") if isinstance(error, dict) else None,
        "has_result": isinstance(msg, dict) and "result" in msg,
    })


def send_padded_response(rid, total_line_bytes):
    prefix = ('{"jsonrpc":"2.0","id":%d,"result":{"ok":true,"pad":"' % rid).encode()
    suffix = b'"}}\n'
    pad = total_line_bytes - len(prefix) - len(suffix)
    if pad < 0:
        pad = 0
    send_raw(prefix + b"a" * pad + suffix)


def handle_request(msg):
    rid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    log({"method": method, "params": params, "id": rid})
    reject_probe_once(method)
    if SCENARIO.get("ignore_method") == method:
        return
    if SCENARIO.get("non_object_on") == method:
        send_raw(b"[]\n")
        return

    if method == "initialize":
        write_layout_report()
        spawn_children()
        if SCENARIO.get("unknown_notification_before_initialize"):
            notify("foo/bar", {"x": 1})
        result = SCENARIO.get("initialize_result") or {
            "protocolVersion": 1,
            "agentInfo": {"name": "fake-hermes", "version": "1.0.0"},
            "agentCapabilities": {
                "loadSession": True,
                "promptCapabilities": {"image": False},
                "sessionCapabilities": {"list": {}},
            },
            "authMethods": [],
        }
        respond(rid, result=result)
        return

    if method == "initialized":
        return

    if method == "session/new":
        reject_probe_once(method)
        if SCENARIO.get("session_new_error"):
            respond(rid, error={"code": -32603, "message": "Internal error", "data": {"details": "invalid_params"}})
            return
        respond(rid, result=session_new_result())
        return

    if method == "session/set_config_option":
        log({
            "event": "set_config_option",
            "sessionId": params.get("sessionId"),
            "configId": params.get("configId"),
            "value": params.get("value"),
        })
        mode = SCENARIO.get("setter_mode", "strict")
        if mode == "lenient":
            respond(rid, result={})
            return
        configs = STATE["config_options"]
        if isinstance(configs, list) and mode == "strict":
            cid = params.get("configId")
            val = params.get("value")
            for option in configs:
                if option.get("id") == cid:
                    option["currentValue"] = val
        respond(rid, result={"configOptions": configs})
        return

    if method == "session/list":
        STATE["list_calls"] += 1
        mode = SCENARIO.get("limit_mode")
        if mode == "limit":
            if STATE["list_calls"] == 1:
                send_padded_response(rid, 52_428_801)
            else:
                send_padded_response(rid, 52_428_802)
            return
        if SCENARIO.get("session_list_error"):
            respond(rid, error={"code": -32603, "message": "Internal error", "data": {"details": "invalid_params"}})
            return
        if "list_pages" in SCENARIO:
            pages = SCENARIO["list_pages"]
            cursor = params.get("cursor")
            key = "first" if cursor is None else cursor
            page = pages.get(key, {"sessions": []})
            result = {"sessions": page.get("sessions", [])}
            if "nextCursor" in page:
                result["nextCursor"] = page["nextCursor"]
            respond(rid, result=result)
            return
        sessions = SCENARIO.get("list_sessions", [])
        respond(rid, result={"sessions": sessions})
        return

    if method == "session/load":
        if SCENARIO.get("load_error"):
            respond(rid, error={"code": -32603, "message": "Internal error", "data": {"details": "not_found"}})
            return
        history = STATE.get("history", [])
        replay = len(history) if SCENARIO.get("replay_turns") else int(SCENARIO.get("load_replay", 0))
        sid = params.get("sessionId")
        for index in range(replay):
            kind = "user_message_chunk" if index % 2 == 0 else "agent_message_chunk"
            notify("session/update", {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": kind,
                    "content": {"type": "text", "text": history[index] if history else "replay"},
                },
            })
        marker = SCENARIO.get("load_session_id", "missing")
        result = {}
        if marker == "match":
            result["sessionId"] = sid
        elif marker == "different":
            result["sessionId"] = "fake-session-other"
        elif isinstance(marker, str) and marker not in ("missing",):
            result["sessionId"] = marker
        depth = SCENARIO.get("load_compression_depth", 0)
        acp_id = sid if not SCENARIO.get("load_provenance_mismatch") else "fake-session-other"
        result["_meta"] = {"hermes": {"sessionProvenance": {
            "acpSessionId": acp_id,
            "currentHermesSessionId": acp_id,
            "rootHermesSessionId": acp_id,
            "parentHermesSessionId": None,
            "sessionKind": "root",
            "compressionDepth": depth,
        }}}
        if "load_models" in SCENARIO:
            result["models"] = SCENARIO["load_models"]
        elif STATE["models"] != "__omit__":
            result["models"] = STATE["models"]
        if "load_config_options" in SCENARIO:
            result["configOptions"] = SCENARIO["load_config_options"]
        elif isinstance(STATE["config_options"], list):
            result["configOptions"] = STATE["config_options"]
        respond(rid, result=result)
        return

    if method == "session/prompt":
        if SCENARIO.get("memory_report"):
            home = pathlib.Path(os.environ["HERMES_HOME"])
            path = home / "memories" / "MEMORY.md"
            config = (home / "config.yaml").read_text().split("memory:\n")[-1]
            log({"memory": path.read_text() if path.is_file() else "", "home": str(home), "flags": config.splitlines() if "memory_enabled:" in config else []})
            if params["prompt"][0]["text"] == "save":
                path.parent.mkdir(exist_ok=True)
                path.write_text("marker")
        if SCENARIO.get("prompt_error"):
            respond(rid, error={"code": -32603, "message": "Internal error", "data": {"details": "admitted_turn_failed"}})
            return
        index = STATE["turn"]
        STATE["turn"] += 1
        chunk_sets = SCENARIO.get("prompt_chunks") or [
            ["first-", "turn-", "alpha"],
            ["second-", "turn-", "alpha"],
            ["third-", "turn-", "alpha"],
        ]
        chunks = chunk_sets[min(index, len(chunk_sets) - 1)]
        if SCENARIO.get("replay_turns"):
            STATE.setdefault("history", []).extend([params["prompt"][0]["text"], "".join(chunks)])
        sid = params.get("sessionId")
        if SCENARIO.get("thought_chunks"):
            notify("session/update", {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "thought"},
                },
            })
        if SCENARIO.get("unknown_notification_during_prompt"):
            notify("unknown/notification", {"x": 1})
        for chunk in chunks:
            notify("session/update", {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": chunk},
                },
            })
        notify("session/update", {
            "sessionId": sid,
            "update": {"sessionUpdate": "usage_update", "used": 1, "size": 10},
        })
        stop_reason = SCENARIO.get("stop_reason", "end_turn")
        respond(rid, result={
            "stopReason": stop_reason,
            "usage": {
                "inputTokens": 2,
                "outputTokens": 3,
                "totalTokens": 5,
            },
        })
        return

    if method == "session/cancel":
        return

    if rid is None:
        return
    respond(rid, error={"code": -32601, "message": "Method not found"})


def main():
    for raw in sys.stdin.buffer:
        if not raw.strip():
            continue
        try:
            msg = json.loads(raw)
        except Exception:
            continue
        if not isinstance(msg, dict):
            continue
        method = msg.get("method")
        if not isinstance(method, str):
            continue
        if method == "initialized":
            log({"method": method, "params": msg.get("params") or {}, "id": None})
            flood = SCENARIO.get("flood_after_initialized")
            if flood:
                for i in range(int(flood.get("count", 0))):
                    notify("flood/frame", {"i": i, "pad": "x" * 80})
                marker = flood.get("marker_path")
                if marker:
                    pathlib.Path(marker).write_text(str(flood.get("count", 0)))
            continue
        if "id" not in msg:
            log({"notification": method, "params": msg.get("params") or {}})
            continue
        handle_request(msg)


if __name__ == "__main__":
    main()
"#;

fn account() -> String {
    current_system_account().unwrap()
}

fn temp_workdir() -> TempDir {
    let base = Path::new("/tmp/opencode");
    if base.is_dir() {
        tempfile::Builder::new()
            .prefix("clowder-acp-hermes-")
            .tempdir_in(base)
            .unwrap()
    } else {
        tempfile::tempdir().unwrap()
    }
}

fn write_fake(dir: &Path, scenario: &Value) -> (PathBuf, PathBuf) {
    std::fs::create_dir_all(dir).unwrap();
    let script = dir.join(FAKE_SCRIPT);
    std::fs::write(&script, FAKE_HERMES).unwrap();
    std::fs::write(
        dir.join("fake-scenario.json"),
        serde_json::to_vec(scenario).unwrap(),
    )
    .unwrap();
    let log = dir.join("fake-requests.log");
    (script, log)
}

fn read_log(path: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn spawn_fake_client_with_capacity(dir: &Path, scenario: &Value, capacity: usize) -> AcpClient {
    let (script, _) = write_fake(dir, scenario);
    let mut cmd = Command::new(PYTHON);
    cmd.arg(&script)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", dir)
        .env("TMPDIR", dir);
    let process = BoundedStdioProcess::spawn(cmd, StdioShutdownPolicy::default()).unwrap();
    let stdout = process.take_stdout().unwrap();
    AcpClient::with_frame_channel_capacity(process, stdout, capacity)
}

fn spawn_fake_client(dir: &Path, scenario: &Value) -> AcpClient {
    spawn_fake_client_with_capacity(
        dir,
        scenario,
        clowder_daemon::acp::ACP_FRAME_CHANNEL_CAPACITY,
    )
}

struct Fixture {
    _work: TempDir,
    workspace: PathBuf,
    other_workspace: PathBuf,
    root: PathBuf,
    script: PathBuf,
    installs_source: PathBuf,
    log_path: PathBuf,
    report_path: PathBuf,
    pids_path: PathBuf,
    def: InstanceDef,
    model: ModelSelection,
}

fn make_fixture(scenario: &Value) -> Fixture {
    let work = temp_workdir();
    let base = work.path();
    let workspace = base.join("workspace");
    let other = base.join("other-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let workspace = std::fs::canonicalize(&workspace).unwrap();
    let other_workspace = std::fs::canonicalize(&other).unwrap();

    let fake_dir = base.join("fake");
    let (script, log_path) = write_fake(&fake_dir, scenario);
    let report_path = base.join("layout-report.json");
    let pids_path = base.join("child-pids.json");

    let source_dir = base.join("readonly-source");
    std::fs::create_dir_all(source_dir.join("installs")).unwrap();
    let config_source = source_dir.join("config.yaml");
    std::fs::write(
        &config_source,
        "model:\n  provider: custom\n  base_url: http://127.0.0.1:1\n  api_key: SOURCE_SECRET_MARKER_DO_NOT_COPY\n  default: fake-model\n",
    )
    .unwrap();
    let config_source = std::fs::canonicalize(&config_source).unwrap();
    let installs_source = std::fs::canonicalize(source_dir.join("installs")).unwrap();

    let root = base.join("instance-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let id = format!("hm{}", COUNTER.fetch_add(1, Ordering::SeqCst));
    let def = InstanceDef {
        id,
        tool: "hermes".into(),
        binary: PYTHON.into(),
        args: vec![script.to_str().unwrap().to_owned()],
        env_allowlist: Vec::new(),
        config_sources: vec![
            ConfigSource {
                kind: ConfigSourceKind::HermesConfigReadOnly,
                path: Some(config_source.clone()),
                endpoint: None,
            },
            ConfigSource {
                kind: ConfigSourceKind::HermesInstallsReadOnlyLink,
                path: Some(installs_source.clone()),
                endpoint: None,
            },
            ConfigSource {
                kind: ConfigSourceKind::CredentialBrokerLoopback,
                path: None,
                endpoint: Some("http://127.0.0.1:9".into()),
            },
        ],
        root: root.clone(),
        allowed_directories: vec![workspace.clone(), other_workspace.clone()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account()),
    };
    Fixture {
        _work: work,
        workspace,
        other_workspace,
        root,
        script,
        installs_source,
        log_path,
        report_path,
        pids_path,
        def,
        model: ModelSelection::new("hermes", "custom:fake-model", "default"),
    }
}

fn write_scenario(fixture: &Fixture, scenario: &Value) {
    let fake_dir = fixture.script.parent().unwrap();
    std::fs::write(
        fake_dir.join("fake-scenario.json"),
        serde_json::to_vec(scenario).unwrap(),
    )
    .unwrap();
    let _ = std::fs::remove_file(&fixture.log_path);
    let _ = std::fs::remove_file(&fixture.report_path);
    let _ = std::fs::remove_file(&fixture.pids_path);
}

fn launch_options() -> AdapterLaunchOptions {
    AdapterLaunchOptions::default()
}

async fn launch(
    fixture: &Fixture,
    purpose: AdapterPurpose,
    model: Option<&ModelSelection>,
    session_id: Option<&str>,
) -> Result<Arc<dyn AgentAdapter>, AdapterError> {
    let factory = clowder_daemon::acp::HermesStubFactory;
    let options = launch_options();
    factory
        .launch(AdapterLaunchRequest {
            def: &fixture.def,
            purpose,
            model,
            session_id,
            launch_options: &options,
        })
        .await
}

fn with_report_path(mut scenario: Value, fixture_path: &Path) -> Value {
    if let Some(object) = scenario.as_object_mut() {
        object.insert(
            "report_path".into(),
            Value::String(fixture_path.to_string_lossy().into_owned()),
        );
    }
    scenario
}

fn find_hermes_home(root: &Path) -> PathBuf {
    let sessions = root.join(HERMES_SESSIONS_DIR);
    let entries: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected exactly one isolated session dir"
    );
    entries[0].path().join("home").join(".hermes")
}

fn read_isolated_api_key(hermes_home: &Path) -> String {
    let config = std::fs::read_to_string(hermes_home.join("config.yaml")).unwrap();
    config
        .lines()
        .find_map(|line| line.trim().strip_prefix("api_key: "))
        .expect("isolated config api_key")
        .trim()
        .to_owned()
}

fn assert_random_placeholder(token: &str) {
    assert_ne!(token, HERMES_DUMMY_API_KEY);
    let hex = token
        .strip_prefix("clowder-hermes-")
        .expect("random placeholder prefix");
    assert_eq!(hex.len(), 64);
    assert!(hex.chars().all(|ch| ch.is_ascii_hexdigit()));
}

fn pid_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
        return false;
    };
    let state = rest
        .split_whitespace()
        .next()
        .and_then(|value| value.as_bytes().first())
        .copied();
    matches!(state, Some(state) if state != b'Z')
}

async fn wait_pid_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    !pid_alive(pid)
}

async fn collect_turn_events(
    turn: &mut Box<dyn clowder_daemon::adapter::AdapterTurn>,
) -> Vec<AdapterEvent> {
    let mut events = Vec::new();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(60), turn.next_event())
            .await
            .expect("turn event timeout")
            .expect("turn event error");
        let Some(event) = next else {
            break;
        };
        events.push(event);
        if events.len() > 1000 {
            panic!("too many turn events");
        }
    }
    events
}

// ---- ACP v1 core tests --------------------------------------------------------------------

#[tokio::test]
async fn acp_requires_initialize_before_business_request() {
    let work = temp_workdir();
    let scenario = json!({});
    let client = spawn_fake_client(work.path(), &scenario);
    let error = client
        .request(
            "session/new",
            json!({"cwd": work.path(), "mcpServers": []}),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(error, AcpError::NotInitialized);
    let log = work.path().join("fake-requests.log");
    assert!(
        !log.exists() || std::fs::read_to_string(&log).unwrap().trim().is_empty(),
        "business request must not reach the child before initialize"
    );
    let init = client.initialize().await.unwrap();
    assert!(init.load_session);
    let reply = client
        .request(
            "session/list",
            json!({"cwd": null, "cursor": null}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(reply.result, json!({"sessions": []}));
    let _ = client.shutdown().await;
}

#[tokio::test]
async fn acp_frame_limit_52428801_and_oversize_is_incomplete() {
    let work = temp_workdir();
    let client = spawn_fake_client(work.path(), &json!({"limit_mode": "limit"}));
    client.initialize().await.unwrap();
    assert_eq!(ACP_MAX_FRAME_BYTES, 52_428_801);
    let accepted = client
        .request(
            "session/list",
            json!({"cwd": null, "cursor": null}),
            Duration::from_secs(30),
        )
        .await
        .expect("52,428,801-byte frame must be accepted");
    assert_eq!(accepted.result.get("ok"), Some(&json!(true)));
    let error = client
        .request(
            "session/list",
            json!({"cwd": null, "cursor": null}),
            Duration::from_secs(30),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        AcpError::Incomplete(AcpIncompleteReason::FrameTooLarge)
    );
    assert!(client.is_closed());
    let _ = client.shutdown().await;
}

#[tokio::test]
async fn acp_non_object_json_is_safe_incomplete() {
    let work = temp_workdir();
    let client = spawn_fake_client(work.path(), &json!({"non_object_on": "initialize"}));
    let error = client.initialize().await.unwrap_err();
    assert_eq!(
        error,
        AcpError::Incomplete(AcpIncompleteReason::NonObjectFrame)
    );
    assert!(client.is_closed());
    let _ = client.shutdown().await;

    let work2 = temp_workdir();
    let client = spawn_fake_client(work2.path(), &json!({"non_object_on": "session/list"}));
    client.initialize().await.unwrap();
    let error = client
        .request(
            "session/list",
            json!({"cwd": null, "cursor": null}),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        AcpError::Incomplete(AcpIncompleteReason::NonObjectFrame)
    );
    assert!(client.is_closed());
    let _ = client.shutdown().await;
}

#[tokio::test]
async fn acp_fixture_starts_while_script_writer_is_still_open() {
    let work = temp_workdir();
    // Model a concurrent child holding a copy of the script writer until exec.
    let _writer = std::fs::File::create(work.path().join(FAKE_SCRIPT)).unwrap();
    let client = spawn_fake_client(work.path(), &json!({}));
    assert!(client.initialize().await.unwrap().load_session);
    let _ = client.shutdown().await;
}

#[tokio::test]
async fn acp_unknown_notification_is_ignored_and_connection_survives() {
    let work = temp_workdir();
    let client = spawn_fake_client(
        work.path(),
        &json!({"unknown_notification_before_initialize": true}),
    );
    client.initialize().await.unwrap();
    let reply = client
        .request(
            "session/list",
            json!({"cwd": null, "cursor": null}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(reply.result, json!({"sessions": []}));
    assert!(!client.is_closed());
    let _ = client.shutdown().await;
}

#[tokio::test]
async fn acp_unknown_request_is_fail_closed() {
    let work = temp_workdir();
    let client = spawn_fake_client(
        work.path(),
        &json!({"unknown_server_request_on": "session/list"}),
    );
    client.initialize().await.unwrap();
    // Outgoing unknown request is rejected locally and never written.
    let local = client
        .request("foo/bar", json!({}), Duration::from_secs(5))
        .await
        .unwrap_err();
    assert_eq!(local, AcpError::UnknownMethod);
    let reply = client
        .request(
            "session/list",
            json!({"cwd": null, "cursor": null}),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(reply.result, json!({"sessions": []}));
    assert!(client.rejected_server_requests() >= 1);
    let log = read_log(&work.path().join("fake-requests.log"));
    let rejected = log
        .iter()
        .find(|entry| entry.get("event") == Some(&json!("client_error_response")))
        .expect("fake script must observe the fail-closed error response");
    assert_eq!(rejected.get("code"), Some(&json!(-32601)));
    assert_eq!(rejected.get("has_result"), Some(&json!(false)));
    assert!(
        !log.iter()
            .any(|entry| entry.get("method") == Some(&json!("foo/bar"))),
        "unknown outgoing request must never reach the child"
    );
    let _ = client.shutdown().await;
}

#[tokio::test]
async fn acp_timeout_marks_connection_closed() {
    let work = temp_workdir();
    let client = spawn_fake_client(work.path(), &json!({"ignore_method": "session/list"}));
    client.initialize().await.unwrap();
    let error = client
        .request(
            "session/list",
            json!({"cwd": null, "cursor": null}),
            Duration::from_millis(200),
        )
        .await
        .unwrap_err();
    assert_eq!(error, AcpError::Timeout);
    assert!(client.is_closed());
    assert!(client.process_exited());
    let _ = client.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_bounded_frame_channel_applies_backpressure_and_recovers() {
    let work = temp_workdir();
    let marker = work.path().join("flood-complete");
    let scenario = json!({
        "flood_after_initialized": {
            "count": 5000,
            "marker_path": marker.to_string_lossy().into_owned(),
        }
    });
    let client = spawn_fake_client_with_capacity(work.path(), &scenario, 2);
    client.initialize().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !marker.exists(),
        "bounded frame channel must block the reader/producer while the consumer is idle"
    );
    let reply = client
        .request(
            "session/list",
            json!({"cwd": null, "cursor": null}),
            Duration::from_secs(30),
        )
        .await
        .expect("consumer draining the bounded queue must recover");
    assert_eq!(reply.result, json!({"sessions": []}));
    assert!(
        marker.exists(),
        "producer must complete after the consumer drains"
    );
    let _ = client.shutdown().await;
}

// ---- Hermes adapter tests ----------------------------------------------------------------

#[tokio::test]
async fn hermes_isolated_layout_and_env_whitelist_has_no_copied_credentials() {
    let work = temp_workdir();
    let mut fixture = make_fixture(&json!({}));
    fixture.report_path = work.path().join("layout-report.json");
    let scenario = with_report_path(json!({}), &fixture.report_path);
    write_scenario(&fixture, &scenario);
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("layout-session"),
    )
    .await
    .unwrap();
    let report: Value =
        serde_json::from_str(&std::fs::read_to_string(&fixture.report_path).unwrap()).unwrap();
    let hermes_home = find_hermes_home(&fixture.root);
    let session_root = hermes_home.parent().unwrap().parent().unwrap();

    // Layout: private dirs, only installs symlink, config 0600 with only the
    // loopback endpoint and dummy placeholder.
    let config = std::fs::read_to_string(hermes_home.join("config.yaml")).unwrap();
    assert!(config.contains("provider: custom"));
    assert!(config.contains("base_url: http://127.0.0.1:"));
    let api_key = config
        .lines()
        .find_map(|line| line.trim().strip_prefix("api_key: "))
        .expect("isolated config api_key");
    assert_ne!(api_key, HERMES_DUMMY_API_KEY);
    let token = api_key
        .strip_prefix("clowder-hermes-")
        .expect("random placeholder prefix");
    assert_eq!(token.len(), 64);
    assert!(token.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert!(config.contains("default: \"fake-model\""));
    assert!(!config.contains("SOURCE_SECRET_MARKER"));
    let config_meta = std::fs::metadata(hermes_home.join("config.yaml")).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(config_meta.mode() & 0o777, 0o600);
    let link = hermes_home.join("installs");
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::canonicalize(&link).unwrap(),
        fixture.installs_source
    );
    let only_symlink: Vec<String> = std::fs::read_dir(&hermes_home)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_symlink())
                .unwrap_or(false)
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(only_symlink, vec!["installs".to_owned()]);
    for name in ["gateway.lock", "gateway.pid", "gateway.sock"] {
        let path = hermes_home.join(name);
        if path.exists() || std::fs::symlink_metadata(&path).is_ok() {
            assert!(
                !std::fs::symlink_metadata(&path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{name} must never be linked to the host gateway"
            );
        }
    }
    for dir in [
        PathBuf::from(""),
        PathBuf::from("home"),
        PathBuf::from("home/.hermes"),
        PathBuf::from("xdg/config"),
        PathBuf::from("xdg/data"),
        PathBuf::from("xdg/cache"),
        PathBuf::from("xdg/state"),
        PathBuf::from("xdg/run"),
        PathBuf::from("tmp"),
        PathBuf::from("work"),
    ] {
        let meta = std::fs::metadata(session_root.join(dir)).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o700);
    }

    // Environment: fixed launcher whitelist, no inherited host proxy or
    // credential values, and no copied source secret.
    let env = report["env"].as_object().unwrap();
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "LITELLM_API_KEY",
        "LITELLM_BASE_URL",
        "OPENAI_API_KEY",
        "OPENCODE_PASSWORD",
        "OPENCODE_CONFIG_CONTENT",
        "TERMINAL_DOCKER_SHARED_CONTAINER_KEY",
    ] {
        assert!(!env.contains_key(key), "forbidden env key leaked: {key}");
    }
    assert!(
        !env.keys().any(|key| key.starts_with("HERMES_PEER_")),
        "hermes peer keys must not leak"
    );
    assert_eq!(
        env.get("HERMES_DISABLE_LAZY_INSTALLS")
            .and_then(Value::as_str),
        Some("1")
    );
    let env_json = serde_json::to_string(env).unwrap();
    assert!(!env_json.contains("SOURCE_SECRET_MARKER"));
    for sensitive in ["LITELLM_API_KEY", "LITELLM_BASE_URL"] {
        if let Ok(value) = std::env::var(sensitive)
            && !value.is_empty()
        {
            assert!(
                !env_json.contains(&value),
                "host credential value leaked into agent env"
            );
        }
    }
    assert_eq!(
        PathBuf::from(env["HERMES_HOME"].as_str().unwrap()),
        hermes_home
    );
    assert!(
        env["HOME"]
            .as_str()
            .unwrap()
            .starts_with(&session_root.to_string_lossy().to_string())
    );
    assert!(
        env["TMPDIR"]
            .as_str()
            .unwrap()
            .starts_with(&session_root.to_string_lossy().to_string())
    );
    assert_eq!(
        PathBuf::from(report["cwd"].as_str().unwrap()),
        std::fs::canonicalize(session_root.join("work")).unwrap()
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_capabilities_follow_real_probe_and_unowned_sessions_fail_closed() {
    let fixture = make_fixture(&json!({}));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("caps-session"),
    )
    .await
    .unwrap();
    let caps = adapter
        .probe_directory(&fixture.workspace)
        .await
        .unwrap()
        .capabilities
        .expect("valid fake catalog confirms capabilities");
    // #102 defaults verified against real Hermes 1.0.0: permission
    // interactions and interrupt are supported, history replay follows the
    // advertised `loadSession`, and the default toolset never offers `question`.
    assert_eq!(caps.interactions, vec!["permission".to_owned()]);
    assert!(!caps.interactions.iter().any(|kind| kind == "question"));
    assert!(caps.supports_interrupt);
    assert!(!caps.supports_permission_reject_message);
    assert!(caps.supports_history_replay);
    assert!(!caps.supports_steer);
    assert!(!caps.supports_tool_injection);
    assert!(caps.supports_config_options);
    // Interactions, interrupt and recovery are wired but fail closed for a
    // session this adapter does not own (never a guessed upstream call).
    assert!(matches!(
        adapter
            .interrupt(
                "fake-session-1",
                &clowder_daemon::adapter::NativeTurnHandle::new("x"),
            )
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(matches!(
        adapter.get_permission("fake-session-1", "p").await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    assert!(matches!(
        adapter
            .recover_turn(
                "fake-session-1",
                &clowder_daemon::adapter::NativeTurnHandle::new("x")
            )
            .await,
        Err(AdapterError::SessionNotOwned(_))
    ));
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_empty_model_or_missing_provider_fails_closed() {
    let fixture = make_fixture(&json!({
        "models": {"availableModels": [], "currentModelId": null}
    }));
    let adapter = launch(&fixture, AdapterPurpose::Probe, None, None)
        .await
        .unwrap();
    let probe = adapter.probe_directory(&fixture.workspace).await.unwrap();
    assert!(probe.models.is_empty());
    assert!(
        probe.capabilities.is_none(),
        "empty catalog must block capabilities"
    );
    let error = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, AdapterError::ModelUnavailable { .. }),
        "empty model catalog must fail closed, got {error:?}"
    );
    adapter.shutdown().await;

    let fixture = make_fixture(&json!({
        "models": {"availableModels": [{"name": "Missing Id"}], "currentModelId": "x"}
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("missing-id"),
    )
    .await
    .unwrap();
    let probe = adapter.probe_directory(&fixture.workspace).await.unwrap();
    assert!(probe.models.is_empty());
    assert!(probe.capabilities.is_none());
    adapter.shutdown().await;

    let fixture = make_fixture(&json!({}));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("missing-provider"),
    )
    .await
    .unwrap();
    for model in [
        ModelSelection::new("", "custom:fake-model", "default"),
        ModelSelection::new("hermes", "", "default"),
        ModelSelection::new("hermes", "custom:fake-model", ""),
        ModelSelection::new("other", "custom:fake-model", "default"),
    ] {
        let error = adapter
            .create_session(SessionCreateRequest {
                directory: fixture.workspace.clone(),
                model,
                config_options: Vec::new(),
                mcp_injection: None,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, AdapterError::InvalidModelSelection { .. }),
            "invalid selection must fail closed, got {error:?}"
        );
    }
    let log = read_log(&fixture.log_path);
    assert!(
        !log.iter()
            .any(|entry| entry.get("method") == Some(&json!("session/new"))),
        "invalid model selections must fail before session/new"
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_config_options_and_lenient_setters_are_validated() {
    let fixture = make_fixture(&json!({}));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("opts"),
    )
    .await
    .unwrap();
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let caps = outcome
        .capabilities
        .expect("valid configOptions confirm capability");
    assert!(caps.supports_config_options);
    assert_eq!(caps.interactions, vec!["permission".to_owned()]);
    assert!(!caps.interactions.iter().any(|kind| kind == "question"));
    assert!(caps.supports_interrupt);
    assert!(caps.supports_history_replay);
    assert!(!caps.supports_permission_reject_message);
    assert!(!caps.supports_steer);
    assert!(!caps.supports_tool_injection);
    let ids: Vec<&str> = caps
        .config_options
        .iter()
        .map(|option| option.id.as_str())
        .collect();
    assert_eq!(ids, vec!["model", "reasoning_effort"]);
    assert_eq!(
        caps.config_options
            .iter()
            .find(|option| option.id == "reasoning_effort")
            .unwrap()
            .current_value
            .as_deref(),
        Some("default")
    );

    // Unknown config option is rejected locally without a lenient setter call.
    let before = read_log(&fixture.log_path).len();
    let error = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: vec![clowder_daemon::adapter::ConfigOptionOverride {
                id: "no_such_option".into(),
                value: "x".into(),
            }],
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::Unsupported(_)));
    let after = read_log(&fixture.log_path);
    assert!(
        !after[before..]
            .iter()
            .any(|entry| entry.get("event") == Some(&json!("set_config_option"))),
        "unknown configId must not reach the lenient Hermes setter"
    );

    // Unknown model is rejected locally against the catalog.
    let error = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: ModelSelection::new("hermes", "custom:unknown-model", "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::InvalidModelSelection { .. }));
    adapter.shutdown().await;

    // Lenient `{}` setter is not support evidence.
    let fixture = make_fixture(&json!({"setter_mode": "lenient"}));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("lenient"),
    )
    .await
    .unwrap();
    let error = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: ModelSelection::new("hermes", "custom:fake-model", "high"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, AdapterError::Protocol(_)),
        "lenient {{}} setter must not confirm a config option"
    );
    adapter.shutdown().await;

    // Strict setter confirms the updated reasoning_effort value.
    let fixture = make_fixture(&json!({"setter_mode": "strict"}));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("strict"),
    )
    .await
    .unwrap();
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: ModelSelection::new("hermes", "custom:fake-model", "high"),
            config_options: vec![clowder_daemon::adapter::ConfigOptionOverride {
                id: "reasoning_effort".into(),
                value: "high".into(),
            }],
            mcp_injection: None,
        })
        .await
        .unwrap();
    let caps = outcome.capabilities.unwrap();
    assert_eq!(
        caps.config_options
            .iter()
            .find(|option| option.id == "reasoning_effort")
            .unwrap()
            .current_value
            .as_deref(),
        Some("high")
    );
    let log = read_log(&fixture.log_path);
    let setters = log
        .iter()
        .filter(|entry| entry.get("event") == Some(&json!("set_config_option")))
        .count();
    assert!(setters >= 1);
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_session_load_missing_or_mismatched_session_id_is_safe() {
    let fixture = make_fixture(&json!({
        "load_session_id": "missing",
        "load_replay": 2
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("load-safe"),
    )
    .await
    .unwrap();
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let session_id = outcome.info.id.clone();
    let caps = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: session_id.clone(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap()
        .expect("missing sessionId response binds to the requested id");
    assert!(caps.supports_config_options);
    // The connection still uses the requested id for turns.
    let mut turn = adapter
        .open_turn(
            &session_id,
            TurnRequest {
                bot_prompt: None,
                text: "hello".into(),
                model: fixture.model.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    let events = collect_turn_events(&mut turn).await;
    assert!(events.iter().any(
        |event| matches!(event, AdapterEvent::TextEnded { text, .. } if text == "first-turn-alpha")
    ));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    adapter.shutdown().await;

    // Mismatched response sessionId is rejected and never overwrites binding.
    let fixture = make_fixture(&json!({
        "load_session_id": "different",
        "load_replay": 2
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("load-mismatch"),
    )
    .await
    .unwrap();
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: outcome.info.id.clone(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, AdapterError::SessionBindingChanged(_)),
        "mismatched sessionId must require verification, got {error:?}"
    );
    // Local binding remains the original session and can still open a turn.
    let mut turn = adapter
        .open_turn(
            &outcome.info.id,
            TurnRequest {
                bot_prompt: None,
                text: "after mismatch".into(),
                model: fixture.model.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    let events = collect_turn_events(&mut turn).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    adapter.shutdown().await;

    // A persisted session load with zero replay enters NeedsVerification.
    let fixture = make_fixture(&json!({
        "load_session_id": "missing",
        "load_replay": 0
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("load-noreplay"),
    )
    .await
    .unwrap();
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    // One successful turn makes this a persisted session.
    let mut turn = adapter
        .open_turn(
            &outcome.info.id,
            TurnRequest {
                bot_prompt: None,
                text: "turn".into(),
                model: fixture.model.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    let _ = collect_turn_events(&mut turn).await;
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: outcome.info.id.clone(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, AdapterError::Protocol(_)),
        "no replay must not report verified recovery, got {error:?}"
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_session_load_cross_cwd_is_rejected() {
    // Same adapter: local binding rejects a different cwd before session/load.
    let fixture = make_fixture(&json!({
        "load_session_id": "missing",
        "load_replay": 2
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("cross-cwd-local"),
    )
    .await
    .unwrap();
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: outcome.info.id.clone(),
            directory: fixture.other_workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::SessionBindingChanged(_)));
    let log = read_log(&fixture.log_path);
    assert!(
        !log.iter()
            .any(|entry| entry.get("method") == Some(&json!("session/load"))),
        "cross-cwd must reject before sending session/load"
    );
    adapter.shutdown().await;

    // Fresh adapter/process: persisted session/list cwd mismatch is rejected.
    let fixture = make_fixture(&json!({
        "load_session_id": "missing",
        "load_replay": 2,
        "list_sessions": [{
            "sessionId": "fake-session-1",
            "cwd": "",
            "title": "t",
            "updatedAt": "2026-12-23T00:00:00Z"
        }]
    }));
    // Fill the persisted cwd with the workspace path using a second scenario
    // write before launch.
    let scenario = json!({
        "load_session_id": "missing",
        "load_replay": 2,
        "list_sessions": [{
            "sessionId": "fake-session-1",
            "cwd": fixture.workspace.to_string_lossy().into_owned(),
            "title": "t",
            "updatedAt": "2026-12-23T00:00:00Z"
        }]
    });
    write_scenario(&fixture, &scenario);
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("cross-cwd-fresh"),
    )
    .await
    .unwrap();
    // Use one shared fake session id; the fresh adapter has no local binding.
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: "fake-session-1".into(),
            directory: fixture.other_workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, AdapterError::SessionBindingChanged(_)),
        "persisted cwd mismatch must be rejected, got {error:?}"
    );
    let log = read_log(&fixture.log_path);
    assert!(
        !log.iter()
            .any(|entry| entry.get("method") == Some(&json!("session/load"))),
        "persisted cross-cwd mismatch must reject before session/load"
    );
    adapter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_process_and_gateway_bounded_cleanup() {
    let work = temp_workdir();
    let mut fixture = make_fixture(&json!({
        "children": [
            {"grandchild": true},
            {"ignore_sigterm": true}
        ]
    }));
    fixture.pids_path = work.path().join("child-pids.json");
    let grandchild_pids_path = work.path().join("grandchild-pids.txt");
    let scenario = json!({
        "children": [
            {"grandchild": true},
            {"ignore_sigterm": true}
        ],
        "pids_path": fixture.pids_path.to_string_lossy().into_owned(),
        "grandchild_pids_path": grandchild_pids_path.to_string_lossy().into_owned(),
    });
    write_scenario(&fixture, &scenario);
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("cleanup"),
    )
    .await
    .unwrap();
    let pids: Vec<u32> =
        serde_json::from_str(&std::fs::read_to_string(&fixture.pids_path).unwrap()).unwrap();
    assert_eq!(pids.len(), 2);
    for pid in &pids {
        assert!(pid_alive(*pid), "fake gateway child {pid} should be alive");
    }
    let grandchild_pid = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&grandchild_pids_path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("env -i grandchild pid file must appear");
    assert!(pid_alive(grandchild_pid), "env -i grandchild must be alive");
    let hermes_home = find_hermes_home(&fixture.root);
    let tagged = find_hermes_home_processes(&hermes_home);
    for pid in pids.iter().chain(std::iter::once(&grandchild_pid)) {
        assert!(
            tagged.contains(pid),
            "descendant {pid} must be attributed via HERMES_HOME/ppid tree"
        );
    }

    // Unrelated process with a different HERMES_HOME must survive cleanup.
    let unrelated_home = work.path().join("unrelated-hermes-home");
    let mut unrelated = Command::new("/bin/sleep")
        .arg("30")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HERMES_HOME", &unrelated_home)
        .spawn()
        .unwrap();
    let unrelated_pid = unrelated.id();
    assert!(pid_alive(unrelated_pid));

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(12), adapter.shutdown())
        .await
        .expect("bounded adapter shutdown");
    assert!(started.elapsed() < Duration::from_secs(10));
    for pid in pids.iter().chain(std::iter::once(&grandchild_pid)) {
        assert!(
            wait_pid_dead(*pid, Duration::from_secs(2)).await,
            "child/descendant {pid} must be cleaned after shutdown"
        );
    }
    assert!(
        find_hermes_home_processes(&hermes_home).is_empty(),
        "no residual process may remain for this HERMES_HOME"
    );
    assert!(
        pid_alive(unrelated_pid),
        "unrelated HERMES_HOME process must not be killed"
    );
    let _ = unrelated.kill();
    let _ = unrelated.wait();

    // Direct bounded cleanup: SIGTERM then SIGKILL for a stubborn process.
    let tag_home = work.path().join("direct-cleanup-home");
    let mut normal = Command::new("/usr/bin/python3")
        .arg("-c")
        .arg("import time; time.sleep(120)")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HERMES_HOME", &tag_home)
        .spawn()
        .unwrap();
    let mut stubborn = Command::new("/usr/bin/python3")
        .arg("-c")
        .arg("import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(120)")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HERMES_HOME", &tag_home)
        .spawn()
        .unwrap();
    let normal_pid = normal.id();
    let stubborn_pid = stubborn.id();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(pid_alive(normal_pid));
    assert!(pid_alive(stubborn_pid));
    let tag_home_for_cleanup = tag_home.clone();
    let report = tokio::task::spawn_blocking(move || {
        cleanup_hermes_home_processes(&tag_home_for_cleanup, Duration::from_millis(500))
    })
    .await
    .unwrap();
    assert!(report.platform_supported);
    assert!(report.matched.contains(&normal_pid));
    assert!(report.matched.contains(&stubborn_pid));
    assert!(report.sigterm_sent >= 2);
    assert!(report.sigkill_sent >= 1);
    assert!(report.residual.is_empty());
    assert!(!pid_alive(normal_pid));
    assert!(!pid_alive(stubborn_pid));
    let _ = normal.wait();
    let _ = stubborn.wait();
}

#[tokio::test]
async fn hermes_probe_directory_reports_models_and_config_options() {
    let fixture = make_fixture(&json!({}));
    let adapter = launch(&fixture, AdapterPurpose::Probe, None, None)
        .await
        .unwrap();
    let probe = adapter.probe_directory(&fixture.workspace).await.unwrap();
    assert_eq!(probe.models.len(), 1);
    let model = &probe.models[0];
    assert_eq!(model.provider_id, "hermes");
    assert_eq!(model.id, "custom:fake-model");
    assert_eq!(model.model_id, "custom:fake-model");
    assert_eq!(model.name, "Fake Model");
    assert!(model.variants.contains(&"default".to_owned()));
    assert!(model.variants.contains(&"high".to_owned()));
    let caps = probe.capabilities.unwrap();
    assert!(caps.supports_config_options);
    assert_eq!(caps.interactions, vec!["permission".to_owned()]);
    assert!(caps.supports_interrupt);
    assert!(caps.supports_history_replay);
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_session_load_list_pagination_and_miss_never_sends_load() {
    // Paginated list miss: both pages are checked, then session/load is refused.
    let fixture = make_fixture(&json!({
        "list_pages": {
            "first": {"sessions": [], "nextCursor": "cursor-2"},
            "cursor-2": {"sessions": []},
        }
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("list-page-miss"),
    )
    .await
    .unwrap();
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: "fake-session-1".into(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, AdapterError::SessionNotOwned(_)),
        "unlisted session must fail closed before load, got {error:?}"
    );
    let log = read_log(&fixture.log_path);
    assert!(
        !log.iter()
            .any(|entry| entry.get("method") == Some(&json!("session/load"))),
        "miss after paginated list must not send session/load"
    );
    let list_calls: Vec<&Value> = log
        .iter()
        .filter(|entry| entry.get("method") == Some(&json!("session/list")))
        .collect();
    assert!(list_calls.len() >= 2);
    assert!(list_calls.iter().any(|entry| {
        entry.get("params").and_then(|params| params.get("cursor")) == Some(&json!("cursor-2"))
    }));
    adapter.shutdown().await;

    // Empty list miss also refuses session/load.
    let fixture = make_fixture(&json!({"list_sessions": []}));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("list-empty-miss"),
    )
    .await
    .unwrap();
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: "fake-session-1".into(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::SessionNotOwned(_)));
    assert!(
        !read_log(&fixture.log_path)
            .iter()
            .any(|entry| entry.get("method") == Some(&json!("session/load"))),
        "empty list miss must not send session/load"
    );
    adapter.shutdown().await;

    // Malformed/duplicate pagination cursor fails closed before load.
    let fixture = make_fixture(&json!({
        "list_pages": {"first": {"sessions": [], "nextCursor": 123}}
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("list-bad-cursor"),
    )
    .await
    .unwrap();
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: "fake-session-1".into(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::Protocol(_)));
    assert!(
        !read_log(&fixture.log_path)
            .iter()
            .any(|entry| entry.get("method") == Some(&json!("session/load")))
    );
    adapter.shutdown().await;

    // Paginated hit on page 2 is verified against cwd and then allowed to load.
    let fixture = make_fixture(&json!({}));
    let scenario = json!({
        "load_session_id": "missing",
        "load_replay": 2,
        "list_pages": {
            "first": {"sessions": [], "nextCursor": "cursor-2"},
            "cursor-2": {
                "sessions": [{
                    "sessionId": "fake-session-1",
                    "cwd": fixture.workspace.to_string_lossy().into_owned(),
                }]
            }
        }
    });
    write_scenario(&fixture, &scenario);
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("list-page-hit"),
    )
    .await
    .unwrap();
    let caps = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: "fake-session-1".into(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap()
        .expect("paginated cwd hit permits load");
    assert!(caps.supports_config_options);
    assert_eq!(
        read_log(&fixture.log_path)
            .iter()
            .filter(|entry| entry.get("method") == Some(&json!("session/load")))
            .count(),
        1
    );
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_probe_and_chat_homes_and_placeholders_are_isolated() {
    let fixture = make_fixture(&json!({}));
    // Chat requires an explicit Clowder session id and never shares probe home.
    let missing_session =
        match launch(&fixture, AdapterPurpose::Chat, Some(&fixture.model), None).await {
            Ok(_) => panic!("chat launch without a Clowder session id must fail"),
            Err(error) => error,
        };
    assert!(matches!(missing_session, AdapterError::StartFailed(_)));
    let probe = launch(&fixture, AdapterPurpose::Probe, None, None)
        .await
        .unwrap();
    let chat = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("probe"),
    )
    .await
    .unwrap();
    let sessions: Vec<PathBuf> = std::fs::read_dir(fixture.root.join(HERMES_SESSIONS_DIR))
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    assert_eq!(sessions.len(), 2, "probe and chat need distinct homes");
    let mut placeholders = Vec::new();
    for session in &sessions {
        let config = std::fs::read_to_string(session.join("home/.hermes/config.yaml")).unwrap();
        let api_key = config
            .lines()
            .find_map(|line| line.trim().strip_prefix("api_key: "))
            .unwrap()
            .to_owned();
        assert_ne!(api_key, HERMES_DUMMY_API_KEY);
        placeholders.push(api_key);
    }
    assert_ne!(placeholders[0], placeholders[1]);
    probe.shutdown().await;
    chat.shutdown().await;
}

#[tokio::test]
async fn hermes_relaunch_reuses_placeholder_and_keeps_existing_session_usable() {
    let fixture = make_fixture(&json!({}));
    write_scenario(
        &fixture,
        &json!({
            "load_replay": 2,
            "list_sessions": [{
                "sessionId": "fake-session-1",
                "cwd": fixture.workspace.to_string_lossy(),
            }],
        }),
    );
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("restart-session"),
    )
    .await
    .unwrap();
    let hermes_home = find_hermes_home(&fixture.root);
    let first_token = read_isolated_api_key(&hermes_home);
    assert_random_placeholder(&first_token);
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let native_session_id = outcome.info.id.clone();
    let mut first_turn = adapter
        .open_turn(
            &native_session_id,
            TurnRequest {
                bot_prompt: None,
                text: "hello before restart".into(),
                model: fixture.model.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    let first_events = collect_turn_events(&mut first_turn).await;
    assert!(
        first_events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    adapter.shutdown().await;

    // Relaunching the same Clowder session reopens the same isolated home and
    // must keep the exact placeholder bound to the Hermes session.
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("restart-session"),
    )
    .await
    .unwrap();
    let second_token = read_isolated_api_key(&hermes_home);
    assert_eq!(second_token, first_token);
    let config_text = std::fs::read_to_string(hermes_home.join("config.yaml")).unwrap();
    assert!(!config_text.contains("SOURCE_SECRET_MARKER"));
    use std::os::unix::fs::MetadataExt;
    let config_meta = std::fs::metadata(hermes_home.join("config.yaml")).unwrap();
    assert_eq!(config_meta.mode() & 0o777, 0o600);
    let caps = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: native_session_id.clone(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap()
        .expect("relaunch adopts the existing Hermes session");
    assert!(caps.supports_history_replay);
    let mut second_turn = adapter
        .open_turn(
            &native_session_id,
            TurnRequest {
                bot_prompt: None,
                text: "continue after restart".into(),
                model: fixture.model.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .unwrap();
    let second_events = collect_turn_events(&mut second_turn).await;
    assert!(
        second_events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    adapter.shutdown().await;
    let sessions_after_restart = std::fs::read_dir(fixture.root.join(HERMES_SESSIONS_DIR))
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect::<Vec<_>>();
    assert_eq!(
        sessions_after_restart.len(),
        1,
        "relaunch must reuse the same isolated home"
    );

    // A genuinely new session home still gets fresh random placeholder bytes.
    let other = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("another-session"),
    )
    .await
    .unwrap();
    let other_root = std::fs::read_dir(fixture.root.join(HERMES_SESSIONS_DIR))
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| path != sessions_after_restart.first().unwrap())
        .expect("new session directory");
    let other_home = other_root.join("home").join(".hermes");
    let third_token = read_isolated_api_key(&other_home);
    assert_random_placeholder(&third_token);
    assert_ne!(third_token, first_token);
    other.shutdown().await;
}

#[tokio::test]
async fn hermes_relaunch_replaces_non_placeholder_config_key() {
    let fixture = make_fixture(&json!({}));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("foreign-key-session"),
    )
    .await
    .unwrap();
    let hermes_home = find_hermes_home(&fixture.root);
    let original_token = read_isolated_api_key(&hermes_home);
    adapter.shutdown().await;
    // An unexpected non-placeholder value in the isolated config must never
    // be reused or copied back; the launcher generates a fresh placeholder.
    let config_path = hermes_home.join("config.yaml");
    let replaced = std::fs::read_to_string(&config_path)
        .unwrap()
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("api_key:") {
                "  api_key: SOURCE_SECRET_MARKER_DO_NOT_COPY".to_owned()
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&config_path, replaced).unwrap();
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("foreign-key-session"),
    )
    .await
    .unwrap();
    let token = read_isolated_api_key(&hermes_home);
    assert_random_placeholder(&token);
    assert_ne!(token, original_token);
    let config_text = std::fs::read_to_string(&config_path).unwrap();
    assert!(!config_text.contains("SOURCE_SECRET_MARKER"));
    adapter.shutdown().await;
}

#[tokio::test]
async fn hermes_config_default_and_load_edges_fail_closed() {
    // reasoning_effort advertised without "default": default selection rejected.
    let fixture = make_fixture(&json!({
        "config_options": [
            {
                "id": "model",
                "name": "Model",
                "type": "select",
                "currentValue": "custom:fake-model",
                "options": [{"value": "custom:fake-model", "name": "Fake Model"}],
            },
            {
                "id": "reasoning_effort",
                "name": "Reasoning effort",
                "type": "select",
                "currentValue": "low",
                "options": [{"value": "low", "name": "low"}],
            }
        ]
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("default-missing"),
    )
    .await
    .unwrap();
    let error = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::InvalidModelSelection { .. }));
    adapter.shutdown().await;

    // Non-u64 compressionDepth fails closed.
    let fixture = make_fixture(&json!({
        "load_session_id": "missing",
        "load_replay": 2,
        "load_compression_depth": "1"
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("compress-string"),
    )
    .await
    .unwrap();
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: outcome.info.id.clone(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::Protocol(_)));
    adapter.shutdown().await;

    // Explicit empty models list on session/load fails closed.
    let fixture = make_fixture(&json!({
        "load_session_id": "missing",
        "load_replay": 2,
        "load_models": {"availableModels": [], "currentModelId": null}
    }));
    let adapter = launch(
        &fixture,
        AdapterPurpose::Chat,
        Some(&fixture.model),
        Some("load-empty-models"),
    )
    .await
    .unwrap();
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: outcome.info.id.clone(),
            directory: fixture.workspace.clone(),
            model: fixture.model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::ModelUnavailable { .. }));
    adapter.shutdown().await;
}

// ---- loopback credential broker test ------------------------------------------------------

async fn read_full_http_request(
    stream: &mut TcpStream,
) -> (String, Vec<(String, String)>, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
        let read = stream.read(&mut chunk).await.unwrap();
        if read == 0 {
            panic!("client closed before headers");
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8(buffer[..header_end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap().to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_owned();
            let value = value.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap();
            }
            headers.push((name, value));
        }
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).await.unwrap();
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    (request_line, headers, body)
}

fn is_peer_close_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrokerResponsePolicy {
    /// Successful forwarded requests must complete strict writes and reads.
    Strict,
    /// Requests expected to be rejected early before reaching upstream
    /// (401/403/400) may observe a peer close/reset while the broker rejects
    /// them; the parsed response must still be complete and correctly framed.
    ExpectEarlyReject,
}

struct BrokerResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn parse_broker_response(response: &[u8]) -> Result<BrokerResponse, String> {
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "broker response missing header terminator".to_owned())?;
    let head = std::str::from_utf8(&response[..split])
        .map_err(|error| format!("broker response headers are not valid UTF-8: {error}"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "broker response missing status line".to_owned())?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("broker response status line malformed: {status_line}"))?
        .parse()
        .map_err(|error| format!("broker response status code invalid: {error}"))?;
    let mut headers_out = Vec::new();
    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_owned();
            let value = value.trim().to_owned();
            let lower = name.to_ascii_lowercase();
            if lower == "transfer-encoding"
                && value
                    .to_ascii_lowercase()
                    .split(',')
                    .any(|coding| coding.trim() == "chunked")
            {
                chunked = true;
            }
            if lower == "content-length" {
                let parsed: usize = value
                    .parse()
                    .map_err(|error| format!("broker response Content-Length invalid: {error}"))?;
                if let Some(previous) = content_length
                    && previous != parsed
                {
                    return Err(format!(
                        "broker response has conflicting Content-Length headers: {previous} vs {parsed}"
                    ));
                }
                content_length = Some(parsed);
            }
            headers_out.push((name, value));
        }
    }
    let raw_body = &response[split + 4..];
    let body = if chunked {
        decode_chunked_body(raw_body)?
    } else if let Some(declared) = content_length {
        if raw_body.len() != declared {
            return Err(format!(
                "broker response body length mismatch: Content-Length declared {declared}, received {}",
                raw_body.len()
            ));
        }
        raw_body.to_vec()
    } else {
        return Err("broker response has neither Content-Length nor chunked framing".to_owned());
    };
    Ok(BrokerResponse {
        status,
        headers: headers_out,
        body,
    })
}

fn decode_chunked_body(mut rest: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoded = Vec::new();
    loop {
        let line_end = rest
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| "chunked response missing chunk size line".to_owned())?;
        let size_line = std::str::from_utf8(&rest[..line_end])
            .map_err(|error| format!("chunked response size line invalid UTF-8: {error}"))?;
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        if size_text.is_empty() {
            return Err("chunked response has empty chunk size".to_owned());
        }
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|error| format!("chunked response chunk size invalid: {error}"))?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            loop {
                if let Some(after) = rest.strip_prefix(b"\r\n") {
                    if !after.is_empty() {
                        return Err("chunked response has bytes after terminal chunk".to_owned());
                    }
                    return Ok(decoded);
                }
                let trailer_end = rest
                    .windows(2)
                    .position(|window| window == b"\r\n")
                    .ok_or_else(|| "chunked response missing terminal CRLF".to_owned())?;
                rest = &rest[trailer_end + 2..];
            }
        }
        let Some(chunk_len) = size.checked_add(2) else {
            return Err(format!(
                "chunked response chunk size overflow: declared {size} bytes"
            ));
        };
        if rest.len() < chunk_len {
            return Err(format!(
                "chunked response chunk truncated: declared {size} bytes, only {} available",
                rest.len()
            ));
        }
        if &rest[size..chunk_len] != b"\r\n" {
            return Err("chunked response missing CRLF after chunk data".to_owned());
        }
        decoded.extend_from_slice(&rest[..size]);
        rest = &rest[chunk_len..];
    }
}

async fn read_broker_response(
    stream: &mut TcpStream,
    policy: BrokerResponsePolicy,
) -> Result<BrokerResponse, String> {
    let mut response = Vec::new();
    match policy {
        BrokerResponsePolicy::Strict => {
            stream
                .read_to_end(&mut response)
                .await
                .map_err(|error| format!("broker response read error: {error}"))?;
        }
        BrokerResponsePolicy::ExpectEarlyReject => {
            let mut chunk = [0u8; 4096];
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(read) => response.extend_from_slice(&chunk[..read]),
                    Err(error) if is_peer_close_error(&error) => break,
                    Err(error) => {
                        return Err(format!("unexpected broker response read error: {error}"));
                    }
                }
            }
        }
    }
    parse_broker_response(&response)
}

async fn broker_client_request_inner(
    base_url: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    policy: BrokerResponsePolicy,
) -> Result<BrokerResponse, String> {
    broker_client_request_line(
        base_url,
        &format!("{method} {path} HTTP/1.1"),
        headers,
        body,
        policy,
    )
    .await
}

async fn broker_client_request_line(
    base_url: &str,
    request_line: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    policy: BrokerResponsePolicy,
) -> Result<BrokerResponse, String> {
    let authority = base_url.trim_start_matches("http://");
    let mut stream = TcpStream::connect(authority)
        .await
        .map_err(|error| format!("broker connect to {authority} failed: {error}"))?;
    let mut request = format!("{request_line}\r\nHost: {authority}\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    // Combine headers and body into one buffer passed to `write_all` so an
    // early-rejecting broker is less likely to respond and close while only
    // the headers have been queued. `write_all` may still issue multiple
    // writes/syscalls; only expected early rejects tolerate a peer close error.
    let mut wire = request.into_bytes();
    wire.extend_from_slice(body);
    match policy {
        BrokerResponsePolicy::Strict => {
            stream
                .write_all(&wire)
                .await
                .map_err(|error| format!("broker request write error: {error}"))?;
            stream
                .flush()
                .await
                .map_err(|error| format!("broker request flush error: {error}"))?;
        }
        BrokerResponsePolicy::ExpectEarlyReject => {
            if let Err(error) = stream.write_all(&wire).await
                && !is_peer_close_error(&error)
            {
                return Err(format!("unexpected broker request write error: {error}"));
            }
            if let Err(error) = stream.flush().await
                && !is_peer_close_error(&error)
            {
                return Err(format!("unexpected broker request flush error: {error}"));
            }
        }
    }
    read_broker_response(&mut stream, policy).await
}

fn unwrap_broker_response(
    result: Result<BrokerResponse, String>,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    match result {
        Ok(response) => (response.status, response.headers, response.body),
        Err(error) => panic!("broker client request failed: {error}"),
    }
}

async fn broker_client_request(
    base_url: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    unwrap_broker_response(
        broker_client_request_inner(
            base_url,
            method,
            path,
            headers,
            body,
            BrokerResponsePolicy::Strict,
        )
        .await,
    )
}

async fn broker_client_request_expecting_early_reject(
    base_url: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    unwrap_broker_response(
        broker_client_request_inner(
            base_url,
            method,
            path,
            headers,
            body,
            BrokerResponsePolicy::ExpectEarlyReject,
        )
        .await,
    )
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

struct BrokerResponseFixture {
    base_url: String,
    server: tokio::task::JoinHandle<Result<(), String>>,
}

async fn serve_broker_response(response: &'static [u8]) -> BrokerResponseFixture {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind fixture listener");
    let authority = listener
        .local_addr()
        .expect("read fixture listener address");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|error| format!("fixture accept failed: {error}"))?;
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let read = stream
                .read(&mut buf)
                .await
                .map_err(|error| format!("fixture request read failed: {error}"))?;
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buf[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        stream
            .write_all(response)
            .await
            .map_err(|error| format!("fixture response write failed: {error}"))?;
        stream
            .flush()
            .await
            .map_err(|error| format!("fixture response flush failed: {error}"))?;
        stream
            .shutdown()
            .await
            .map_err(|error| format!("fixture stream shutdown failed: {error}"))?;
        Ok(())
    });
    BrokerResponseFixture {
        base_url: format!("http://{authority}"),
        server,
    }
}

async fn finish_broker_response_fixture(
    server: tokio::task::JoinHandle<Result<(), String>>,
) -> Result<(), String> {
    match tokio::time::timeout(Duration::from_secs(5), server).await {
        Err(_) => Err("fixture server task timed out".to_owned()),
        Ok(join_result) => {
            join_result.map_err(|error| format!("fixture server task failed: {error}"))?
        }
    }
}

async fn run_single_response_fixture(
    response: &'static [u8],
) -> (Result<BrokerResponse, String>, Result<(), String>) {
    let fixture = serve_broker_response(response).await;
    let client = broker_client_request_inner(
        &fixture.base_url,
        "GET",
        "/models",
        &[],
        b"",
        BrokerResponsePolicy::Strict,
    )
    .await;
    let fixture_result = finish_broker_response_fixture(fixture.server).await;
    (client, fixture_result)
}

#[tokio::test]
async fn broker_client_request_rejects_truncated_responses() {
    // Positive controls: the same fixture must successfully transfer complete
    // 200 responses so the negative assertions below cannot pass because the
    // fixture or client transport is broken.
    for (label, response, expected_body) in [
        (
            "complete Content-Length 200 response",
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"object\":\"list\"}"
                as &[u8],
            b"{\"object\":\"list\"}" as &[u8],
        ),
        (
            "complete chunked 200 response",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nabcd\r\n0\r\n\r\n"
                as &[u8],
            b"abcd" as &[u8],
        ),
    ] {
        let (client, fixture) = run_single_response_fixture(response).await;
        fixture.unwrap_or_else(|error| panic!("{label}: fixture failed: {error}"));
        let parsed = client.unwrap_or_else(|error| panic!("{label}: complete response must parse: {error}"));
        assert_eq!(parsed.status, 200, "{label}: status");
        assert_eq!(parsed.body, expected_body, "{label}: body");
    }

    for (label, response, expected_error) in [
        (
            "complete headers with zero Content-Length body",
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 16\r\nConnection: close\r\n\r\n"
                as &[u8],
            "broker response body length mismatch: Content-Length declared 16, received 0",
        ),
        (
            "complete headers with Content-Length body truncated",
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{\"object\":\"list\"",
            "broker response body length mismatch: Content-Length declared 20, received 16",
        ),
        (
            "chunked response truncated mid-chunk",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\nabcd",
            "chunked response chunk truncated: declared 16 bytes, only 4 available",
        ),
        (
            "chunked response missing terminal chunk",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nabcd\r\n",
            "chunked response missing chunk size line",
        ),
    ] {
        let (client, fixture) = run_single_response_fixture(response).await;
        fixture.unwrap_or_else(|error| panic!("{label}: fixture failed: {error}"));
        match client {
            Ok(parsed) => panic!(
                "{label}: truncated response must fail instead of returning partial success: status {} body {:?}",
                parsed.status, parsed.body
            ),
            Err(error) => assert!(
                error.contains(expected_error),
                "{label}: expected framing error containing {expected_error:?}, got {error:?}"
            ),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_loopback_broker_replaces_authorization_and_redacts_logs() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let observed = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let observed_for_server = Arc::clone(&observed);
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break; };
                    let (line, headers, _body) = read_full_http_request(&mut stream).await;
                    let auth = header_value(&headers, "authorization").map(str::to_owned);
                    observed_for_server.lock().unwrap().push(json!({
                        "line": line,
                        "authorization": auth,
                    }));
                    let path = line.split_whitespace().nth(1).unwrap_or("");
                    if path == "/v1/chat/completions" {
                        let chunk = b"data: {\"choices\":[{\"delta\":{\"content\":\"broker-ok\"}}]}\n\n";
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                            chunk.len(),
                            String::from_utf8_lossy(chunk)
                        );
                        stream.write_all(response.as_bytes()).await.unwrap();
                    } else if path == "/v1/models" {
                        let body = b"{\"object\":\"list\",\"data\":[{\"id\":\"m\"}]}";
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        stream.write_all(response.as_bytes()).await.unwrap();
                        stream.write_all(body).await.unwrap();
                    } else {
                        let body = b"{\"error\":\"not found\"}";
                        let response = format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        stream.write_all(response.as_bytes()).await.unwrap();
                        stream.write_all(body).await.unwrap();
                    }
                    stream.flush().await.unwrap();
                }
            }
        }
    });

    let real_key_marker = "test-broker-real-key-marker-97";
    let placeholder = "clowder-hermes-session-token-0123456789abcdef";
    let upstream_base = format!("http://{upstream_addr}/v1");
    let broker = HermesBroker::start(&upstream_base, real_key_marker, placeholder)
        .await
        .unwrap();
    let base_url = broker.base_url().to_owned();
    assert!(base_url.starts_with("http://127.0.0.1:"));
    let valid_auth = format!("Bearer {placeholder}");

    // Missing/wrong Authorization must return 401 without touching upstream.
    let (status, _, _) = broker_client_request_expecting_early_reject(
        &base_url,
        "POST",
        "/chat/completions",
        &[("Content-Type", "application/json")],
        br#"{"model":"m","stream":true,"messages":[]}"#,
    )
    .await;
    assert_eq!(status, 401);
    let (status, _, _) = broker_client_request_expecting_early_reject(
        &base_url,
        "POST",
        "/chat/completions",
        &[
            ("Authorization", "Bearer wrong-token"),
            ("Content-Type", "application/json"),
        ],
        br#"{"model":"m","stream":true,"messages":[]}"#,
    )
    .await;
    assert_eq!(status, 401);

    // Path traversal, forbidden method, query/encoded escapes are rejected and
    // never reach upstream even with the valid session token.
    for (method, path) in [
        ("GET", "/../admin"),
        ("DELETE", "/models"),
        ("GET", "/models?escape=1"),
        ("GET", "/models/%2e%2e/admin"),
    ] {
        let (status, _, _) = broker_client_request_expecting_early_reject(
            &base_url,
            method,
            path,
            &[("Authorization", &valid_auth)],
            b"",
        )
        .await;
        assert!(
            status == 403 || status == 400,
            "{method} {path} must be rejected, got {status}"
        );
    }

    // Valid D3/prefix-compatible requests are forwarded with real auth.
    let (status, _, body) = broker_client_request(
        &base_url,
        "POST",
        "/chat/completions",
        &[
            ("Authorization", &valid_auth),
            ("Content-Type", "application/json"),
        ],
        br#"{"model":"m","stream":true,"messages":[]}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("broker-ok"));
    let (status, _, body) = broker_client_request(
        &base_url,
        "GET",
        "/models",
        &[("Authorization", &valid_auth)],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("\"id\":\"m\""));
    for path in [
        "/api/v1/models",
        "/api/tags",
        "/v1/props",
        "/props",
        "/version",
    ] {
        let (status, _, _) = broker_client_request(
            &base_url,
            "GET",
            path,
            &[("Authorization", &valid_auth)],
            b"",
        )
        .await;
        assert_eq!(status, 404, "{path} probe must be forwarded and return 404");
    }
    let (status, _, _) = broker_client_request(
        &base_url,
        "GET",
        "/v1/models",
        &[("Authorization", &valid_auth)],
        b"",
    )
    .await;
    assert_eq!(status, 200);

    let _ = stop_tx.send(());
    server.await.unwrap();
    let observed = observed.lock().unwrap().clone();
    assert_eq!(
        observed.len(),
        8,
        "rejected requests must not touch upstream"
    );
    let expected_lines = [
        "POST /v1/chat/completions HTTP/1.1",
        "GET /v1/models HTTP/1.1",
        "GET /v1/api/v1/models HTTP/1.1",
        "GET /v1/api/tags HTTP/1.1",
        "GET /v1/props HTTP/1.1",
        "GET /v1/props HTTP/1.1",
        "GET /v1/version HTTP/1.1",
        "GET /v1/models HTTP/1.1",
    ];
    for (index, expected) in expected_lines.iter().enumerate() {
        assert_eq!(observed[index]["line"], json!(expected));
        assert_eq!(
            observed[index]["authorization"],
            json!(format!("Bearer {real_key_marker}"))
        );
    }

    let records = broker.records();
    assert_eq!(records.len(), 14);
    assert_eq!(
        records
            .iter()
            .filter(|record| record.status == Some(401))
            .count(),
        2
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| record.status == Some(403))
            .count(),
        4
    );
    assert!(records[6].stream);
    assert!(records[6].client_auth_present);
    assert!(records[6].client_auth_matches_placeholder);
    assert!(!records[6].client_auth_contains_real_key);
    let rendered = format!("{records:?}");
    assert!(!rendered.contains(real_key_marker));
    assert!(!rendered.contains(placeholder));
    assert!(!rendered.contains("wrong-token"));
    assert!(!rendered.contains("127.0.0.1"));
    assert!(!rendered.contains("localhost"));
    assert!(!rendered.contains("prompt_tokens"));
    broker.stop().await;
    let connect = TcpStream::connect(base_url.trim_start_matches("http://")).await;
    assert!(connect.is_err(), "broker listener must close on stop");
}

#[tokio::test]
async fn hermes_loopback_broker_rejects_invalid_request_lines_before_forwarding() {
    let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let origin = format!("http://{}", upstream.local_addr().unwrap());
    let broker = HermesBroker::start(&origin, "fixture-upstream", "fixture-session")
        .await
        .unwrap();
    for (case, line, expected) in [
        ("lowercase", "get /models HTTP/1.1", 403),
        ("mixed case", "Post /models HTTP/1.1", 403),
        ("unknown method", "DELETE /models HTTP/1.1", 403),
        ("extra token", "GET /models fixture-private HTTP/1.1", 400),
        ("missing version", "GET /models", 400),
        ("wrong version", "GET /models HTTP/1.0", 400),
        ("malformed version", "GET /models http/1.1", 400),
        ("tab separator", "GET\t/models HTTP/1.1", 400),
        ("Unicode separator", "GET\u{a0}/models HTTP/1.1", 400),
        ("extra space", "GET  /models HTTP/1.1", 400),
        ("leading space", " GET /models HTTP/1.1", 400),
        ("trailing space", "GET /models HTTP/1.1 ", 400),
        ("bare newline", "GET\n/models HTTP/1.1", 400),
        ("bad method token", "G@T /models HTTP/1.1", 400),
        ("missing target", "GET  HTTP/1.1", 400),
    ] {
        let (status, _, body) = tokio::select! {
            biased;
            _ = upstream.accept() => panic!("{case}: rejected request reached upstream"),
            response = broker_client_request_line(
                broker.base_url(),
                line,
                &[("Authorization", "Bearer fixture-session"), ("Expect", "100-continue")],
                b"",
                BrokerResponsePolicy::ExpectEarlyReject,
            ) => unwrap_broker_response(response),
        };
        assert_eq!(status, expected, "{case}");
        assert_eq!(body, b"{}", "{case}");
    }
    let records = broker.records();
    assert_eq!(records.len(), 3, "malformed request lines are not recorded");
    assert!(records.iter().all(|record| {
        record.status == Some(403)
            && record.path == "/models"
            && record.error == Some("forbidden_method")
    }));
    let rendered = format!("{records:?}");
    for marker in ["fixture-session", "fixture-upstream", "fixture-private"] {
        assert!(
            !rendered.contains(marker),
            "broker observation leaked test data"
        );
    }
    broker.stop().await;
}

#[tokio::test]
async fn hermes_loopback_broker_strips_queries_from_rejected_request_records() {
    let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let origin = format!("http://{}", upstream.local_addr().unwrap());
    let broker = HermesBroker::start(&origin, "fixture-upstream", "fixture-session")
        .await
        .unwrap();
    for (auth, status, error) in [
        (&[][..], 401, "unauthorized"),
        (
            &[("Authorization", "Bearer fixture-session")][..],
            403,
            "forbidden_path",
        ),
    ] {
        let (actual, _, body) = tokio::select! {
            biased;
            _ = upstream.accept() => panic!("rejected query reached upstream"),
            response = broker_client_request_expecting_early_reject(
                broker.base_url(),
                "GET",
                "/models?api_key=fixture-session&other=fixture-upstream",
                auth,
                b"",
            ) => response,
        };
        assert_eq!(actual, status);
        assert_eq!(body, b"{}");
        let records = broker.records();
        let record = records.last().unwrap();
        assert_eq!(record.status, Some(status));
        assert_eq!(record.error, Some(error));
        assert!(
            record.path == "/models",
            "rejected path must omit the query ({status})"
        );
    }
    let records = broker.records();
    assert_eq!(records.len(), 2);
    let rendered = format!("{records:?}");
    for marker in ["?", "api_key", "fixture-session", "fixture-upstream"] {
        assert!(
            !rendered.contains(marker),
            "broker observation leaked query data"
        );
    }
    broker.stop().await;
}

#[tokio::test]
async fn hermes_loopback_broker_rebinds_preferred_port_for_restart() {
    async fn assert_serving(broker: &HermesBroker) {
        let probe = broker_client_request_expecting_early_reject(
            broker.base_url(),
            "GET",
            "/models",
            &[],
            b"",
        );
        let (status, _, _) = tokio::time::timeout(Duration::from_secs(3), probe)
            .await
            .expect("broker must respond");
        assert_eq!(status, 401);
        assert_eq!(broker.records().len(), 1);
    }

    let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let origin = format!("http://{}", upstream.local_addr().unwrap());

    // Keep the port out of concurrent bind(0) allocations across stop/start.
    // This socket never listens. SO_REUSEADDR permits an explicit broker bind.
    let reservation = tokio::net::TcpSocket::new_v4().unwrap();
    reservation.set_reuseaddr(true).unwrap();
    reservation.bind(([127, 0, 0, 1], 0).into()).unwrap();
    let addr = reservation.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let start = || {
        HermesBroker::start_with_preferred_port(
            &origin,
            "fixture-upstream",
            "fixture-session",
            Some(addr.port()),
        )
    };
    let first = start().await.unwrap();
    assert_eq!(first.base_url(), base_url);
    assert_serving(&first).await;

    // A second fixture must fall back while the original listener is active.
    let concurrent = start().await.unwrap();
    assert_ne!(concurrent.base_url(), base_url);
    first.stop().await;
    assert_eq!(
        TcpStream::connect(addr)
            .await
            .expect_err("first broker listener must be closed before rebinding")
            .kind(),
        std::io::ErrorKind::ConnectionRefused
    );
    let second = start().await.unwrap();
    assert_eq!(second.base_url(), base_url);
    assert_serving(&second).await;
    assert_serving(&concurrent).await;
    second.stop().await;
    concurrent.stop().await;
}

// ---- real Hermes test (ignored; requires real hermes-acp + LITELLM env) ------------------

fn env_or_blocked(name: &str) -> String {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => value,
        _ => panic!("BLOCKED: required real Hermes environment {name} is not set"),
    }
}

#[cfg(unix)]
fn scan_files_for(needle: &str, root: &Path) -> bool {
    fn visit(needle: &str, path: &Path) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if meta.file_type().is_symlink() {
            return false;
        }
        if meta.is_dir() {
            let Ok(entries) = std::fs::read_dir(path) else {
                return false;
            };
            for entry in entries.flatten() {
                if visit(needle, &entry.path()) {
                    return true;
                }
            }
            return false;
        }
        if !meta.is_file() || meta.len() > 20 * 1024 * 1024 {
            return false;
        }
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        bytes
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }
    visit(needle, root)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires real hermes-acp 1.0.0 and controlled LITELLM_BASE_URL/LITELLM_API_KEY"]
async fn hermes_real_two_turns_emit_end_turn_in_order() {
    let home = PathBuf::from(env_or_blocked("HOME"));
    let binary = std::env::var("HERMES_ACP_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join(".local").join("bin").join("hermes-acp"));
    if !binary.is_file() {
        panic!("BLOCKED: real hermes-acp binary is unavailable");
    }
    let installs = match std::env::var("HERMES_INSTALLS_SOURCE") {
        Ok(path) => PathBuf::from(path),
        Err(_) => home.join(".hermes").join("installs"),
    };
    let installs = std::fs::canonicalize(&installs)
        .unwrap_or_else(|_| panic!("BLOCKED: real Hermes installs source is unavailable"));
    let base_url = env_or_blocked("LITELLM_BASE_URL");
    let api_key = env_or_blocked("LITELLM_API_KEY");
    let upstream_host = url::Url::parse(&base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .expect("BLOCKED: LITELLM_BASE_URL is not a valid URL");

    let model_id = match std::env::var("CLOWDER_HERMES_TEST_MODEL") {
        Ok(value) if !value.trim().is_empty() => {
            if value.contains(':') {
                value
            } else {
                format!("custom:{value}")
            }
        }
        _ => "custom:kimi--kimi-for-coding".to_owned(),
    };
    let raw_model = model_id.strip_prefix("custom:").unwrap_or(&model_id);

    let work = temp_workdir();
    let workspace = work.path().join("workspace");
    let other_workspace = work.path().join("other-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&other_workspace).unwrap();
    let workspace = std::fs::canonicalize(&workspace).unwrap();
    let other_workspace = std::fs::canonicalize(&other_workspace).unwrap();
    let config_source = work.path().join("config.yaml");
    std::fs::write(&config_source, format!("model:\n  default: {raw_model}\n")).unwrap();
    let config_source = std::fs::canonicalize(&config_source).unwrap();
    let root = work.path().join("instance-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let def = InstanceDef {
        id: "hm-real".into(),
        tool: "hermes".into(),
        binary,
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: vec![
            ConfigSource {
                kind: ConfigSourceKind::HermesConfigReadOnly,
                path: Some(config_source),
                endpoint: None,
            },
            ConfigSource {
                kind: ConfigSourceKind::HermesInstallsReadOnlyLink,
                path: Some(installs.clone()),
                endpoint: None,
            },
        ],
        root: root.clone(),
        allowed_directories: vec![workspace.clone(), other_workspace.clone()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(current_system_account().unwrap()),
    };
    let model = ModelSelection::new("hermes", model_id, "default");
    let factory = clowder_daemon::acp::HermesStubFactory;
    let options = AdapterLaunchOptions::default();
    let adapter = factory
        .launch(AdapterLaunchRequest {
            def: &def,
            purpose: AdapterPurpose::Chat,
            model: Some(&model),
            session_id: Some("real-hermes-session"),
            launch_options: &options,
        })
        .await
        .expect("real hermes initialize");
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: workspace.clone(),
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .expect("real hermes session/new");
    let session_id = outcome.info.id.clone();
    assert!(!session_id.is_empty());
    let caps = outcome.capabilities.expect("real hermes capabilities");
    assert_eq!(caps.interactions, vec!["permission".to_owned()]);
    assert!(!caps.interactions.iter().any(|kind| kind == "question"));
    assert!(caps.supports_interrupt);
    assert!(caps.supports_history_replay);
    assert!(!caps.supports_permission_reject_message);
    assert!(caps.supports_config_options);

    // Missing sessionId on real session/load binds to the requested id.
    let loaded = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: session_id.clone(),
            directory: workspace.clone(),
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .expect("real hermes session/load");
    assert!(loaded.is_some());

    let mut first = adapter
        .open_turn(
            &session_id,
            TurnRequest {
                bot_prompt: None,
                text: "Reply with exactly the single word alpha.".into(),
                model: model.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .expect("open real turn 1");
    let first_events = collect_turn_events(&mut first).await;
    let first_ended = first_events
        .iter()
        .position(|event| matches!(event, AdapterEvent::TextEnded { .. }))
        .expect("turn 1 TextEnded");
    let first_terminal = first_events
        .iter()
        .position(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
        .expect("turn 1 succeeded");
    assert!(
        first_ended < first_terminal,
        "TextEnded must precede terminal"
    );
    assert!(
        first_events[..first_ended]
            .iter()
            .any(|event| matches!(event, AdapterEvent::TextDelta { .. }))
    );
    let first_text = first_events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::TextEnded { text, .. } => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    assert!(
        first_text.to_ascii_lowercase().contains("alpha"),
        "unexpected first response"
    );
    assert_eq!(first.terminal(), Some(&TurnStatus::Succeeded));

    let mut second = adapter
        .open_turn(
            &session_id,
            TurnRequest {
                bot_prompt: None,
                text: "In my previous message I asked you to reply with a single word. Reply with just that word.".into(),
                model: model.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .expect("open real turn 2");
    let second_events = collect_turn_events(&mut second).await;
    let second_ended = second_events
        .iter()
        .position(|event| matches!(event, AdapterEvent::TextEnded { .. }))
        .expect("turn 2 TextEnded");
    let second_terminal = second_events
        .iter()
        .position(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
        .expect("turn 2 succeeded");
    assert!(second_ended < second_terminal);
    let second_text = second_events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::TextEnded { text, .. } => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    assert!(
        second_text.to_ascii_lowercase().contains("alpha"),
        "second turn must recall the first word"
    );

    // Real persisted session/load emits replay and keeps the requested id.
    let loaded_after = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: session_id.clone(),
            directory: workspace.clone(),
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .expect("real session/load with replay");
    assert!(loaded_after.is_some());

    // Cross cwd is rejected before load.
    let error = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: session_id.clone(),
            directory: other_workspace.clone(),
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, AdapterError::SessionBindingChanged(_)));

    let hermes_home = find_hermes_home(&root);
    let config_text = std::fs::read_to_string(hermes_home.join("config.yaml")).unwrap();
    let placeholder_line = config_text
        .lines()
        .find_map(|line| line.trim().strip_prefix("api_key: "))
        .expect("real isolated config api_key");
    assert_ne!(placeholder_line, HERMES_DUMMY_API_KEY);
    assert_eq!(
        placeholder_line
            .strip_prefix("clowder-hermes-")
            .map(str::len),
        Some(64)
    );
    assert!(!config_text.contains(&api_key));
    assert!(!config_text.contains(&upstream_host));
    assert!(!hermes_home.join(".env").exists());
    assert!(!hermes_home.join("auth.json").exists());
    assert!(!hermes_home.join("credentials").exists());
    assert!(!scan_files_for(&api_key, &hermes_home));
    assert!(!scan_files_for(&upstream_host, &hermes_home));

    tokio::time::timeout(Duration::from_secs(15), adapter.shutdown())
        .await
        .expect("bounded real hermes shutdown");
    assert!(
        find_hermes_home_processes(&hermes_home).is_empty(),
        "real hermes gateway/descendants must be cleaned after shutdown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires real hermes-acp 1.0.0 and controlled LITELLM_BASE_URL/LITELLM_API_KEY"]
async fn hermes_real_restart_reuses_placeholder_and_resumes_session() {
    let home = PathBuf::from(env_or_blocked("HOME"));
    let binary = std::env::var("HERMES_ACP_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join(".local").join("bin").join("hermes-acp"));
    if !binary.is_file() {
        panic!("BLOCKED: real hermes-acp binary is unavailable");
    }
    let installs = match std::env::var("HERMES_INSTALLS_SOURCE") {
        Ok(path) => PathBuf::from(path),
        Err(_) => home.join(".hermes").join("installs"),
    };
    let installs = std::fs::canonicalize(&installs)
        .unwrap_or_else(|_| panic!("BLOCKED: real Hermes installs source is unavailable"));
    let base_url = env_or_blocked("LITELLM_BASE_URL");
    let api_key = env_or_blocked("LITELLM_API_KEY");
    let upstream_host = url::Url::parse(&base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .expect("BLOCKED: LITELLM_BASE_URL is not a valid URL");
    let model_id = match std::env::var("CLOWDER_HERMES_TEST_MODEL") {
        Ok(value) if !value.trim().is_empty() => {
            if value.contains(':') {
                value
            } else {
                format!("custom:{value}")
            }
        }
        _ => "custom:kimi--kimi-for-coding".to_owned(),
    };
    let raw_model = model_id.strip_prefix("custom:").unwrap_or(&model_id);

    let work = temp_workdir();
    let workspace = work.path().join("workspace");
    let other_workspace = work.path().join("other-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&other_workspace).unwrap();
    let workspace = std::fs::canonicalize(&workspace).unwrap();
    let other_workspace = std::fs::canonicalize(&other_workspace).unwrap();
    let config_source = work.path().join("config.yaml");
    std::fs::write(&config_source, format!("model:\n  default: {raw_model}\n")).unwrap();
    let config_source = std::fs::canonicalize(&config_source).unwrap();
    let root = work.path().join("instance-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let def = InstanceDef {
        id: "hm-real-restart".into(),
        tool: "hermes".into(),
        binary,
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: vec![
            ConfigSource {
                kind: ConfigSourceKind::HermesConfigReadOnly,
                path: Some(config_source),
                endpoint: None,
            },
            ConfigSource {
                kind: ConfigSourceKind::HermesInstallsReadOnlyLink,
                path: Some(installs.clone()),
                endpoint: None,
            },
        ],
        root: root.clone(),
        allowed_directories: vec![workspace.clone(), other_workspace.clone()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(current_system_account().unwrap()),
    };
    let model = ModelSelection::new("hermes", model_id, "default");
    let factory = clowder_daemon::acp::HermesStubFactory;
    let options = AdapterLaunchOptions::default();
    let adapter = factory
        .launch(AdapterLaunchRequest {
            def: &def,
            purpose: AdapterPurpose::Chat,
            model: Some(&model),
            session_id: Some("real-hermes-restart-session"),
            launch_options: &options,
        })
        .await
        .expect("real hermes initialize before restart");
    let outcome = adapter
        .create_session(SessionCreateRequest {
            directory: workspace.clone(),
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .expect("real hermes session/new before restart");
    let session_id = outcome.info.id.clone();
    let mut first = adapter
        .open_turn(
            &session_id,
            TurnRequest {
                bot_prompt: None,
                text: "Reply with exactly the single word alpha.".into(),
                model: model.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .expect("open real turn before restart");
    let first_events = collect_turn_events(&mut first).await;
    let first_text = first_events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::TextEnded { text, .. } => Some(text.clone()),
            _ => None,
        })
        .expect("turn before restart TextEnded");
    assert!(
        first_text.to_ascii_lowercase().contains("alpha"),
        "unexpected first response"
    );
    assert_eq!(first.terminal(), Some(&TurnStatus::Succeeded));
    let hermes_home = find_hermes_home(&root);
    let first_placeholder = read_isolated_api_key(&hermes_home);
    assert_random_placeholder(&first_placeholder);
    tokio::time::timeout(Duration::from_secs(15), adapter.shutdown())
        .await
        .expect("bounded real hermes shutdown before restart");
    assert!(
        find_hermes_home_processes(&hermes_home).is_empty(),
        "real hermes gateway must be cleaned before restart"
    );

    // Simulated gen=2: a fresh adapter process/broker reopens the same
    // isolated home and must keep the placeholder bound to the session.
    let adapter = factory
        .launch(AdapterLaunchRequest {
            def: &def,
            purpose: AdapterPurpose::Chat,
            model: Some(&model),
            session_id: Some("real-hermes-restart-session"),
            launch_options: &options,
        })
        .await
        .expect("real hermes initialize after restart");
    let second_placeholder = read_isolated_api_key(&hermes_home);
    assert_eq!(second_placeholder, first_placeholder);
    let config_text = std::fs::read_to_string(hermes_home.join("config.yaml")).unwrap();
    assert!(!config_text.contains(&api_key));
    assert!(!config_text.contains(&upstream_host));
    assert!(!scan_files_for(&api_key, &hermes_home));
    let loaded = adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: session_id.clone(),
            directory: workspace.clone(),
            model: model.clone(),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .expect("real hermes adopts existing session after restart");
    assert!(loaded.is_some());
    let mut second = adapter
        .open_turn(
            &session_id,
            TurnRequest {
                bot_prompt: None,
                text: "In my previous message I asked you to reply with a single word. Reply with just that word.".into(),
                model: model.clone(),
                effort: None,
                config_options: Vec::new(),
            },
        )
        .await
        .expect("open real turn after restart");
    let second_events = collect_turn_events(&mut second).await;
    let second_ended = second_events
        .iter()
        .position(|event| matches!(event, AdapterEvent::TextEnded { .. }))
        .expect("turn after restart TextEnded");
    let second_terminal = second_events
        .iter()
        .position(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
        .expect("turn after restart succeeded");
    assert!(second_ended < second_terminal);
    let second_text = second_events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::TextEnded { text, .. } => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    assert!(
        second_text.to_ascii_lowercase().contains("alpha"),
        "turn after restart must recall the first word"
    );
    assert_eq!(second.terminal(), Some(&TurnStatus::Succeeded));
    tokio::time::timeout(Duration::from_secs(15), adapter.shutdown())
        .await
        .expect("bounded real hermes shutdown after restart");
    assert!(
        find_hermes_home_processes(&hermes_home).is_empty(),
        "real hermes gateway/descendants must be cleaned after restart"
    );
    assert!(!scan_files_for(&upstream_host, &hermes_home));
}

#[path = "support/bot_prompt.rs"]
mod bot_prompt;

#[tokio::test]
async fn hermes_bot_prompt_reaches_acp_once() {
    let fixture = make_fixture(&json!({"replay_turns": true}));
    bot_prompt::exercise(
        fixture.def,
        &fixture.workspace,
        "custom:fake-model",
        "default",
    )
    .await;
    let log = read_log(&fixture.log_path);
    bot_prompt::assert_inputs(
        log.iter()
            .filter(|f| f["method"] == "session/prompt")
            .map(|f| {
                let parts = f["params"]["prompt"].as_array().unwrap();
                assert_eq!(parts.len(), 1);
                assert_eq!(parts[0]["type"], "text");
                parts[0]["text"].clone()
            })
            .collect(),
    );
}

#[cfg(target_os = "linux")]
mod bot_memory {
    use super::*;
    use clowder_daemon::targets::TargetRegistry;
    use clowder_protocol::{TARGET_ACTION_CHECK_DIRECTORY, TARGET_REQUEST_TYPE, TargetRequest};
    use std::os::unix::fs::PermissionsExt;

    fn fixture(version: &str) -> Fixture {
        let mut fixture = make_fixture(&json!({
            "initialize_result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "hermes-agent", "version": version},
                "agentCapabilities": {"loadSession": true},
            },
            "load_replay": 2,
        }));
        std::fs::write(&fixture.script, format!("#!{PYTHON}\n{FAKE_HERMES}")).unwrap();
        std::fs::set_permissions(&fixture.script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let scenario = fixture.script.parent().unwrap().join("fake-scenario.json");
        let mut data: Value = serde_json::from_slice(&std::fs::read(&scenario).unwrap()).unwrap();
        data["memory_report"] = json!(true);
        data["list_sessions"] = json!([{"sessionId":"fake-session-1","cwd":fixture.workspace}]);
        std::fs::write(scenario, data.to_string()).unwrap();
        fixture.def.binary = fixture.script.clone();
        fixture.def.args = vec!["acp".into()];
        fixture
    }

    fn check(fixture: &Fixture) -> TargetRequest {
        TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_memory".into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some(fixture.def.id.clone()),
            directory: Some(fixture.workspace.to_str().unwrap().into()),
            expected_system_account: Some(account()),
        }
    }

    fn mount_supported() -> bool {
        Command::new("/usr/bin/bwrap")
            .args([
                "--unshare-pid",
                "--bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--",
                "/usr/bin/true",
            ])
            .env_clear()
            .status()
            .is_ok_and(|s| s.success())
    }

    #[tokio::test]
    async fn directory_proof_requires_supported_agent_and_current_launch_configuration() {
        let supported = mount_supported();
        for version in ["unknown", "1.0.1", "1.0.0"] {
            let f = fixture(version);
            let mut registry = TargetRegistry::new("env_pair", account(), vec![f.def.clone()]);
            let response = registry.handle_shared(check(&f)).await;
            assert!(response.ok, "{:?}", response.error);
            assert_eq!(
                response.bot_memory_proof.is_some(),
                supported && version == "1.0.0"
            );
            if let Some(proof) = response.bot_memory_proof {
                assert_eq!(proof.len(), 64);
                assert_eq!(
                    registry.handle_shared(check(&f)).await.bot_memory_proof,
                    Some(proof)
                );
                let config = f.def.config_sources[0].path.as_ref().unwrap();
                std::fs::write(config, "model:\n  default: different\n").unwrap();
                assert!(
                    registry
                        .handle_shared(check(&f))
                        .await
                        .bot_memory_proof
                        .is_none()
                );
            }
            registry.shutdown().await;
        }
    }

    use clowder_daemon::chat::ChatService;
    use clowder_protocol::{BotMemory, BotMemoryMode, CHAT_SUBMIT_TYPE, ChatSubmit};

    async fn submit(chat: &Arc<ChatService>, request: ChatSubmit) -> Value {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
        tokio::time::timeout(
            Duration::from_secs(10),
            chat.clone().handle_submit(request, tx),
        )
        .await
        .unwrap();
        while let Ok(frame) = rx.try_recv() {
            let value: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if value["type"] == "chat_ack" {
                return value;
            }
        }
        panic!("missing ack");
    }

    #[tokio::test]
    async fn chat_binds_only_memories_and_keeps_mode_and_scope_across_restart() {
        let f = fixture("1.0.0");
        let mut registry = TargetRegistry::new("env_pair", account(), vec![f.def.clone()]);
        let proof = registry.handle_shared(check(&f)).await.bot_memory_proof;
        registry.shutdown().await;
        let state = f.workspace.parent().unwrap().join("chat");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let open = || {
            Arc::new(ChatService::new("env_pair", account(), vec![f.def.clone()], &state).unwrap())
        };
        let chat = open();
        let mut request = ChatSubmit {
            bot_memory: Some(BotMemory {
                mode: BotMemoryMode::Native,
                scope: "a".repeat(64),
                proof: proof.clone().unwrap_or_else(|| "b".repeat(64)),
            }),
            delegation_generation: None,
            bot_prompt: None,
            message_type: CHAT_SUBMIT_TYPE.into(),
            request_id: "req_bot_memory_save".into(),
            session_id: "clw_ses_memory_0".into(),
            environment_id: "env_pair".into(),
            instance_id: f.def.id.clone(),
            directory: f.workspace.to_str().unwrap().into(),
            expected_system_account: Some(account()),
            allow_create_session: true,
            provider_id: "hermes".into(),
            model_id: "custom:fake-model".into(),
            variant: "default".into(),
            text: "save".into(),
            references: vec![],
        };
        let mut stale = request.clone();
        stale.request_id = "req_bot_memory_stale".into();
        stale.bot_memory.as_mut().unwrap().proof = "0".repeat(64);
        assert_eq!(submit(&chat, stale).await["ok"], false);
        let first = submit(&chat, request.clone()).await;
        if !mount_supported() {
            assert_eq!(first["ok"], false);
            assert!(proof.is_none());
            chat.shutdown().await;
            return;
        }
        assert_eq!(first["ok"], true, "{first}");
        let mut drifted = request.clone();
        drifted.bot_memory = None;
        assert_eq!(
            submit(&chat, drifted.clone()).await["error"],
            "request_conflict"
        );
        drifted.request_id = "req_bot_memory_dropped".into();
        assert_eq!(submit(&chat, drifted).await["error"], "session_mismatch");
        let mut switched = request.clone();
        switched.request_id = "req_bot_memory_switched".into();
        switched.bot_memory.as_mut().unwrap().mode = BotMemoryMode::Off;
        assert_eq!(submit(&chat, switched).await["error"], "session_mismatch");
        request.text = "read".into();
        for (i, (scope, mode)) in [
            ("b", BotMemoryMode::Native),
            ("a", BotMemoryMode::Off),
            ("a", BotMemoryMode::Native),
        ]
        .into_iter()
        .enumerate()
        {
            let mut next = request.clone();
            next.request_id = format!("req_bot_memory_read_{i}");
            next.session_id = format!("clw_ses_read_{i}");
            next.bot_memory.as_mut().unwrap().mode = mode;
            next.bot_memory.as_mut().unwrap().scope = scope.repeat(64);
            assert_eq!(submit(&chat, next).await["ok"], true);
        }
        chat.shutdown().await;
        drop(chat);
        let restarted = open();
        // An uncertain turn must reattach to this home's existing ACP session.
        // The fake advertises replay but cannot prove the turn's terminal status.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        restarted.attach_outbound_with_server_generation(tx.clone(), Some(2));
        let offset = read_log(&f.log_path).len();
        restarted
            .handle_sync_request(
                clowder_protocol::ChatSyncRequest {
                    message_type: clowder_protocol::CHAT_SYNC_REQUEST_TYPE.into(),
                    environment_id: request.environment_id.clone(),
                    expected_system_account: account(),
                    connection_generation: 2,
                    sync_round_id: None,
                    chunk_index: None,
                    chunk_count: None,
                    final_chunk: None,
                    sessions: vec![clowder_protocol::ChatSyncSessionCursor {
                        session_id: request.session_id.clone(),
                        last_daemon_seq: 0,
                        active_request_id: None,
                        unverified_request_id: Some(request.request_id.clone()),
                        has_accepted_request: true,
                    }],
                },
                tx,
            )
            .await;
        let done = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|frame| serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap())
            .find(|frame| frame["type"] == "chat_sync_done")
            .unwrap();
        assert_eq!(done["sessions"][0]["state"], "needs_verification");
        let log = read_log(&f.log_path);
        assert!(log[offset..].iter().any(|e| e["method"] == "session/load"));
        assert!(!log[offset..].iter().any(|e| e["method"] == "session/new"));
        request.allow_create_session = false;
        request.request_id = "req_bot_memory_drifted".into();
        let mut drifted = request.clone();
        drifted.bot_memory.as_mut().unwrap().scope = "b".repeat(64);
        assert_eq!(
            submit(&restarted, drifted).await["error"],
            "session_mismatch"
        );
        request.request_id = "req_bot_memory_resumed".into();
        let resumed = submit(&restarted, request.clone()).await;
        assert_eq!(resumed["ok"], true, "{resumed}");
        // A stale or mis-restored note must not be followed into another scope.
        let root = f.root.join("hermes-memories");
        let note = root.join("a".repeat(64)).join("MEMORY.md");
        std::os::unix::fs::symlink(note, root.join("b".repeat(64)).join("USER.md")).unwrap();
        request.request_id = "req_bot_memory_linked".into();
        request.session_id = "clw_ses_linked".into();
        request.allow_create_session = true;
        request.bot_memory.as_mut().unwrap().scope = "b".repeat(64);
        assert_eq!(submit(&restarted, request.clone()).await["ok"], false);
        // Hermes otherwise silently treats unreadable or malformed notes as empty.
        request.bot_memory.as_mut().unwrap().scope = "a".repeat(64);
        let store = root.join("a".repeat(64));
        for (i, (name, permissions, contents)) in [
            ("USER.md", 0o000, b"private".as_slice()),
            ("USER.md", 0o600, b"\xff"),
            ("MEMORY.md.lock", 0o400, b"lock"),
        ]
        .into_iter()
        .enumerate()
        {
            let path = store.join(name);
            std::fs::write(&path, contents).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(permissions)).unwrap();
            request.request_id = format!("req_bot_memory_invalid_{i}");
            request.session_id = format!("clw_ses_invalid_{i}");
            assert_eq!(submit(&restarted, request.clone()).await["ok"], false);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), contents);
            std::fs::remove_file(path).unwrap();
        }
        // A fresh launch must still match the ACP version behind the proof.
        let changed = json!({"initialize_result": {"protocolVersion": 1,
            "agentInfo": {"name":"hermes-agent","version":"unknown"}}});
        std::fs::write(
            f.script.parent().unwrap().join("fake-scenario.json"),
            changed.to_string(),
        )
        .unwrap();
        request.request_id = "req_bot_memory_changed".into();
        request.session_id = "clw_ses_changed".into();
        request.bot_memory.as_mut().unwrap().scope = "a".repeat(64);
        assert_eq!(submit(&restarted, request).await["ok"], false);
        restarted.shutdown().await;
        let reports = read_log(&f.log_path)
            .into_iter()
            .filter(|r| r.get("memory").is_some())
            .collect::<Vec<_>>();
        assert_eq!(
            reports
                .iter()
                .map(|r| r["memory"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["", "", "", "marker", "marker"]
        );
        assert_ne!(reports[0]["home"], reports[3]["home"]);
        assert_eq!(reports[0]["home"], reports[4]["home"]);
        for (i, r) in reports.iter().enumerate() {
            let on = i != 2;
            assert_eq!(
                r["flags"],
                json!([
                    format!("  memory_enabled: {on}"),
                    format!("  user_profile_enabled: {on}"),
                    "  provider: \"\""
                ])
            );
            let home = Path::new(r["home"].as_str().unwrap());
            assert!(!home.join("memories").is_symlink());
            assert!(!home.join("memories/MEMORY.md").exists());
            assert!(find_hermes_home_processes(home).is_empty());
        }
    }
}
