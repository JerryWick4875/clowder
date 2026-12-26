//! Tests for Codex 0.179.0 two-phase interrupt and bounded process cleanup (#109).
//!
//! Protocol ordering, ACK shapes, natural-terminal races, generation/handle
//! gating and single terminal events run over a deterministic in-memory
//! transport. Descendant tree, cross-pgid, `/proc` parsing, zombie handling,
//! SIGTERM -> bounded wait -> SIGKILL -> rescan and residual handling use real
//! controlled helper processes with temporary 0700 directories and no real
//! credentials. Real `codex-cli 0.179.0` R&P is executed separately.

use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use clowder_daemon::adapter::{
    AdapterFuture, AdapterTurn, AgentAdapter, SessionAdoptRequest, SessionCreateRequest,
    TurnRequest,
};
use clowder_daemon::codex::{
    CodexAdapter, CodexClientError, CodexInstanceConfig, CodexTransport, codex_capabilities,
};
use clowder_daemon::opencode::{
    AdapterError, AdapterEvent, ModelSelection, PermissionDecision, TurnStatus,
};
use serde_json::{Value, json};
use tempfile::TempDir;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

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

// ---------------------------------------------------------------------------
// Deterministic protocol transport with optional real leader process
// ---------------------------------------------------------------------------

struct LeaderGuard {
    pid: u32,
    child: Mutex<Option<Child>>,
}

impl LeaderGuard {
    fn spawn(script: &Path, spec: &str, dir: &Path, env_root: Option<&Path>) -> Arc<Self> {
        let mut cmd = Command::new("python3");
        cmd.arg(script)
            .arg(spec)
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(root) = env_root {
            // Descendants inherit controlled session paths below the adapter's
            // owned session root, matching the real app-server environment.
            cmd.env("HOME", root.join("home"));
            cmd.env("CODEX_HOME", root.join("codex-home"));
            cmd.env("TMPDIR", root.join("tmp"));
            cmd.env("XDG_CONFIG_HOME", root.join("config"));
            cmd.env("XDG_CACHE_HOME", root.join("cache"));
            cmd.env("XDG_DATA_HOME", root.join("data"));
            cmd.env("XDG_STATE_HOME", root.join("state"));
        }
        cmd.process_group(0);
        let child = cmd.spawn().expect("spawn controlled leader");
        Arc::new(Self {
            pid: child.id(),
            child: Mutex::new(Some(child)),
        })
    }

    fn stop(&self) {
        let mut guard = self.child.lock().unwrap();
        if let Some(mut child) = guard.take() {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGKILL);
            }
            let _ = child.wait();
        }
    }

    fn wait_for_exit(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let mut guard = self.child.lock().unwrap();
                let Some(child) = guard.as_mut() else {
                    return;
                };
                match child.try_wait() {
                    Ok(Some(_)) => {
                        guard.take();
                        return;
                    }
                    Ok(None) => {}
                    Err(error) => panic!("wait for controlled leader failed: {error}"),
                }
            }
            assert!(
                Instant::now() < deadline,
                "controlled leader did not exit before deadline"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for LeaderGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

struct KillOnDrop {
    pid: u32,
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.pid as i32, libc::SIGKILL);
        }
    }
}

struct KillSlotOnDrop {
    slot: Arc<AtomicUsize>,
}

impl Drop for KillSlotOnDrop {
    fn drop(&mut self) {
        let pid = self.slot.load(Ordering::SeqCst) as i32;
        if pid > 0 {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaderMode {
    None,
    Bare,
    CleanTree,
    WeirdCommAndZombie,
    ExitedLeaderTree,
}

fn write_leader_script(work: &TempDir) -> PathBuf {
    let path = work.path().join(format!("leader-{}.py", unique_suffix()));
    let body = r#"#!/usr/bin/python3
import os
import subprocess
import sys
import time

mode = sys.argv[1]
out = sys.argv[2]

def write(name, value):
    tmp = os.path.join(out, name + ".tmp")
    with open(tmp, "w") as handle:
        handle.write(str(value))
    os.replace(tmp, os.path.join(out, name))

if mode == "clean_tree":
    same = subprocess.Popen(["sleep", "60"])
    cross = subprocess.Popen(
        ["sh", "-c", "trap '' TERM; sleep 60"],
        preexec_fn=os.setsid,
    )
    write("same.pid", same.pid)
    write("cross.pid", cross.pid)
elif mode == "weird_comm_zombie":
    weird = subprocess.Popen([
        sys.executable,
        "-c",
        "import ctypes, time; ctypes.CDLL(None).prctl(15, b'a) weird (name', 0, 0, 0); time.sleep(60)",
    ])
    zombie = subprocess.Popen(["true"])
    time.sleep(0.1)
    write("weird.pid", weird.pid)
    write("zombie.pid", zombie.pid)
elif mode == "exited_leader_tree":
    same = subprocess.Popen(["sleep", "60"])
    orphan_code = """
import os, subprocess, sys, time
out = sys.argv[1]
grand = subprocess.Popen(
    ["sleep", "60"],
    preexec_fn=os.setsid,
    env={"PATH": "/usr/bin:/bin"},
)
tmp = os.path.join(out, "grand.pid.tmp")
with open(tmp, "w") as handle:
    handle.write(str(grand.pid))
os.replace(tmp, os.path.join(out, "grand.pid"))
while True:
    time.sleep(0.25)
"""
    cross = subprocess.Popen(
        [sys.executable, "-c", orphan_code, out],
        preexec_fn=os.setsid,
    )
    write("same.pid", same.pid)
    write("cross.pid", cross.pid)
write("ready", os.getpid())
if mode == "exited_leader_tree":
    exit_path = os.path.join(out, "exit")
    while not os.path.exists(exit_path):
        time.sleep(0.05)
    os._exit(0)
while True:
    time.sleep(0.25)
"#;
    std::fs::write(&path, body).unwrap();
    path
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AckMode {
    /// ACK with `result={}` and leave `turn/completed` to the test.
    ResultObject,
    /// ACK with a non-object `result`.
    ResultMalformed,
    /// ACK with a non-empty object `result` (malformed; only `{}` is valid).
    ResultNonEmptyObject,
    /// JSON-RPC error response.
    ErrorResponse,
    /// No response at all (first ACK wait timeout).
    NoResponse,
    /// Close the transport right after recording the request.
    TransportClose,
}

struct ScriptState {
    codex_home: String,
    thread_id: String,
    thread_cwd: String,
    thread_model: String,
    turn_seq: u64,
    last_turn: Option<String>,
    ack_mode: AckMode,
    interrupt_requests: Vec<Value>,
    turn_start_requests: Vec<Value>,
    resume_requests: Vec<Value>,
}

struct FakeState {
    sent: Vec<Value>,
    inbound: VecDeque<Value>,
    closed: bool,
}

type TestResponder = Box<dyn Fn(&Value, &TestHandle) + Send + Sync>;

struct FakeInner {
    state: Mutex<FakeState>,
    ready: Condvar,
    exited: AtomicBool,
    shutdown_calls: AtomicUsize,
    responder: TestResponder,
    leader: Option<Arc<LeaderGuard>>,
    shutdown_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Clone)]
struct TestHandle {
    inner: Arc<FakeInner>,
}

impl TestHandle {
    fn push_inbound(&self, frame: Value) {
        let mut state = self.inner.state.lock().unwrap();
        state.inbound.push_back(frame);
        self.inner.ready.notify_all();
    }

    fn wait_for_sent(&self, timeout: Duration, predicate: impl Fn(&[Value]) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.state.lock().unwrap();
        loop {
            if predicate(&state.sent) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .inner
                .ready
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
    }

    fn close_and_exit(&self) {
        let mut state = self.inner.state.lock().unwrap();
        state.closed = true;
        state.inbound.clear();
        self.inner.exited.store(true, Ordering::SeqCst);
        self.inner.ready.notify_all();
    }

    fn shutdown_calls(&self) -> usize {
        self.inner.shutdown_calls.load(Ordering::SeqCst)
    }

    fn set_shutdown_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.inner.shutdown_hook.lock().unwrap() = Some(Box::new(hook));
    }
}

struct TestTransport {
    inner: Arc<FakeInner>,
}

// Simpler implementation: the script state lives on the test side behind this
// wrapper shared with the responder closure.
struct SharedScript(Arc<Mutex<ScriptState>>);

fn shared_transport_new(
    codex_home: String,
    leader: Option<Arc<LeaderGuard>>,
    thread_id: &str,
) -> (Arc<TestTransport>, TestHandle, SharedScript) {
    let script = Arc::new(Mutex::new(ScriptState {
        codex_home,
        thread_id: thread_id.to_owned(),
        thread_cwd: String::new(),
        thread_model: String::new(),
        turn_seq: 0,
        last_turn: None,
        ack_mode: AckMode::ResultObject,
        interrupt_requests: Vec::new(),
        turn_start_requests: Vec::new(),
        resume_requests: Vec::new(),
    }));
    let responder_script = Arc::clone(&script);
    let inner = Arc::new(FakeInner {
        state: Mutex::new(FakeState {
            sent: Vec::new(),
            inbound: VecDeque::new(),
            closed: false,
        }),
        ready: Condvar::new(),
        exited: AtomicBool::new(false),
        shutdown_calls: AtomicUsize::new(0),
        responder: Box::new(move |frame, handle| {
            respond(frame, handle, &responder_script);
        }),
        leader,
        shutdown_hook: Mutex::new(None),
    });
    let handle = TestHandle {
        inner: Arc::clone(&inner),
    };
    let transport = Arc::new(TestTransport { inner });
    (transport, handle, SharedScript(script))
}

fn respond(frame: &Value, handle: &TestHandle, script: &Arc<Mutex<ScriptState>>) {
    let Some(method) = frame.get("method").and_then(Value::as_str) else {
        return;
    };
    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    let params = frame.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialized" => {}
        "initialize" => {
            let codex_home = script.lock().unwrap().codex_home.clone();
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
                let mut st = script.lock().unwrap();
                st.thread_cwd = cwd.clone();
                st.thread_model = model.clone();
                st.thread_id.clone()
            };
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "thread": {
                        "id": thread_id,
                        "historyMode": "paginated",
                        "ephemeral": false,
                        "cwd": cwd,
                        "model": model
                    },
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
            let (cwd, model) = {
                let mut st = script.lock().unwrap();
                st.resume_requests.push(frame.clone());
                (st.thread_cwd.clone(), st.thread_model.clone())
            };
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "thread": {
                        "id": requested,
                        "historyMode": "paginated",
                        "cwd": cwd,
                        "model": model
                    },
                    "cwd": cwd,
                    "model": model
                }
            }));
        }
        "turn/start" => {
            let turn_id = {
                let mut st = script.lock().unwrap();
                st.turn_seq += 1;
                st.turn_start_requests.push(frame.clone());
                let turn_id = format!("turn_native_secret_109_{}", st.turn_seq);
                st.last_turn = Some(turn_id.clone());
                turn_id
            };
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"turn": {"id": turn_id}}
            }));
        }
        "turn/interrupt" => {
            let mode = {
                let mut st = script.lock().unwrap();
                st.interrupt_requests.push(frame.clone());
                st.ack_mode
            };
            match mode {
                AckMode::ResultObject => {
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {}
                    }));
                }
                AckMode::ResultMalformed => {
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": 42
                    }));
                }
                AckMode::ResultNonEmptyObject => {
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"unexpected": true}
                    }));
                }
                AckMode::ErrorResponse => {
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32600, "message": "upstream error secret"}
                    }));
                }
                AckMode::NoResponse => {}
                AckMode::TransportClose => {
                    handle.close_and_exit();
                }
            }
        }
        _ => {
            handle.push_inbound(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "unsupported test method"}
            }));
        }
    }
}

impl CodexTransport for TestTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        {
            let mut state = self.inner.state.lock().unwrap();
            if state.closed {
                return Err(CodexClientError::Closed);
            }
            state.sent.push(frame.clone());
        }
        self.inner.ready.notify_all();
        let handle = TestHandle {
            inner: Arc::clone(&self.inner),
        };
        (self.inner.responder)(&frame, &handle);
        Ok(())
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        let mut state = self.inner.state.lock().unwrap();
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
        self.inner.exited.load(Ordering::SeqCst)
    }

    fn pid(&self) -> Option<u32> {
        self.inner.leader.as_ref().map(|leader| leader.pid)
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        Box::pin(async move {
            self.stop_blocking();
        })
    }

    fn stop_blocking(&self) {
        self.inner.shutdown_calls.fetch_add(1, Ordering::SeqCst);
        {
            let mut state = self.inner.state.lock().unwrap();
            state.closed = true;
            state.inbound.clear();
        }
        self.inner.exited.store(true, Ordering::SeqCst);
        self.inner.ready.notify_all();
        if let Some(leader) = &self.inner.leader {
            leader.stop();
        }
        // Test seam: simulate a descendant spawned during the shutdown window
        // exactly at the second-boundary shutdown point.
        let hook = self.inner.shutdown_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }
}

impl SharedScript {
    fn lock(&self) -> std::sync::MutexGuard<'_, ScriptState> {
        self.0.lock().unwrap()
    }
}

// ---------------------------------------------------------------------------
// Real helper process tree inspection
// ---------------------------------------------------------------------------

fn process_alive(pid: u32) -> bool {
    let Ok(content) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(close) = content.rfind(')') else {
        return false;
    };
    let rest = content.get(close + 1..).unwrap_or("");
    let Some(fields) = rest.split_whitespace().next() else {
        return false;
    };
    !matches!(fields, "Z" | "X")
}

fn proc_state(pid: u32) -> Option<char> {
    let content = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = content.rfind(')')?;
    let rest = content.get(close + 1..)?;
    rest.split_whitespace().next()?.chars().next()
}

fn wait_for_file(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.trim().is_empty()
        {
            return text.trim().to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for helper file {path:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_pid_file(path: &Path) -> u32 {
    wait_for_file(path).parse().expect("helper pid")
}

// ---------------------------------------------------------------------------
// Adapter harness
// ---------------------------------------------------------------------------

struct Harness {
    adapter: Arc<CodexAdapter>,
    handle: TestHandle,
    script: SharedScript,
    project: PathBuf,
    session_id: String,
    work: TempDir,
    _leader: Option<Arc<LeaderGuard>>,
    _pid_guards: Vec<KillOnDrop>,
}

impl Harness {
    async fn new(
        leader_mode: LeaderMode,
        persistent: bool,
        request_timeout: Duration,
        short_seams: bool,
        skipped_pids: &[u32],
    ) -> Self {
        Self::new_with_turn_timeout(
            leader_mode,
            persistent,
            request_timeout,
            Duration::from_secs(5),
            short_seams,
            skipped_pids,
        )
        .await
    }

    async fn new_with_turn_timeout(
        leader_mode: LeaderMode,
        persistent: bool,
        request_timeout: Duration,
        turn_timeout: Duration,
        short_seams: bool,
        skipped_pids: &[u32],
    ) -> Self {
        let work = TempDir::new().unwrap();
        let project = make_project(&work);
        let auth = make_auth_file(&work);
        let base_root = work.path().join("root");
        std::fs::create_dir_all(&base_root).unwrap();
        let base_root = std::fs::canonicalize(&base_root).unwrap();
        let session_root = base_root.join(format!("session-{}", unique_suffix()));
        let mut config = CodexInstanceConfig::new(
            "codex-interrupt-test",
            PathBuf::from("/nonexistent/codex-for-fake-transport"),
            base_root,
            session_root,
            vec![project.clone()],
            Some(auth),
        );
        config.persistent_session = persistent;
        config.request_timeout = request_timeout;
        config.turn_timeout = turn_timeout;

        let leader_env_root = config.session_root.clone();
        let codex_home = config
            .session_root
            .join("codex-home")
            .to_string_lossy()
            .into_owned();
        let mut leader = None;
        let mut pid_guards = Vec::new();
        if !matches!(leader_mode, LeaderMode::None) {
            let spec = match leader_mode {
                LeaderMode::None => unreachable!(),
                LeaderMode::Bare => "bare",
                LeaderMode::CleanTree => "clean_tree",
                LeaderMode::WeirdCommAndZombie => "weird_comm_zombie",
                LeaderMode::ExitedLeaderTree => "exited_leader_tree",
            };
            let dir = work.path().join(format!("leader-dir-{}", unique_suffix()));
            std::fs::create_dir_all(&dir).unwrap();
            let script_path = write_leader_script(&work);
            let guard = LeaderGuard::spawn(&script_path, spec, &dir, Some(&leader_env_root));
            wait_for_file(&dir.join("ready"));
            if matches!(leader_mode, LeaderMode::CleanTree) {
                let same = wait_for_pid_file(&dir.join("same.pid"));
                let cross = wait_for_pid_file(&dir.join("cross.pid"));
                pid_guards.push(KillOnDrop { pid: same });
                pid_guards.push(KillOnDrop { pid: cross });
            } else if matches!(leader_mode, LeaderMode::WeirdCommAndZombie) {
                let weird = wait_for_pid_file(&dir.join("weird.pid"));
                pid_guards.push(KillOnDrop { pid: weird });
            } else if matches!(leader_mode, LeaderMode::ExitedLeaderTree) {
                let same = wait_for_pid_file(&dir.join("same.pid"));
                let cross = wait_for_pid_file(&dir.join("cross.pid"));
                let grand = wait_for_pid_file(&dir.join("grand.pid"));
                pid_guards.push(KillOnDrop { pid: same });
                pid_guards.push(KillOnDrop { pid: cross });
                pid_guards.push(KillOnDrop { pid: grand });
            }
            leader = Some(guard);
        }

        let thread_id = "thread_native_secret_109";
        let (transport, handle, script) =
            shared_transport_new(codex_home.clone(), leader.clone(), thread_id);
        // Patch the script holder used by the responder.
        let adapter = CodexAdapter::with_transport(config, transport)
            .await
            .unwrap();
        if short_seams {
            adapter.configure_interrupt_test_seams(60, 80, 80, 20, skipped_pids);
        }
        let session = adapter
            .create_session(SessionCreateRequest {
                directory: project.clone(),
                model: ModelSelection::new("codex", "gpt-6.3-astra", "default"),
                config_options: Vec::new(),
                mcp_injection: None,
            })
            .await
            .unwrap();
        assert_eq!(session.info.id, thread_id);
        Self {
            adapter,
            handle,
            script,
            project,
            session_id: session.info.id,
            work,
            _leader: leader,
            _pid_guards: pid_guards,
        }
    }

    fn turn_request(&self, text: &str) -> TurnRequest {
        TurnRequest {
            bot_prompt: None,
            text: text.to_owned(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "default"),
            effort: None,
            config_options: Vec::new(),
        }
    }

    async fn open_turn(&self, text: &str) -> Box<dyn AdapterTurn> {
        self.adapter
            .open_turn(&self.session_id, self.turn_request(text))
            .await
            .unwrap()
    }

    fn turn_completed(&self, turn_id: &str, status: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "turn/completed",
            "params": {
                "threadId": self.session_id,
                "turn": {"id": turn_id, "threadId": self.session_id, "status": status}
            }
        })
    }

    fn interrupt_requests(&self) -> Vec<Value> {
        let script = self.script.lock();
        script.interrupt_requests.clone()
    }

    async fn drain_turn(
        &self,
        turn: &mut Box<dyn AdapterTurn>,
        timeout: Duration,
    ) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        loop {
            match tokio::time::timeout(timeout, turn.next_event()).await {
                Ok(Ok(Some(event))) => events.push(event),
                Ok(Ok(None)) => break,
                Ok(Err(error)) => panic!("turn event failed: {error:?}"),
                Err(_) => panic!("timed out draining turn events"),
            }
        }
        events
    }
}

fn count_interrupted(events: &[AdapterEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, AdapterEvent::ExecutionInterrupted { .. }))
        .count()
}

fn leader_dir(work: &TempDir) -> PathBuf {
    std::fs::read_dir(work.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("leader-dir-"))
        })
        .expect("leader dir")
}

async fn drain_turn_owned(
    mut turn: Box<dyn AdapterTurn>,
    timeout: Duration,
) -> (Vec<AdapterEvent>, Box<dyn AdapterTurn>) {
    let mut events = Vec::new();
    loop {
        match tokio::time::timeout(timeout, turn.next_event()).await {
            Ok(Ok(Some(event))) => events.push(event),
            Ok(Ok(None)) => break,
            Ok(Err(error)) => panic!("turn event failed: {error:?}"),
            Err(_) => panic!("timed out draining turn events"),
        }
    }
    (events, turn)
}

async fn wait_for_interrupt_request(harness: &Harness, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if harness.interrupt_requests().len() >= expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for turn/interrupt request"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---------------------------------------------------------------------------
// Required exact-name tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn codex_interrupt_ack_is_not_terminal() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;
    // Keep the post-ACK deadline longer than the observation window so ACK
    // cannot be mistaken for a terminal during the wait check.
    harness
        .adapter
        .configure_interrupt_test_seams(1000, 80, 80, 20, &[]);
    let mut turn = harness.open_turn("run long command").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();

    let accepted = harness
        .adapter
        .interrupt(&harness.session_id, &handle)
        .await
        .expect("ACK result={} is accepted");
    assert!(accepted);
    let requests = harness.interrupt_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .pointer("/params/threadId")
            .and_then(Value::as_str),
        Some(harness.session_id.as_str())
    );
    assert_eq!(
        requests[0]
            .pointer("/params/turnId")
            .and_then(Value::as_str),
        Some(turn_id.as_str())
    );
    assert_eq!(
        requests[0]
            .pointer("/params")
            .and_then(Value::as_object)
            .map(|params| params.len()),
        Some(2),
        "turn/interrupt params must carry only threadId and turnId"
    );

    // ACK alone must stay in InterruptRequested: no terminal, no event, no
    // cleanup/retire while waiting for the authoritative completion.
    let waiting = tokio::time::timeout(Duration::from_millis(120), turn.next_event()).await;
    assert!(
        waiting.is_err(),
        "ACK must not settle the turn before turn/completed"
    );
    assert!(turn.terminal().is_none());
    assert!(!harness.adapter.process_exited());
    assert_eq!(harness.handle.shutdown_calls(), 0);

    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    assert_eq!(count_interrupted(&events), 1);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Interrupted { .. }));
}

#[tokio::test]
async fn codex_interrupt_cleans_descendant_tree_with_bounded_wait() {
    let harness = Harness::new(
        LeaderMode::CleanTree,
        false,
        Duration::from_secs(2),
        true,
        &[],
    )
    .await;
    // Recover the helper pids recorded by the leader script from the temp
    // directories (pid files are in the leader-dir-* sibling).
    let dir = std::fs::read_dir(harness.work.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("leader-dir-"))
        })
        .expect("leader dir");
    let same = wait_for_pid_file(&dir.join("same.pid"));
    let cross = wait_for_pid_file(&dir.join("cross.pid"));
    assert!(process_alive(same));
    assert!(process_alive(cross));

    let mut turn = harness.open_turn("run long tool").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let started = Instant::now();
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    let elapsed = started.elapsed();
    assert_eq!(count_interrupted(&events), 1);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    assert!(
        elapsed >= Duration::from_millis(60),
        "SIGTERM grace must be honored before escalation: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "descendant cleanup must stay bounded: {elapsed:?}"
    );
    assert!(!process_alive(same), "same-pgid descendant must be gone");
    assert!(!process_alive(cross), "cross-pgid descendant must be gone");
    assert!(
        !harness.adapter.process_exited(),
        "clean interrupt keeps the adapter alive for the next turn"
    );
    assert_eq!(
        harness.handle.shutdown_calls(),
        0,
        "clean interrupt must not retire/shutdown the app-server"
    );
}

#[tokio::test]
async fn codex_interrupt_residual_process_enters_needs_verification() {
    // A real clean-tree leader provides the descendants. One cross-pgid child
    // is exempted from signal delivery so it survives both SIGTERM and
    // SIGKILL rescans (real /proc observation) and drives residual handling.
    let harness = Harness::new(
        LeaderMode::CleanTree,
        false,
        Duration::from_secs(2),
        true,
        &[],
    )
    .await;
    let hdir = std::fs::read_dir(harness.work.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("leader-dir-"))
        })
        .expect("leader dir");
    let harness_cross = wait_for_pid_file(&hdir.join("cross.pid"));
    let harness_same = wait_for_pid_file(&hdir.join("same.pid"));
    harness
        .adapter
        .configure_interrupt_test_seams(60, 50, 50, 10, &[harness_cross]);
    assert!(process_alive(harness_cross));
    assert!(process_alive(harness_same));

    let mut turn = harness.open_turn("stubborn tool").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(6)).await;
    assert_eq!(
        count_interrupted(&events),
        0,
        "residual process must never emit ExecutionInterrupted"
    );
    assert!(
        matches!(turn.terminal(), Some(TurnStatus::Incomplete { .. })),
        "residual maps to Incomplete/NeedsVerification: {:?}",
        turn.terminal()
    );
    let _ = turn.finish(None);
    assert!(harness.adapter.process_exited());
    assert!(harness.handle.shutdown_calls() >= 1);
    assert!(
        !harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap(),
        "retired adapter is not active"
    );
    assert_eq!(
        harness.interrupt_requests().len(),
        1,
        "retired adapter must not send another upstream request"
    );
    let next = harness
        .adapter
        .open_turn(&harness.session_id, harness.turn_request("next"))
        .await;
    assert!(
        next.is_err(),
        "retired adapter must permanently reject new turns"
    );
    assert!(
        process_alive(harness_cross),
        "exempted residual remains for the final rescan check"
    );
    assert!(!process_alive(harness_same));
}

#[tokio::test]
async fn codex_interrupt_old_generation_cannot_stop_new_turn() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;

    // First turn completes naturally and releases its binding.
    let mut first = harness.open_turn("first").await;
    let old_handle = first.turn_handle().clone();
    let first_id = old_handle.as_str().to_owned();
    harness
        .handle
        .push_inbound(harness.turn_completed(&first_id, "completed"));
    let first_events = harness.drain_turn(&mut first, Duration::from_secs(2)).await;
    assert!(
        first_events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    let _ = first.finish(None);

    // A terminal/idle handle has no in-flight turn: Ok(false), zero request.
    assert!(
        !harness
            .adapter
            .interrupt(&harness.session_id, &old_handle)
            .await
            .unwrap()
    );
    assert_eq!(harness.interrupt_requests().len(), 0);

    let mut second = harness.open_turn("second").await;
    let new_handle = second.turn_handle().clone();
    let new_id = new_handle.as_str().to_owned();
    assert_ne!(old_handle.as_str(), new_handle.as_str());

    // Old handle cannot stop the new turn.
    assert!(
        !harness
            .adapter
            .interrupt(&harness.session_id, &old_handle)
            .await
            .unwrap()
    );
    assert_eq!(harness.interrupt_requests().len(), 0);
    assert!(second.terminal().is_none());

    // A different session is not owned by this adapter.
    let foreign = harness
        .adapter
        .interrupt("foreign-session", &new_handle)
        .await
        .unwrap_err();
    assert!(matches!(foreign, AdapterError::SessionNotOwned(_)));
    assert_eq!(harness.interrupt_requests().len(), 0);

    // Only the current handle reaches the upstream exactly once.
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &new_handle)
            .await
            .unwrap()
    );
    let requests = harness.interrupt_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .pointer("/params/turnId")
            .and_then(Value::as_str),
        Some(new_id.as_str())
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&new_id, "interrupted"));
    let events = harness
        .drain_turn(&mut second, Duration::from_secs(5))
        .await;
    assert_eq!(count_interrupted(&events), 1);
    let _ = second.finish(None);
}

#[tokio::test]
async fn codex_interrupt_cancelled_event_is_emitted_once() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;
    let mut turn = harness.open_turn("cancel me").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();

    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    // Duplicate interrupt is idempotent: accepted, zero new upstream request.
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    assert_eq!(harness.interrupt_requests().len(), 1);

    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    // Duplicate and late notifications must not duplicate the event.
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "completed"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    assert_eq!(count_interrupted(&events), 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    assert_eq!(turn.next_event().await.unwrap(), None);
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Interrupted { .. }));
}

// ---------------------------------------------------------------------------
// Additional required coverage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn codex_interrupt_natural_completed_wins_race() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;
    let mut turn = harness.open_turn("natural complete").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "completed"));
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(2)).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    assert_eq!(count_interrupted(&events), 0);
    assert!(matches!(turn.terminal(), Some(TurnStatus::Succeeded)));
    assert_eq!(harness.handle.shutdown_calls(), 0);
    let _ = turn.finish(None);
}

#[tokio::test]
async fn codex_interrupt_natural_failed_wins_race() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;
    let mut turn = harness.open_turn("natural fail").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "failed"));
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(2)).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionFailed { .. }))
    );
    assert_eq!(count_interrupted(&events), 0);
    assert!(matches!(turn.terminal(), Some(TurnStatus::Failed { .. })));
    assert_eq!(harness.handle.shutdown_calls(), 0);
    let _ = turn.finish(None);
}

#[tokio::test]
async fn codex_interrupt_ack_timeout_and_malformed_fail_closed() {
    for mode in [
        AckMode::NoResponse,
        AckMode::ResultMalformed,
        AckMode::ErrorResponse,
        AckMode::TransportClose,
    ] {
        let harness = Harness::new(
            LeaderMode::Bare,
            false,
            Duration::from_millis(80),
            true,
            &[],
        )
        .await;
        harness.script.lock().ack_mode = mode;
        let mut turn = harness.open_turn("ack failure").await;
        let handle = turn.turn_handle().clone();
        let started = Instant::now();
        let error = harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .expect_err("ACK failure must return a fail-closed error");
        assert!(
            matches!(error, AdapterError::Unknown(_)),
            "ACK failure maps to Unknown: {error:?}"
        );
        let text = error.to_string();
        // Transport close also tears down the app-server before the snapshot,
        // so the static whitelist diagnostic may be snapshot_unavailable.
        assert!(
            text.contains("interrupt_timeout")
                || text.contains("transport_failed")
                || text.contains("snapshot_unavailable"),
            "private static diagnostic expected, got {text} mode {mode:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "ACK failure cleanup must be bounded"
        );
        let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
        assert_eq!(count_interrupted(&events), 0, "mode {mode:?}");
        assert!(matches!(
            turn.terminal(),
            Some(TurnStatus::Incomplete { .. })
        ));
        let _ = turn.finish(None);
        assert!(harness.adapter.process_exited());
        assert_eq!(harness.interrupt_requests().len(), 1);
        assert!(harness.handle.shutdown_calls() >= 1);
    }
}

#[tokio::test]
async fn codex_interrupt_nonempty_ack_object_fails_closed() {
    let harness = Harness::new(
        LeaderMode::CleanTree,
        false,
        Duration::from_millis(80),
        true,
        &[],
    )
    .await;
    harness.script.lock().ack_mode = AckMode::ResultNonEmptyObject;
    let hdir = leader_dir(&harness.work);
    let same = wait_for_pid_file(&hdir.join("same.pid"));
    let cross = wait_for_pid_file(&hdir.join("cross.pid"));
    assert!(process_alive(same));
    assert!(process_alive(cross));

    let mut turn = harness.open_turn("non-empty ack object").await;
    let handle = turn.turn_handle().clone();
    let started = Instant::now();
    let error = harness
        .adapter
        .interrupt(&harness.session_id, &handle)
        .await
        .expect_err("non-empty ACK object must fail closed");
    assert!(
        matches!(error, AdapterError::Unknown(_)),
        "malformed ACK maps to Unknown: {error:?}"
    );
    let text = error.to_string();
    assert!(
        text.contains("transport_failed")
            || text.contains("snapshot_unavailable")
            || text.contains("process_residual"),
        "private static diagnostic expected, got {text}"
    );
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "non-empty ACK cleanup must be bounded: {elapsed:?}"
    );
    assert_eq!(count_interrupted(&events), 0);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { .. })
    ));
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert!(!process_alive(same), "same-pgid descendant must be cleaned");
    assert!(
        !process_alive(cross),
        "cross-pgid descendant must be cleaned"
    );
    assert!(harness.adapter.process_exited());
    assert!(harness.handle.shutdown_calls() >= 1);
    assert_eq!(harness.interrupt_requests().len(), 1);
    let next = harness
        .adapter
        .open_turn(&harness.session_id, harness.turn_request("after"))
        .await;
    assert!(next.is_err(), "retired adapter must reject new turns");
}

#[tokio::test]
async fn codex_interrupt_post_ack_timeout_cleans_and_is_incomplete() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;
    let mut turn = harness.open_turn("post ack silence").await;
    let handle = turn.turn_handle().clone();
    let started = Instant::now();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    assert!(
        started.elapsed() >= Duration::from_millis(60),
        "post-ACK wait must be bounded, not instant"
    );
    assert_eq!(count_interrupted(&events), 0);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { .. })
    ));
    let _ = turn.finish(None);
    assert!(harness.adapter.process_exited());
    assert_eq!(harness.interrupt_requests().len(), 1);
    assert!(harness.handle.shutdown_calls() >= 1);
}

#[tokio::test]
async fn codex_interrupt_unrequested_interrupted_still_cleans_once() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;
    let mut turn = harness.open_turn("unrequested interrupted").await;
    let turn_id = turn.turn_handle().as_str().to_owned();
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    assert_eq!(
        count_interrupted(&events),
        1,
        "authoritative interrupted plus clean tree emits once after Cleaning"
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    assert!(harness.interrupt_requests().is_empty());
    let _ = turn.finish(None);
}

#[tokio::test]
async fn codex_interrupt_without_snapshot_fails_closed_incomplete() {
    let harness = Harness::new(LeaderMode::None, false, Duration::from_secs(1), true, &[]).await;
    let mut turn = harness.open_turn("no snapshot").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    assert_eq!(count_interrupted(&events), 0);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { .. })
    ));
    let _ = turn.finish(None);
    assert!(harness.adapter.process_exited());
}

#[tokio::test]
async fn codex_interrupt_proc_stat_parses_comm_with_parens_and_ignores_zombies() {
    let harness = Harness::new(
        LeaderMode::WeirdCommAndZombie,
        false,
        Duration::from_secs(2),
        true,
        &[],
    )
    .await;
    let dir = std::fs::read_dir(harness.work.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("leader-dir-"))
        })
        .expect("leader dir");
    let weird = wait_for_pid_file(&dir.join("weird.pid"));
    let zombie = wait_for_pid_file(&dir.join("zombie.pid"));
    assert!(process_alive(weird));
    assert_eq!(proc_state(zombie), Some('Z'), "zombie must be present");

    let mut turn = harness.open_turn("weird comm").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    assert_eq!(count_interrupted(&events), 1);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    assert!(!process_alive(weird));
    assert!(
        matches!(proc_state(zombie), Some('Z') | None),
        "zombie is never a live residual"
    );
    let _ = turn.finish(None);
}

#[tokio::test]
async fn codex_interrupt_next_turn_same_adapter_succeeds() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;
    let mut first = harness.open_turn("first").await;
    let handle = first.turn_handle().clone();
    let first_id = handle.as_str().to_owned();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&first_id, "interrupted"));
    let events = harness.drain_turn(&mut first, Duration::from_secs(5)).await;
    assert_eq!(count_interrupted(&events), 1);
    let _ = first.finish(None);
    assert!(!harness.adapter.process_exited());

    let mut second = harness.open_turn("second").await;
    let second_id = second.turn_handle().as_str().to_owned();
    harness
        .handle
        .push_inbound(harness.turn_completed(&second_id, "completed"));
    let events = harness
        .drain_turn(&mut second, Duration::from_secs(5))
        .await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    assert!(matches!(second.terminal(), Some(TurnStatus::Succeeded)));
    let _ = second.finish(None);
}

#[tokio::test]
async fn codex_interrupt_retired_adapter_rejects_and_rebuilt_adapter_adopts() {
    let harness = Harness::new(LeaderMode::None, true, Duration::from_secs(1), true, &[]).await;
    let codex_home = harness.adapter.session_environment().codex_home.clone();
    let marker = codex_home.join("persistent-marker-109");
    std::fs::write(&marker, b"keep").unwrap();
    let session_root = harness.adapter.session_environment().session_root.clone();
    let base_root = harness.adapter.session_environment().base_root.clone();
    let allowed = harness.project.clone();
    let auth = harness.adapter.session_environment().auth_source.clone();
    let thread_id = harness.session_id.clone();

    let mut turn = harness.open_turn("retire me").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    assert_eq!(count_interrupted(&events), 0);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { .. })
    ));
    let _ = turn.finish(None);
    assert!(harness.adapter.process_exited());
    assert!(
        marker.exists(),
        "persistent codex-home must survive fail-closed retirement"
    );

    let old_next = harness
        .adapter
        .open_turn(&harness.session_id, harness.turn_request("old"))
        .await;
    assert!(old_next.is_err());

    // Build a fresh PerSession adapter over the same controlled persistent
    // directory and recover via thread/resume -> adopt_session -> open_turn.
    let mut config = CodexInstanceConfig::new(
        "codex-interrupt-test",
        PathBuf::from("/nonexistent/codex-for-fake-transport"),
        base_root,
        session_root.clone(),
        vec![allowed.clone()],
        Some(auth),
    );
    config.persistent_session = true;
    config.request_timeout = Duration::from_secs(1);
    config.turn_timeout = Duration::from_secs(5);
    let rebuilt = rebuild_adapter(
        config,
        thread_id.clone(),
        allowed.clone(),
        "gpt-6.3-astra".to_owned(),
    )
    .await;
    let caps = rebuilt
        .adapter
        .adopt_session(SessionAdoptRequest {
            native_session_id: thread_id.clone(),
            directory: allowed.clone(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap()
        .expect("adopt returns capabilities");
    assert!(caps.supports_interrupt);
    assert!(caps.supports_history_replay);

    let mut next = rebuilt
        .adapter
        .open_turn(&thread_id, rebuilt.turn_request("after"))
        .await
        .unwrap();
    let next_id = next.turn_handle().as_str().to_owned();
    rebuilt.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {
            "threadId": thread_id,
            "turn": {"id": next_id, "threadId": thread_id, "status": "completed"}
        }
    }));
    let events = rebuilt.drain_turn(&mut next, Duration::from_secs(5)).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AdapterEvent::ExecutionSucceeded { .. }))
    );
    assert!(matches!(next.terminal(), Some(TurnStatus::Succeeded)));
    let _ = next.finish(None);
    assert!(marker.exists());
}

struct RebuiltHarness {
    adapter: Arc<CodexAdapter>,
    handle: TestHandle,
}

impl RebuiltHarness {
    fn turn_request(&self, text: &str) -> TurnRequest {
        TurnRequest {
            bot_prompt: None,
            text: text.to_owned(),
            model: ModelSelection::new("codex", "gpt-6.3-astra", "default"),
            effort: None,
            config_options: Vec::new(),
        }
    }

    async fn drain_turn(
        &self,
        turn: &mut Box<dyn AdapterTurn>,
        timeout: Duration,
    ) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        loop {
            match tokio::time::timeout(timeout, turn.next_event()).await {
                Ok(Ok(Some(event))) => events.push(event),
                Ok(Ok(None)) => break,
                Ok(Err(error)) => panic!("turn event failed: {error:?}"),
                Err(_) => panic!("timed out draining turn events"),
            }
        }
        events
    }
}

async fn rebuild_adapter(
    config: CodexInstanceConfig,
    thread_id: String,
    project: PathBuf,
    model: String,
) -> RebuiltHarness {
    let codex_home = config
        .session_root
        .join("codex-home")
        .to_string_lossy()
        .into_owned();
    let script = Arc::new(Mutex::new(ScriptState {
        codex_home,
        thread_id,
        thread_cwd: project.to_string_lossy().into_owned(),
        thread_model: model,
        turn_seq: 0,
        last_turn: None,
        ack_mode: AckMode::ResultObject,
        interrupt_requests: Vec::new(),
        turn_start_requests: Vec::new(),
        resume_requests: Vec::new(),
    }));
    let responder_script = Arc::clone(&script);
    let inner = Arc::new(FakeInner {
        state: Mutex::new(FakeState {
            sent: Vec::new(),
            inbound: VecDeque::new(),
            closed: false,
        }),
        ready: Condvar::new(),
        exited: AtomicBool::new(false),
        shutdown_calls: AtomicUsize::new(0),
        responder: Box::new(move |frame, handle| {
            respond(frame, handle, &responder_script);
        }),
        leader: None,
        shutdown_hook: Mutex::new(None),
    });
    let handle = TestHandle {
        inner: Arc::clone(&inner),
    };
    let transport = Arc::new(TestTransport { inner });
    let adapter = CodexAdapter::with_transport(config, transport)
        .await
        .unwrap();
    RebuiltHarness { adapter, handle }
}

#[tokio::test]
async fn codex_interrupt_clears_pending_approval_and_rejects_late_reply() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;
    let mut turn = harness.open_turn("needs approval").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "id": 77,
        "method": "item/commandExecution/requestApproval",
        "params": {
            "threadId": harness.session_id,
            "turnId": turn_id,
            "itemId": "item_native_109",
            "command": "touch marker-should-not-exist"
        }
    }));
    // Wait for the approval to become pending on the interaction registry.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut public_id = None;
    while Instant::now() < deadline {
        match harness
            .adapter
            .get_permission(&harness.session_id, "codex-permission-1")
            .await
        {
            Ok(request) => {
                public_id = Some(request.id);
                break;
            }
            Err(AdapterError::InteractionNotPending) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(other) => panic!("unexpected permission lookup error: {other:?}"),
        }
    }
    let public_id = public_id.expect("approval must be pending before interrupt");

    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    // Immediate clear_turn: late reply sees NotPending, zero wire reply.
    let late_reply = harness
        .adapter
        .reply_permission(
            &harness.session_id,
            &public_id,
            PermissionDecision::Once,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(late_reply, AdapterError::InteractionNotPending));

    // A late approval server request after clear_turn is answered -32601.
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "id": 78,
        "method": "item/commandExecution/requestApproval",
        "params": {
            "threadId": harness.session_id,
            "turnId": turn_id,
            "itemId": "item_native_late_109",
            "command": "touch marker-late-should-not-exist"
        }
    }));
    assert!(
        harness
            .handle
            .wait_for_sent(Duration::from_secs(2), |frames| {
                frames.iter().any(|frame| {
                    frame.get("id") == Some(&json!(78))
                        && frame.pointer("/error/code") == Some(&json!(-32601))
                })
            }),
        "late approval must be fail-closed with -32601"
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    assert_eq!(count_interrupted(&events), 1);
    let _ = turn.finish(None);
}

#[tokio::test]
async fn codex_interrupt_exited_leader_cleans_orphans_and_shutdown_window() {
    let harness = Harness::new(
        LeaderMode::ExitedLeaderTree,
        false,
        Duration::from_secs(1),
        true,
        &[],
    )
    .await;
    harness
        .adapter
        .configure_interrupt_test_seams(60, 80, 80, 200, &[]);
    let hdir = leader_dir(&harness.work);
    let same = wait_for_pid_file(&hdir.join("same.pid"));
    let cross = wait_for_pid_file(&hdir.join("cross.pid"));
    let grand = wait_for_pid_file(&hdir.join("grand.pid"));
    let leader_guard = Arc::clone(harness._leader.as_ref().expect("leader guard"));
    let leader_pid = leader_guard.pid;
    assert!(process_alive(same));
    assert!(process_alive(cross));
    assert!(process_alive(grand));
    assert!(process_alive(leader_pid));

    let shutdown_child = Arc::new(AtomicUsize::new(0));
    let _hook_guard = KillSlotOnDrop {
        slot: Arc::clone(&shutdown_child),
    };
    let shutdown_child_hook = Arc::clone(&shutdown_child);
    let spawned_shutdown_children = Arc::new(Mutex::new(Vec::<Child>::new()));
    let spawned_shutdown_children_hook = Arc::clone(&spawned_shutdown_children);
    let env_root = harness.adapter.session_environment().session_root.clone();
    let shutdown_pid_file = harness
        .work
        .path()
        .join(format!("shutdown-child-{}.pid", unique_suffix()));
    let shutdown_pid_file_hook = shutdown_pid_file.clone();
    harness.handle.set_shutdown_hook(move || {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 60");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.env("HOME", env_root.join("home"));
        cmd.env("CODEX_HOME", env_root.join("codex-home"));
        cmd.env("TMPDIR", env_root.join("tmp"));
        cmd.process_group(0);
        let child = cmd.spawn().expect("spawn shutdown-window child");
        let pid = child.id();
        std::fs::write(&shutdown_pid_file_hook, pid.to_string()).unwrap();
        shutdown_child_hook.store(pid as usize, Ordering::SeqCst);
        spawned_shutdown_children_hook.lock().unwrap().push(child);
    });

    let mut turn = harness.open_turn("leader exits before cleanup").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    std::fs::write(hdir.join("exit"), b"exit").unwrap();
    leader_guard.wait_for_exit();
    assert_eq!(
        proc_state(leader_pid),
        None,
        "recorded leader pid must be gone before cleanup"
    );

    let started = Instant::now();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(6)).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "exited-leader cleanup must stay bounded: {elapsed:?}"
    );
    assert_eq!(
        count_interrupted(&events),
        0,
        "dead leader cannot prove a clean interrupted turn"
    );
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { .. })
    ));
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert!(!process_alive(same), "leader-pgid orphan must be cleaned");
    assert!(
        !process_alive(cross),
        "controlled-env cross-pgid orphan must be cleaned"
    );
    assert!(
        !process_alive(grand),
        "second-generation orphan must be cleaned"
    );
    let hook_pid = shutdown_child.load(Ordering::SeqCst) as u32;
    assert_ne!(hook_pid, 0, "shutdown hook must have spawned its child");
    assert_eq!(
        std::fs::read_to_string(&shutdown_pid_file)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap(),
        hook_pid
    );
    assert!(
        !process_alive(hook_pid),
        "shutdown-window descendant must be cleaned by the post-shutdown rescan"
    );
    for mut child in spawned_shutdown_children.lock().unwrap().drain(..) {
        // Cleanup normally kills and reaps this child; wait is a no-op after a
        // completed reap and guarantees no zombie remains if this test fails.
        let pid = child.id() as i32;
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        let _ = child.wait();
    }
    assert!(harness.adapter.process_exited());
    assert!(harness.handle.shutdown_calls() >= 1);
    assert_eq!(harness.interrupt_requests().len(), 1);
    let next = harness
        .adapter
        .open_turn(&harness.session_id, harness.turn_request("after"))
        .await;
    assert!(next.is_err(), "retired adapter must reject new turns");
}

#[tokio::test]
async fn codex_interrupt_post_ack_transport_close_cleans_concurrently() {
    let harness = Harness::new(
        LeaderMode::CleanTree,
        false,
        Duration::from_secs(1),
        true,
        &[],
    )
    .await;
    let hdir = leader_dir(&harness.work);
    let same = wait_for_pid_file(&hdir.join("same.pid"));
    let cross = wait_for_pid_file(&hdir.join("cross.pid"));
    assert!(process_alive(same));
    assert!(process_alive(cross));

    let turn = harness.open_turn("post ack transport close").await;
    let handle = turn.turn_handle().clone();
    let drain = tokio::spawn(drain_turn_owned(turn, Duration::from_secs(6)));
    tokio::task::yield_now().await;
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    // Post-ACK: close the transport while turn.next_event() is concurrently
    // polling the notification stream.
    let close_started = Instant::now();
    harness.handle.close_and_exit();
    let (events, turn) = tokio::time::timeout(Duration::from_secs(6), drain)
        .await
        .expect("drain timed out")
        .expect("drain join");
    let elapsed = close_started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "post-ACK cleanup must stay bounded: {elapsed:?}"
    );
    assert_eq!(count_interrupted(&events), 0);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { .. })
    ));
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert!(!process_alive(same), "same-pgid descendant must be cleaned");
    assert!(
        !process_alive(cross),
        "cross-pgid descendant must be cleaned"
    );
    assert!(harness.adapter.process_exited());
    assert!(harness.handle.shutdown_calls() >= 1);
    assert_eq!(harness.interrupt_requests().len(), 1);
    let next = harness
        .adapter
        .open_turn(&harness.session_id, harness.turn_request("after"))
        .await;
    assert!(next.is_err(), "retired adapter must reject new turns");
}

#[tokio::test]
async fn codex_interrupt_pre_ack_transport_close_race_cleans_descendants() {
    let harness = Harness::new(
        LeaderMode::CleanTree,
        false,
        Duration::from_secs(1),
        true,
        &[],
    )
    .await;
    harness.script.lock().ack_mode = AckMode::TransportClose;
    let hdir = leader_dir(&harness.work);
    let same = wait_for_pid_file(&hdir.join("same.pid"));
    let cross = wait_for_pid_file(&hdir.join("cross.pid"));
    assert!(process_alive(same));
    assert!(process_alive(cross));

    let turn = harness.open_turn("pre ack transport close").await;
    let handle = turn.turn_handle().clone();
    let drain = tokio::spawn(drain_turn_owned(turn, Duration::from_secs(6)));
    tokio::task::yield_now().await;
    let started = Instant::now();
    let error = harness
        .adapter
        .interrupt(&harness.session_id, &handle)
        .await
        .expect_err("pre-ACK transport close fails closed");
    assert!(matches!(error, AdapterError::Unknown(_)));
    let text = error.to_string();
    assert!(
        text.contains("transport_failed")
            || text.contains("snapshot_unavailable")
            || text.contains("process_residual")
            || text.contains("interrupt_timeout"),
        "private static diagnostic expected, got {text}"
    );
    let (events, turn) = tokio::time::timeout(Duration::from_secs(6), drain)
        .await
        .expect("drain timed out")
        .expect("drain join");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "pre-ACK race cleanup must stay bounded: {elapsed:?}"
    );
    assert_eq!(count_interrupted(&events), 0);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { .. })
    ));
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert!(!process_alive(same), "same-pgid descendant must be cleaned");
    assert!(
        !process_alive(cross),
        "cross-pgid descendant must be cleaned"
    );
    assert!(harness.adapter.process_exited());
    assert!(harness.handle.shutdown_calls() >= 1);
    assert_eq!(harness.interrupt_requests().len(), 1);
    let next = harness
        .adapter
        .open_turn(&harness.session_id, harness.turn_request("after"))
        .await;
    assert!(next.is_err(), "retired adapter must reject new turns");
}

#[tokio::test]
async fn codex_interrupt_lagged_notifications_claims_cleanup_concurrently() {
    let harness = Harness::new(
        LeaderMode::CleanTree,
        false,
        Duration::from_secs(3),
        true,
        &[],
    )
    .await;
    harness.script.lock().ack_mode = AckMode::NoResponse;
    let hdir = leader_dir(&harness.work);
    let same = wait_for_pid_file(&hdir.join("same.pid"));
    let cross = wait_for_pid_file(&hdir.join("cross.pid"));
    assert!(process_alive(same));
    assert!(process_alive(cross));

    let turn = harness.open_turn("lagged notifications").await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    let adapter = Arc::clone(&harness.adapter);
    let session_id = harness.session_id.clone();
    let handle_for_task = handle.clone();
    let interrupt_task =
        tokio::spawn(async move { adapter.interrupt(&session_id, &handle_for_task).await });
    wait_for_interrupt_request(&harness, 1).await;
    for _ in 0..400u32 {
        harness.handle.push_inbound(json!({
            "jsonrpc": "2.0",
            "method": "item/agentMessage/delta",
            "params": {
                "threadId": harness.session_id,
                "turnId": turn_id,
                "itemId": "burst_item",
                "delta": "x"
            }
        }));
    }
    // Let the dispatcher overflow the 256-frame broadcast ring before the
    // turn polls for notifications, guaranteeing RecvError::Lagged.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let drain = tokio::spawn(drain_turn_owned(turn, Duration::from_secs(6)));
    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(6), interrupt_task)
        .await
        .expect("interrupt timed out")
        .expect("interrupt join");
    let error = result.expect_err("ACK failure after lagged stream fails closed");
    assert!(matches!(error, AdapterError::Unknown(_)));
    let text = error.to_string();
    assert!(
        text.contains("transport_failed")
            || text.contains("snapshot_unavailable")
            || text.contains("process_residual")
            || text.contains("interrupt_timeout"),
        "private static diagnostic expected, got {text}"
    );
    let (events, turn) = tokio::time::timeout(Duration::from_secs(6), drain)
        .await
        .expect("drain timed out")
        .expect("drain join");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "lagged-stream cleanup must stay bounded: {elapsed:?}"
    );
    assert_eq!(count_interrupted(&events), 0);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Incomplete { .. })
    ));
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert!(!process_alive(same), "same-pgid descendant must be cleaned");
    assert!(
        !process_alive(cross),
        "cross-pgid descendant must be cleaned"
    );
    assert!(harness.adapter.process_exited());
    assert!(harness.handle.shutdown_calls() >= 1);
    assert_eq!(harness.interrupt_requests().len(), 1);
    let next = harness
        .adapter
        .open_turn(&harness.session_id, harness.turn_request("after"))
        .await;
    assert!(next.is_err(), "retired adapter must reject new turns");
}

#[tokio::test]
async fn codex_interrupt_late_ack_timeout_during_authoritative_cleaning_is_consistent() {
    let harness = Harness::new(
        LeaderMode::CleanTree,
        false,
        Duration::from_millis(150),
        true,
        &[],
    )
    .await;
    harness
        .adapter
        .configure_interrupt_test_seams(60, 400, 80, 100, &[]);
    harness.script.lock().ack_mode = AckMode::NoResponse;
    let hdir = leader_dir(&harness.work);
    let same = wait_for_pid_file(&hdir.join("same.pid"));
    let cross = wait_for_pid_file(&hdir.join("cross.pid"));
    assert!(process_alive(same));
    assert!(process_alive(cross));

    let turn = harness
        .open_turn("late ack during authoritative cleaning")
        .await;
    let handle = turn.turn_handle().clone();
    let turn_id = handle.as_str().to_owned();
    let adapter = Arc::clone(&harness.adapter);
    let session_id = harness.session_id.clone();
    let handle_for_task = handle.clone();
    let interrupt_task =
        tokio::spawn(async move { adapter.interrupt(&session_id, &handle_for_task).await });
    wait_for_interrupt_request(&harness, 1).await;
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let drain = tokio::spawn(drain_turn_owned(turn, Duration::from_secs(6)));
    // Ensure next_event has observed the authoritative completion and claimed
    // Cleaning(AuthoritativeInterrupted) before the ACK timeout fires.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let result = tokio::time::timeout(Duration::from_secs(6), interrupt_task)
        .await
        .expect("interrupt timed out")
        .expect("interrupt join");
    assert!(
        result.expect("late ACK failure during authoritative cleaning stays accepted"),
        "authoritative interrupted path must settle as accepted"
    );
    let (events, turn) = tokio::time::timeout(Duration::from_secs(6), drain)
        .await
        .expect("drain timed out")
        .expect("drain join");
    assert_eq!(count_interrupted(&events), 1);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Interrupted { .. }));
    assert!(!process_alive(same), "same-pgid descendant must be cleaned");
    assert!(
        !process_alive(cross),
        "cross-pgid descendant must be cleaned"
    );
    assert_eq!(
        harness.handle.shutdown_calls(),
        0,
        "clean authoritative interrupt keeps the app-server alive"
    );
    assert_eq!(harness.interrupt_requests().len(), 1);
}

#[tokio::test]
async fn codex_interrupt_turn_completed_requires_thread_binding() {
    let harness = Harness::new(LeaderMode::Bare, false, Duration::from_secs(1), true, &[]).await;
    let mut turn = harness.open_turn("binding required").await;
    let turn_id = turn.turn_handle().as_str().to_owned();
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {"turn": {"id": turn_id, "status": "completed"}}
    }));
    harness.handle.push_inbound(json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {"turn": {"id": turn_id, "status": "interrupted"}}
    }));
    let waiting = tokio::time::timeout(Duration::from_millis(120), turn.next_event()).await;
    assert!(
        waiting.is_err(),
        "turn/completed without a threadId binding must be ignored"
    );
    assert!(turn.terminal().is_none());
    harness
        .handle
        .push_inbound(harness.turn_completed(&turn_id, "interrupted"));
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    assert_eq!(count_interrupted(&events), 1);
    assert!(matches!(
        turn.terminal(),
        Some(TurnStatus::Interrupted { reason }) if reason == "user"
    ));
    let _ = turn.finish(None);
}

#[tokio::test]
async fn codex_turn_deadline_during_interrupt_requested_runs_coordinator_cleanup_not_shortcut() {
    let harness = Harness::new_with_turn_timeout(
        LeaderMode::CleanTree,
        false,
        Duration::from_secs(1),
        Duration::from_millis(250),
        true,
        &[],
    )
    .await;
    // Keep the post-ACK deadline far beyond turn_deadline so the turn deadline
    // is what expires while the turn sits in InterruptRequested.
    harness
        .adapter
        .configure_interrupt_test_seams(5_000, 80, 80, 20, &[]);
    let hdir = leader_dir(&harness.work);
    let same = wait_for_pid_file(&hdir.join("same.pid"));
    let cross = wait_for_pid_file(&hdir.join("cross.pid"));
    assert!(process_alive(same));
    assert!(process_alive(cross));

    let mut turn = harness.open_turn("interrupt near turn deadline").await;
    let handle = turn.turn_handle().clone();
    let started = Instant::now();
    assert!(
        harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    // ACK is the default empty object; no turn/completed ever arrives.
    let events = harness.drain_turn(&mut turn, Duration::from_secs(5)).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(200),
        "turn_deadline must drive the cleanup wait: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "coordinator cleanup must stay bounded: {elapsed:?}"
    );
    assert_eq!(
        count_interrupted(&events),
        0,
        "turn_deadline cleanup must never fabricate ExecutionInterrupted"
    );
    assert!(
        matches!(turn.terminal(), Some(TurnStatus::Incomplete { .. })),
        "turn_deadline coordinator cleanup must settle as Incomplete: {:?}",
        turn.terminal()
    );
    let result = turn.finish(None);
    assert!(matches!(result.status, TurnStatus::Incomplete { .. }));
    assert!(
        !process_alive(same),
        "leader-pgid descendant must be cleaned"
    );
    assert!(
        !process_alive(cross),
        "detached owned_roots orphan must be cleaned by coordinator cleanup"
    );
    assert!(harness.adapter.process_exited());
    assert!(harness.handle.shutdown_calls() >= 1);
    assert_eq!(harness.interrupt_requests().len(), 1);
    assert!(
        !harness
            .adapter
            .interrupt(&harness.session_id, &handle)
            .await
            .unwrap()
    );
    let next = harness
        .adapter
        .open_turn(&harness.session_id, harness.turn_request("after"))
        .await;
    assert!(next.is_err(), "retired adapter must reject new turns");
}

#[tokio::test]
async fn codex_external_adapter_shutdown_fails_running_turn_immediately_without_waiting_turn_deadline()
 {
    let harness = Harness::new_with_turn_timeout(
        LeaderMode::Bare,
        false,
        Duration::from_secs(1),
        Duration::from_secs(30),
        true,
        &[],
    )
    .await;
    let mut turn = harness.open_turn("running when shutdown").await;
    assert!(turn.terminal().is_none());
    let started = Instant::now();
    harness.adapter.shutdown().await;
    let error = tokio::time::timeout(Duration::from_secs(1), turn.next_event())
        .await
        .expect("external shutdown must not wait for the 30s turn deadline")
        .expect_err("running turn must fail closed after external shutdown");
    assert!(
        matches!(error, AdapterError::Protocol(_)),
        "expected fail-closed protocol error, got {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "running turn must settle immediately after external shutdown: {:?}",
        started.elapsed()
    );
    let _ = turn.finish(None);
}

#[tokio::test]
async fn codex_interrupt_capability_matrix_is_canonical() {
    let expected = codex_capabilities();
    assert_eq!(expected.interactions, vec!["permission".to_owned()]);
    assert!(!expected.interactions.iter().any(|kind| kind == "question"));
    assert!(expected.supports_interrupt);
    assert!(expected.supports_history_replay);
    assert!(!expected.supports_permission_reject_message);
    assert!(!expected.supports_steer);
    assert!(!expected.supports_tool_injection);
    assert!(!expected.supports_config_options);
    assert!(expected.config_options.is_empty());
    // #104: the frozen constructor keeps delegation false.
    assert!(!expected.supports_delegation);

    let harness = Harness::new(LeaderMode::None, false, Duration::from_secs(1), true, &[]).await;
    let mut confirmed = expected.clone();
    // #104: confirmed adapter capabilities publish delegation through the gate.
    confirmed.supports_delegation = true;
    assert_eq!(harness.adapter.capabilities(), confirmed);
}
