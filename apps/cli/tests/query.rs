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

cert, key, port_file, log_file, mode, expected_token, allowed_directory = sys.argv[1:8]

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _send(self, status, payload):
        if mode == "offline" and "schedulable" in payload:
            payload.update(status="offline", schedulable=False)
        if mode == "account" and "instances" in payload:
            payload["instances"][0]["system_account"] = "other"
        if mode == "missing_instance" and "instances" in payload:
            payload["instances"] = []
        if mode.startswith("target:") and "target" in payload:
            payload["target"].update(json.loads(mode.split(":", 1)[1]))
        if mode == "positional_model" and "models" in payload:
            payload["models"] = [["p", "m", "Model", [], True]]
        if mode == "mixed_models" and "models" in payload:
            payload["models"].append(["p", "m", "Model", [], True])
        if mode == "model_object" and "models" in payload:
            payload["models"] = payload["models"][0]
        if mode == "incomplete" and "models" in payload:
            payload["models"].append({"id": "model-b", "provider_id": "fixture"})
        if mode == "duplicate" and "models" in payload:
            payload["models"] *= 2
        if mode == "no_models" and "models" in payload:
            payload["models"] = []
        if mode.startswith("variants:") and "models" in payload:
            payload["models"][0]["variants"] = json.loads(mode.split(":", 1)[1])
        if mode == "stale" and "target" in payload:
            payload["target"]["connection_generation"] = 8
        if mode == "multiple_models" and "models" in payload:
            payload["models"].append(dict(payload["models"][0], id="model-b"))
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
            "idempotency_key": self.headers.get("Idempotency-Key"),
            "token_in_path": expected_token in self.path,
            "token_in_body": expected_token in raw.decode(errors="replace"),
            "body": body,
            "has_key": "Idempotency-Key" in self.headers,
            "same_key": self.headers.get_all("Idempotency-Key") == ["turn-1"],
        }
        with open(log_file, "a", encoding="utf-8") as handle:
            handle.write(json.dumps(entry, separators=(",", ":")) + "\n")
        # The CLI cannot distinguish expired, revoked, or invalid tokens: the
        # Server returns 401 {"error":"unauthenticated"} for all of them. This
        # mode simulates that stable 401 response.
        if mode == "expired":
            self._send(401, {"error": "unauthenticated"})
            return
        if not entry["auth_ok"]:
            self._send(401, {"error": "unauthenticated"})
            return
        path = self.path.split("?", 1)[0]
        if self.command == "POST" and path == "/api/sessions":
            if mode in ("revoked", "forbidden", "conflict"):
                status, payload = {
                    "revoked": (401, {"error": "unauthenticated"}),
                    "forbidden": (403, {"error": "forbidden"}),
                    "conflict": (409, {"error": "idempotency_conflict", "state": "failed"}),
                }[mode]
                self._send(status, payload)
                return
            if mode == "disconnect":
                self.close_connection = True
                return
            if mode == "truncated":
                self.send_response(202)
                self.send_header("Content-Length", "20")
                self.end_headers()
                self.wfile.write(b"{")
                self.close_connection = True
                return
            if mode == "non_json":
                self._send_raw(200, b"accepted")
            elif mode.startswith("status_"):
                self._send(int(mode.split("_", 1)[1]), {"error": "fixture_error"})
            else:
                self._send(202, {"request": {"request_id": "req_fixture_00000001", "token": expected_token}, "state": "accepted"})
            return
        if self.command == "GET" and path == "/api/requests/req_demo":
            self._send(200, {
                "request": {
                    "request_id": "req_demo",
                    "state": "accepted",
                    "error": None,
                    "session_id": "ses_demo",
                    "token": expected_token,
                },
                "session_id": "ses_demo",
                "environment_id": "env_demo",
                "connection_generation": 7,
                "needs_verification": False,
                "verification_reason": None,
                "continuation_available": True,
                "continuation_unavailable_reason": None,
            })
            return
        if self.command == "GET" and path == "/api/requests/req_offline":
            self._send(200, {
                "request": {
                    "request_id": "req_offline",
                    "state": "accepted",
                    "error": None,
                    "session_id": "ses_demo",
                },
                "session_id": "ses_demo",
                "environment_id": "env_demo",
                "connection_generation": None,
                "needs_verification": False,
                "verification_reason": None,
                "continuation_available": True,
                "continuation_unavailable_reason": None,
            })
            return
        if self.command == "GET" and path == "/api/requests/req_generation":
            self._send(200, {
                "request": {
                    "request_id": "req_generation",
                    "state": "accepted",
                    "error": None,
                    "session_id": "ses_demo",
                },
                "session_id": "ses_demo",
                "environment_id": "env_demo",
                "connection_generation": 8,
                "needs_verification": False,
                "verification_reason": None,
                "continuation_available": True,
                "continuation_unavailable_reason": None,
            })
            return
        if self.command == "GET" and path == "/api/requests/req_needs_verification":
            self._send(200, {
                "request": {
                    "request_id": "req_needs_verification",
                    "state": "accepted",
                    "error": None,
                    "session_id": "ses_demo",
                },
                "session_id": "ses_demo",
                "environment_id": "env_demo",
                "connection_generation": 7,
                "needs_verification": True,
                "verification_reason": "daemon_restarted",
                "continuation_available": False,
                "continuation_unavailable_reason": "session_mapping_missing",
            })
            return
        if self.command == "GET" and path == "/api/requests/req_restart":
            self._send(200, {
                "request": {
                    "request_id": "req_restart",
                    "state": "uncertain",
                    "error": "server_restarted",
                    "session_id": "ses_demo",
                },
                "session_id": "ses_demo",
                "environment_id": "env_demo",
                "connection_generation": None,
                "needs_verification": False,
                "verification_reason": None,
                "continuation_available": True,
                "continuation_unavailable_reason": None,
            })
            return
        if self.command == "GET" and path == "/api/requests/req_malformed":
            self._send(200, {
                "request": {"request_id": "req_malformed", "state": "accepted"},
                "session_id": "ses_demo",
            })
            return
        if self.command == "GET" and path == "/api/environments":
            self._send(200, {"environments": [{
                "id": "env_demo",
                "name": "demo",
                "device_name": "test-device",
                "system_account": "master",
                "status": "online",
                "schedulable": True,
                "connection_generation": 7,
            }]})
            return
        if self.command == "GET" and path == "/api/environments/env_demo/schedulability":
            self._send(200, {"environment_id": "env_demo", "status": "online", "schedulable": True})
            return
        if self.command == "GET" and path == "/api/environments/env_demo/instances":
            self._send(200, {
                "environment": {
                    "id": "env_demo",
                    "device_name": "test-device",
                    "system_account": "master",
                    "connection_generation": 7,
                },
                "instances": [{
                    "id": "main",
                    "tool": "opencode",
                    "tool_label": "OpenCode",
                    "system_account": "master",
                    "status": "available",
                }],
            })
            return
        if self.command == "POST" and path == "/api/environments/env_demo/target/check":
            directory = (body or {}).get("directory")
            if directory != allowed_directory or mode == "denied":
                self._send(422, {"error": "invalid_directory"})
                return
            self._send(200, {
                "target": {
                    "environment_id": "env_demo",
                    "instance_id": "main",
                    "directory": directory,
                    "canonical_directory": directory,
                    "connection_generation": 7,
                },
                "models": [{
                    "provider_id": "fixture",
                    "id": "model-a",
                    "name": "Fixture Model",
                    "variants": ["default"],
                    "tools": True,
                }],
            })
            return
        if self.command == "GET" and path == "/api/sessions":
            self._send(200, {"sessions": [{
                "id": "ses_demo",
                "environment_id": "env_demo",
                "device_name": "test-device",
                "system_account": "master",
                "instance_id": "main",
                "directory": allowed_directory,
                "canonical_directory": allowed_directory,
                "provider_id": "fixture",
                "model_id": "model-a",
                "variant": "default",
                "created_at": 10,
                "updated_at": 20,
                "first_message": "hello",
                "needs_verification": False,
                "verification_reason": None,
            }]})
            return
        if self.command == "GET" and path == "/api/sessions/ses_demo":
            self._send(200, {
                "session": {"id": "ses_demo", "needs_verification": False},
                "requests": [{"request_id": "req_demo", "state": "accepted"}],
                "events": [],
                "interactions": [],
                "latest_seq": 0,
                "last_seq": 0,
                "has_more": False,
                "next_cursor": None,
                "pending_interaction_count": 0,
                "active_request_id": None,
                "stop_pending": False,
                "needs_verification": False,
                "verification_reason": None,
                "continuation_available": True,
                "continuation_unavailable_reason": None,
                "target_capabilities": {
                    "interactions": [],
                    "supports_interrupt": False,
                    "interrupt_capability": "unknown",
                },
            })
            return
        if self.command == "GET" and path == "/api/sessions/ses_demo/events":
            self._send(200, {
                "session_id": "ses_demo",
                "events": [{"request_id": "req_demo", "seq": 1, "kind": "text", "event": {"text": "hi"}}],
                "latest_seq": 1,
                "last_seq": 1,
                "has_more": False,
                "next_cursor": None,
            })
            return
        if self.command == "GET" and path == "/api/sessions/ses_forbidden":
            self._send(403, {"error": "forbidden"})
            return
        if self.command == "GET" and path == "/api/sessions/ses_broken":
            self._send(500, {"error": "internal_error"})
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
    stderr: PathBuf,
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
        "[req]\ndistinguished_name=req_distinguished_name\nx509_extensions=v3_ca\nprompt=no\n[req_distinguished_name]\nCN=CLI query test CA\n[v3_ca]\nbasicConstraints=critical,CA:true,pathlen:1\nkeyUsage=critical,keyCertSign,cRLSign\n",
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

fn start_server(
    root: &Path,
    mode: &str,
    expected_token: &str,
    allowed_directory: &str,
) -> TlsFixture {
    let server_pem = generate_cert(root);
    let script = root.join("query_server.py");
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
        .arg(allowed_directory)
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
        stderr: stderr_path,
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

fn query_args<'a>(
    profile_file: &'a str,
    ca_pem: &'a str,
    command: &'a str,
    extra: &'a [&'a str],
) -> Vec<&'a str> {
    let mut args = vec![
        "query",
        command,
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca_pem,
    ];
    args.extend_from_slice(extra);
    args
}

fn recovery_args<'a>(profile_file: &'a str, ca_pem: &'a str, request: &'a str) -> Vec<&'a str> {
    vec![
        "recovery",
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca_pem,
        "--request",
        request,
    ]
}

fn requests(log: &Path) -> Vec<Value> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn query_commands_return_stable_json_use_only_read_routes_and_do_not_modify_profile() {
    let dir = tempdir().unwrap();
    let token = "clw_token_query_fixture";
    let fixture = start_server(dir.path(), "ok", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_before = fs::read(&profile_path).unwrap();
    let profile_dir_entries = || {
        let mut names: Vec<_> = fs::read_dir(profile_path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let entries_before = profile_dir_entries();
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();

    let cases: Vec<(&str, Vec<&str>, &str)> = vec![
        ("environments", vec![], "environments"),
        (
            "schedulability",
            vec!["--environment", "env_demo"],
            "environment_id",
        ),
        ("instances", vec!["--environment", "env_demo"], "instances"),
        (
            "target-check",
            vec![
                "--environment",
                "env_demo",
                "--instance",
                "main",
                "--directory",
                "/workspace/project",
                "--generation",
                "7",
            ],
            "models",
        ),
        ("sessions", vec![], "sessions"),
        ("session", vec!["--session", "ses_demo"], "requests"),
        (
            "session-events",
            vec!["--session", "ses_demo", "--after-seq", "0", "--limit", "10"],
            "events",
        ),
    ];
    for (command, extra, expected_field) in &cases {
        let args = query_args(profile_file, ca, command, extra);
        let output = run_cli(&args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{command}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let body = json_line(&output);
        assert!(
            body.get(*expected_field).is_some(),
            "missing {expected_field}"
        );
        let raw = String::from_utf8(output.stdout).unwrap();
        assert!(!raw.contains(token));
        if *command == "environments" {
            let raw = raw.into_bytes();
            let repeated = run_cli(&args);
            assert_eq!(repeated.status.code(), Some(0));
            assert_eq!(repeated.stdout, raw);
            assert_eq!(json_line(&repeated), body);
        }
    }

    let target = run_cli(&query_args(
        profile_file,
        ca,
        "target-check",
        &[
            "--environment",
            "env_demo",
            "--instance",
            "main",
            "--directory",
            "/workspace/project",
            "--generation",
            "7",
        ],
    ));
    let target_body = json_line(&target);
    assert_eq!(
        target_body["target"]["canonical_directory"],
        "/workspace/project"
    );
    assert_eq!(target_body["models"][0]["id"], "model-a");

    let requests = requests(&fixture.log);
    assert_eq!(requests.len(), cases.len() + 2);
    assert!(requests.iter().all(|entry| entry["auth_ok"] == true));
    assert!(
        requests
            .iter()
            .all(|entry| entry["token_in_path"] == false && entry["token_in_body"] == false)
    );
    for entry in &requests {
        let method = entry["method"].as_str().unwrap();
        let path = entry["path"].as_str().unwrap();
        if path == "/api/environments/env_demo/target/check" {
            assert_eq!(method, "POST");
        } else {
            assert_eq!(method, "GET", "unexpected write route: {path}");
        }
        assert!(!path.contains("/stop"));
        assert!(!path.contains("/reply"));
        assert!(!path.contains("/tokens"));
        assert!(!path.contains("/device"));
    }
    assert!(
        requests
            .iter()
            .any(|entry| entry["path"] == "/api/sessions/ses_demo/events?after_seq=0&limit=10")
    );
    assert_eq!(fs::read(&profile_path).unwrap(), profile_before);
    assert_eq!(profile_dir_entries(), entries_before);
    assert_eq!(fs::read_to_string(&fixture.stderr).unwrap_or_default(), "");
}

#[test]
fn query_with_expired_token_returns_stable_auth_error_exit_4_without_writes() {
    // Expired, revoked, and invalid tokens all surface as Server 401
    // {"error":"unauthenticated"}; real `expires_at=0` coverage lives in the
    // run-and-prove evidence, this fixture proves the CLI mapping is stable.
    let dir = tempdir().unwrap();
    let token = "clw_token_expired_fixture";
    let fixture = start_server(dir.path(), "expired", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_before = fs::read(&profile_path).unwrap();
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();

    for (command, extra) in [
        ("environments", vec![]),
        ("sessions", vec![]),
        ("session", vec!["--session", "ses_demo"]),
        (
            "target-check",
            vec![
                "--environment",
                "env_demo",
                "--instance",
                "main",
                "--directory",
                "/workspace/project",
                "--generation",
                "7",
            ],
        ),
    ] {
        let args = query_args(profile_file, ca, command, &extra);
        let first = run_cli(&args);
        assert_eq!(first.status.code(), Some(4), "{command}");
        let body = json_line(&first);
        assert_eq!(body, serde_json::json!({"error": "unauthenticated"}));
        let raw = String::from_utf8(first.stdout.clone()).unwrap();
        assert!(!raw.contains(token));
        let second = run_cli(&args);
        assert_eq!(second.status.code(), Some(4));
        assert_eq!(second.stdout, first.stdout);
        assert_eq!(second.stderr, first.stderr);
    }

    let requests = requests(&fixture.log);
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|entry| {
        entry["token_in_path"] == false
            && entry["token_in_body"] == false
            && (entry["method"] == "GET"
                || entry["path"] == "/api/environments/env_demo/target/check")
    }));
    assert_eq!(fs::read(&profile_path).unwrap(), profile_before);
}

#[test]
fn query_short_or_unprefixed_token_does_not_corrupt_unauthorized_error_code() {
    // The CLI cannot distinguish expired, revoked, or invalid tokens; the
    // Server returns 401 {"error":"unauthenticated"} for all of them. A
    // hand-edited profile with a short or non-server-issued token must not let
    // defense-in-depth redaction rewrite that stable error code.
    let dir = tempdir().unwrap();
    let token = "clw_token_server_expected";
    let fixture = start_server(dir.path(), "ok", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    for profile_token in ["e", "clw_token_12345", "not-a-server-issued-token"] {
        let root = tempdir().unwrap();
        let profile_path = save_profile(root.path(), &server, profile_token);
        let output = run_cli(&query_args(
            profile_path.to_str().unwrap(),
            fixture.ca_pem.to_str().unwrap(),
            "environments",
            &[],
        ));
        assert_eq!(output.status.code(), Some(4), "{profile_token}");
        assert_eq!(
            json_line(&output),
            serde_json::json!({"error": "unauthenticated"}),
            "{profile_token}"
        );
        let raw = String::from_utf8(output.stdout).unwrap();
        assert!(!raw.contains("REDACTED"), "{profile_token}");
        assert!(!raw.contains(token), "{profile_token}");
    }
}

#[test]
fn query_known_directory_only_rejects_browsing_and_server_denied_directories() {
    let dir = tempdir().unwrap();
    let token = "clw_token_directory_fixture";
    let fixture = start_server(dir.path(), "ok", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_before = fs::read(&profile_path).unwrap();
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();

    for (command, extra, expected_error) in [
        ("files", vec!["--environment", "env_demo"], "unknown_query"),
        ("directories", vec![], "unknown_query"),
        ("browse", vec!["--directory", "/etc"], "unknown_query"),
        ("sessions", vec!["--directory", "/etc"], "invalid_arguments"),
        ("session", vec!["--session", "../escape"], "invalid_session"),
        ("session", vec!["--session", "."], "invalid_session"),
        ("session", vec!["--session", ".."], "invalid_session"),
        ("session-events", vec!["--session", ".."], "invalid_session"),
        (
            "schedulability",
            vec!["--environment", "."],
            "invalid_environment",
        ),
        (
            "instances",
            vec!["--environment", ".."],
            "invalid_environment",
        ),
        (
            "target-check",
            vec![
                "--environment",
                "..",
                "--instance",
                "main",
                "--directory",
                "/workspace/project",
                "--generation",
                "7",
            ],
            "invalid_environment",
        ),
        ("request-state", vec!["--request", "."], "invalid_request"),
        ("request-state", vec!["--request", ".."], "invalid_request"),
        (
            "session-events",
            vec![
                "--session",
                "ses_demo",
                "--after-seq",
                "1",
                "--before-seq",
                "2",
            ],
            "invalid_cursor",
        ),
        (
            "target-check",
            vec![
                "--environment",
                "env_demo",
                "--instance",
                "main",
                "--directory",
                "   ",
                "--generation",
                "7",
            ],
            "invalid_directory",
        ),
        (
            "target-check",
            vec![
                "--environment",
                "env_demo",
                "--instance",
                "../escape",
                "--directory",
                "/workspace/project",
                "--generation",
                "7",
            ],
            "invalid_instance",
        ),
    ] {
        let args = query_args(profile_file, ca, command, &extra);
        let output = run_cli(&args);
        assert_eq!(output.status.code(), Some(2), "{command}");
        assert_eq!(
            json_line(&output),
            serde_json::json!({"error": expected_error})
        );
    }
    assert!(requests(&fixture.log).is_empty());

    let denied = run_cli(&query_args(
        profile_file,
        ca,
        "target-check",
        &[
            "--environment",
            "env_demo",
            "--instance",
            "main",
            "--directory",
            "/etc",
            "--generation",
            "7",
        ],
    ));
    assert_eq!(denied.status.code(), Some(5));
    assert_eq!(
        json_line(&denied),
        serde_json::json!({"error": "invalid_directory"})
    );
    let requests = requests(&fixture.log);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["method"], "POST");
    assert_eq!(
        requests[0]["path"],
        "/api/environments/env_demo/target/check"
    );
    assert_eq!(requests[0]["body"]["directory"], "/etc");
    assert_eq!(requests[0]["auth_ok"], true);
    assert_eq!(requests[0]["token_in_path"], false);
    assert_eq!(requests[0]["token_in_body"], false);
    assert_eq!(fs::read(&profile_path).unwrap(), profile_before);
}

#[test]
fn query_usage_profile_auth_and_server_errors_have_stable_json_and_exit_codes() {
    let dir = tempdir().unwrap();
    let token = "clw_token_errors_fixture";
    let fixture = start_server(dir.path(), "ok", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();
    let missing_profile = dir.path().join("missing.json");
    let missing_ca = dir.path().join("missing-ca.pem");

    let cases: Vec<(Vec<&str>, i32, &str)> = vec![
        (vec!["query"], 2, "missing_query"),
        (vec!["query", "environments"], 2, "missing_profile"),
        (
            vec![
                "query",
                "environments",
                "--profile",
                "work",
                "--profile-file",
                missing_profile.to_str().unwrap(),
            ],
            4,
            "profile_not_found",
        ),
        (
            vec![
                "query",
                "environments",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                missing_ca.to_str().unwrap(),
            ],
            3,
            "client_init_failed",
        ),
        (
            query_args(profile_file, ca, "session", &["--session", "ses_forbidden"]),
            5,
            "forbidden",
        ),
        (
            query_args(profile_file, ca, "session", &["--session", "ses_broken"]),
            5,
            "internal_error",
        ),
        (
            query_args(profile_file, ca, "session", &["--session", "ses_missing"]),
            5,
            "not_found",
        ),
    ];
    for (args, expected_code, expected_error) in cases {
        let first = run_cli(&args);
        assert_eq!(
            first.status.code(),
            Some(expected_code),
            "{args:?}: {}",
            String::from_utf8_lossy(&first.stdout)
        );
        assert_eq!(
            json_line(&first),
            serde_json::json!({"error": expected_error})
        );
        let second = run_cli(&args);
        assert_eq!(second.status.code(), Some(expected_code));
        assert_eq!(second.stdout, first.stdout);
        assert!(!String::from_utf8_lossy(&first.stdout).contains(token));
    }
}

#[test]
fn submit_continue_contract_validates_locally_redacts_tokens_and_rejects_non_json() {
    let dir = tempdir().unwrap();
    let token = "clw_token_submit_fixture_secret";
    let fixture = start_server(dir.path(), "ok", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let before = fs::read(&profile_path).unwrap();
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();
    let valid = [
        "chat",
        "submit",
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca,
        "--environment",
        "env_demo",
        "--instance",
        "main",
        "--directory",
        "/workspace/project",
        "--canonical-directory",
        "/workspace/project",
        "--generation",
        "7",
        "--provider",
        "fixture",
        "--model",
        "model-a",
        "--text",
        "hello",
        "--key",
        "turn-1",
    ];
    let output = run_cli(&valid);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let raw = String::from_utf8(output.stdout).unwrap();
    assert!(!raw.contains(token));
    assert!(raw.contains("[REDACTED]"));
    assert_eq!(fs::read(&profile_path).unwrap(), before);
    let logged_requests = requests(&fixture.log);
    assert_eq!(logged_requests.len(), 1);
    assert_eq!(logged_requests[0]["method"], "POST");
    assert_eq!(logged_requests[0]["path"], "/api/sessions");
    assert_eq!(logged_requests[0]["auth_ok"], true);

    let invalid_key = [
        "chat",
        "continue",
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca,
        "--session",
        "ses_demo",
        "--generation",
        "7",
        "--text",
        "hello",
        "--key",
        "中文",
    ];
    let output = run_cli(&invalid_key);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(json_line(&output)["error"], "invalid_idempotency_key");
    assert_eq!(requests(&fixture.log).len(), 1);

    let non_json_root = tempdir().unwrap();
    let non_json = start_server(
        non_json_root.path(),
        "non_json",
        token,
        "/workspace/project",
    );
    let non_json_server = format!("https://localhost:{}", non_json.port);
    let non_json_profile = save_profile(non_json_root.path(), &non_json_server, token);
    let output = run_cli(&[
        "chat",
        "submit",
        "--profile",
        "work",
        "--profile-file",
        non_json_profile.to_str().unwrap(),
        "--ca-cert",
        non_json.ca_pem.to_str().unwrap(),
        "--environment",
        "env_demo",
        "--instance",
        "main",
        "--directory",
        "/workspace/project",
        "--canonical-directory",
        "/workspace/project",
        "--generation",
        "7",
        "--provider",
        "fixture",
        "--model",
        "model-a",
        "--text",
        "hello",
    ]);
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(json_line(&output)["error"], "invalid_response");

    let expired_root = tempdir().unwrap();
    let expired = start_server(expired_root.path(), "expired", token, "/workspace/project");
    let expired_server = format!("https://localhost:{}", expired.port);
    let expired_profile = save_profile(expired_root.path(), &expired_server, token);
    let output = run_cli(&[
        "chat",
        "submit",
        "--profile",
        "work",
        "--profile-file",
        expired_profile.to_str().unwrap(),
        "--ca-cert",
        expired.ca_pem.to_str().unwrap(),
        "--environment",
        "env_demo",
        "--instance",
        "main",
        "--directory",
        "/workspace/project",
        "--canonical-directory",
        "/workspace/project",
        "--generation",
        "7",
        "--provider",
        "fixture",
        "--model",
        "model-a",
        "--text",
        "hello",
    ]);
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(json_line(&output)["error"], "unauthenticated");

    for (mode, expected_code) in [
        ("status_403", 5),
        ("status_404", 5),
        ("status_409", 5),
        ("status_500", 5),
    ] {
        let root = tempdir().unwrap();
        let fixture = start_server(root.path(), mode, token, "/workspace/project");
        let profile = save_profile(
            root.path(),
            &format!("https://localhost:{}", fixture.port),
            token,
        );
        let output = run_cli(&[
            "chat",
            "submit",
            "--profile",
            "work",
            "--profile-file",
            profile.to_str().unwrap(),
            "--ca-cert",
            fixture.ca_pem.to_str().unwrap(),
            "--environment",
            "env_demo",
            "--instance",
            "main",
            "--directory",
            "/workspace/project",
            "--canonical-directory",
            "/workspace/project",
            "--generation",
            "7",
            "--provider",
            "fixture",
            "--model",
            "model-a",
            "--text",
            "hello",
        ]);
        assert_eq!(output.status.code(), Some(expected_code));
        assert_eq!(json_line(&output)["error"], "fixture_error");
    }
}

#[test]
fn submit_disconnect_continue_and_request_state_contracts_are_stable() {
    let dir = tempdir().unwrap();
    let token = "clw_token_submit_contract_fixture";
    let fixture = start_server(dir.path(), "ok", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();
    let before = fs::read(&profile_path).unwrap();
    let submit_args = [
        "chat",
        "submit",
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca,
        "--environment",
        "env_demo",
        "--instance",
        "main",
        "--directory",
        "/workspace/project",
        "--canonical-directory",
        "/workspace/project",
        "--generation",
        "7",
        "--provider",
        "fixture",
        "--model",
        "model-a",
        "--text",
        "hello",
        "--request-id",
        "req_contract_000001",
        "--key",
        "contract-key-1",
    ];
    let output = run_cli(&submit_args);
    assert_eq!(output.status.code(), Some(0));
    let continue_args = [
        "chat",
        "continue",
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca,
        "--session",
        "ses_demo",
        "--generation",
        "7",
        "--text",
        "continue",
        "--request-id",
        "req_contract_000002",
        "--key",
        "contract-key-2",
    ];
    let output = run_cli(&continue_args);
    assert_eq!(output.status.code(), Some(0));
    let logged = requests(&fixture.log);
    assert_eq!(logged.len(), 2);
    assert_eq!(logged[0]["method"], "POST");
    assert_eq!(logged[1]["method"], "POST");
    assert_eq!(logged[1]["path"], "/api/sessions");
    assert_eq!(logged[1]["body"]["session_id"], "ses_demo");
    assert_eq!(logged[1]["body"].get("environment_id"), None);
    assert_eq!(logged[1]["body"].get("model"), None);
    assert_eq!(logged[1]["idempotency_key"], "contract-key-2");
    assert!(logged[1]["auth_ok"].as_bool().unwrap());
    let state = run_cli(&[
        "query",
        "request-state",
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca,
        "--request",
        "req_demo",
    ]);
    assert_eq!(state.status.code(), Some(0));
    let raw = String::from_utf8(state.stdout.clone()).unwrap();
    assert!(!raw.contains(token));
    assert!(raw.contains("[REDACTED]"));
    assert_eq!(json_line(&state)["request"]["request_id"], "req_demo");
    assert_eq!(fs::read(&profile_path).unwrap(), before);
    let logged = requests(&fixture.log);
    assert_eq!(logged.len(), 3);
    assert_eq!(logged[2]["method"], "GET");
    assert_eq!(logged[2]["path"], "/api/requests/req_demo");

    let disconnect_root = tempdir().unwrap();
    let disconnect = start_server(
        disconnect_root.path(),
        "disconnect",
        token,
        "/workspace/project",
    );
    let disconnect_server = format!("https://localhost:{}", disconnect.port);
    let disconnect_profile = save_profile(disconnect_root.path(), &disconnect_server, token);
    let disconnect_before = fs::read(&disconnect_profile).unwrap();
    let output = run_cli(&[
        "chat",
        "submit",
        "--profile",
        "work",
        "--profile-file",
        disconnect_profile.to_str().unwrap(),
        "--ca-cert",
        disconnect.ca_pem.to_str().unwrap(),
        "--environment",
        "env_demo",
        "--instance",
        "main",
        "--directory",
        "/workspace/project",
        "--canonical-directory",
        "/workspace/project",
        "--generation",
        "7",
        "--provider",
        "fixture",
        "--model",
        "model-a",
        "--text",
        "hello",
        "--request-id",
        "req_disconnect_000001",
        "--key",
        "disconnect-key-1",
    ]);
    assert_eq!(output.status.code(), Some(3));
    let body = json_line(&output);
    assert_eq!(body["error"], "network");
    assert_eq!(body["state"], "uncertain");
    assert_eq!(body["request_id"], "req_disconnect_000001");
    assert_eq!(requests(&disconnect.log).len(), 1);
    assert_eq!(fs::read(&disconnect_profile).unwrap(), disconnect_before);
}

#[test]
fn recovery_queries_are_read_only_and_report_authoritative_states_with_stable_exit_codes() {
    let dir = tempdir().unwrap();
    let token = "clw_token_recovery_fixture_secret";
    let fixture = start_server(dir.path(), "ok", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_before = fs::read(&profile_path).unwrap();
    let profile_entries = || {
        let mut names: Vec<_> = fs::read_dir(profile_path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let entries_before = profile_entries();
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();

    let run_recovery = |request: &str, expected_code: i32| {
        let args = recovery_args(profile_file, ca, request);
        let first = run_cli(&args);
        assert_eq!(
            first.status.code(),
            Some(expected_code),
            "{request}: {}",
            String::from_utf8_lossy(&first.stdout)
        );
        let value = json_line(&first);
        let raw_stdout = first.stdout.clone();
        let raw_stderr = first.stderr.clone();
        let raw = String::from_utf8(raw_stdout.clone()).unwrap();
        assert!(!raw.contains(token), "token leaked for {request}");
        let second = run_cli(&args);
        assert_eq!(
            second.status.code(),
            Some(expected_code),
            "{request} repeat"
        );
        assert_eq!(second.stdout, raw_stdout, "{request} stable stdout bytes");
        assert_eq!(second.stderr, raw_stderr, "{request} stable stderr bytes");
        assert!(second.stderr.is_empty(), "unexpected stderr for {request}");
        (value, raw)
    };

    let (demo, demo_raw) = run_recovery("req_demo", 0);
    assert_eq!(demo["request"]["state"], "accepted");
    assert_eq!(demo["request"]["request_id"], "req_demo");
    assert_eq!(demo["connection_generation"], 7);
    assert_eq!(demo["needs_verification"], false);
    assert_eq!(demo["continuation_available"], true);
    assert_eq!(demo.as_object().unwrap().len(), 8);
    assert!(
        demo_raw.contains("[REDACTED]"),
        "recovery must redact echoed server token"
    );

    let (offline, _) = run_recovery("req_offline", 0);
    assert_eq!(offline["connection_generation"], Value::Null);
    assert_eq!(offline["request"]["state"], "accepted");

    let (generation, _) = run_recovery("req_generation", 0);
    assert_eq!(generation["connection_generation"], 8);

    let (needs_verification, _) = run_recovery("req_needs_verification", 0);
    assert_eq!(needs_verification["needs_verification"], true);
    assert_eq!(
        needs_verification["verification_reason"],
        "daemon_restarted"
    );
    assert_eq!(needs_verification["continuation_available"], false);
    assert_eq!(
        needs_verification["continuation_unavailable_reason"],
        "session_mapping_missing"
    );
    assert_eq!(needs_verification["request"]["state"], "accepted");

    let (restart, _) = run_recovery("req_restart", 0);
    assert_eq!(restart["request"]["state"], "uncertain");
    assert_eq!(restart["request"]["error"], "server_restarted");
    assert_eq!(restart["connection_generation"], Value::Null);

    let (malformed, _) = run_recovery("req_malformed", 5);
    assert_eq!(malformed, serde_json::json!({"error": "invalid_response"}));

    let (missing, _) = run_recovery("req_missing", 5);
    assert_eq!(missing, serde_json::json!({"error": "not_found"}));

    let logged = requests(&fixture.log);
    assert_eq!(logged.len(), 14);
    for entry in &logged {
        assert_eq!(entry["method"], "GET");
        let path = entry["path"].as_str().unwrap();
        assert!(
            path.starts_with("/api/requests/"),
            "unexpected route: {path}"
        );
        assert!(!path.contains("/reply"));
        assert!(!path.contains("/stop"));
        assert!(!path.contains("/tokens"));
        assert!(!path.contains("/device"));
        assert!(!path.contains("/sessions"));
        assert_eq!(entry["auth_ok"], true);
        assert_eq!(entry["token_in_path"], false);
        assert_eq!(entry["token_in_body"], false);
    }
    assert_eq!(fs::read(&profile_path).unwrap(), profile_before);
    assert_eq!(profile_entries(), entries_before);
    assert_eq!(fs::read_to_string(&fixture.stderr).unwrap_or_default(), "");
}

#[test]
fn recovery_with_expired_token_returns_stable_auth_error_exit_4_without_writes() {
    let dir = tempdir().unwrap();
    let token = "clw_token_recovery_expired_fixture";
    let fixture = start_server(dir.path(), "expired", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_before = fs::read(&profile_path).unwrap();
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();
    let args = recovery_args(profile_file, ca, "req_demo");

    let first = run_cli(&args);
    assert_eq!(first.status.code(), Some(4));
    assert_eq!(
        json_line(&first),
        serde_json::json!({"error": "unauthenticated"})
    );
    assert!(!String::from_utf8_lossy(&first.stdout).contains(token));
    let second = run_cli(&args);
    assert_eq!(second.status.code(), Some(4));
    assert_eq!(second.stdout, first.stdout);
    assert_eq!(second.stderr, first.stderr);

    let logged = requests(&fixture.log);
    assert_eq!(logged.len(), 2);
    assert!(logged.iter().all(|entry| {
        entry["method"] == "GET"
            && entry["path"] == "/api/requests/req_demo"
            && entry["token_in_path"] == false
            && entry["token_in_body"] == false
    }));
    assert_eq!(fs::read(&profile_path).unwrap(), profile_before);
}

#[test]
fn recovery_validates_arguments_locally_and_maps_unreachable_server_to_exit_3() {
    let dir = tempdir().unwrap();
    let token = "clw_token_recovery_args_fixture";
    let fixture = start_server(dir.path(), "ok", token, "/workspace/project");
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();

    let invalid_cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec![
                "recovery",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--request",
                "req_demo",
                "extra",
            ],
            "invalid_arguments",
        ),
        (
            vec![
                "recovery",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "missing_request",
        ),
        (
            vec![
                "recovery",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--request",
                "../escape",
            ],
            "invalid_request",
        ),
        (
            vec![
                "recovery",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--request",
                "req_demo",
            ],
            "missing_profile",
        ),
        (
            vec![
                "recovery",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--request",
                "req_demo",
                "--session",
                "ses_demo",
            ],
            "invalid_arguments",
        ),
        (
            vec![
                "recovery",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--request",
                "req_demo",
                "--request",
                "req_demo",
            ],
            "invalid_arguments",
        ),
    ];
    for (args, expected_error) in invalid_cases {
        let output = run_cli(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            json_line(&output),
            serde_json::json!({"error": expected_error}),
            "{args:?}"
        );
    }
    assert!(requests(&fixture.log).is_empty());

    let unreachable_root = tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let unreachable_profile = save_profile(
        unreachable_root.path(),
        &format!("https://localhost:{port}"),
        "clw_token_recovery_unreachable",
    );
    let args = recovery_args(unreachable_profile.to_str().unwrap(), ca, "req_demo");
    let first = run_cli(&args);
    assert_eq!(first.status.code(), Some(3));
    assert_eq!(json_line(&first), serde_json::json!({"error": "network"}));
    assert!(!String::from_utf8_lossy(&first.stdout).contains("clw_token_recovery_unreachable"));
    let second = run_cli(&args);
    assert_eq!(second.status.code(), Some(3));
    assert_eq!(second.stdout, first.stdout);
    assert_eq!(second.stderr, first.stderr);
}

fn chat_start(mode: &str, extra: &[&str], code: i32) -> (Value, Vec<Value>) {
    let dir = tempdir().unwrap();
    let token = "clw_token_query_fixture";
    let fixture = start_server(dir.path(), mode, token, "/workspace/project");
    let profile = save_profile(
        dir.path(),
        &format!("https://localhost:{}", fixture.port),
        token,
    );
    let mut args = vec![
        "chat",
        "start",
        "--profile",
        "work",
        "--profile-file",
        profile.to_str().unwrap(),
        "--ca-cert",
        fixture.ca_pem.to_str().unwrap(),
        "--environment",
        "env_demo",
        "--instance",
        "main",
        "--directory",
        "/workspace/project",
        "--text",
        "hello",
    ];
    args.extend_from_slice(extra);
    let output = run_cli(&args);
    let result = json_line(&output);
    assert!(!result.to_string().contains(token));
    assert_eq!(output.status.code(), Some(code), "{mode} {result}");
    let log = requests(&fixture.log);
    for (entry, (method, path)) in log.iter().zip([
        ("GET", "/api/environments/env_demo/schedulability"),
        ("GET", "/api/environments/env_demo/instances"),
        ("POST", "/api/environments/env_demo/target/check"),
        ("POST", "/api/sessions"),
    ]) {
        assert_eq!(entry["method"], method);
        assert_eq!(entry["path"], path);
        assert_eq!(entry["has_key"], path == "/api/sessions");
    }
    assert!(log.len() <= 4, "unexpected retry: {mode}");
    (result, log)
}

#[test]
fn chat_start_unique_model() {
    let (result, log) = chat_start(r#"target:{"canonical_directory":"/resolved"}"#, &[], 0);
    assert_eq!(result["state"], "accepted");
    assert_eq!(log.len(), 4);
    assert!(log.iter().all(|r| r["auth_ok"] == true
        && r["token_in_path"] == false
        && r["token_in_body"] == false));
    assert_eq!(
        log[2]["body"],
        serde_json::json!({"instance_id":"main","directory":"/workspace/project","connection_generation":7})
    );
    assert_eq!(log[3]["path"], "/api/sessions");
    let body = &log[3]["body"];
    assert!(body["request_id"].as_str().unwrap().starts_with("req_"));
    assert_eq!(
        body,
        &serde_json::json!({
            "request_id": body["request_id"], "text":"hello", "environment_id":"env_demo",
            "instance_id":"main", "directory":"/workspace/project", "canonical_directory":"/resolved",
            "connection_generation":7, "model":{"provider_id":"fixture","id":"model-a","variant":"default"}
        })
    );
}

#[test]
fn ambiguous_model_zero_submit() {
    let (result, log) = chat_start("multiple_models", &[], 2);
    assert_eq!(result["error"], "ambiguous_model");
    assert_eq!(log.len(), 3);
    let (_, log) = chat_start(
        "multiple_models",
        &["--provider", "fixture", "--model", "model-b"],
        0,
    );
    assert_eq!(log[3]["body"]["model"]["id"], "model-b");
    let (result, log) = chat_start("ok", &["--provider", "other", "--model", "model-a"], 5);
    assert_eq!(result["error"], "model_unavailable");
    assert_eq!(log.len(), 3);
}

#[test]
fn changed_generation_no_retry() {
    let (result, log) = chat_start("stale", &[], 5);
    assert_eq!(result["error"], "target_generation_mismatch");
    assert_eq!(log.len(), 3);
    let (result, log) = chat_start("status_409", &[], 5);
    assert_eq!(result["error"], "fixture_error");
    assert_eq!(log.len(), 4);
}

#[test]
fn response_loss_single_submit() {
    let (result, log) = chat_start("disconnect", &[], 3);
    assert_eq!(log.len(), 4);
    assert_eq!(
        result,
        serde_json::json!({"error":"network", "state":"uncertain", "request_id":log[3]["body"]["request_id"]})
    );
}

#[test]
fn ambiguous_variant_zero_submit() {
    let mode = r#"variants:["low","high"]"#;
    let (result, log) = chat_start(mode, &[], 2);
    assert_eq!(result["error"], "ambiguous_variant");
    assert_eq!(log.len(), 3);
    let (_, log) = chat_start(mode, &["--variant", "high"], 0);
    assert_eq!(log[3]["body"]["model"]["variant"], "high");
    let (_, log) = chat_start(mode, &["--variant", "default"], 5);
    assert_eq!(log.len(), 3);
}

#[test]
fn single_variant_selected() {
    let (_, log) = chat_start(r#"variants:["high"]"#, &[], 0);
    assert_eq!(log[3]["body"]["model"]["variant"], "high");
}

#[test]
fn empty_variants_default() {
    for extra in [&[][..], &["--variant", "default"]] {
        let (_, log) = chat_start("variants:[]", extra, 0);
        assert_eq!(log[3]["body"]["model"]["variant"], "default");
    }
    let (_, log) = chat_start("variants:[]", &["--variant", "high"], 5);
    assert_eq!(log.len(), 3);
}

#[test]
fn response_body_failed_keeps_request_id() {
    for mode in ["non_json", "truncated"] {
        let (result, log) = chat_start(mode, &[], 5);
        assert_eq!(log.len(), 4);
        assert_eq!(
            result,
            serde_json::json!({"error":"invalid_response", "request_id":log[3]["body"]["request_id"]})
        );
    }
}

#[test]
fn chat_start_rejects_local_errors_before_profile_or_network() {
    for extra in [
        &["--provider", "fixture"][..],
        &["--model", "model-a"],
        &["--variant", ""],
        &["--key", "invalid key"],
        &["--generation", "7"],
        &["--canonical-directory", "/project"],
        &["--session", "ses_demo"],
        &["--request-id", "req_fixture_00000001"],
        &["--provider", " ", "--model", "model-a"],
    ] {
        let mut args = vec![
            "chat",
            "start",
            "--profile",
            "work",
            "--profile-file",
            "/missing/profile",
            "--environment",
            "env_demo",
            "--instance",
            "main",
            "--directory",
            "/project",
            "--text",
            "hello",
        ];
        args.extend_from_slice(extra);
        let output = run_cli(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{extra:?} {}",
            json_line(&output)
        );
    }
}

#[test]
fn chat_start_rejects_unbound_or_incomplete_targets() {
    for (mode, count) in [
        ("denied", 3),
        ("offline", 1),
        ("account", 2),
        ("missing_instance", 2),
        (r#"target:{"instance_id":"elsewhere"}"#, 3),
        (r#"target:{"environment_id":"other"}"#, 3),
        (r#"target:{"directory":"/other"}"#, 3),
        (r#"target:{"canonical_directory":"relative"}"#, 3),
        ("incomplete", 3),
        ("duplicate", 3),
        ("no_models", 3),
        (r#"variants:["high","high"]"#, 3),
    ] {
        let (_, log) = chat_start(mode, &["--provider", "fixture", "--model", "model-a"], 5);
        assert_eq!(log.len(), count, "{mode}");
        assert!(log.iter().all(|r| r["path"] != "/api/sessions"));
    }
}

#[test]
fn chat_start_preserves_idempotency_and_authorization_results() {
    let (replay, log) = chat_start("ok", &["--key", "turn-1"], 0);
    assert_eq!(log[3]["same_key"], true);
    assert_eq!(replay["request"]["request_id"], "req_fixture_00000001");
    for (mode, code, error) in [
        ("revoked", 4, "unauthenticated"),
        ("forbidden", 5, "forbidden"),
        ("conflict", 5, "idempotency_conflict"),
    ] {
        let (result, log) = chat_start(mode, &["--key", "turn-1"], code);
        assert_eq!(log[3]["same_key"], true);
        assert_eq!(result["error"], error);
    }
}

#[test]
fn chat_start_requires_an_array_of_model_objects() {
    for (mode, args) in [
        ("positional_model", &[][..]),
        (
            "mixed_models",
            &["--provider", "fixture", "--model", "model-a"],
        ),
        ("model_object", &[]),
    ] {
        let (result, log) = chat_start(mode, args, 5);
        assert_eq!(result, serde_json::json!({"error":"invalid_response"}));
        assert_eq!(log.len(), 3);
        assert!(log.iter().all(|r| r["path"] != "/api/sessions"));
    }
}
