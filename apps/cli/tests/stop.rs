use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use clowder_cli::profile::{Profile, save_atomic};
use serde_json::Value;
use tempfile::tempdir;

const SERVER_SCRIPT: &str = r#"
import http.server
import json
import ssl
import sys
import threading
import urllib.parse

cert, key, port_file, log_file, mode, expected_token = sys.argv[1:7]

REQUEST_ID = "req_stop_fixture_0001"
SESSION_ID = "ses_demo"
lock = threading.Lock()
get_count = 0

def detail_pending():
    return {
        "events": [],
        "stop_pending": True,
        "active_request_id": REQUEST_ID,
        "echo": expected_token,
    }

def terminal_event(status, error):
    return {
        "request_id": REQUEST_ID,
        "seq": 3,
        "kind": "terminal",
        "event": {"kind": "terminal", "status": status, "error": error},
        "created_at": 30,
    }

def detail_with(events, stop_pending, active_request_id):
    return {
        "events": events,
        "stop_pending": stop_pending,
        "active_request_id": active_request_id,
        "echo": expected_token,
    }

def detail_for_mode():
    global get_count
    with lock:
        get_count += 1
        count = get_count
    if mode in ("unconfirmed", "duplicate", "token_echo"):
        # In duplicate mode the fixture only replays the same 202; Server-side
        # duplicate idempotency (single marker/outbound) is proven by the
        # isolated real run-and-prove flow, not by this mock.
        return 200, detail_pending()
    if mode == "interrupted":
        return 200, detail_with([terminal_event("interrupted", "user")], False, None)
    if mode == "interrupted_after_second_get":
        if count < 2:
            return 200, detail_pending()
        return 200, detail_with([terminal_event("interrupted", "user")], False, None)
    if mode == "stop_failed":
        event = {
            "request_id": REQUEST_ID,
            "seq": 2,
            "kind": "stop_failed",
            "event": {"kind": "stop_failed", "error": "not_active"},
            "created_at": 20,
        }
        return 200, detail_with([event], False, REQUEST_ID)
    if mode == "terminal_failed":
        return 200, detail_with([terminal_event("failed", "rate_limited")], False, None)
    if mode == "terminal_succeeded":
        return 200, detail_with([terminal_event("succeeded", None)], False, None)
    if mode == "malformed_detail":
        return 200, {"events": "bad", "stop_pending": True, "active_request_id": REQUEST_ID}
    return 200, detail_pending()

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _send(self, status, payload):
        data = json.dumps(payload, separators=(",", ":")).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _send_raw(self, status, data):
        self.send_response(status)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _handle(self):
        length = int(self.headers.get("Content-Length", "0") or "0")
        raw = self.rfile.read(length) if length else b""
        auth = self.headers.get("Authorization", "")
        try:
            body = json.loads(raw.decode()) if raw else None
        except Exception:
            body = None
        entry = {
            "method": self.command,
            "path": self.path,
            "auth_ok": auth == "Bearer " + expected_token,
            "token_in_path": expected_token in self.path,
            "token_in_body": expected_token in raw.decode(errors="replace"),
            "body": body,
        }
        with open(log_file, "a", encoding="utf-8") as handle:
            handle.write(json.dumps(entry, separators=(",", ":")) + "\n")
        if mode == "expired":
            self._send(401, {"error": "unauthenticated"})
            return
        if not entry["auth_ok"]:
            self._send(401, {"error": "unauthenticated"})
            return
        path = urllib.parse.urlparse(self.path).path
        if self.command == "POST" and path == "/api/sessions/ses_demo/stop":
            if mode == "disconnect_post":
                self.close_connection = True
                return
            if mode == "non_json_post":
                self._send_raw(202, b"accepted")
                return
            if mode == "unsupported":
                self._send(422, {"error": "interrupt_unsupported"})
                return
            if mode == "offline":
                self._send(409, {"error": "environment_offline"})
                return
            if mode == "forbidden":
                self._send(403, {"error": "forbidden"})
                return
            if mode == "auth":
                self._send(401, {"error": "unauthenticated"})
                return
            if mode == "conflict":
                self._send(409, {"error": "no_active_turn"})
                return
            if mode == "token_echo":
                self._send(202, {
                    "state": "stop_requested",
                    "request_id": REQUEST_ID,
                    "echo": expected_token,
                })
                return
            self._send(202, {"state": "stop_requested", "request_id": REQUEST_ID})
            return
        if self.command == "GET" and path == "/api/sessions/ses_demo":
            if mode == "disconnect_get":
                self.close_connection = True
                return
            if mode == "non_json_get":
                self._send_raw(200, b"not json")
                return
            if mode == "wait_auth":
                self._send(401, {"error": "unauthenticated"})
                return
            if mode == "wait_forbidden":
                self._send(403, {"error": "forbidden"})
                return
            if mode == "wait_404":
                self._send(404, {"error": "not_found"})
                return
            status, payload = detail_for_mode()
            self._send(status, payload)
            return
        self._send(404, {"error": "not_found"})

    do_GET = _handle
    do_POST = _handle

class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

server = Server(("127.0.0.1", 0), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)
server.socket = context.wrap_socket(server.socket, server_side=True)
with open(port_file, "w", encoding="utf-8") as handle:
    handle.write(str(server.server_address[1]))
server.serve_forever()
"#;

struct TlsFixture {
    child: Child,
    port: u16,
    ca_pem: PathBuf,
    log: PathBuf,
}

impl Drop for TlsFixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn openssl(args: &[&str]) {
    let output = Command::new("openssl").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "openssl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn generate_cert(root: &Path) -> PathBuf {
    let ca_key = root.join("ca.key");
    let ca_pem = root.join("ca.pem");
    let server_key = root.join("server.key");
    let server_csr = root.join("server.csr");
    let server_pem = root.join("server.pem");
    let ca_config = root.join("ca.cnf");
    let server_config = root.join("server.cnf");
    fs::write(
        &ca_config,
        "[req]\ndistinguished_name=req_distinguished_name\nx509_extensions=v3_ca\nprompt=no\n[req_distinguished_name]\nCN=CLI stop test CA\n[v3_ca]\nbasicConstraints=critical,CA:true,pathlen:1\nkeyUsage=critical,keyCertSign,cRLSign\n",
    )
    .unwrap();
    fs::write(
        &server_config,
        "[req]\ndistinguished_name=req_distinguished_name\nprompt=no\n[req_distinguished_name]\nCN=localhost\n[v3_server]\nsubjectAltName=DNS:localhost\nbasicConstraints=critical,CA:false\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();
    openssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "1",
        "-config",
        ca_config.to_str().unwrap(),
        "-keyout",
        ca_key.to_str().unwrap(),
        "-out",
        ca_pem.to_str().unwrap(),
    ]);
    openssl(&[
        "req",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-config",
        server_config.to_str().unwrap(),
        "-keyout",
        server_key.to_str().unwrap(),
        "-out",
        server_csr.to_str().unwrap(),
    ]);
    openssl(&[
        "x509",
        "-req",
        "-in",
        server_csr.to_str().unwrap(),
        "-CA",
        ca_pem.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        server_config.to_str().unwrap(),
        "-extensions",
        "v3_server",
        "-out",
        server_pem.to_str().unwrap(),
    ]);
    server_pem
}

fn start_server(root: &Path, mode: &str, expected_token: &str) -> TlsFixture {
    let server_pem = generate_cert(root);
    let script = root.join("stop_server.py");
    fs::write(&script, SERVER_SCRIPT).unwrap();
    let port_file = root.join("port");
    let log = root.join("requests.jsonl");
    let stderr_path = root.join("python.err");
    let stderr = fs::File::create(&stderr_path).unwrap();
    let child = Command::new("python3")
        .arg(&script)
        .arg(&server_pem)
        .arg(root.join("server.key"))
        .arg(&port_file)
        .arg(&log)
        .arg(mode)
        .arg(expected_token)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let port = loop {
        if let Ok(text) = fs::read_to_string(&port_file)
            && let Ok(port) = text.trim().parse::<u16>()
        {
            break port;
        }
        if Instant::now() >= deadline {
            let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!("python HTTPS fixture did not start: {stderr}");
        }
        thread::sleep(Duration::from_millis(20));
    };
    TlsFixture {
        child,
        port,
        ca_pem: root.join("ca.pem"),
        log,
    }
}

fn save_profile(root: &Path, server: &str, token: &str) -> PathBuf {
    let dir = root.join("profile");
    fs::create_dir(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = dir.join("profiles.json");
    save_atomic(
        &path,
        "work",
        &Profile {
            server: server.to_owned(),
            token: token.to_owned(),
            ca_cert: None,
        },
    )
    .unwrap();
    path
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_clowder-cli"))
        .args(args)
        .output()
        .unwrap()
}

fn json_line(output: &std::process::Output) -> Value {
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    let trimmed = text.trim_end_matches('\n');
    assert_eq!(trimmed.lines().count(), 1, "expected one JSON line: {text}");
    serde_json::from_str(trimmed).unwrap()
}

fn stop_args<'a>(profile_file: &'a str, ca_pem: &'a str, extra: &'a [&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "stop",
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca_pem,
        "--session",
        "ses_demo",
        "--generation",
        "7",
    ];
    args.extend_from_slice(extra);
    args
}

fn requests(log: &Path) -> Vec<Value> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn with_fixture<F>(mode: &str, check: F)
where
    F: FnOnce(&TlsFixture, &Path, &str, &str, &str),
{
    let dir = tempdir().unwrap();
    let token = "clw_token_stop_fixture_0001";
    let fixture = start_server(dir.path(), mode, token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap().to_owned();
    let ca = fixture.ca_pem.to_str().unwrap().to_owned();
    let profile_before = fs::read(&profile_path).unwrap();
    check(&fixture, &profile_path, &profile_file, &ca, token);
    let profile_after = fs::read(&profile_path).unwrap();
    assert_eq!(
        profile_after, profile_before,
        "stop must not modify profile"
    );
    let saved: Value = serde_json::from_slice(&profile_after).unwrap();
    assert_eq!(saved["profiles"]["work"]["token"], token);
}

#[test]
fn accepted_stop_returns_accepted_without_wait_and_does_not_retry() {
    with_fixture("accepted", |fixture, _path, profile_file, ca, token| {
        let args = stop_args(profile_file, ca, &[]);
        let output = run_cli(&args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let body = json_line(&output);
        assert_eq!(
            body,
            serde_json::json!({
                "state": "accepted",
                "session_id": "ses_demo",
                "request_id": "req_stop_fixture_0001",
            })
        );
        let raw = String::from_utf8(output.stdout.clone()).unwrap();
        assert!(!raw.contains(token));
        let logged = requests(&fixture.log);
        assert_eq!(
            logged.len(),
            1,
            "must send exactly one stop POST: {logged:?}"
        );
        assert_eq!(logged[0]["method"], "POST");
        assert_eq!(logged[0]["path"], "/api/sessions/ses_demo/stop");
        assert_eq!(logged[0]["auth_ok"], true);
        assert_eq!(logged[0]["token_in_path"], false);
        assert_eq!(logged[0]["token_in_body"], false);
        assert_eq!(
            logged[0]["body"],
            serde_json::json!({"connection_generation": 7})
        );
    });
}

#[test]
fn unconfirmed_stop_after_wait_limit_keeps_stop_pending_without_retrying_post() {
    with_fixture("unconfirmed", |fixture, _path, profile_file, ca, _token| {
        let args = stop_args(profile_file, ca, &["--wait", "1"]);
        let started = Instant::now();
        let output = run_cli(&args);
        assert!(started.elapsed() >= Duration::from_millis(900));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "wait deadline must bound the poll loop: {:?}",
            started.elapsed()
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let body = json_line(&output);
        assert_eq!(
            body,
            serde_json::json!({
                "state": "unconfirmed",
                "session_id": "ses_demo",
                "request_id": "req_stop_fixture_0001",
                "stop_pending": true,
            })
        );
        let logged = requests(&fixture.log);
        let posts: Vec<_> = logged
            .iter()
            .filter(|entry| entry["method"] == "POST")
            .collect();
        let gets: Vec<_> = logged
            .iter()
            .filter(|entry| entry["method"] == "GET")
            .collect();
        assert_eq!(posts.len(), 1, "wait must not re-send stop POST");
        assert!(gets.len() >= 2, "wait must poll authoritative detail");
        assert!(
            logged
                .iter()
                .all(|entry| entry["path"] == "/api/sessions/ses_demo/stop"
                    || entry["path"] == "/api/sessions/ses_demo")
        );
    });
}

#[test]
fn interrupted_stop_waits_for_authoritative_terminal_and_maps_interrupted() {
    with_fixture(
        "interrupted_after_second_get",
        |fixture, _path, profile_file, ca, _token| {
            let args = stop_args(profile_file, ca, &["--wait", "2"]);
            let output = run_cli(&args);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            let body = json_line(&output);
            assert_eq!(
                body,
                serde_json::json!({
                    "state": "interrupted",
                    "session_id": "ses_demo",
                    "request_id": "req_stop_fixture_0001",
                    "terminal_status": "interrupted",
                    "error": "user",
                })
            );
            let logged = requests(&fixture.log);
            assert_eq!(
                logged
                    .iter()
                    .filter(|entry| entry["method"] == "POST")
                    .count(),
                1
            );
            assert!(
                logged
                    .iter()
                    .filter(|entry| entry["method"] == "GET")
                    .count()
                    >= 2
            );
        },
    );
}

#[test]
fn failed_stop_maps_stop_failed_event() {
    with_fixture(
        "stop_failed",
        |_fixture, _path, profile_file, ca, _token| {
            let args = stop_args(profile_file, ca, &["--wait", "1"]);
            let output = run_cli(&args);
            assert_eq!(output.status.code(), Some(5));
            assert_eq!(
                json_line(&output),
                serde_json::json!({
                    "state": "failed",
                    "session_id": "ses_demo",
                    "request_id": "req_stop_fixture_0001",
                    "error": "not_active",
                })
            );
        },
    );
}

#[test]
fn failed_stop_maps_terminal_failed_and_preserves_safe_error_category() {
    with_fixture(
        "terminal_failed",
        |_fixture, _path, profile_file, ca, _token| {
            let args = stop_args(profile_file, ca, &["--wait", "1"]);
            let output = run_cli(&args);
            assert_eq!(output.status.code(), Some(5));
            assert_eq!(
                json_line(&output),
                serde_json::json!({
                    "state": "failed",
                    "session_id": "ses_demo",
                    "request_id": "req_stop_fixture_0001",
                    "terminal_status": "failed",
                    "error": "rate_limited",
                })
            );
        },
    );
}

#[test]
fn failed_stop_maps_succeeded_terminal_that_won_before_interrupt() {
    with_fixture(
        "terminal_succeeded",
        |_fixture, _path, profile_file, ca, _token| {
            let args = stop_args(profile_file, ca, &["--wait", "1"]);
            let output = run_cli(&args);
            assert_eq!(output.status.code(), Some(5));
            let body = json_line(&output);
            assert_eq!(
                body,
                serde_json::json!({
                    "state": "failed",
                    "session_id": "ses_demo",
                    "request_id": "req_stop_fixture_0001",
                    "terminal_status": "succeeded",
                    "error": null,
                })
            );
        },
    );
}

#[test]
fn stop_rejections_map_unsupported_offline_forbidden_conflict_and_auth() {
    for (mode, exit, error) in [
        ("unsupported", 5, "interrupt_unsupported"),
        ("offline", 5, "environment_offline"),
        ("forbidden", 5, "forbidden"),
        ("conflict", 5, "no_active_turn"),
        ("auth", 4, "unauthenticated"),
    ] {
        with_fixture(mode, |fixture, _path, profile_file, ca, token| {
            let args = stop_args(profile_file, ca, &[]);
            let output = run_cli(&args);
            assert_eq!(
                output.status.code(),
                Some(exit),
                "{mode}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            let body = json_line(&output);
            assert_eq!(
                body,
                serde_json::json!({
                    "state": "failed",
                    "session_id": "ses_demo",
                    "request_id": null,
                    "error": error,
                }),
                "{mode}"
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
            let logged = requests(&fixture.log);
            assert_eq!(logged.len(), 1, "{mode}: no retry");
            assert_eq!(logged[0]["method"], "POST");
        });
    }
}

// CLI has no local stop state: each invocation sends one POST and projects the
// Server response. Server-side idempotency for duplicate stops (same
// request_id, single marker and single outbound frame) is proven by the
// isolated real run-and-prove flow.
#[test]
fn duplicate_stop_returns_same_accepted_request_and_cli_sends_one_post_per_call() {
    with_fixture("duplicate", |fixture, _path, profile_file, ca, _token| {
        let args = stop_args(profile_file, ca, &[]);
        let first = run_cli(&args);
        let second = run_cli(&args);
        assert_eq!(first.status.code(), Some(0));
        assert_eq!(second.status.code(), Some(0));
        let first_body = json_line(&first);
        let second_body = json_line(&second);
        assert_eq!(
            first_body,
            serde_json::json!({
                "state": "accepted",
                "session_id": "ses_demo",
                "request_id": "req_stop_fixture_0001",
            })
        );
        assert_eq!(second_body, first_body);
        let logged = requests(&fixture.log);
        assert_eq!(logged.len(), 2, "each invocation sends exactly one POST");
        assert!(logged.iter().all(|entry| entry["method"] == "POST"));
        assert!(logged.iter().all(|entry| entry["method"] != "GET"));
    });
}

#[test]
fn uncertain_stop_maps_post_network_and_invalid_response_without_retry() {
    for (mode, exit, error, gets_expected) in [
        ("disconnect_post", 3, "network", 0),
        ("non_json_post", 5, "invalid_response", 0),
    ] {
        with_fixture(mode, |fixture, _path, profile_file, ca, _token| {
            let args = stop_args(profile_file, ca, &[]);
            let output = run_cli(&args);
            assert_eq!(
                output.status.code(),
                Some(exit),
                "{mode}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert_eq!(
                json_line(&output),
                serde_json::json!({
                    "state": "uncertain",
                    "session_id": "ses_demo",
                    "request_id": null,
                    "error": error,
                }),
                "{mode}"
            );
            let logged = requests(&fixture.log);
            assert_eq!(
                logged
                    .iter()
                    .filter(|entry| entry["method"] == "POST")
                    .count(),
                1,
                "{mode}: must send exactly one POST"
            );
            assert_eq!(
                logged
                    .iter()
                    .filter(|entry| entry["method"] == "GET")
                    .count(),
                gets_expected,
                "{mode}"
            );
        });
    }
}

#[test]
fn uncertain_stop_maps_wait_read_failures_and_malformed_session_detail() {
    for (mode, exit, error) in [
        ("disconnect_get", 3, "network"),
        ("non_json_get", 5, "invalid_response"),
        ("malformed_detail", 5, "invalid_response"),
        ("wait_auth", 4, "unauthenticated"),
        ("wait_forbidden", 5, "forbidden"),
        ("wait_404", 5, "not_found"),
    ] {
        with_fixture(mode, |fixture, _path, profile_file, ca, _token| {
            let args = stop_args(profile_file, ca, &["--wait", "1"]);
            let output = run_cli(&args);
            assert_eq!(
                output.status.code(),
                Some(exit),
                "{mode}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert_eq!(
                json_line(&output),
                serde_json::json!({
                    "state": "uncertain",
                    "session_id": "ses_demo",
                    "request_id": "req_stop_fixture_0001",
                    "error": error,
                }),
                "{mode}"
            );
            let logged = requests(&fixture.log);
            assert_eq!(
                logged
                    .iter()
                    .filter(|entry| entry["method"] == "POST")
                    .count(),
                1,
                "{mode}: no POST retry"
            );
        });
    }
}

#[test]
fn local_validation_rejects_invalid_arguments_without_any_request() {
    let dir = tempdir().unwrap();
    let token = "clw_token_stop_fixture_0001";
    let fixture = start_server(dir.path(), "accepted", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();

    let cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec![
                "stop",
                "--session",
                "ses_demo",
                "--generation",
                "7",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "missing_profile",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--generation",
                "7",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "missing_session",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--session",
                "../escape",
                "--generation",
                "7",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "invalid_session",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--session",
                "ses_demo",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "invalid_generation",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--session",
                "ses_demo",
                "--generation",
                "0",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "invalid_generation",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--session",
                "ses_demo",
                "--generation",
                "seven",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "invalid_generation",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--session",
                "ses_demo",
                "--generation",
                "7",
                "--wait",
                "0",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "invalid_wait",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--session",
                "ses_demo",
                "--generation",
                "7",
                "--wait",
                "31",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "invalid_wait",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--session",
                "ses_demo",
                "--generation",
                "7",
                "--wait",
                "soon",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "invalid_wait",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--session",
                "ses_demo",
                "--generation",
                "7",
                "--unknown",
                "x",
            ],
            "invalid_arguments",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--profile",
                "work",
                "--session",
                "ses_demo",
                "--generation",
                "7",
            ],
            "invalid_arguments",
        ),
        (
            vec![
                "stop",
                "--profile",
                "work",
                "--session",
                "ses_demo",
                "--generation",
                "7",
                "extra",
            ],
            "invalid_arguments",
        ),
    ];
    for (args, expected_error) in cases {
        let output = run_cli(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let body = json_line(&output);
        assert_eq!(
            body,
            serde_json::json!({"error": expected_error}),
            "{args:?}"
        );
    }
    assert!(requests(&fixture.log).is_empty());
}

#[test]
fn profile_and_client_errors_map_without_contacting_server_and_redact_token() {
    let dir = tempdir().unwrap();
    let token = "clw_token_stop_fixture_0001";
    let fixture = start_server(dir.path(), "accepted", token);
    let ca = fixture.ca_pem.to_str().unwrap();
    let missing_profile = dir.path().join("missing-profiles.json");
    let missing_profile = missing_profile.to_str().unwrap();

    let args = stop_args(missing_profile, ca, &[]);
    let output = run_cli(&args);
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        json_line(&output),
        serde_json::json!({
            "state": "failed",
            "session_id": "ses_demo",
            "request_id": null,
            "error": "profile_not_found",
        })
    );
    assert!(requests(&fixture.log).is_empty());

    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let missing_ca = dir.path().join("missing-ca.pem");
    let args = stop_args(profile_file, missing_ca.to_str().unwrap(), &[]);
    let output = run_cli(&args);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        json_line(&output),
        serde_json::json!({
            "state": "failed",
            "session_id": "ses_demo",
            "request_id": null,
            "error": "client_init_failed",
        })
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
    assert!(requests(&fixture.log).is_empty());
}

#[test]
fn stop_never_leaks_token_from_request_or_echoed_response() {
    with_fixture("token_echo", |fixture, _path, profile_file, ca, token| {
        let args = stop_args(profile_file, ca, &["--wait", "1"]);
        let output = run_cli(&args);
        assert_eq!(output.status.code(), Some(0));
        let body = json_line(&output);
        assert_eq!(body["state"], "unconfirmed");
        let raw = String::from_utf8(output.stdout.clone()).unwrap();
        assert!(!raw.contains(token), "token leaked in output: {raw}");
        let logged = requests(&fixture.log);
        assert!(!logged.is_empty());
        for entry in logged {
            assert_eq!(entry["auth_ok"], true);
            assert_eq!(entry["token_in_path"], false);
            assert_eq!(entry["token_in_body"], false);
        }
    });
}
