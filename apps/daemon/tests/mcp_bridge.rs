#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clowder_daemon::mcp_bridge::{
    BRIDGE_IPC_PROTOCOL_VERSION, BridgeError, BridgeFuture, BridgeGrantRequest,
    BridgeHandshakeErrorCode, BridgeHostConfig, BridgeIpcRequest, BridgeIpcResponse, BridgeLedger,
    BridgeRequestHandler, BridgeRuntimeCleanupGuard, BridgeSessionContext, BridgeShutdownReport,
    BridgeToolErrorCode, BridgeToolOutcome, BridgeToolSpec, FailClosedBridgeHandler,
    HandoffResidualMetrics, LockedBinary, McpBridgeHost, OwnerLedger, PinnedRuntimeDir,
    ProcessIdentity, RuntimeCleanupExitReport, SafeUnlinkOutcome, StaleSweepReport,
    sanitize_tool_payload, sweep_stale_bridge_runtimes, validate_strict_absolute_path,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, watch};

const BIN: &str = env!("CARGO_BIN_EXE_clowder-daemon");

fn daemon_bin() -> PathBuf {
    PathBuf::from(BIN)
}

fn sha256_hex_12(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(12);
    for &b in &digest[..6] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn make_secure_tempdir() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .expect("create 0700 tempdir in /tmp");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn make_0700_dir(base: &Path, name: &str) -> PathBuf {
    let p = base.join(name);
    fs::create_dir(&p).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn send_mcp_line(stdin: &mut ChildStdin, payload: &Value) {
    let line = serde_json::to_string(payload).unwrap();
    stdin.write_all(line.as_bytes()).unwrap();
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
}

fn read_mcp_line(reader: &mut BufReader<ChildStdout>) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0, "expected MCP response line, got EOF");
    serde_json::from_str(&line).unwrap()
}

fn proc_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn proc_is_zombie(pid: u32) -> bool {
    let Ok(raw) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    raw.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_ascii_whitespace().next())
        == Some("Z")
}

fn wait_for_pid_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !proc_exists(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    !proc_exists(pid)
}

fn assert_live_bridge_ledger(pid: u32, path: &Path) {
    let ledger: BridgeLedger = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(ledger.bridge.pid, pid);
    assert_eq!(ledger.bridge.starttime_ticks, read_proc_starttime(pid));
}

async fn assert_bridge_reaped(pid: u32, ledger: &Path, timeout: Duration) {
    // The reaper can win waitpid and still be unlinking the ledger when
    // revoke returns. Both observations must fit the same cleanup budget.
    let deadline = Instant::now() + timeout;
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    for (name, path) in [("process", proc_dir.as_path()), ("ledger", ledger)] {
        loop {
            let exists = path.try_exists().unwrap();
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "bridge {pid} {name} cleanup not confirmed within {timeout:?}"
            );
            if !exists {
                break;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(10))).await;
        }
    }
    assert!(!proc_is_zombie(pid));
}

fn read_proc_starttime(pid: u32) -> u64 {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let (_, after) = raw.rsplit_once(')').unwrap();
    after
        .split_ascii_whitespace()
        .nth(19)
        .unwrap()
        .parse::<u64>()
        .unwrap()
}

fn read_boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_owned()
}

fn create_test_seqpacket_pair() -> (OwnedFd, OwnedFd) {
    let mut fds = [0i32; 2];
    let rc = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    assert_eq!(rc, 0);
    let enable: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            fds[0],
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&enable as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

fn create_test_pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [0i32; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    assert_eq!(rc, 0);
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

/// Spawns real `clowder-daemon mcp-bridge --ipc-fd 3 --bootstrap-fd 4` directly
/// with caller-supplied FD 3, FD 4, and optional extra leaked non-CLOEXEC FD.
fn spawn_real_bridge_direct(
    ipc_fd: RawFd,
    boot_fd: RawFd,
    extra_leaked_fd: Option<RawFd>,
) -> Child {
    let mut cmd = Command::new(BIN);
    cmd.env_clear()
        .args(["mcp-bridge", "--ipc-fd", "3", "--bootstrap-fd", "4"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    unsafe {
        cmd.pre_exec(move || {
            let mut isrc = ipc_fd;
            let mut bsrc = boot_fd;
            if isrc == 4 {
                isrc = libc::fcntl(isrc, libc::F_DUPFD_CLOEXEC, 10);
            }
            if bsrc == 3 {
                bsrc = libc::fcntl(bsrc, libc::F_DUPFD_CLOEXEC, 10);
            }
            if isrc == 3 {
                libc::fcntl(3, libc::F_SETFD, 0);
            } else {
                libc::dup2(isrc, 3);
            }
            if bsrc == 4 {
                libc::fcntl(4, libc::F_SETFD, 0);
            } else {
                libc::dup2(bsrc, 4);
            }
            if let Some(extra) = extra_leaked_fd {
                // Place extra non-CLOEXEC FD at 7 and close everything else > 7.
                libc::dup2(extra, 7);
                libc::syscall(libc::SYS_close_range, 8u32, u32::MAX, 0u32);
            } else {
                libc::syscall(libc::SYS_close_range, 5u32, u32::MAX, 0u32);
            }
            Ok(())
        });
    }
    cmd.spawn().unwrap()
}

fn send_raw_seqpacket(fd: RawFd, bytes: &[u8]) {
    let rc = unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), libc::MSG_NOSIGNAL) };
    assert_eq!(rc as usize, bytes.len(), "send_raw_seqpacket failed");
}

fn recv_raw_seqpacket(fd: RawFd, timeout_ms: i32) -> Option<Vec<u8>> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let prc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if prc <= 0 {
        return None;
    }
    let mut buf = vec![0u8; 65_536];
    let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(buf)
}

fn write_all_raw(fd: RawFd, data: &[u8]) {
    let mut off = 0;
    while off < data.len() {
        let rc = unsafe { libc::write(fd, data[off..].as_ptr().cast(), data.len() - off) };
        assert!(rc > 0);
        off += rc as usize;
    }
}

struct EchoHandler {
    seen_contexts: Arc<Mutex<Vec<BridgeSessionContext>>>,
    delay: Duration,
    cancel_seen: Arc<AtomicBool>,
    gate: Option<Arc<Notify>>,
    in_flight_count: Arc<AtomicUsize>,
    return_payload: Option<Value>,
}

impl EchoHandler {
    fn simple() -> Self {
        Self {
            seen_contexts: Arc::new(Mutex::new(Vec::new())),
            delay: Duration::ZERO,
            cancel_seen: Arc::new(AtomicBool::new(false)),
            gate: None,
            in_flight_count: Arc::new(AtomicUsize::new(0)),
            return_payload: None,
        }
    }
}

impl BridgeRequestHandler for EchoHandler {
    fn tools(&self, _ctx: &BridgeSessionContext) -> Vec<BridgeToolSpec> {
        vec![BridgeToolSpec {
            name: "echo_ctx".into(),
            description: "Echo host-authoritative context".into(),
            input_schema: json!({"type": "object"}),
        }]
    }

    fn invoke<'a>(
        &'a self,
        ctx: &'a BridgeSessionContext,
        tool_name: &'a str,
        arguments: Value,
        mut cancel: watch::Receiver<bool>,
    ) -> BridgeFuture<'a, BridgeToolOutcome> {
        let seen = Arc::clone(&self.seen_contexts);
        let delay = self.delay;
        let cancel_seen = Arc::clone(&self.cancel_seen);
        let gate = self.gate.clone();
        let in_flight = Arc::clone(&self.in_flight_count);
        let custom_payload = self.return_payload.clone();
        let ctx_clone = ctx.clone();
        let tool = tool_name.to_owned();

        Box::pin(async move {
            in_flight.fetch_add(1, Ordering::SeqCst);
            seen.lock().unwrap().push(ctx_clone.clone());

            if let Some(g) = gate {
                tokio::select! {
                    _ = g.notified() => {}
                    _ = cancel.changed() => {
                        if *cancel.borrow() {
                            cancel_seen.store(true, Ordering::SeqCst);
                            in_flight.fetch_sub(1, Ordering::SeqCst);
                            return BridgeToolOutcome::Err(BridgeToolErrorCode::Cancelled);
                        }
                    }
                }
            } else if !delay.is_zero() {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = cancel.changed() => {
                        if *cancel.borrow() {
                            cancel_seen.store(true, Ordering::SeqCst);
                            in_flight.fetch_sub(1, Ordering::SeqCst);
                            return BridgeToolOutcome::Err(BridgeToolErrorCode::Cancelled);
                        }
                    }
                }
            }

            in_flight.fetch_sub(1, Ordering::SeqCst);
            if let Some(p) = custom_payload {
                return BridgeToolOutcome::Ok(p);
            }
            BridgeToolOutcome::Ok(json!({
                "tool": tool,
                "parent_session_id": ctx_clone.parent_session_id,
                "environment_id": ctx_clone.environment_id,
                "system_account": ctx_clone.system_account,
                "connection_generation": ctx_clone.connection_generation,
                "arg_echo": arguments.get("msg").cloned().unwrap_or(Value::Null),
            }))
        })
    }
}

// ===========================================================================
// T02: Mode A socketpair auth + real non-CLOEXEC FD isolation + full MCP flow
// ===========================================================================

fn parent_fixture_fds(dir: &Path) -> [OwnedFd; 4] {
    let path = dir.join("secret_parent.txt");
    fs::write(&path, b"CANARY_LEAKED_FILE").unwrap();
    let file = fs::File::open(path).expect("open parent fixture file");
    let socket = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(socket >= 0, "socket: {}", std::io::Error::last_os_error());
    // SAFETY: socket returned a fresh descriptor owned by this test.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    let (read, write) = create_test_pipe();

    // Other threads can release 3 or 4 at any time. F_DUPFD allocates above
    // both bridge slots and clears FD_CLOEXEC in the same operation.
    [file.into(), socket, read, write].map(|source| {
        let fd = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_DUPFD, 5) };
        assert!(fd >= 0, "F_DUPFD: {}", std::io::Error::last_os_error());
        // SAFETY: F_DUPFD returned a new descriptor distinct from the source.
        unsafe { OwnedFd::from_raw_fd(fd) }
    })
}

#[test]
fn parent_fixture_fds_do_not_rely_on_tokio_occupying_bridge_slots() {
    let tmp = make_secure_tempdir();
    let fds = parent_fixture_fds(tmp.path());
    for fd in &fds {
        assert!(fd.as_raw_fd() >= 5);
        assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) }, 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_mode_a_socketpair_auth_and_non_cloexec_fd_isolation() {
    let tmp = make_secure_tempdir();
    let rt_dir = make_0700_dir(tmp.path(), "runtime");

    let parent_leaked_fds = parent_fixture_fds(tmp.path());
    let file_fd = parent_leaked_fds[0].as_raw_fd();
    let mut parent_leaked_inodes = HashSet::new();
    for descriptor in &parent_leaked_fds {
        let fd = descriptor.as_raw_fd();
        assert!(fd >= 5, "unexpected parent fixture descriptor {fd}");
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, 0);
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(fd, &mut st) }, 0);
        parent_leaked_inodes.insert((st.st_dev, st.st_ino));
    }

    let mut cfg = BridgeHostConfig::new("env_t02", "master", 3, daemon_bin());
    cfg.runtime_dir = Some(rt_dir.clone());
    let host = McpBridgeHost::new(cfg, Arc::new(EchoHandler::simple())).unwrap();

    let grant = host
        .spawn_owned_bridge(BridgeGrantRequest {
            parent_session_id: "ses_t02".into(),
        })
        .unwrap();
    let (mut stdin, stdout) = grant.take_stdio().unwrap();
    let mut reader = BufReader::new(stdout);

    // Complete initialize -> notifications/initialized -> ping -> tools/list -> tools/call.
    send_mcp_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
    );
    let init_resp = read_mcp_line(&mut reader);
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(
        init_resp["result"]["serverInfo"]["name"],
        "clowder-mcp-bridge"
    );

    send_mcp_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    );
    send_mcp_line(&mut stdin, &json!({"jsonrpc":"2.0","id":2,"method":"ping"}));
    assert_eq!(read_mcp_line(&mut reader)["result"], json!({}));

    send_mcp_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
    );
    let list_resp = read_mcp_line(&mut reader);
    assert_eq!(list_resp["result"]["tools"][0]["name"], "echo_ctx");

    send_mcp_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":"call-1","method":"tools/call","params":{"name":"echo_ctx","arguments":{"msg":"hello"}}}),
    );
    let call_resp = read_mcp_line(&mut reader);
    assert_eq!(call_resp["id"], "call-1");
    assert_eq!(call_resp["result"]["isError"], false);
    let text_payload: Value =
        serde_json::from_str(call_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text_payload["parent_session_id"], "ses_t02");
    assert_eq!(text_payload["arg_echo"], "hello");

    // Inspect child's `/proc/<pid>/fd`, `/proc/<pid>/environ`, `/proc/<pid>/cmdline`, and runtime dir!
    let cpid = grant.child_pid();
    for entry in fs::read_dir(format!("/proc/{cpid}/fd")).unwrap() {
        let entry = entry.unwrap();
        let target = fs::read_link(entry.path()).unwrap();
        let target_str = target.to_string_lossy();
        // No leaked `/proc/*/fd` scan_dir_fd handle!
        assert!(
            !target_str.contains("/proc/") || !target_str.ends_with("/fd"),
            "leaked scan_dir_fd in child: {target_str}"
        );
        // No leaked parent file/socket/pipe inode!
        if let Ok(meta) = fs::metadata(entry.path()) {
            assert!(
                !parent_leaked_inodes.contains(&(meta.dev(), meta.ino())),
                "child inherited parent non-CLOEXEC FD target {target_str}!"
            );
        }
        // After Stage 2 closes bootstrap pipe FD 4, Stage 4 Tokio runtime may reuse FD 4 for
        // `anon_inode:[eventpoll]`/`[eventfd]`, so FD 4 must NEVER be a `pipe:`!
        if entry.file_name().to_string_lossy() == "4" {
            assert!(
                target_str.starts_with("anon_inode:"),
                "FD 4 must not still be bootstrap pipe (got {target_str})"
            );
        }
    }

    let environ = fs::read(format!("/proc/{cpid}/environ")).unwrap();
    assert!(environ.is_empty(), "child environ must be empty");

    let cmdline_raw = fs::read(format!("/proc/{cpid}/cmdline")).unwrap();
    let cmd_segs: Vec<&[u8]> = cmdline_raw
        .strip_suffix(b"\0")
        .unwrap()
        .split(|&b| b == 0)
        .collect();
    assert_eq!(cmd_segs.len(), 6);
    assert_eq!(cmd_segs[1], b"mcp-bridge");
    assert_eq!(cmd_segs[2], b"--ipc-fd");
    assert_eq!(cmd_segs[3], b"3");
    assert_eq!(cmd_segs[4], b"--bootstrap-fd");
    assert_eq!(cmd_segs[5], b"4");

    // Runtime directory must contain zero `.sock` and zero `.desc.json` files.
    fn walk_check_no_sock_or_desc(dir: &Path) {
        for ent in fs::read_dir(dir).unwrap() {
            let ent = ent.unwrap();
            let name = ent.file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".sock"), "forbidden .sock file: {name}");
            assert!(
                !name.ends_with(".desc.json"),
                "forbidden .desc.json file: {name}"
            );
            if ent.file_type().unwrap().is_dir() {
                walk_check_no_sock_or_desc(&ent.path());
            }
        }
    }
    walk_check_no_sock_or_desc(&rt_dir);

    let report = host.shutdown().await;
    assert!(report.residual_pids.is_empty());

    // 2. Direct spawn with an extra inherited non-CLOEXEC FD >= 5 must fail startup audit (exit 1, zero stdout).
    let (h_ipc, c_ipc) = create_test_seqpacket_pair();
    let (b_read, b_write) = create_test_pipe();
    drop(b_write);
    let bad_child = spawn_real_bridge_direct(c_ipc.as_raw_fd(), b_read.as_raw_fd(), Some(file_fd));
    drop(c_ipc);
    drop(b_read);
    drop(h_ipc);
    let out = bad_child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());

    drop(parent_leaked_fds);
}

// ===========================================================================
// T03: FailClosedBridgeHandler exposes zero tools
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_fail_closed_default_handler_exposes_no_tools() {
    let tmp = make_secure_tempdir();
    let rt_dir = make_0700_dir(tmp.path(), "runtime");
    let mut cfg = BridgeHostConfig::new("env_t03", "master", 1, daemon_bin());
    cfg.runtime_dir = Some(rt_dir);

    let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
    let grant = host
        .spawn_owned_bridge(BridgeGrantRequest {
            parent_session_id: "ses_t03".into(),
        })
        .unwrap();
    let (mut stdin, stdout) = grant.take_stdio().unwrap();
    let mut reader = BufReader::new(stdout);

    send_mcp_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    );
    let list_resp = read_mcp_line(&mut reader);
    assert_eq!(list_resp["result"]["tools"], json!([]));

    send_mcp_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"delegate_task","arguments":{}}}),
    );
    let call_resp = read_mcp_line(&mut reader);
    assert_eq!(call_resp["result"]["isError"], true);
    let text = call_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("tool_unavailable"));

    let report = host.shutdown().await;
    assert!(report.residual_pids.is_empty());
}

// ===========================================================================
// T04: Rejects bad FDs, tampered bootstrap, and non-daemon wrapper binary
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_rejects_unauthenticated_wrong_peer_and_bad_fds() {
    // 1. Unopened FD 3/4 -> exit 1, zero stdout.
    let out = Command::new(BIN)
        .env_clear()
        .args(["mcp-bridge", "--ipc-fd", "3", "--bootstrap-fd", "4"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());

    // 2. Non-socket FD 3 (pipe) + valid pipe FD 4 -> exit 1, zero stdout.
    let (p1r, _p1w) = create_test_pipe();
    let (b_read, b_write) = create_test_pipe();
    let child = spawn_real_bridge_direct(p1r.as_raw_fd(), b_read.as_raw_fd(), None);
    drop(p1r);
    drop(b_read);
    write_all_raw(
        b_write.as_raw_fd(),
        b"v1\x00brg_1\x00ses_1\x00env_1\x001\x00cap123\x00",
    );
    drop(b_write);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());

    // 3. Valid socket FD 3 + non-pipe FD 4 (socket) -> exit 1, zero stdout.
    let (_h_ipc, c_ipc) = create_test_seqpacket_pair();
    let (_h_fake_b, c_fake_b) = create_test_seqpacket_pair();
    let child = spawn_real_bridge_direct(c_ipc.as_raw_fd(), c_fake_b.as_raw_fd(), None);
    drop(c_ipc);
    drop(c_fake_b);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());

    // 4. Tampered bootstrap payloads (bad version, >1024B, missing NUL, gen=0) -> exit 1, zero MCP response.
    let huge = vec![b'a'; 1_200];
    for bad_boot in [
        b"v2\x00brg_1\x00ses_1\x00env_1\x001\x00cap\x00".as_slice(),
        b"v1\x00brg_1\x00ses_1\x00env_1\x000\x00cap\x00".as_slice(),
        b"v1\x00brg_1\x00ses_1\x00env_1\x001\x00cap".as_slice(),
        huge.as_slice(),
    ] {
        let (h_ipc, c_ipc) = create_test_seqpacket_pair();
        let (b_read, b_write) = create_test_pipe();
        let mut child = spawn_real_bridge_direct(c_ipc.as_raw_fd(), b_read.as_raw_fd(), None);
        drop(c_ipc);
        drop(b_read);
        let _ = unsafe {
            libc::write(
                b_write.as_raw_fd(),
                bad_boot.as_ptr().cast(),
                bad_boot.len(),
            )
        };
        drop(b_write);
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n");
        }
        let out = child.wait_with_output().unwrap();
        drop(h_ipc);
        assert_eq!(out.status.code(), Some(1));
        assert!(
            out.stdout.is_empty(),
            "must never respond to initialize on bad bootstrap"
        );
    }

    // 5. Tampered capability rejected by host -> child exits 1, never responds to initialize.
    {
        let (h_ipc, c_ipc) = create_test_seqpacket_pair();
        let (b_read, b_write) = create_test_pipe();
        let mut child = spawn_real_bridge_direct(c_ipc.as_raw_fd(), b_read.as_raw_fd(), None);
        drop(c_ipc);
        drop(b_read);
        write_all_raw(
            b_write.as_raw_fd(),
            b"v1\x00brg_1\x00ses_1\x00env_1\x001\x00tampered_cap\x00",
        );
        drop(b_write);
        let hello = recv_raw_seqpacket(h_ipc.as_raw_fd(), 2_000).expect("must receive Hello");
        let parsed: BridgeIpcRequest = serde_json::from_slice(&hello).unwrap();
        assert!(matches!(parsed, BridgeIpcRequest::Hello { .. }));
        let reject = serde_json::to_vec(&BridgeIpcResponse::HelloAck {
            ok: false,
            tools: vec![],
            error_code: Some(BridgeHandshakeErrorCode::BindingMismatch),
        })
        .unwrap();
        send_raw_seqpacket(h_ipc.as_raw_fd(), &reject);
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n");
        }
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
    }

    // 6. Shell wrapper script as `bridge_binary`: `/proc/<pid>/exe` is `/bin/sh`, NOT script inode -> rejected!
    let tmp = make_secure_tempdir();
    let rt_dir = make_0700_dir(tmp.path(), "runtime");
    let wrapper = tmp.path().join("fake_wrapper.sh");
    fs::write(&wrapper, "#!/bin/sh\nsleep 5\n").unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();

    let mut cfg = BridgeHostConfig::new("env_t04", "master", 1, wrapper);
    cfg.runtime_dir = Some(rt_dir);
    cfg.handshake_timeout = Duration::from_millis(200);
    let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
    let grant = host
        .spawn_owned_bridge(BridgeGrantRequest {
            parent_session_id: "ses_wrap".into(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        !grant.is_active(),
        "wrapper script must never become active"
    );
    let rep = host.shutdown().await;
    assert!(rep.residual_pids.is_empty());
}

// ===========================================================================
// T05: Wrong session/env/generation/version binding rejection
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_rejects_wrong_session_env_generation_and_version_binding() {
    // Config validation rejects connection_generation == 0.
    let bad_cfg = BridgeHostConfig::new("env_t05", "master", 0, daemon_bin());
    assert!(matches!(
        McpBridgeHost::new(bad_cfg, Arc::new(FailClosedBridgeHandler)),
        Err(BridgeError::InvalidConfig)
    ));

    // Real bridge child exits 1 with zero stdout on both BindingMismatch and ProtocolMismatch.
    for code in [
        BridgeHandshakeErrorCode::BindingMismatch,
        BridgeHandshakeErrorCode::ProtocolMismatch,
    ] {
        let (h_ipc, c_ipc) = create_test_seqpacket_pair();
        let (b_read, b_write) = create_test_pipe();
        let child = spawn_real_bridge_direct(c_ipc.as_raw_fd(), b_read.as_raw_fd(), None);
        drop(c_ipc);
        drop(b_read);
        write_all_raw(
            b_write.as_raw_fd(),
            b"v1\x00brg_t05\x00ses_t05\x00env_t05\x005\x00cap_t05\x00",
        );
        drop(b_write);

        let hello_raw = recv_raw_seqpacket(h_ipc.as_raw_fd(), 2_000).unwrap();
        let hello: BridgeIpcRequest = serde_json::from_slice(&hello_raw).unwrap();
        assert!(matches!(
            hello,
            BridgeIpcRequest::Hello {
                ipc_protocol_version: BRIDGE_IPC_PROTOCOL_VERSION,
                connection_generation: 5,
                ..
            }
        ));
        let ack = serde_json::to_vec(&BridgeIpcResponse::HelloAck {
            ok: false,
            tools: vec![],
            error_code: Some(code),
        })
        .unwrap();
        send_raw_seqpacket(h_ipc.as_raw_fd(), &ack);

        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
    }
}

// ===========================================================================
// T06: Handshake timeout, revoke race, and isolated fault tolerance
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_handshake_timeout_concurrent_cas_replay_and_revoke_race() {
    // 1. Child handshake timeout (host never sends HelloAck) -> child exits 1 after ~2s.
    let (h_ipc, c_ipc) = create_test_seqpacket_pair();
    let (b_read, b_write) = create_test_pipe();
    let child = spawn_real_bridge_direct(c_ipc.as_raw_fd(), b_read.as_raw_fd(), None);
    drop(c_ipc);
    drop(b_read);
    write_all_raw(
        b_write.as_raw_fd(),
        b"v1\x00brg_to\x00ses_to\x00env_to\x002\x00cap_to\x00",
    );
    drop(b_write);
    let _hello = recv_raw_seqpacket(h_ipc.as_raw_fd(), 2_000).expect("child sends Hello");
    // Hold socket open without replying -> child hits 2s IPC_HANDSHAKE_TIMEOUT and exits 1.
    let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    drop(h_ipc);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());

    // 2. Immediate revoke racing with handshake on bridge A never disrupts active bridge B.
    let tmp = make_secure_tempdir();
    let rt_dir = make_0700_dir(tmp.path(), "runtime");
    let mut cfg = BridgeHostConfig::new("env_t06", "master", 2, daemon_bin());
    cfg.runtime_dir = Some(rt_dir);
    let host = McpBridgeHost::new(cfg, Arc::new(EchoHandler::simple())).unwrap();

    let grant_b = host
        .spawn_owned_bridge(BridgeGrantRequest {
            parent_session_id: "ses_b".into(),
        })
        .unwrap();
    let (mut stdin_b, stdout_b) = grant_b.take_stdio().unwrap();
    let mut reader_b = BufReader::new(stdout_b);
    send_mcp_line(
        &mut stdin_b,
        &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
    );
    assert_eq!(read_mcp_line(&mut reader_b)["result"], json!({}));

    let grant_a = host
        .spawn_owned_bridge(BridgeGrantRequest {
            parent_session_id: "ses_a".into(),
        })
        .unwrap();
    let pid_a = grant_a.child_pid();
    // Immediately revoke A while handshake is racing.
    host.revoke_bridge(grant_a.bridge_id()).await.unwrap();
    assert!(wait_for_pid_gone(pid_a, Duration::from_secs(2)));

    // Bridge B remains completely unaffected.
    send_mcp_line(
        &mut stdin_b,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo_ctx","arguments":{"msg":"still-alive"}}}),
    );
    let resp_b = read_mcp_line(&mut reader_b);
    assert_eq!(resp_b["result"]["isError"], false);

    let rep = host.shutdown().await;
    assert!(rep.residual_pids.is_empty());
}

// ===========================================================================
// T07: Multi-parent isolation & immutable host-authoritative context
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_multi_parent_isolation_and_context_immutability() {
    let tmp = make_secure_tempdir();
    let rt_dir = make_0700_dir(tmp.path(), "runtime");
    let mut cfg = BridgeHostConfig::new("env_t07", "master", 11, daemon_bin());
    cfg.runtime_dir = Some(rt_dir.clone());
    let handler = Arc::new(EchoHandler::simple());
    let host = McpBridgeHost::new(cfg, handler).unwrap();

    let grant_a = host
        .spawn_owned_bridge(BridgeGrantRequest {
            parent_session_id: "parent_A".into(),
        })
        .unwrap();
    let grant_b = host
        .spawn_owned_bridge(BridgeGrantRequest {
            parent_session_id: "parent_B".into(),
        })
        .unwrap();

    let (mut stdin_a, stdout_a) = grant_a.take_stdio().unwrap();
    let mut reader_a = BufReader::new(stdout_a);
    let (mut stdin_b, stdout_b) = grant_b.take_stdio().unwrap();
    let mut reader_b = BufReader::new(stdout_b);

    // Parent A attempts to spoof parent_B / env_evil / gen 999 in tool arguments!
    send_mcp_line(
        &mut stdin_a,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "echo_ctx",
                "arguments": {
                    "parent_session_id": "parent_B",
                    "environment_id": "env_evil",
                    "connection_generation": 999,
                    "msg": "from_a"
                }
            }
        }),
    );
    let resp_a = read_mcp_line(&mut reader_a);
    let payload_a: Value =
        serde_json::from_str(resp_a["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload_a["parent_session_id"], "parent_A");
    assert_eq!(payload_a["environment_id"], "env_t07");
    assert_eq!(payload_a["connection_generation"], 11);

    // Revoke A -> A exits & its ledger disappears, while B keeps working.
    let instance_dir = rt_dir
        .join(sha256_hex_12("env_t07"))
        .join(host.runtime_instance().inst_dir_name());
    let ledger_a_path = instance_dir.join(grant_a.ledger_name());
    let ledger_b_path = instance_dir.join(grant_b.ledger_name());
    let pid_a = grant_a.child_pid();
    assert_live_bridge_ledger(pid_a, &ledger_a_path);
    assert_live_bridge_ledger(grant_b.child_pid(), &ledger_b_path);

    host.revoke_bridge(grant_a.bridge_id()).await.unwrap();
    assert!(!grant_a.is_active());
    assert_bridge_reaped(pid_a, &ledger_a_path, Duration::from_secs(2)).await;
    assert_live_bridge_ledger(grant_b.child_pid(), &ledger_b_path);

    send_mcp_line(
        &mut stdin_b,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo_ctx","arguments":{"msg":"from_b"}}}),
    );
    let resp_b = read_mcp_line(&mut reader_b);
    let payload_b: Value =
        serde_json::from_str(resp_b["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload_b["parent_session_id"], "parent_B");
    assert_eq!(payload_b["arg_echo"], "from_b");

    let rep = host.shutdown().await;
    assert!(rep.residual_pids.is_empty());
    assert!(!rep.runtime_cleanup_inconsistent);
    assert!(!instance_dir.try_exists().unwrap());
}

// ===========================================================================
// T08: PinnedRuntimeDir permissions, rename+symlink TOCTOU, & ledger replace
// ===========================================================================

#[test]
fn mcp_bridge_pinned_dir_permissions_rename_toctou_and_ledger_file_replace() {
    let tmp = make_secure_tempdir();

    // 1. Strict string-level path rejections.
    for bad in [
        Path::new("relative/path"),
        Path::new("/tmp//double"),
        Path::new("/tmp/trailing/"),
        Path::new("/tmp/../escape"),
        Path::new("/tmp/./dot"),
        Path::new("/tmp/bad\nctrl"),
    ] {
        assert_eq!(
            validate_strict_absolute_path(bad),
            Err(BridgeError::PathValidationFailed),
            "must reject {bad:?}"
        );
    }

    // 2. Entry rejection: symlink & loose 0755 directory (NEVER auto-chmod!).
    let target_0700 = make_0700_dir(tmp.path(), "real0700");
    let sym = tmp.path().join("sym_rt");
    std::os::unix::fs::symlink(&target_0700, &sym).unwrap();
    assert_eq!(
        PinnedRuntimeDir::open_existing(&sym).unwrap_err(),
        BridgeError::InsecurePath
    );
    assert_eq!(
        PinnedRuntimeDir::open_or_create_0700(&sym).unwrap_err(),
        BridgeError::InsecurePath
    );

    let loose = tmp.path().join("loose0755");
    fs::create_dir(&loose).unwrap();
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        PinnedRuntimeDir::open_existing(&loose).unwrap_err(),
        BridgeError::InsecurePath
    );
    assert_eq!(
        PinnedRuntimeDir::open_or_create_0700(&loose).unwrap_err(),
        BridgeError::InsecurePath
    );
    let mode_after = fs::metadata(&loose).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode_after, 0o755,
        "must NEVER auto-chmod existing loose directory"
    );

    // 3. Mid-directory rename() + symlink swap TOCTOU race.
    let live_path = make_0700_dir(tmp.path(), "live");
    let moved_path = tmp.path().join("moved");
    let decoy_path = make_0700_dir(tmp.path(), "decoy");

    let pinned = PinnedRuntimeDir::open_existing(&live_path).unwrap();
    let f1_di = pinned
        .write_atomic_ledger("b11111111.pid.json", b"first")
        .unwrap();

    // Swap `live` -> `moved`, then point symlink `live` -> `decoy`!
    fs::rename(&live_path, &moved_path).unwrap();
    std::os::unix::fs::symlink(&decoy_path, &live_path).unwrap();

    // (a) Existing pinned FD still operates safely on original inode (`moved`), decoy untouched!
    let f2_di = pinned
        .write_atomic_ledger("b22222222.pid.json", b"second")
        .unwrap();
    assert!(moved_path.join("b22222222.pid.json").exists());
    assert_eq!(
        fs::read_dir(&decoy_path).unwrap().count(),
        0,
        "decoy dir must have 0 files"
    );
    assert_eq!(
        pinned.safe_unlinkat("b11111111.pid.json", f1_di).unwrap(),
        SafeUnlinkOutcome::Removed
    );
    assert!(!moved_path.join("b11111111.pid.json").exists());

    // (b) Re-opening via original path detects symlink and fails closed!
    assert_eq!(
        PinnedRuntimeDir::open_existing(&live_path).unwrap_err(),
        BridgeError::InsecurePath
    );

    // 4. In-place ledger file replacement (new inode via rename) -> safe_unlinkat refuses!
    let foreign_tmp = moved_path.join("foreign.tmp");
    fs::write(&foreign_tmp, b"foreign_owner").unwrap();
    fs::rename(&foreign_tmp, moved_path.join("b22222222.pid.json")).unwrap();
    assert_eq!(
        pinned.safe_unlinkat("b22222222.pid.json", f2_di).unwrap(),
        SafeUnlinkOutcome::InodeMismatch
    );
    assert!(
        moved_path.join("b22222222.pid.json").exists(),
        "foreign inode must NOT be unlinked"
    );
}

// ===========================================================================
// T10: Quotas, bounded 1 MiB stdio, deep JSON, circuit breaker, ToolResult E2E,
//      timeout, cancel, and slow consumer isolation
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_dos_quotas_preparse_depth_bounded_stdio_and_slow_reader() {
    let tmp = make_secure_tempdir();

    // 1. Per-bridge concurrency limit (4) + per-parent quota fairness (A full doesn't block B).
    {
        let rt = make_0700_dir(tmp.path(), "rt_t10_quota");
        let gate = Arc::new(Notify::new());
        let handler = Arc::new(EchoHandler {
            seen_contexts: Arc::new(Mutex::new(Vec::new())),
            delay: Duration::ZERO,
            cancel_seen: Arc::new(AtomicBool::new(false)),
            gate: Some(Arc::clone(&gate)),
            in_flight_count: Arc::new(AtomicUsize::new(0)),
            return_payload: None,
        });
        let mut cfg = BridgeHostConfig::new("env_t10a", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt);
        cfg.max_bridges_per_parent_session = 2;
        let host =
            McpBridgeHost::new(cfg, Arc::clone(&handler) as Arc<dyn BridgeRequestHandler>).unwrap();

        let g_a1 = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "parent_A".into(),
            })
            .unwrap();
        // Wait for g_a1 to become active so pending slot (1 per parent) frees up before spawning g_a2.
        let (mut stdin_a1, stdout_a1) = g_a1.take_stdio().unwrap();
        let mut reader_a1 = BufReader::new(stdout_a1);
        send_mcp_line(
            &mut stdin_a1,
            &json!({"jsonrpc":"2.0","id":0,"method":"ping"}),
        );
        let _ = read_mcp_line(&mut reader_a1);

        let _g_a2 = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "parent_A".into(),
            })
            .unwrap();
        // 3rd bridge for parent_A hits CapacityExceeded!
        assert_eq!(
            host.spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "parent_A".into(),
            })
            .unwrap_err(),
            BridgeError::CapacityExceeded
        );
        // Parent B is unaffected!
        let g_b = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "parent_B".into(),
            })
            .unwrap();
        let (mut stdin_b, stdout_b) = g_b.take_stdio().unwrap();
        let mut reader_b = BufReader::new(stdout_b);
        send_mcp_line(
            &mut stdin_b,
            &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
        );
        assert_eq!(read_mcp_line(&mut reader_b)["result"], json!({}));

        // Send 5 concurrent `tools/call` on g_a1 while gate blocks the first 4 -> 5th immediately `limit_exceeded`!
        for i in 1..=5 {
            send_mcp_line(
                &mut stdin_a1,
                &json!({"jsonrpc":"2.0","id":i,"method":"tools/call","params":{"name":"echo_ctx","arguments":{"msg":i}}}),
            );
        }
        let fast_5th = read_mcp_line(&mut reader_a1);
        assert_eq!(fast_5th["result"]["isError"], true);
        assert!(
            fast_5th["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("limit_exceeded")
        );

        // Cancel one in-flight request via `notifications/cancelled`!
        send_mcp_line(
            &mut stdin_a1,
            &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
        );
        let cancel_resp = read_mcp_line(&mut reader_a1);
        assert_eq!(cancel_resp["id"], 1);
        assert_eq!(cancel_resp["result"]["isError"], true);
        assert!(handler.cancel_seen.load(Ordering::SeqCst));

        // Release remaining 3 in-flight calls.
        gate.notify_waiters();
        for _ in 0..3 {
            let r = read_mcp_line(&mut reader_a1);
            assert_eq!(r["result"]["isError"], false);
        }

        let rep = host.shutdown().await;
        assert!(rep.residual_pids.is_empty());
    }

    // 2. Real bridge 1 MiB unterminated stdio line -> fixed -32600 + exit 1 without OOM!
    {
        let rt = make_0700_dir(tmp.path(), "rt_t10_1mb");
        let mut cfg = BridgeHostConfig::new("env_t10b", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt);
        let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
        let grant = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_1mb".into(),
            })
            .unwrap();
        let cpid = grant.child_pid();
        let (mut stdin, stdout) = grant.take_stdio().unwrap();
        let mut reader = BufReader::new(stdout);
        // Ensure bridge is authenticated first.
        send_mcp_line(&mut stdin, &json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        assert_eq!(read_mcp_line(&mut reader)["result"], json!({}));

        // Write 1 MiB without '\n' in a background thread (pipe may EPIPE once child exits at 65_537 B!).
        let writer_handle = std::thread::spawn(move || {
            let chunk = vec![b'Z'; 16_384];
            for _ in 0..64 {
                if stdin.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
        let err_resp = read_mcp_line(&mut reader);
        assert_eq!(err_resp["error"]["code"], -32600);
        assert!(!err_resp.to_string().contains("ZZZZ"));
        assert!(wait_for_pid_gone(cpid, Duration::from_secs(2)));
        let _ = writer_handle.join();
        let rep = host.shutdown().await;
        assert!(rep.residual_pids.is_empty());
    }

    // 3. Stdio 5,000-deep JSON + duplicate keys + 8 malformed lines circuit breaker -> exit 1.
    {
        let rt = make_0700_dir(tmp.path(), "rt_t10_malformed");
        let mut cfg = BridgeHostConfig::new("env_t10c", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt);
        let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
        let grant = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_malf".into(),
            })
            .unwrap();
        let cpid = grant.child_pid();
        let (mut stdin, stdout) = grant.take_stdio().unwrap();
        let mut reader = BufReader::new(stdout);

        let deep = format!("{}{}\n", "[".repeat(5_000), "]".repeat(5_000));
        let dup = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"\\u006dethod\":\"ping\"}\n";
        for i in 0..8 {
            let line = if i == 0 {
                deep.as_str()
            } else if i == 1 {
                dup
            } else {
                "{not-json\n"
            };
            stdin.write_all(line.as_bytes()).unwrap();
            stdin.flush().unwrap();
            let r = read_mcp_line(&mut reader);
            assert_eq!(r["error"]["code"], -32600);
        }
        assert!(wait_for_pid_gone(cpid, Duration::from_secs(2)));
        let rep = host.shutdown().await;
        assert!(rep.residual_pids.is_empty());
    }

    // 4. Real bridge end-to-end ToolResult protocol invariant & duplicate-key enforcement (B8).
    {
        fn test_bridge_tool_result_frame(raw_tool_result_json: &str, expect_accepted: bool) {
            let (h_ipc, c_ipc) = create_test_seqpacket_pair();
            let (b_read, b_write) = create_test_pipe();
            let mut child = spawn_real_bridge_direct(c_ipc.as_raw_fd(), b_read.as_raw_fd(), None);
            drop(c_ipc);
            drop(b_read);
            write_all_raw(
                b_write.as_raw_fd(),
                b"v1\x00brg_b8\x00ses_b8\x00env_b8\x001\x00cap_b8\x00",
            );
            drop(b_write);

            let _hello = recv_raw_seqpacket(h_ipc.as_raw_fd(), 2_000).expect("Hello");
            let ack = serde_json::to_vec(&BridgeIpcResponse::HelloAck {
                ok: true,
                tools: vec![BridgeToolSpec {
                    name: "probe".into(),
                    description: "probe".into(),
                    input_schema: json!({"type":"object"}),
                }],
                error_code: None,
            })
            .unwrap();
            send_raw_seqpacket(h_ipc.as_raw_fd(), &ack);

            let mut stdin = child.stdin.take().unwrap();
            send_mcp_line(
                &mut stdin,
                &json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"probe","arguments":{}}}),
            );
            let _invoke = recv_raw_seqpacket(h_ipc.as_raw_fd(), 2_000).expect("InvokeTool");
            send_raw_seqpacket(h_ipc.as_raw_fd(), raw_tool_result_json.as_bytes());

            if expect_accepted {
                let mut reader = BufReader::new(child.stdout.take().unwrap());
                let resp = read_mcp_line(&mut reader);
                assert_eq!(resp["id"], 7);
                drop(stdin);
                let status = child.wait().unwrap();
                assert_eq!(status.code(), Some(0));
            } else {
                // Bridge MUST reject frame, exit code 1, and produce ZERO MCP output!
                let out = child.wait_with_output().unwrap();
                assert_eq!(
                    out.status.code(),
                    Some(1),
                    "bridge must exit 1 for illegal ToolResult: {raw_tool_result_json}"
                );
                assert!(
                    out.stdout.is_empty(),
                    "bridge must produce zero MCP output for illegal ToolResult: {raw_tool_result_json}, got {:?}",
                    String::from_utf8_lossy(&out.stdout)
                );
            }
            drop(h_ipc);
        }

        // Rejected invalid ToolResult & duplicate-key frames (B8).
        for bad in [
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":null}"#,
            r#"{"type":"tool_result","request_seq":1,"payload":null,"ok":true}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":123}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":[]}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"a":1},"error_code":"tool_unavailable"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"a":1},"error_code":""}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"a":1},"error_message":"err"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"a":1},"error_message":""}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"","error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"   ","error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"unknown_code","error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"ToolUnavailable","error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":123,"error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":null,"error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"timeout"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"timeout","error_message":""}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"timeout","error_message":"   "}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":{"a":1},"error_code":"timeout","error_message":"m"}"#,
            // Duplicate protocol keys (plain + escaped + reversed).
            r#"{"type":"tool_result","request_seq":1,"ok":false,"ok":true,"payload":{"a":1}}"#,
            r#"{"type":"tool_result","request_seq":1,"\u006f\u006b":false,"ok":true,"payload":{"a":1}}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"timeout","\u0065rror_code":"cancelled","error_message":"m"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"timeout","error_message":"a","\u0065rror_message":"b"}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":null,"\u0070ayload":{"a":1}}"#,
            r#"{"type":"tool_result","request_seq":1,"ok":true,"\u0070ayload":{"a":1},"payload":null}"#,
        ] {
            test_bridge_tool_result_frame(bad, false);
        }

        // Accepted valid ToolResult frames.
        test_bridge_tool_result_frame(
            r#"{"type":"tool_result","request_seq":1,"ok":false,"payload":null,"error_code":"tool_unavailable","error_message":"tool unavailable"}"#,
            true,
        );
        test_bridge_tool_result_frame(
            r#"{"type":"tool_result","request_seq":1,"ok":true,"payload":{"ok":1}}"#,
            true,
        );
    }

    // 5. Slow handler timeout (120ms) returns MCP isError:true + "timeout".
    {
        let rt = make_0700_dir(tmp.path(), "rt_t10_timeout");
        let handler = Arc::new(EchoHandler {
            seen_contexts: Arc::new(Mutex::new(Vec::new())),
            delay: Duration::from_secs(5),
            cancel_seen: Arc::new(AtomicBool::new(false)),
            gate: None,
            in_flight_count: Arc::new(AtomicUsize::new(0)),
            return_payload: None,
        });
        let mut cfg = BridgeHostConfig::new("env_t10d", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt);
        cfg.request_timeout = Duration::from_millis(120);
        let host = McpBridgeHost::new(cfg, handler).unwrap();
        let grant = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_to".into(),
            })
            .unwrap();
        let (mut stdin, stdout) = grant.take_stdio().unwrap();
        let mut reader = BufReader::new(stdout);
        send_mcp_line(
            &mut stdin,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo_ctx","arguments":{}}}),
        );
        let r = read_mcp_line(&mut reader);
        assert_eq!(r["result"]["isError"], true);
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("timeout")
        );
        let rep = host.shutdown().await;
        assert!(rep.residual_pids.is_empty());
    }

    // 6. Slow consumer isolation: frozen bridge A hits idle/slow timeout while bridge B stays responsive!
    {
        let rt = make_0700_dir(tmp.path(), "rt_t10_slow");
        let mut cfg = BridgeHostConfig::new("env_t10e", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt);
        cfg.runtime_read_idle_timeout = Duration::from_millis(200);
        cfg.write_timeout = Duration::from_millis(150);
        let host = McpBridgeHost::new(cfg, Arc::new(EchoHandler::simple())).unwrap();

        let grant_a = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_slow_a".into(),
            })
            .unwrap();
        let grant_b = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_fast_b".into(),
            })
            .unwrap();
        let pid_a = grant_a.child_pid();
        let (mut stdin_b, stdout_b) = grant_b.take_stdio().unwrap();
        let mut reader_b = BufReader::new(stdout_b);

        // Freeze A so it cannot read or write; A must be reaped after 200ms idle timeout.
        unsafe { libc::kill(pid_a as libc::pid_t, libc::SIGSTOP) };

        // Bridge B continues responding promptly while A is frozen and being torn down.
        for i in 1..=3 {
            send_mcp_line(
                &mut stdin_b,
                &json!({"jsonrpc":"2.0","id":i,"method":"tools/call","params":{"name":"echo_ctx","arguments":{"msg":i}}}),
            );
            let r = read_mcp_line(&mut reader_b);
            assert_eq!(r["result"]["isError"], false);
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        assert!(wait_for_pid_gone(pid_a, Duration::from_secs(2)));
        let rep = host.shutdown().await;
        assert!(rep.residual_pids.is_empty());
    }
}

// ===========================================================================
// T11: Path A (<=500ms), Path B (<=1.5s), Path C future cancel & panic/drop
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_shutdown_deadlines_cancel_panic_drop_and_reaper_handoff() {
    let tmp = make_secure_tempdir();

    // 1. Path A: stdin EOF exits 0 in <= 500ms; revoke_bridge & shutdown <= 500ms, empty residuals.
    {
        let rt = make_0700_dir(tmp.path(), "rt_t11a");
        let mut cfg = BridgeHostConfig::new("env_t11a", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt);
        let host = McpBridgeHost::new(cfg, Arc::new(EchoHandler::simple())).unwrap();

        let g1 = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_eof".into(),
            })
            .unwrap();
        let (mut stdin, stdout) = g1.take_stdio().unwrap();
        let mut reader = BufReader::new(stdout);
        send_mcp_line(&mut stdin, &json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        let _ = read_mcp_line(&mut reader);
        let t0 = Instant::now();
        drop(stdin); // send EOF
        // Read until EOF on stdout.
        let mut sink = String::new();
        let _ = reader.read_line(&mut sink);
        assert!(
            t0.elapsed() <= Duration::from_millis(500),
            "EOF exit took {:?}",
            t0.elapsed()
        );

        let g2 = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_rev".into(),
            })
            .unwrap();
        let (mut stdin2, stdout2) = g2.take_stdio().unwrap();
        let mut reader2 = BufReader::new(stdout2);
        send_mcp_line(
            &mut stdin2,
            &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
        );
        let _ = read_mcp_line(&mut reader2);

        let t1 = Instant::now();
        let report = host.shutdown().await;
        assert!(
            t1.elapsed() <= Duration::from_millis(500),
            "Path A shutdown took {:?}",
            t1.elapsed()
        );
        assert!(report.residual_pids.is_empty());
    }

    // 2. Path B: SIGSTOPped child (cannot react to EOF or SIGTERM) escalates to SIGKILL + reaper <= 1.5s.
    {
        let rt = make_0700_dir(tmp.path(), "rt_t11b");
        let mut cfg = BridgeHostConfig::new("env_t11b", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt.clone());
        let host = McpBridgeHost::new(cfg, Arc::new(EchoHandler::simple())).unwrap();

        let grant = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_stuck".into(),
            })
            .unwrap();
        let pid = grant.child_pid();
        let instance_dir = rt
            .join(sha256_hex_12("env_t11b"))
            .join(host.runtime_instance().inst_dir_name());
        let ledger_path = instance_dir.join(grant.ledger_name());
        assert_live_bridge_ledger(pid, &ledger_path);

        let (mut stdin, stdout) = grant.take_stdio().unwrap();
        let mut reader = BufReader::new(stdout);
        send_mcp_line(&mut stdin, &json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        let _ = read_mcp_line(&mut reader);

        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) }, 0);

        let t0 = Instant::now();
        host.revoke_bridge(grant.bridge_id()).await.unwrap();
        assert!(
            t0.elapsed() <= Duration::from_millis(1_500),
            "Path B escalation took {:?}",
            t0.elapsed()
        );
        assert!(!grant.is_active());
        assert_bridge_reaped(pid, &ledger_path, Duration::from_millis(500)).await;

        let report = host.shutdown().await;
        assert!(report.residual_pids.is_empty());
        assert!(!report.runtime_cleanup_inconsistent);
        assert!(!instance_dir.try_exists().unwrap());
    }

    // 3. Path C future cancel & 4. Path C panic/drop: O(1) non-blocking Drop (<20ms), reaper cleans PID & ledger.
    {
        let rt = make_0700_dir(tmp.path(), "rt_t11c");
        let mut cfg = BridgeHostConfig::new("env_t11c", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt.clone());
        let host = Arc::new(McpBridgeHost::new(cfg, Arc::new(EchoHandler::simple())).unwrap());

        // 3a. Future cancel
        let g_cancel = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_cancel".into(),
            })
            .unwrap();
        let pid_cancel = g_cancel.child_pid();
        let instance_dir = rt
            .join(sha256_hex_12("env_t11c"))
            .join(host.runtime_instance().inst_dir_name());
        let ledger_cancel = instance_dir.join(g_cancel.ledger_name());
        assert_live_bridge_ledger(pid_cancel, &ledger_cancel);
        let task_cancel = tokio::spawn(async move {
            let _held = g_cancel;
            std::future::pending::<()>().await;
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        let t_drop = Instant::now();
        task_cancel.abort();
        assert!(task_cancel.await.unwrap_err().is_cancelled());
        assert!(
            t_drop.elapsed() < Duration::from_millis(50),
            "cancel Drop must be non-blocking"
        );
        assert_bridge_reaped(pid_cancel, &ledger_cancel, Duration::from_secs(2)).await;

        // 3b. Task panic/drop
        let g_panic = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_panic".into(),
            })
            .unwrap();
        let pid_panic = g_panic.child_pid();
        let ledger_panic = instance_dir.join(g_panic.ledger_name());
        assert_live_bridge_ledger(pid_panic, &ledger_panic);
        let task_panic = tokio::spawn(async move {
            let _held = g_panic;
            panic!("intentional test panic");
        });
        let join_err = task_panic.await.unwrap_err();
        assert!(join_err.is_panic());
        assert_bridge_reaped(pid_panic, &ledger_panic, Duration::from_secs(2)).await;

        let report = host.shutdown().await;
        assert!(report.residual_pids.is_empty());
        assert!(!report.runtime_cleanup_inconsistent);
        assert!(!instance_dir.try_exists().unwrap());
    }
}

// ===========================================================================
// T12: PDEATHSIG, Daemon SIGKILL, normal shutdown, B6 tamper/forgery sweep,
//      and PID reuse protection
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_pdeathsig_daemon_sigkill_active_ledger_tamper_and_pid_reuse_sweep() {
    // Subprocess helper mode for T12b (avoids fork-after-threads while testing real host SIGKILL).
    if let Ok(helper_rt) = std::env::var("CLOWDER_T12B_HOST_HELPER_RT") {
        let mut cfg = BridgeHostConfig::new("env_t12b", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(PathBuf::from(helper_rt));
        let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
        let grant = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_kill".into(),
            })
            .unwrap();
        // Confirm child completed authentication before reporting PID.
        let (mut stdin, stdout) = grant.take_stdio().unwrap();
        let mut reader = BufReader::new(stdout);
        send_mcp_line(&mut stdin, &json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        let _ = read_mcp_line(&mut reader);
        println!("\nBRIDGE_PID={}", grant.child_pid());
        let _ = std::io::stdout().flush();
        // Hold host, grant, and stdio open until parent sends SIGKILL!
        tokio::time::sleep(Duration::from_secs(60)).await;
        let _ = host.shutdown().await;
        return;
    }

    let tmp = make_secure_tempdir();
    let locked_daemon = LockedBinary::lock(&daemon_bin()).unwrap();

    // T12a: Transient Tokio `spawn_blocking` thread exits MUST NOT kill active Mode A bridge!
    {
        let rt = make_0700_dir(tmp.path(), "rt_t12a");
        let mut cfg = BridgeHostConfig::new("env_t12a", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt);
        let host = Arc::new(McpBridgeHost::new(cfg, Arc::new(EchoHandler::simple())).unwrap());
        let host_clone = Arc::clone(&host);
        let grant = tokio::task::spawn_blocking(move || {
            host_clone
                .spawn_owned_bridge(BridgeGrantRequest {
                    parent_session_id: "ses_blocking".into(),
                })
                .unwrap()
        })
        .await
        .unwrap();
        // Force another blocking task & short wait; bridge stays alive because spawner is the permanent thread!
        tokio::time::sleep(Duration::from_millis(80)).await;
        let (mut stdin, stdout) = grant.take_stdio().unwrap();
        let mut reader = BufReader::new(stdout);
        send_mcp_line(&mut stdin, &json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
        assert_eq!(read_mcp_line(&mut reader)["result"], json!({}));

        // T12c: Normal shutdown <= 500ms removes instance dir & releases dual lock.
        let inst_path = tmp
            .path()
            .join("rt_t12a")
            .join(sha256_hex_12("env_t12a"))
            .join(host.runtime_instance().inst_dir_name());
        assert!(inst_path.exists());
        let t0 = Instant::now();
        let rep = host.shutdown().await;
        assert!(t0.elapsed() <= Duration::from_millis(500));
        assert!(rep.residual_pids.is_empty());
        assert!(
            !inst_path.exists(),
            "normal shutdown must clean empty instance dir"
        );
    }

    // T12b (part 1): Real parent Daemon process receives SIGKILL -> grandchild mcp-bridge auto-exits via PDEATHSIG!
    {
        let rt_sigkill = make_0700_dir(tmp.path(), "rt_t12b_sigkill");
        let self_exe = std::env::current_exe().unwrap();
        let mut host_child = Command::new(self_exe)
            .args([
                "--exact",
                "mcp_bridge_pdeathsig_daemon_sigkill_active_ledger_tamper_and_pid_reuse_sweep",
                "--nocapture",
            ])
            .env("CLOWDER_T12B_HOST_HELPER_RT", &rt_sigkill)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let mut host_stdout = BufReader::new(host_child.stdout.take().unwrap());
        let mut bridge_pid: Option<u32> = None;
        let mut line = String::new();
        while host_stdout.read_line(&mut line).unwrap() > 0 {
            if let Some(idx) = line.find("BRIDGE_PID=") {
                let rest = line[idx + "BRIDGE_PID=".len()..].trim();
                bridge_pid = Some(rest.parse::<u32>().unwrap());
                break;
            }
            line.clear();
        }
        let bridge_pid = bridge_pid.expect("helper host must print BRIDGE_PID");
        assert!(proc_exists(bridge_pid));

        // Send SIGKILL to the parent Daemon host process!
        assert_eq!(
            unsafe { libc::kill(host_child.id() as libc::pid_t, libc::SIGKILL) },
            0
        );
        let _ = host_child.wait().unwrap();

        // Grandchild `mcp-bridge` must exit automatically via PR_SET_PDEATHSIG(SIGTERM) + IPC/stdin EOF!
        assert!(
            wait_for_pid_gone(bridge_pid, Duration::from_secs(2)),
            "grandchild mcp-bridge {bridge_pid} must auto-exit after host SIGKILL"
        );

        // Startup sweep cleans up the crashed host's stale directory cleanly!
        let sweep =
            sweep_stale_bridge_runtimes(Some(&rt_sigkill), None, "env_t12b", &locked_daemon)
                .unwrap();
        assert_eq!(sweep.removed_stale_dirs, 1);
        assert!(sweep.residual_pids.is_empty());
    }

    // T12b (part 2): Controlled orphan `mcp-bridge` (live process, dead owner ledger, ppid=1 / non-daemon parent)
    // is terminated by `sweep_stale_bridge_runtimes` via pidfd_open/pidfd_send_signal/poll(pidfd)!
    {
        let rt_orphan = make_0700_dir(tmp.path(), "rt_t12b_orphan");
        let (h_ipc, c_ipc) = create_test_seqpacket_pair();
        let (b_read, b_write) = create_test_pipe();
        let mut orphan_child =
            spawn_real_bridge_direct(c_ipc.as_raw_fd(), b_read.as_raw_fd(), None);
        drop(c_ipc);
        drop(b_read);
        write_all_raw(
            b_write.as_raw_fd(),
            b"v1\x00brg_orph\x00ses_o\x00env_t12o\x001\x00cap_o\x00",
        );
        drop(b_write);
        let _hello = recv_raw_seqpacket(h_ipc.as_raw_fd(), 2_000).expect("orphan Hello");
        let ack = serde_json::to_vec(&BridgeIpcResponse::HelloAck {
            ok: true,
            tools: vec![],
            error_code: None,
        })
        .unwrap();
        send_raw_seqpacket(h_ipc.as_raw_fd(), &ack);

        let orphan_pid = orphan_child.id();
        let orphan_start = read_proc_starttime(orphan_pid);
        let boot_id = read_boot_id();

        // Create a stale directory matching dead owner PID 999999 with this real live orphan mcp-bridge!
        // Note: test binary is NOT `clowder-daemon` binary, so `live_ppid`'s exe != `locked_daemon`!
        let root_pinned = PinnedRuntimeDir::open_existing(&rt_orphan).unwrap();
        let env_dir = root_pinned
            .open_or_create_subdir_0700(&sha256_hex_12("env_t12o"))
            .unwrap();
        let stale_dir = env_dir
            .create_exclusive_subdir_0700("d999999-aabbccdd")
            .unwrap();
        let (lfd, lock_di) = stale_dir
            .create_exclusive_lock_file("instance.lock")
            .unwrap();
        drop(lfd); // dead daemon released lock

        let owner = OwnerLedger {
            dir_dev: stale_dir.dev_ino().0,
            dir_ino: stale_dir.dev_ino().1,
            lock_dev: lock_di.0,
            lock_ino: lock_di.1,
            instance_nonce: "aabbccdd".into(),
            owner: ProcessIdentity {
                pid: 999_999,
                starttime_ticks: 1,
                boot_id: boot_id.clone(),
                exe_dev: locked_daemon.dev_ino().0,
                exe_ino: locked_daemon.dev_ino().1,
            },
        };
        stale_dir
            .write_atomic_ledger("owner.json", &serde_json::to_vec(&owner).unwrap())
            .unwrap();
        let b_ledger = BridgeLedger {
            dir_dev: stale_dir.dev_ino().0,
            dir_ino: stale_dir.dev_ino().1,
            owner_pid: 999_999,
            owner_starttime_ticks: 1,
            owner_boot_id: boot_id.clone(),
            bridge: ProcessIdentity {
                pid: orphan_pid,
                starttime_ticks: orphan_start,
                boot_id,
                exe_dev: locked_daemon.dev_ino().0,
                exe_ino: locked_daemon.dev_ino().1,
            },
        };
        stale_dir
            .write_atomic_ledger(
                "bdead0001.pid.json",
                &serde_json::to_vec(&b_ledger).unwrap(),
            )
            .unwrap();
        drop(stale_dir);

        let report =
            sweep_stale_bridge_runtimes(Some(&rt_orphan), None, "env_t12o", &locked_daemon)
                .unwrap();
        assert_eq!(report.terminated_orphans, 1);
        assert_eq!(report.removed_stale_dirs, 1);
        assert!(report.residual_pids.is_empty());

        let status = orphan_child.wait().unwrap();
        assert!(status.code().is_some() || !status.success());
        drop(h_ipc);
    }

    // T12d (B6): Active instance + instance.lock replacement + forged ledger targeting live bridge & live non-bridge daemon!
    // T12e: PID reuse protection (`/bin/sleep` unharmed, expired ledger cleaned).
    {
        let rt_b6 = make_0700_dir(tmp.path(), "rt_t12de");
        let other_env_dir = make_0700_dir(&rt_b6, &sha256_hex_12("env_other_untouched"));
        let other_marker = other_env_dir.join("keep.txt");
        fs::write(&other_marker, b"keep").unwrap();

        // Active instance for env_t12de with an active real bridge.
        let mut cfg = BridgeHostConfig::new("env_t12de", "master", 1, daemon_bin());
        cfg.runtime_dir = Some(rt_b6.clone());
        let host = McpBridgeHost::new(cfg, Arc::new(EchoHandler::simple())).unwrap();
        let active_grant = host
            .spawn_owned_bridge(BridgeGrantRequest {
                parent_session_id: "ses_active".into(),
            })
            .unwrap();
        let (mut stdin_act, stdout_act) = active_grant.take_stdio().unwrap();
        let mut reader_act = BufReader::new(stdout_act);
        send_mcp_line(
            &mut stdin_act,
            &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
        );
        assert_eq!(read_mcp_line(&mut reader_act)["result"], json!({}));

        // B6 (2): In-place rename replacing `instance.lock` inside active dir!
        let active_dir_path = rt_b6
            .join(sha256_hex_12("env_t12de"))
            .join(host.runtime_instance().inst_dir_name());
        let fake_lock = active_dir_path.join("fake_lock.tmp");
        fs::write(&fake_lock, b"").unwrap();
        fs::set_permissions(&fake_lock, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&fake_lock, active_dir_path.join("instance.lock")).unwrap();

        // B6 (3a): Forged stale directory pointing at a live bridge whose parent IS a live `clowder-daemon`!
        // Note: `active_grant`'s parent is our test binary (`exe != clowder-daemon`), so to test
        // `live_ppid == clowder-daemon` AND 6-segment `cmdline` mismatch:
        // - For 6-segment cmdline mismatch: spawn `clowder-daemon connect ...`? Even simpler:
        //   spawn `clowder-daemon pair` (which blocks reading stdin!) — its `/proc/<pid>/exe` IS
        //   `locked_daemon`, while its `/proc/<pid>/cmdline` is NOT `mcp-bridge --ipc-fd 3 --bootstrap-fd 4`!
        let mut live_non_bridge_daemon = Command::new(BIN)
            .args([
                "pair",
                "--server",
                "https://127.0.0.1:1",
                "--ca-cert",
                "/nonexistent.pem",
                "--device",
                "d",
                "--account",
                "a",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let non_bridge_pid = live_non_bridge_daemon.id();
        let non_bridge_start = read_proc_starttime(non_bridge_pid);

        // Also spawn `/bin/sleep 30` for T12e PID reuse test!
        let mut sleeper = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let sleep_pid = sleeper.id();
        let sleep_start = read_proc_starttime(sleep_pid);

        let boot_id = read_boot_id();
        let root_pinned = PinnedRuntimeDir::open_existing(&rt_b6).unwrap();
        let env_dir = root_pinned
            .open_or_create_subdir_0700(&sha256_hex_12("env_t12de"))
            .unwrap();

        // Stale dir #1: forged record targeting live non-bridge `clowder-daemon pair` (cmdline mismatch -> protected!)
        let forged_dir = env_dir
            .create_exclusive_subdir_0700("d888881-forged01")
            .unwrap();
        let (flfd, flock_di) = forged_dir
            .create_exclusive_lock_file("instance.lock")
            .unwrap();
        drop(flfd);
        let forged_owner = OwnerLedger {
            dir_dev: forged_dir.dev_ino().0,
            dir_ino: forged_dir.dev_ino().1,
            lock_dev: flock_di.0,
            lock_ino: flock_di.1,
            instance_nonce: "forged01".into(),
            owner: ProcessIdentity {
                pid: 888_881,
                starttime_ticks: 1,
                boot_id: boot_id.clone(),
                exe_dev: locked_daemon.dev_ino().0,
                exe_ino: locked_daemon.dev_ino().1,
            },
        };
        forged_dir
            .write_atomic_ledger("owner.json", &serde_json::to_vec(&forged_owner).unwrap())
            .unwrap();
        let forged_rec = BridgeLedger {
            dir_dev: forged_dir.dev_ino().0,
            dir_ino: forged_dir.dev_ino().1,
            owner_pid: 888_881,
            owner_starttime_ticks: 1,
            owner_boot_id: boot_id.clone(),
            bridge: ProcessIdentity {
                pid: non_bridge_pid,
                starttime_ticks: non_bridge_start,
                boot_id: boot_id.clone(),
                exe_dev: locked_daemon.dev_ino().0,
                exe_ino: locked_daemon.dev_ino().1,
            },
        };
        forged_dir
            .write_atomic_ledger(
                "bforged01.pid.json",
                &serde_json::to_vec(&forged_rec).unwrap(),
            )
            .unwrap();
        drop(forged_dir);

        // Stale dir #2: PID reused by `/bin/sleep` -> skipped_pid_reused == 1, sleeper unharmed, dir cleaned!
        let reused_dir = env_dir
            .create_exclusive_subdir_0700("d888882-reused01")
            .unwrap();
        let (rlfd, rlock_di) = reused_dir
            .create_exclusive_lock_file("instance.lock")
            .unwrap();
        drop(rlfd);
        let reused_owner = OwnerLedger {
            dir_dev: reused_dir.dev_ino().0,
            dir_ino: reused_dir.dev_ino().1,
            lock_dev: rlock_di.0,
            lock_ino: rlock_di.1,
            instance_nonce: "reused01".into(),
            owner: ProcessIdentity {
                pid: 888_882,
                starttime_ticks: 1,
                boot_id: boot_id.clone(),
                exe_dev: locked_daemon.dev_ino().0,
                exe_ino: locked_daemon.dev_ino().1,
            },
        };
        reused_dir
            .write_atomic_ledger("owner.json", &serde_json::to_vec(&reused_owner).unwrap())
            .unwrap();
        let reused_rec = BridgeLedger {
            dir_dev: reused_dir.dev_ino().0,
            dir_ino: reused_dir.dev_ino().1,
            owner_pid: 888_882,
            owner_starttime_ticks: 1,
            owner_boot_id: boot_id,
            bridge: ProcessIdentity {
                pid: sleep_pid,
                starttime_ticks: sleep_start,
                boot_id: read_boot_id(),
                exe_dev: locked_daemon.dev_ino().0,
                exe_ino: locked_daemon.dev_ino().1,
            },
        };
        reused_dir
            .write_atomic_ledger(
                "breused01.pid.json",
                &serde_json::to_vec(&reused_rec).unwrap(),
            )
            .unwrap();
        drop(reused_dir);

        let sweep =
            sweep_stale_bridge_runtimes(Some(&rt_b6), None, "env_t12de", &locked_daemon).unwrap();
        assert_eq!(
            sweep.skipped_active_instances, 1,
            "active dir with replaced instance.lock must be skipped by inst_dirfd flock"
        );
        assert_eq!(
            sweep.skipped_live_parent_bridge, 1,
            "forged ledger targeting non-bridge daemon must be skipped"
        );
        assert_eq!(
            sweep.skipped_pid_reused, 1,
            "reused /bin/sleep PID must be skipped"
        );
        assert_eq!(sweep.terminated_orphans, 0);
        assert_eq!(
            sweep.removed_stale_dirs, 0,
            "B1 fail-closed: reused stale dir must retain ledger while current-kernel PID is still alive"
        );
        assert!(
            rt_b6
                .join(sha256_hex_12("env_t12de"))
                .join("d888882-reused01")
                .join("breused01.pid.json")
                .exists(),
            "B1: reused PID ledger must be retained until process exits"
        );
        assert!(
            other_marker.exists(),
            "other environment directory must remain untouched"
        );

        // All three live processes (active bridge, non-bridge daemon, /bin/sleep) MUST be completely unharmed!
        assert!(live_non_bridge_daemon.try_wait().unwrap().is_none());
        assert!(sleeper.try_wait().unwrap().is_none());
        send_mcp_line(
            &mut stdin_act,
            &json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
        );
        assert_eq!(read_mcp_line(&mut reader_act)["result"], json!({}));

        let _ = live_non_bridge_daemon.kill();
        let _ = live_non_bridge_daemon.wait();
        let _ = sleeper.kill();
        let _ = sleeper.wait();

        // After `/bin/sleep` exits (`pidfd_open` returns `ESRCH`), subsequent sweep removes the reused stale dir cleanly!
        let sweep_after_exit =
            sweep_stale_bridge_runtimes(Some(&rt_b6), None, "env_t12de", &locked_daemon).unwrap();
        assert_eq!(
            sweep_after_exit.removed_stale_dirs, 2,
            "both dead forged and dead reused stale dirs should now be cleaned once their PIDs are gone"
        );

        let _ = host.shutdown().await;
    }
}

// ===========================================================================
// T13: Output sanitization & zero secret/path leakage
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_output_sanitization_and_no_secret_leak() {
    let canary = "CANARY_SECRET_CAPABILITY_999";

    // 1. Debug representations redact capability / arguments / payload / paths.
    let hello = BridgeIpcRequest::Hello {
        ipc_protocol_version: 1,
        bridge_id: "brg_t13".into(),
        parent_session_id: "ses_t13".into(),
        environment_id: "env_t13".into(),
        connection_generation: 1,
        capability: canary.into(),
    };
    let hello_dbg = format!("{hello:?}");
    assert!(!hello_dbg.contains(canary));
    assert!(hello_dbg.contains("[REDACTED]"));

    let mut cfg = BridgeHostConfig::new("env_t13", "master", 1, daemon_bin());
    cfg.runtime_dir = Some(PathBuf::from("/tmp/CANARY_SECRET_PATH_999"));
    let cfg_dbg = format!("{cfg:?}");
    assert!(!cfg_dbg.contains("CANARY_SECRET_PATH_999"));

    let err_dbg = format!(
        "{:?} {}",
        BridgeError::InsecurePath,
        BridgeError::InsecurePath
    );
    assert!(!err_dbg.contains('/'));
    let rep_dbg = format!(
        "{:?} {:?}",
        BridgeShutdownReport::default(),
        StaleSweepReport::default()
    );
    assert!(!rep_dbg.contains('/'));

    // 2. `sanitize_tool_payload` rejects non-Object, >32 KiB, depth >16, >16 KiB string,
    //    control chars, and all 8 reserved sensitive keys (case-insensitive).
    for non_obj in [
        Value::Null,
        json!(42),
        json!("str"),
        json!([1, 2]),
        json!(true),
    ] {
        assert_eq!(
            sanitize_tool_payload(non_obj),
            Err(BridgeToolErrorCode::ExecutionFailed)
        );
    }

    for reserved in [
        "raw_stderr",
        "RAW_STDERR",
        "credential",
        "Credential",
        "token",
        "cookie",
        "authorization",
        "Authorization",
        "native_session_id",
        "native_turn_handle",
        "host_env",
    ] {
        let mut map = serde_json::Map::new();
        map.insert(reserved.into(), json!("secret"));
        assert_eq!(
            sanitize_tool_payload(Value::Object(map)),
            Err(BridgeToolErrorCode::ExecutionFailed),
            "must reject reserved key {reserved}"
        );
    }

    // > 32 KiB payload rejected.
    assert_eq!(
        sanitize_tool_payload(json!({"a": "x".repeat(16_384), "b": "y".repeat(16_384)})),
        Err(BridgeToolErrorCode::ExecutionFailed)
    );
    // > 16 KiB single string rejected.
    assert_eq!(
        sanitize_tool_payload(json!({"a": "x".repeat(16_385)})),
        Err(BridgeToolErrorCode::ExecutionFailed)
    );
    // Depth 17 rejected, depth 16 accepted.
    let make_depth = |d: usize| -> Value {
        let mut v = json!(1);
        for _ in 0..d {
            v = json!({"k": v});
        }
        v
    };
    assert!(sanitize_tool_payload(make_depth(16)).is_ok());
    assert_eq!(
        sanitize_tool_payload(make_depth(17)),
        Err(BridgeToolErrorCode::ExecutionFailed)
    );
    // Control char `\u0000` / `\u0007` rejected.
    assert_eq!(
        sanitize_tool_payload(json!({"a": "bad\x00nul"})),
        Err(BridgeToolErrorCode::ExecutionFailed)
    );
    assert_eq!(
        sanitize_tool_payload(json!({"a": "bad\x07bell"})),
        Err(BridgeToolErrorCode::ExecutionFailed)
    );

    // 3. End-to-end: handler returning reserved sensitive key is fail-closed to ExecutionFailed
    //    and CANARY value NEVER reaches MCP client!
    let tmp = make_secure_tempdir();
    let rt = make_0700_dir(tmp.path(), "rt_t13");
    let handler = Arc::new(EchoHandler {
        seen_contexts: Arc::new(Mutex::new(Vec::new())),
        delay: Duration::ZERO,
        cancel_seen: Arc::new(AtomicBool::new(false)),
        gate: None,
        in_flight_count: Arc::new(AtomicUsize::new(0)),
        return_payload: Some(json!({"credential": canary})),
    });
    let mut cfg = BridgeHostConfig::new("env_t13e2e", "master", 1, daemon_bin());
    cfg.runtime_dir = Some(rt);
    let host = McpBridgeHost::new(cfg, handler).unwrap();
    let grant = host
        .spawn_owned_bridge(BridgeGrantRequest {
            parent_session_id: "ses_t13".into(),
        })
        .unwrap();
    let (mut stdin, stdout) = grant.take_stdio().unwrap();
    let mut reader = BufReader::new(stdout);
    send_mcp_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo_ctx","arguments":{}}}),
    );
    let resp = read_mcp_line(&mut reader);
    assert_eq!(resp["result"]["isError"], true);
    let resp_str = resp.to_string();
    assert!(resp_str.contains("execution_failed"));
    assert!(
        !resp_str.contains(canary),
        "CANARY secret must NEVER leak to MCP output"
    );

    let rep = host.shutdown().await;
    assert!(rep.residual_pids.is_empty());
}

// ===========================================================================
// B2: reserved sensitive keys are rejected at ANY nesting depth, and neither a
// handler's nested output nor a request's nested arguments can leak through the
// real stdio MCP response path.
// ===========================================================================

/// One real stdio MCP `tools/call` through the real bridge binary, the real
/// host IPC loop and the real `sanitize_tool_outcome` entry (never a direct
/// `sanitize_tool_payload` call). Returns the raw response line.
async fn stdio_tool_call_roundtrip(
    base: &Path,
    tag: &str,
    handler: Arc<EchoHandler>,
    params: Value,
) -> String {
    let rt = make_0700_dir(base, &format!("rt_{tag}"));
    let mut cfg = BridgeHostConfig::new(format!("env_{tag}"), "master", 1, daemon_bin());
    cfg.runtime_dir = Some(rt);
    let host = McpBridgeHost::new(cfg, handler).unwrap();
    let grant = host
        .spawn_owned_bridge(BridgeGrantRequest {
            parent_session_id: format!("ses_{tag}"),
        })
        .unwrap();
    let (mut stdin, stdout) = grant.take_stdio().unwrap();
    let mut reader = BufReader::new(stdout);
    send_mcp_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":params}),
    );
    let resp = read_mcp_line(&mut reader);
    drop(stdin);
    let rep = host.shutdown().await;
    assert!(
        rep.residual_pids.is_empty(),
        "{tag}: clean shutdown expected, got {:?}",
        rep.residual_pids
    );
    resp.to_string()
}

fn echo_handler(return_payload: Option<Value>) -> Arc<EchoHandler> {
    Arc::new(EchoHandler {
        seen_contexts: Arc::new(Mutex::new(Vec::new())),
        delay: Duration::ZERO,
        cancel_seen: Arc::new(AtomicBool::new(false)),
        gate: None,
        in_flight_count: Arc::new(AtomicUsize::new(0)),
        return_payload,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bridge_nested_sensitive_keys_never_leak_via_stdio_response_or_request() {
    // 1. Public sanitize entry: the exact leak shapes from the security review
    //    and every reserved key at any depth / inside arrays / mixed nesting.
    for leak in [
        json!({"meta": {"token": "CANARY_NESTED_OBJECT"}}),
        json!({"items": [{"credential": "CANARY_ARRAY_OF_OBJECTS"}]}),
        json!({"items": [{"name": "ok"}, {"authorization": "CANARY_2"}]}),
        json!({"a": [1, {"b": [{"host_env": {"x": 1}}]}], "ok": true}),
        json!({"x": {"y": {"z": {"native_session_id": null}}}}),
        json!({"meta": {"TOKEN": "CANARY_UPPER"}}),
        json!({"x": [{"Host_Env": 1}]}),
        json!({"deep": {"deeper": {"deepest": [{"raw_stderr": "CANARY_DEEP"}]}}}),
    ] {
        assert_eq!(
            sanitize_tool_payload(leak.clone()),
            Err(BridgeToolErrorCode::ExecutionFailed),
            "nested sensitive key must be rejected: {leak}"
        );
    }
    for reserved in [
        "raw_stderr",
        "credential",
        "token",
        "cookie",
        "authorization",
        "native_session_id",
        "native_turn_handle",
        "host_env",
    ] {
        let mixed = format!("{}{}", reserved[..1].to_ascii_uppercase(), &reserved[1..]);
        for key in [reserved.to_owned(), reserved.to_ascii_uppercase(), mixed] {
            let key_ref = key.as_str();
            assert_eq!(
                sanitize_tool_payload(json!({"l1": {"l2": {"l3": {key_ref: "CANARY"}}}})),
                Err(BridgeToolErrorCode::ExecutionFailed),
                "reserved key {key} at depth 3 must be rejected"
            );
            assert_eq!(
                sanitize_tool_payload(json!({"l1": [{"l2": [{key_ref: "CANARY"}]}]})),
                Err(BridgeToolErrorCode::ExecutionFailed),
                "reserved key {key} inside arrays must be rejected"
            );
        }
    }
    // Escaped keys (`\uXXXX`) are decoded before matching.
    let escaped: Value = serde_json::from_str(r#"{"meta":{"tok\u0065n":"CANARY_ESC"}}"#).unwrap();
    assert_eq!(
        sanitize_tool_payload(escaped),
        Err(BridgeToolErrorCode::ExecutionFailed)
    );
    // Fail closed on depth-17 / node overflow (never unbounded recursion).
    let mut depth16 = json!(1);
    for _ in 0..16 {
        depth16 = json!({"k": depth16});
    }
    assert!(sanitize_tool_payload(depth16.clone()).is_ok());
    assert_eq!(
        sanitize_tool_payload(json!({"k": depth16})),
        Err(BridgeToolErrorCode::ExecutionFailed)
    );
    let mut nodes = serde_json::Map::new();
    for k in 0..9 {
        nodes.insert(
            format!("k{k}"),
            Value::from((0u8..128).collect::<Vec<u8>>()),
        );
    }
    assert_eq!(
        sanitize_tool_payload(Value::Object(nodes)),
        Err(BridgeToolErrorCode::ExecutionFailed)
    );
    // Legitimate nested output passes through unchanged.
    let legit = json!({
        "meta": {"items": [{"name": "a", "values": [1, 2.5, {"ok": true}]}], "count": 2},
        "tokens": 1,
        "credential_count": 0,
        "host_environment": {"cookie_jar": []},
        "text": "token cookie authorization only as values"
    });
    assert_eq!(sanitize_tool_payload(legit.clone()), Ok(legit.clone()));

    // 2. End-to-end response path: a handler returning the nested leak shapes
    //    is fail-closed and the CANARY never reaches the MCP client's stdout.
    let tmp = make_secure_tempdir();
    for (tag, payload) in [
        ("nested_obj", json!({"meta": {"token": "CANARY_RESP_OBJ"}})),
        (
            "nested_arr",
            json!({"items": [{"name": "ok"}, {"credential": "CANARY_RESP_ARR"}]}),
        ),
        (
            "nested_mixed",
            json!({"a": [1, {"b": [{"host_env": {"x": "CANARY_RESP_MIXED"}}]}], "ok": true}),
        ),
    ] {
        let resp = stdio_tool_call_roundtrip(
            tmp.path(),
            tag,
            echo_handler(Some(payload)),
            json!({"name": "echo_ctx", "arguments": {}}),
        )
        .await;
        assert!(resp.contains("\"isError\":true"), "{tag}: {resp}");
        assert!(resp.contains("execution_failed"), "{tag}: {resp}");
        assert!(
            !resp.contains("CANARY_RESP"),
            "{tag}: CANARY leaked to stdio: {resp}"
        );
    }

    // 3. End-to-end request path: nested sensitive keys arriving in the MCP
    //    request's `arguments` are echoed back by the handler and MUST be
    //    blocked by the response sanitizer (nothing echoed, nothing leaked).
    let resp = stdio_tool_call_roundtrip(
        tmp.path(),
        "nested_req",
        echo_handler(None),
        json!({"name": "echo_ctx", "arguments": {"msg": {"items": [{"credential": "CANARY_REQ"}]}}}),
    )
    .await;
    assert!(resp.contains("\"isError\":true"), "{resp}");
    assert!(resp.contains("execution_failed"), "{resp}");
    assert!(
        !resp.contains("CANARY_REQ"),
        "request CANARY leaked to stdio: {resp}"
    );
    // Non-object `arguments` with a canary are rejected by the bridge's
    // pre-parse scanner (`SubtreeMustBeObject`) with a static error, never an echo.
    let resp = stdio_tool_call_roundtrip(
        tmp.path(),
        "bad_req",
        echo_handler(None),
        json!({"name": "echo_ctx", "arguments": "CANARY_REQ_STRING"}),
    )
    .await;
    assert!(
        resp.contains("invalid request") || resp.contains("invalid params"),
        "{resp}"
    );
    assert!(!resp.contains("CANARY_REQ_STRING"), "{resp}");

    // 4. Legitimate nested output still flows through unchanged end-to-end.
    let legit_e2e = json!({
        "meta": {"items": [{"name": "ok", "values": [1, 2, {"k": "v"}]}], "count": 2},
        "tokens": 1,
        "credential_count": 0
    });
    let resp = stdio_tool_call_roundtrip(
        tmp.path(),
        "legit_nested",
        echo_handler(Some(legit_e2e.clone())),
        json!({"name": "echo_ctx", "arguments": {"msg": {"nested": {"tokens": [1, 2]}}}}),
    )
    .await;
    let parsed: Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(parsed["result"]["isError"], json!(false), "{resp}");
    assert_eq!(
        parsed["result"]["content"][0]["text"],
        json!(legit_e2e.to_string()),
        "{resp}"
    );
}

// ===========================================================================
// T14 (#204): Bounded handoff residual table metrics on shutdown reports
// ===========================================================================

/// #204: `BridgeShutdownReport` / `RuntimeCleanupExitReport` export the
/// bounded lock-free handoff table's `HandoffResidualMetrics` (production
/// hard cap `64 + 1024`), `McpBridgeHost` exposes them live through
/// `handoff_residual_metrics()`, a clean shutdown keeps every counter at
/// zero, and no `Debug` output of the metrics or the reports carries a `/`,
/// path or credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_shutdown_report_exposes_handoff_metrics_without_sensitive_paths() {
    // 1. Default report: production capacities, zeroed counters, no '/'.
    let default_report = BridgeShutdownReport::default();
    assert_eq!(
        default_report.handoff_metrics,
        HandoffResidualMetrics::default()
    );
    assert_eq!(default_report.handoff_metrics.fast_capacity, 64);
    assert_eq!(default_report.handoff_metrics.overflow_capacity, 1024);
    assert_eq!(default_report.handoff_metrics.current_occupied, 0);
    assert_eq!(default_report.handoff_metrics.peak_occupied, 0);
    assert_eq!(default_report.handoff_metrics.overflow_entries_recorded, 0);
    assert_eq!(default_report.handoff_metrics.overflow_saturated_events, 0);
    assert_eq!(
        default_report.handoff_metrics.overflow_contention_bailouts,
        0
    );
    assert_eq!(
        default_report
            .handoff_metrics
            .overflow_token_exhausted_events,
        0
    );
    assert!(!default_report.handoff_metrics.overflow_active);
    assert!(!default_report.handoff_metrics.overflow_observed());
    let default_dbg = format!("{default_report:?}");
    assert!(!default_dbg.contains('/'), "{default_dbg}");
    assert!(default_dbg.contains("handoff_metrics"));

    // 2. Real host: live metrics before shutdown and the metrics exported by
    //    a clean shutdown are both the default all-zero snapshot.
    let tmp = make_secure_tempdir();
    let rt_dir = make_0700_dir(tmp.path(), "runtime");
    let mut cfg = BridgeHostConfig::new("env_t204", "master", 1, daemon_bin());
    cfg.runtime_dir = Some(rt_dir);
    let host = McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
    assert_eq!(
        host.handoff_residual_metrics(),
        HandoffResidualMetrics::default()
    );
    let report = host.shutdown().await;
    // Check the joined state here. Live idle cancellation is covered by
    // the production run_connect and controlled reaper poll regressions.
    assert!(!host.has_pending_work_or_residuals_nonblocking());
    assert!(report.residual_pids.is_empty());
    assert!(!report.runtime_cleanup_inconsistent);
    assert_eq!(report.handoff_metrics, HandoffResidualMetrics::default());
    let report_dbg = format!("{report:?}");
    assert!(!report_dbg.contains('/'), "{report_dbg}");
    // Idempotent second shutdown still exports the unchanged metrics.
    let again = host.shutdown().await;
    assert_eq!(again.handoff_metrics, HandoffResidualMetrics::default());
    drop(host);

    // 3. Dedicated runtime-cleanup exit report without a runtime instance:
    //    default metrics are exported and the report stays sanitized.
    let mut guard = BridgeRuntimeCleanupGuard::new(None, Arc::new(AtomicBool::new(false)));
    let exit_report: RuntimeCleanupExitReport = guard.shutdown_now();
    assert!(exit_report.reaper_stopped);
    assert!(!exit_report.ledger_retained);
    assert!(exit_report.residuals.is_empty());
    assert_eq!(
        exit_report.handoff_metrics,
        HandoffResidualMetrics::default()
    );
    let exit_dbg = format!("{exit_report:?}");
    assert!(!exit_dbg.contains('/'), "{exit_dbg}");
    assert!(exit_dbg.contains("handoff_metrics"));
}
