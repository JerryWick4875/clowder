use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;

use clowder_cli::profile::{Profile, save_atomic};
use serde_json::{Value, json};
use tempfile::tempdir;

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_clowder-cli"))
}

#[test]
fn device_login_rejects_unreadable_ca_before_network() {
    let dir = tempdir().unwrap();
    let profile_file = dir.path().join("profiles.json");
    let output = cli()
        .args([
            "device",
            "login",
            "--server",
            "https://example.test",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--ca-cert",
            dir.path().join("missing.pem").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["error"], "client_init_failed");
}

#[test]
fn target_check_requires_positive_generation_with_json_usage_error() {
    let dir = tempdir().unwrap();
    let profile_file = dir.path().join("profiles.json");
    save_atomic(
        &profile_file,
        "work",
        &Profile {
            server: "https://example.test".into(),
            token: "clw_token_test".into(),
            ca_cert: None,
        },
    )
    .unwrap();
    let output = cli()
        .args([
            "query",
            "target-check",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--environment",
            "env",
            "--instance",
            "main",
            "--directory",
            "/workspace",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["error"], "invalid_generation");
}

fn generate_certificates(dir: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let ca_key = dir.join("ca.key");
    let ca_pem = dir.join("ca.pem");
    let unrelated_ca_key = dir.join("unrelated-ca.key");
    let unrelated_ca_pem = dir.join("unrelated-ca.pem");
    let server_key = dir.join("server.key");
    let server_csr = dir.join("server.csr");
    let server_pem = dir.join("server.pem");
    let ca_config = dir.join("ca.cnf");
    let server_config = dir.join("server.cnf");
    std::fs::write(
        &ca_config,
        "[req]\ndistinguished_name=req_distinguished_name\nx509_extensions=v3_ca\nprompt=no\n[req_distinguished_name]\n[v3_ca]\nbasicConstraints=critical,CA:true,pathlen:1\nkeyUsage=critical,keyCertSign,cRLSign\n",
    )
    .unwrap();
    std::fs::write(
        &server_config,
        "[req]\ndistinguished_name=req_distinguished_name\nprompt=no\n[req_distinguished_name]\nCN=localhost\n[v3_server]\nsubjectAltName=DNS:localhost\nbasicConstraints=critical,CA:false\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();
    let openssl = |args: &[&str]| {
        let output = Command::new("openssl").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "openssl failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    for (subject, key, pem) in [
        ("/CN=CLI test CA", &ca_key, &ca_pem),
        (
            "/CN=Unrelated CLI test CA",
            &unrelated_ca_key,
            &unrelated_ca_pem,
        ),
    ] {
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
            "-subj",
            subject,
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            pem.to_str().unwrap(),
        ]);
    }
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
    (ca_pem, server_pem, server_key, unrelated_ca_pem)
}

#[test]
fn query_ca_cert_accepts_trusted_ca_and_rejects_wrong_ca_over_real_tls() {
    let dir = tempdir().unwrap();
    let (ca_pem, server_pem, server_key, unrelated_ca_pem) = generate_certificates(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut server = Command::new("openssl")
        .args([
            "s_server",
            "-accept",
            &port.to_string(),
            "-cert",
            server_pem.to_str().unwrap(),
            "-key",
            server_key.to_str().unwrap(),
            "-www",
            "-quiet",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(300));
    let profile_file = dir.path().join("profiles.json");
    save_atomic(
        &profile_file,
        "work",
        &Profile {
            server: format!("https://localhost:{port}"),
            token: "clw_token_test".into(),
            ca_cert: None,
        },
    )
    .unwrap();
    let trusted = cli()
        .args([
            "query",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--ca-cert",
            ca_pem.to_str().unwrap(),
            "environments",
        ])
        .output()
        .unwrap();
    let rejected = cli()
        .args([
            "query",
            "environments",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--ca-cert",
            unrelated_ca_pem.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    server.kill().unwrap();
    let _ = server.wait();

    assert_eq!(trusted.status.code(), Some(5));
    assert_eq!(
        serde_json::from_slice::<Value>(&trusted.stdout).unwrap()["error"],
        "invalid_response"
    );
    assert_eq!(rejected.status.code(), Some(3));
    let body: Value = serde_json::from_slice(&rejected.stdout).unwrap();
    assert_eq!(body["error"], "network");
}

#[test]
fn query_rejects_extra_positionals_and_environment_path_injection() {
    let dir = tempdir().unwrap();
    let profile_file = dir.path().join("profiles.json");
    save_atomic(
        &profile_file,
        "work",
        &Profile {
            server: "https://example.test".into(),
            token: "clw_token_test".into(),
            ca_cert: None,
        },
    )
    .unwrap();

    let extra = cli()
        .args([
            "query",
            "environments",
            "unexpected",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(extra.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&extra.stdout).unwrap()["error"],
        "invalid_arguments"
    );

    let traversal = cli()
        .args([
            "query",
            "instances",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
            "--environment",
            "env/../escape",
        ])
        .output()
        .unwrap();
    assert_eq!(traversal.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&traversal.stdout).unwrap()["error"],
        "invalid_environment"
    );
}

#[cfg(unix)]
#[test]
fn query_reports_profile_permission_error_without_collapsing_to_not_found() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let profile_file = dir.path().join("profiles.json");
    save_atomic(
        &profile_file,
        "work",
        &Profile {
            server: "https://example.test".into(),
            token: "clw_token_test".into(),
            ca_cert: None,
        },
    )
    .unwrap();
    std::fs::set_permissions(&profile_file, std::fs::Permissions::from_mode(0o644)).unwrap();

    let output = cli()
        .args([
            "query",
            "environments",
            "--profile",
            "work",
            "--profile-file",
            profile_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["error"],
        "profile_permissions_invalid"
    );
}

const DEVICE_SERVER: &str = r#"
import http.server, json, secrets, ssl, sys, time

cert, key, requests, mode = sys.argv[1:]
code = "clw_device_" + secrets.token_hex(32)
token = "clw_token_" + secrets.token_hex(32)

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def respond(self, http_status, **body):
        data = json.dumps(body).encode()
        self.send_response(http_status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/api/environments" and self.headers.get("Authorization") == "Bearer " + token:
            return self.respond(401, error="unauthenticated")
        self.send_error(404)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/api/sessions" and self.headers.get("Authorization") == "Bearer " + token:
            return self.respond(403, error="forbidden")
        if self.path == "/api/device/flow":
            with open(requests, "a") as log:
                print(json.dumps(body), file=log)
            if mode == "limit":
                return self.respond(429, error="too_many_attempts")
            return self.respond(200, device_code=code, user_code="ABCD-EFGH",
                                verification_uri="/device/confirm", interval=1,
                                expires_at=int(time.time()) + 300)
        if self.path == "/api/device/flow/poll" and body == {"device_code": code}:
            if mode in ("denied", "expired"):
                return self.respond(200, status=mode)
            return self.respond(200, status="authorized", secret=token)
        self.send_error(404)

server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)
server.socket = context.wrap_socket(server.socket, server_side=True)
print(server.server_port)
server.serve_forever()
"#;

struct DeviceServer {
    child: std::process::Child,
    origin: String,
    ca: PathBuf,
    profile: PathBuf,
    requests: PathBuf,
}

impl Drop for DeviceServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl DeviceServer {
    fn start(dir: &Path, mode: &str) -> Self {
        let (ca, cert, key, _) = generate_certificates(dir);
        let requests = dir.join("requests");
        let mut child = Command::new("python3")
            .args(["-u", "-c", DEVICE_SERVER])
            .arg(cert)
            .arg(key)
            .arg(&requests)
            .arg(mode)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port: u16 = line.trim().parse().unwrap();
        Self {
            child,
            origin: format!("https://localhost:{port}"),
            ca,
            profile: dir.join("profiles.json"),
            requests,
        }
    }

    fn login(&self, flags: &[&str]) -> std::process::Output {
        cli()
            .args(["device", "login", "--server", &self.origin, "--ca-cert"])
            .arg(&self.ca)
            .arg("--profile-file")
            .arg(&self.profile)
            .args(flags)
            .output()
            .unwrap()
    }

    fn with_profile(&self, args: &[&str]) -> std::process::Output {
        cli()
            .args(args)
            .args(["--profile", "default", "--profile-file"])
            .arg(&self.profile)
            .output()
            .unwrap()
    }

    fn assert_request(&self, flags: &[&str], expected: Value) {
        let output = self.login(flags);
        assert_eq!(output.status.code(), Some(5), "{flags:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({"error":"device_start_failed","status":429})
        );
        let request = std::fs::read_to_string(&self.requests).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&request).unwrap(), expected);
        std::fs::remove_file(&self.requests).unwrap();
    }
}

#[test]
fn device_login_defaults_read() {
    let dir = tempdir().unwrap();
    let server = DeviceServer::start(dir.path(), "limit");
    server.assert_request(&[], json!({"client_name":"default"}));
    server.assert_request(
        &["--access", "read"],
        json!({"client_name":"default","scopes":["read_targets"]}),
    );
}

#[test]
fn request_chat_controls() {
    let dir = tempdir().unwrap();
    let server = DeviceServer::start(dir.path(), "limit");
    let all = [
        "read_targets",
        "write_sessions",
        "control_interactions",
        "control_stop",
    ];
    for (access, scopes) in [
        ("chat", &all[..2]),
        ("chat,interactions", &all[..3]),
        (
            "chat,stop",
            &["read_targets", "write_sessions", "control_stop"],
        ),
        ("chat,interactions,stop", &all),
        ("chat,stop,interactions", &all),
    ] {
        server.assert_request(
            &["--profile", "work", "--access", access],
            json!({"client_name":"work","scopes":scopes}),
        );
    }
}

#[test]
fn reject_invalid_access_before_http() {
    let dir = tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("https://{}", listener.local_addr().unwrap());
    let profile = dir.path().join("profiles.json");
    let reject = |flags: &[&str]| {
        let output = cli()
            .args(["device", "login", "--server", &origin, "--profile-file"])
            .arg(&profile)
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{flags:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({"error":"invalid_arguments"})
        );
    };
    for access in [
        "",
        "READ",
        "Chat",
        " chat",
        "chat ",
        "chat, stop",
        "chat,STOP",
        ",chat",
        "chat,",
        "chat,,stop",
        "chat,chat",
        "chat,stop,stop",
        "chat,interactions,interactions",
        "read,read",
        "read,chat",
        "chat,read",
        "read,stop",
        "interactions",
        "stop",
        "interactions,chat",
        "stop,chat",
        "unknown",
        "chat,files",
        "chat,interactions,stop,bot",
    ] {
        reject(&["--access", access]);
    }
    reject(&["--access"]);
    reject(&["--access", "chat", "--access", "read"]);
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(!profile.exists());
}

fn login_result(output: std::process::Output, exit: i32, expected: Value) {
    assert_eq!(output.status.code(), Some(exit));
    assert!(output.stderr.is_empty());
    let mut lines = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 2);
    let expires = lines[0]
        .as_object_mut()
        .unwrap()
        .remove("expires_at")
        .unwrap();
    assert!(expires.is_u64());
    assert_eq!(
        lines[0],
        json!({"status":"pending","user_code":"ABCD-EFGH","verification_uri":"/device/confirm"})
    );
    assert_eq!(lines[1], expected);
}

#[test]
fn denied_flow_no_profile() {
    for status in ["denied", "expired"] {
        let dir = tempdir().unwrap();
        let server = DeviceServer::start(dir.path(), status);
        login_result(
            server.login(&["--access", "chat"]),
            5,
            json!({"status":status}),
        );
        assert!(!server.profile.exists());
    }
}

#[test]
fn revoked_profile_unauthenticated() {
    let dir = tempdir().unwrap();
    let server = DeviceServer::start(dir.path(), "authorized");
    login_result(
        server.login(&["--access", "chat"]),
        0,
        json!({"status":"authorized","profile":"default"}),
    );
    let output = server.with_profile(&["query", "environments"]);
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"error":"unauthenticated"})
    );
}

#[test]
fn missing_scope_forbidden() {
    let dir = tempdir().unwrap();
    let server = DeviceServer::start(dir.path(), "authorized");
    login_result(
        server.login(&[]),
        0,
        json!({"status":"authorized","profile":"default"}),
    );
    let output = server.with_profile(&[
        "chat",
        "continue",
        "--session",
        "ses_demo",
        "--generation",
        "1",
        "--text",
        "hello",
    ]);
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"error":"forbidden"})
    );
}

#[test]
fn device_login_save_failure_preserves_profile_and_hides_secret() {
    let dir = tempdir().unwrap();
    let server = DeviceServer::start(dir.path(), "authorized");
    std::fs::write(&server.profile, b"invalid-json").unwrap();
    login_result(
        server.login(&["--access", "chat,stop"]),
        4,
        json!({"error":"profile_write_failed"}),
    );
    assert_eq!(std::fs::read(&server.profile).unwrap(), b"invalid-json");
}
