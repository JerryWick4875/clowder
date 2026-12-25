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

lock = threading.Lock()
state = {
    "permission:per_race": {
        "state": "applied" if mode == "already_settled" else "pending",
        "decision": "once" if mode == "already_settled" else None,
        "answer_summary": None,
        "outcome": "applied" if mode == "already_settled" else None,
        "claimed_gets": 0,
    },
    "question:frm_race": {
        "state": "pending",
        "decision": None,
        "answer_summary": None,
        "outcome": None,
        "claimed_gets": 0,
    },
}

def interaction_json(kind):
    item_id = "per_race" if kind == "permission" else "frm_race"
    key = kind + ":" + item_id
    entry = state[key]
    if kind == "permission":
        message = "Write allowed.txt"
        if mode == "token_echo":
            message += " " + expected_token
        spec = {
            "kind": "permission",
            "permission_id": item_id,
            "action": "write",
            "resources": [{
                "raw": "allowed.txt",
                "resolved": "/workspace/allowed.txt",
                "outside_workspace": False,
            }],
            "message": message,
            "source_tool": "call_1",
            "working_directory": "/workspace",
            "options": ["once", "reject"],
        }
    else:
        spec = {
            "kind": "question",
            "form_id": item_id,
            "title": "Choose a color",
            "description": "Pick one",
            "fields": [{
                "key": "color",
                "label": "Color",
                "kind": "string",
                "required": True,
                "custom": False,
                "options": [
                    {"value": "red", "label": "Red"},
                    {"value": "blue", "label": "Blue"},
                ],
            }],
            "cancellable": True,
            "unsupported": False,
        }
    return {
        "interaction_id": key,
        "request_id": "req_demo",
        "environment_id": "env_demo",
        "connection_generation": 7,
        "kind": kind,
        "item_id": item_id,
        "state": entry["state"],
        "spec": spec,
        "decision": entry["decision"],
        "answer_summary": entry["answer_summary"],
        "outcome": entry["outcome"],
        "created_at": 10,
        "updated_at": 20,
        "unknown_sibling": "must not leak",
        "nested_unknown": {"secret": "must not leak"},
    }

def session_detail():
    if mode == "settle_on_refresh":
        for entry in state.values():
            if entry["state"] == "claimed":
                entry["claimed_gets"] += 1
                if entry["claimed_gets"] >= 2:
                    entry["state"] = "applied"
                    entry["outcome"] = "applied"
    interactions = [interaction_json("permission"), interaction_json("question")]
    pending = sum(
        1 for entry in state.values()
        if entry["state"] in ("pending", "claimed", "uncertain")
    )
    return {
        "session": {"id": "ses_demo", "needs_verification": False},
        "requests": [{"request_id": "req_demo", "state": "accepted"}],
        "events": [],
        "interactions": interactions,
        "latest_seq": 0,
        "last_seq": 0,
        "has_more": False,
        "next_cursor": None,
        "pending_interaction_count": pending,
        "active_request_id": "req_demo",
        "stop_pending": False,
        "needs_verification": False,
        "verification_reason": None,
        "continuation_available": True,
        "continuation_unavailable_reason": None,
        "target_capabilities": {
            "interactions": ["permission", "question"],
            "supports_interrupt": False,
            "interrupt_capability": "unknown",
            "unknown_capability": "must not leak",
        },
    }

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
        if mode in ("expired", "auth") or not entry["auth_ok"]:
            self._send(401, {"error": "unauthenticated"})
            return
        path = urllib.parse.urlparse(self.path).path
        if self.command == "GET" and path == "/api/sessions/ses_demo":
            with lock:
                detail = session_detail()
            self._send(200, detail)
            return
        if self.command == "POST" and path.startswith("/api/sessions/ses_demo/interactions/") and path.endswith("/reply"):
            if mode == "forbidden":
                self._send(403, {"error": "forbidden"})
                return
            if mode == "non_json":
                self._send_raw(202, b"claimed")
                return
            if mode == "disconnect":
                self.close_connection = True
                return
            raw_id = path[len("/api/sessions/ses_demo/interactions/"):-len("/reply")]
            interaction_id = urllib.parse.unquote(raw_id)
            with lock:
                if interaction_id not in state:
                    self._send(404, {"error": "not_found"})
                    return
                current = state[interaction_id]
                kind = interaction_id.split(":", 1)[0]
                decision = (body or {}).get("decision")
                answer = (body or {}).get("answer")
                message = (body or {}).get("message")
                if kind == "permission":
                    if decision not in ("once", "reject"):
                        self._send(422, {"error": "invalid_decision", "state": current["state"]})
                        return
                    if answer is not None or (decision == "once" and message is not None):
                        self._send(422, {"error": "invalid_decision", "state": current["state"]})
                        return
                else:
                    if decision not in ("reply", "cancel"):
                        self._send(422, {"error": "invalid_decision", "state": current["state"]})
                        return
                    if decision == "cancel":
                        if answer is not None:
                            self._send(422, {"error": "invalid_decision", "state": current["state"]})
                            return
                    else:
                        if message is not None:
                            self._send(422, {"error": "invalid_decision", "state": current["state"]})
                            return
                        if not isinstance(answer, dict):
                            self._send(422, {"error": "invalid_answer", "state": current["state"]})
                            return
                        color = answer.get("color")
                        if color is None or color == "":
                            self._send(422, {"error": "missing_required_answer", "state": current["state"]})
                            return
                        if color not in ("red", "blue"):
                            self._send(422, {"error": "invalid_answer", "state": current["state"]})
                            return
                if current["state"] != "pending":
                    self._send(409, {"state": current["state"], "outcome": current["outcome"]})
                    return
                current["state"] = "claimed"
                current["decision"] = decision
                if kind == "question" and decision == "reply":
                    current["answer_summary"] = "Blue" if answer.get("color") == "blue" else "Red"
                self._send(202, {"state": "claimed"})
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
        "[req]\ndistinguished_name=req_distinguished_name\nx509_extensions=v3_ca\nprompt=no\n[req_distinguished_name]\nCN=CLI interaction test CA\n[v3_ca]\nbasicConstraints=critical,CA:true,pathlen:1\nkeyUsage=critical,keyCertSign,cRLSign\n",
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
    let script = root.join("interaction_server.py");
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

fn list_args<'a>(profile_file: &'a str, ca_pem: &'a str, extra: &'a [&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "interaction",
        "list",
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca_pem,
        "--session",
        "ses_demo",
    ];
    args.extend_from_slice(extra);
    args
}

fn reply_args<'a>(
    profile_file: &'a str,
    ca_pem: &'a str,
    interaction: &'a str,
    decision: &'a str,
    extra: &'a [&'a str],
) -> Vec<&'a str> {
    let mut args = vec![
        "interaction",
        "reply",
        "--profile",
        "work",
        "--profile-file",
        profile_file,
        "--ca-cert",
        ca_pem,
        "--session",
        "ses_demo",
        "--interaction",
        interaction,
        "--decision",
        decision,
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

#[test]
fn interaction_list_returns_pending_interactions_and_local_errors_make_no_request() {
    let dir = tempdir().unwrap();
    let token = "clw_token_interaction_list_fixture";
    let fixture = start_server(dir.path(), "ok", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_before = fs::read(&profile_path).unwrap();
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();

    let args = list_args(profile_file, ca, &[]);
    let first = run_cli(&args);
    assert_eq!(
        first.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&first.stdout)
    );
    let body = json_line(&first);
    assert_eq!(body["session_id"], "ses_demo");
    assert_eq!(body["pending_interaction_count"], 2);
    assert_eq!(body["interactions"].as_array().unwrap().len(), 2);
    assert_eq!(body["interactions"][0]["state"], "pending");
    assert_eq!(body["interactions"][0]["kind"], "permission");
    assert_eq!(body["interactions"][1]["kind"], "question");
    assert_eq!(
        body["target_capabilities"]["interactions"],
        serde_json::json!(["permission", "question"])
    );
    assert!(
        !body["interactions"][0]
            .as_object()
            .unwrap()
            .contains_key("unknown_sibling")
    );
    assert!(
        !body["interactions"][0]
            .as_object()
            .unwrap()
            .contains_key("nested_unknown")
    );
    assert!(
        !body["target_capabilities"]
            .as_object()
            .unwrap()
            .contains_key("unknown_capability")
    );
    let raw = String::from_utf8(first.stdout.clone()).unwrap();
    assert!(!raw.contains(token));
    assert!(!raw.contains("must not leak"));
    let repeated = run_cli(&args);
    assert_eq!(repeated.status.code(), Some(0));
    assert_eq!(repeated.stdout, first.stdout);
    assert_eq!(repeated.stderr, first.stderr);

    let requests_before = requests(&fixture.log);
    assert_eq!(requests_before.len(), 2);
    assert!(requests_before.iter().all(|entry| {
        entry["method"] == "GET"
            && entry["path"] == "/api/sessions/ses_demo"
            && entry["auth_ok"] == true
            && entry["token_in_path"] == false
            && entry["token_in_body"] == false
    }));

    for (args, expected) in [
        (
            vec![
                "interaction",
                "list",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--session",
                "ses_demo",
            ],
            "missing_profile",
        ),
        (
            vec![
                "interaction",
                "list",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
            ],
            "missing_session",
        ),
        (
            vec![
                "interaction",
                "list",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--session",
                "../escape",
            ],
            "invalid_session",
        ),
        (
            vec![
                "interaction",
                "list",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--session",
                "ses_demo",
                "--decision",
                "once",
            ],
            "invalid_arguments",
        ),
        (
            vec![
                "interaction",
                "browse",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--session",
                "ses_demo",
            ],
            "invalid_arguments",
        ),
    ] {
        let output = run_cli(&args);
        assert_eq!(output.status.code(), Some(2), "{expected}");
        assert_eq!(json_line(&output), serde_json::json!({"error": expected}));
    }
    assert_eq!(requests(&fixture.log).len(), 2);
    assert_eq!(fs::read(&profile_path).unwrap(), profile_before);
    assert_eq!(fs::read_to_string(&fixture.stderr).unwrap_or_default(), "");
}

#[test]
fn interaction_reply_concurrent_clients_have_single_winner_and_refresh_authority() {
    let dir = tempdir().unwrap();
    let token = "clw_token_interaction_race_fixture";
    let fixture = start_server(dir.path(), "settle_on_refresh", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_before = fs::read(&profile_path).unwrap();
    let profile_file = profile_path.to_str().unwrap().to_owned();
    let ca = fixture.ca_pem.to_str().unwrap().to_owned();

    let spawn_reply = |decision: &'static str| {
        let profile_file = profile_file.clone();
        let ca = ca.clone();
        thread::spawn(move || {
            let args = reply_args(&profile_file, &ca, "permission:per_race", decision, &[]);
            run_cli(&args)
        })
    };
    let one = spawn_reply("once");
    let two = spawn_reply("reject");
    let outputs = [one.join().unwrap(), two.join().unwrap()];
    let mut statuses: Vec<i32> = outputs
        .iter()
        .map(|output| output.status.code().unwrap())
        .collect();
    statuses.sort_unstable();
    assert_eq!(statuses, vec![0, 5]);

    let winner = outputs
        .iter()
        .find(|output| output.status.code() == Some(0))
        .unwrap();
    assert_eq!(json_line(winner), serde_json::json!({"state": "claimed"}));
    let loser = outputs
        .iter()
        .find(|output| output.status.code() == Some(5))
        .unwrap();
    let loser_body = json_line(loser);
    assert_eq!(loser_body["state"], "claimed");
    assert!(loser_body.get("outcome").is_some());

    let after_replies = requests(&fixture.log);
    assert_eq!(after_replies.len(), 2);
    assert!(after_replies.iter().all(|entry| {
        entry["method"] == "POST"
            && entry["path"] == "/api/sessions/ses_demo/interactions/permission:per_race/reply"
            && entry["auth_ok"] == true
            && entry["token_in_path"] == false
            && entry["token_in_body"] == false
            && (entry["body"]["decision"] == "once" || entry["body"]["decision"] == "reject")
    }));

    // First refresh reads the authoritative claimed state; second refresh sees
    // the simulated Daemon ACK settlement. The CLI never derives the state.
    let claimed = run_cli(&list_args(&profile_file, &ca, &[]));
    assert_eq!(claimed.status.code(), Some(0));
    let claimed_body = json_line(&claimed);
    assert_eq!(claimed_body["pending_interaction_count"], 2);
    let claimed_permission = claimed_body["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == "permission:per_race")
        .unwrap();
    assert_eq!(claimed_permission["state"], "claimed");
    assert!(claimed_permission["decision"].is_string());

    let applied = run_cli(&list_args(&profile_file, &ca, &[]));
    assert_eq!(applied.status.code(), Some(0));
    let applied_body = json_line(&applied);
    assert_eq!(applied_body["pending_interaction_count"], 1);
    let applied_permission = applied_body["interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["interaction_id"] == "permission:per_race")
        .unwrap();
    assert_eq!(applied_permission["state"], "applied");
    assert_eq!(applied_permission["outcome"], "applied");

    let duplicate = run_cli(&reply_args(
        &profile_file,
        &ca,
        "permission:per_race",
        "once",
        &[],
    ));
    assert_eq!(duplicate.status.code(), Some(5));
    assert_eq!(
        json_line(&duplicate),
        serde_json::json!({"state": "applied", "outcome": "applied"})
    );
    let posts = requests(&fixture.log)
        .into_iter()
        .filter(|entry| entry["method"] == "POST")
        .count();
    assert_eq!(posts, 3, "each reply is one POST with no automatic retry");
    assert_eq!(fs::read(&profile_path).unwrap(), profile_before);
}

#[test]
fn interaction_reply_forbidden_and_validation_422_pass_through_server_errors() {
    let dir = tempdir().unwrap();
    let token = "clw_token_interaction_forbidden_fixture";
    let fixture = start_server(dir.path(), "forbidden", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_before = fs::read(&profile_path).unwrap();
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();

    let listed = run_cli(&list_args(profile_file, ca, &[]));
    assert_eq!(listed.status.code(), Some(0));
    let forbidden = run_cli(&reply_args(
        profile_file,
        ca,
        "permission:per_race",
        "once",
        &[],
    ));
    assert_eq!(forbidden.status.code(), Some(5));
    assert_eq!(
        json_line(&forbidden),
        serde_json::json!({"error": "forbidden"})
    );
    let raw = String::from_utf8(forbidden.stdout).unwrap();
    assert!(!raw.contains(token));
    let log = requests(&fixture.log);
    assert_eq!(log.len(), 2);
    assert_eq!(log[1]["method"], "POST");
    assert_eq!(fs::read(&profile_path).unwrap(), profile_before);

    let dir = tempdir().unwrap();
    let token = "clw_token_interaction_validation_fixture";
    let fixture = start_server(dir.path(), "ok", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();

    let invalid_decision = run_cli(&reply_args(
        profile_file,
        ca,
        "permission:per_race",
        "reply",
        &[],
    ));
    assert_eq!(invalid_decision.status.code(), Some(5));
    assert_eq!(
        json_line(&invalid_decision),
        serde_json::json!({"error": "invalid_decision", "state": "pending"})
    );

    let missing_answer = run_cli(&reply_args(
        profile_file,
        ca,
        "question:frm_race",
        "reply",
        &["--answer-json", "{}"],
    ));
    assert_eq!(missing_answer.status.code(), Some(5));
    assert_eq!(
        json_line(&missing_answer),
        serde_json::json!({"error": "missing_required_answer", "state": "pending"})
    );

    let invalid_answer = run_cli(&reply_args(
        profile_file,
        ca,
        "question:frm_race",
        "reply",
        &["--answer-json", r#"{"color":"green"}"#],
    ));
    assert_eq!(invalid_answer.status.code(), Some(5));
    assert_eq!(
        json_line(&invalid_answer),
        serde_json::json!({"error": "invalid_answer", "state": "pending"})
    );

    let answered = run_cli(&reply_args(
        profile_file,
        ca,
        "question:frm_race",
        "reply",
        &["--answer-json", r#"{"color":"blue"}"#],
    ));
    assert_eq!(answered.status.code(), Some(0));
    assert_eq!(
        json_line(&answered),
        serde_json::json!({"state": "claimed"})
    );
    let log = requests(&fixture.log);
    let last = log.last().unwrap();
    assert_eq!(last["body"]["decision"], "reply");
    assert_eq!(last["body"]["answer"], serde_json::json!({"color": "blue"}));
    assert!(last["body"].get("message").is_none());
    assert_eq!(log.len(), 4);

    let before_local_errors = requests(&fixture.log).len();
    for (args, expected) in [
        (
            reply_args(profile_file, ca, "permission:per_race", "always", &[]),
            "invalid_decision",
        ),
        (
            reply_args(
                profile_file,
                ca,
                "permission:per_race",
                "once",
                &["--answer-json", "[]"],
            ),
            "invalid_answer",
        ),
        (
            reply_args(
                profile_file,
                ca,
                "permission:per_race",
                "once",
                &["--answer-json", r#"{"x":1}"#],
            ),
            "invalid_answer",
        ),
        (
            reply_args(
                profile_file,
                ca,
                "permission:per_race",
                "reject",
                &["--message", "bad\u{0007}message"],
            ),
            "invalid_message",
        ),
        (
            reply_args(
                profile_file,
                ca,
                "permission:per_race",
                "once",
                &["--unknown", "value"],
            ),
            "invalid_arguments",
        ),
        (
            vec![
                "interaction",
                "reply",
                "--profile",
                "work",
                "--profile-file",
                profile_file,
                "--ca-cert",
                ca,
                "--session",
                "ses_demo",
                "--decision",
                "once",
            ],
            "missing_interaction",
        ),
        (
            reply_args(profile_file, ca, "permission\nper_race", "once", &[]),
            "invalid_interaction",
        ),
        (
            reply_args(profile_file, ca, "permission:per_race", "once", &["extra"]),
            "invalid_arguments",
        ),
    ] {
        let output = run_cli(&args);
        assert_eq!(output.status.code(), Some(2), "{expected}");
        assert_eq!(json_line(&output), serde_json::json!({"error": expected}));
    }
    assert_eq!(requests(&fixture.log).len(), before_local_errors);
}

#[test]
fn interaction_reply_maps_auth_network_non_json_conflict_and_redacts_token() {
    let dir = tempdir().unwrap();
    let token = "clw_token_interaction_auth_fixture";
    let fixture = start_server(dir.path(), "auth", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();
    let auth = run_cli(&reply_args(
        profile_file,
        ca,
        "permission:per_race",
        "once",
        &[],
    ));
    assert_eq!(auth.status.code(), Some(4));
    assert_eq!(
        json_line(&auth),
        serde_json::json!({"error": "unauthenticated"})
    );

    let dir = tempdir().unwrap();
    let token = "clw_token_interaction_network_fixture";
    let fixture = start_server(dir.path(), "disconnect", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_before = fs::read(&profile_path).unwrap();
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();
    let disconnected = run_cli(&reply_args(
        profile_file,
        ca,
        "permission:per_race",
        "once",
        &[],
    ));
    assert_eq!(disconnected.status.code(), Some(3));
    assert_eq!(
        json_line(&disconnected),
        serde_json::json!({"error": "network"})
    );
    let log = requests(&fixture.log);
    assert_eq!(log.len(), 1, "network failure must not auto-retry");
    assert_eq!(log[0]["method"], "POST");
    let still_pending = run_cli(&list_args(profile_file, ca, &[]));
    assert_eq!(still_pending.status.code(), Some(0));
    assert_eq!(json_line(&still_pending)["pending_interaction_count"], 2);
    assert_eq!(fs::read(&profile_path).unwrap(), profile_before);

    let dir = tempdir().unwrap();
    let token = "clw_token_interaction_non_json_fixture";
    let fixture = start_server(dir.path(), "non_json", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();
    let non_json = run_cli(&reply_args(
        profile_file,
        ca,
        "permission:per_race",
        "once",
        &[],
    ));
    assert_eq!(non_json.status.code(), Some(5));
    assert_eq!(
        json_line(&non_json),
        serde_json::json!({"error": "invalid_response"})
    );
    assert_eq!(requests(&fixture.log).len(), 1);

    let dir = tempdir().unwrap();
    let token = "clw_token_interaction_conflict_fixture";
    let fixture = start_server(dir.path(), "already_settled", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();
    let conflict = run_cli(&reply_args(
        profile_file,
        ca,
        "permission:per_race",
        "once",
        &[],
    ));
    assert_eq!(conflict.status.code(), Some(5));
    assert_eq!(
        json_line(&conflict),
        serde_json::json!({"state": "applied", "outcome": "applied"})
    );
    assert_eq!(requests(&fixture.log).len(), 1);

    let dir = tempdir().unwrap();
    let token = "clw_token_interaction_echo_fixture";
    let fixture = start_server(dir.path(), "token_echo", token);
    let server = format!("https://localhost:{}", fixture.port);
    let profile_path = save_profile(dir.path(), &server, token);
    let profile_file = profile_path.to_str().unwrap();
    let ca = fixture.ca_pem.to_str().unwrap();
    let echoed = run_cli(&list_args(profile_file, ca, &[]));
    assert_eq!(echoed.status.code(), Some(0));
    let raw = String::from_utf8(echoed.stdout.clone()).unwrap();
    assert!(!raw.contains(token));
    assert!(raw.contains("[REDACTED]"));
    assert_eq!(json_line(&echoed)["pending_interaction_count"], 2);
}
