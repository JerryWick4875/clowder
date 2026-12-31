use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast};

// Shared fake-server helper exposes more methods than this test binary uses.
#[allow(dead_code)]
mod support;

const BIN: &str = env!("CARGO_BIN_EXE_clowder-daemon");

#[derive(Clone, Debug)]
enum WsControl {
    Drop,
    Close(u16, &'static str),
    Text(String),
}

fn random_token(prefix: &str) -> String {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .expect("OS random source for isolated test values");
    let mut token = prefix.to_owned();
    for byte in bytes {
        token.push_str(&format!("{byte:02x}"));
    }
    token
}

struct StubState {
    invite: Mutex<String>,
    status: Mutex<String>,
    device: Mutex<Option<String>>,
    account: Mutex<Option<String>>,
    claim_credential: Mutex<Option<String>>,
    credential: String,
    environment_id: String,
    issued: Mutex<bool>,
    mute: AtomicUsize,
    request_paths: Mutex<Vec<String>>,
    request_bodies: Mutex<Vec<(String, Value)>>,
    auth_headers: Mutex<Vec<Option<String>>>,
    ws_connections: AtomicUsize,
    ws_subscribed: AtomicUsize,
    ws_pongs: AtomicUsize,
    ws_unavailable: AtomicUsize,
    ws_rejections: AtomicUsize,
    target_responses: Mutex<Vec<Value>>,
    chat_frames: Mutex<Vec<Value>>,
    control: broadcast::Sender<WsControl>,
    state_changed: Notify,
    ready_send_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl StubState {
    fn new(invite: &str) -> Arc<Self> {
        Self::new_with_ready_send_gate(invite, None)
    }

    fn new_with_ready_send_gate(
        invite: &str,
        ready_send_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    ) -> Arc<Self> {
        let (control, _) = broadcast::channel(16);
        Arc::new(Self {
            invite: Mutex::new(invite.to_owned()),
            status: Mutex::new("pending".to_owned()),
            device: Mutex::new(None),
            account: Mutex::new(None),
            claim_credential: Mutex::new(None),
            credential: random_token("daemon-credential-"),
            environment_id: random_token("env-"),
            issued: Mutex::new(false),
            mute: AtomicUsize::new(0),
            request_paths: Mutex::new(Vec::new()),
            request_bodies: Mutex::new(Vec::new()),
            auth_headers: Mutex::new(Vec::new()),
            ws_connections: AtomicUsize::new(0),
            ws_subscribed: AtomicUsize::new(0),
            ws_pongs: AtomicUsize::new(0),
            ws_unavailable: AtomicUsize::new(0),
            ws_rejections: AtomicUsize::new(0),
            target_responses: Mutex::new(Vec::new()),
            chat_frames: Mutex::new(Vec::new()),
            control,
            state_changed: Notify::new(),
            ready_send_gate,
        })
    }

    fn is_muted(&self) -> bool {
        self.mute.load(Ordering::SeqCst) != 0
    }

    fn set_status(&self, value: &str) {
        *self.status.lock().unwrap() = value.to_owned();
        self.state_changed.notify_waiters();
    }

    fn status(&self) -> String {
        self.status.lock().unwrap().clone()
    }

    fn record_path(&self, path: &str) {
        self.request_paths.lock().unwrap().push(path.to_owned());
    }

    fn diagnostics(&self) -> String {
        format!(
            "ws_connections={} ws_subscribed={} ws_pongs={} ws_unavailable={} ws_rejections={} request_paths={} target_responses={} chat_frames={} status={}",
            self.ws_connections.load(Ordering::SeqCst),
            self.ws_subscribed.load(Ordering::SeqCst),
            self.ws_pongs.load(Ordering::SeqCst),
            self.ws_unavailable.load(Ordering::SeqCst),
            self.ws_rejections.load(Ordering::SeqCst),
            self.request_paths.lock().unwrap().len(),
            self.target_responses.lock().unwrap().len(),
            self.chat_frames.lock().unwrap().len(),
            self.status(),
        )
    }
}

struct StubServer {
    addr: SocketAddr,
    state: Arc<StubState>,
    ca_path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl StubServer {
    async fn start(dir: &Path, invite: &str) -> Self {
        Self::start_with_names(dir, invite, &["127.0.0.1"]).await
    }

    async fn start_with_names(dir: &Path, invite: &str, names: &[&str]) -> Self {
        Self::start_with_options(dir, invite, names, None).await
    }

    async fn start_with_ready_send_gate(
        dir: &Path,
        invite: &str,
        gate: (Arc<Notify>, Arc<Notify>),
    ) -> Self {
        Self::start_with_options(dir, invite, &["127.0.0.1"], Some(gate)).await
    }

    async fn start_with_options(
        dir: &Path,
        invite: &str,
        names: &[&str],
        ready_send_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    ) -> Self {
        let state = match ready_send_gate {
            None => StubState::new(invite),
            Some(gate) => StubState::new_with_ready_send_gate(invite, Some(gate)),
        };
        let (ca_pem, cert_pem, key_pem) = generate_server_cert(names);
        let suffix = random_token("");
        let cert_path = dir.join(format!("stub-server-{suffix}.pem"));
        let key_path = dir.join(format!("stub-server-{suffix}.key"));
        let ca_path = dir.join(format!("stub-ca-{suffix}.pem"));
        std::fs::write(&cert_path, cert_pem).unwrap();
        std::fs::write(&key_path, key_pem).unwrap();
        std::fs::write(&ca_path, &ca_pem).unwrap();

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert_path, &key_path)
            .await
            .unwrap();
        let app = Router::new()
            .route("/api/daemon/pairing/claim", post(claim))
            .route("/api/daemon/pairing/status", post(status))
            .route("/api/daemon/pairing/complete", post(complete))
            .route("/api/daemon/ws", get(ws))
            .with_state(state.clone());
        let handle = axum_server::Handle::new();
        let server_handle = handle.clone();
        let task = tokio::spawn(async move {
            let _ = axum_server::from_tcp_rustls(listener, tls)
                .unwrap()
                .handle(server_handle)
                .serve(app.into_make_service())
                .await;
        });
        Self {
            addr,
            state,
            ca_path,
            task,
        }
    }

    fn url(&self) -> String {
        format!("https://{}", self.addr)
    }

    fn send_control(&self, event: WsControl) {
        let receivers = self
            .state
            .control
            .send(event)
            .expect("active websocket subscriber must exist before sending control event");
        assert!(receivers >= 1);
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn generate_server_cert(names: &[&str]) -> (String, String, String) {
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let issuer = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
    let ca_pem = issuer.pem();
    let mut params = CertificateParams::new(
        names
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &issuer).unwrap();
    (ca_pem, cert.pem(), key.serialize_pem())
}

async fn claim(
    State(state): State<Arc<StubState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    record_request(&state, "/api/daemon/pairing/claim", &headers);
    state
        .request_bodies
        .lock()
        .unwrap()
        .push(("/api/daemon/pairing/claim".to_owned(), payload.clone()));
    if payload["invite"] != json!(state.invite.lock().unwrap().as_str()) {
        return error(StatusCode::NOT_FOUND, "invitation_unavailable");
    }
    let mut current = state.status.lock().unwrap();
    if *current != "pending" {
        return error(StatusCode::CONFLICT, "invitation_unavailable");
    }
    *current = "claimed".to_owned();
    *state.device.lock().unwrap() = payload["device_name"].as_str().map(ToOwned::to_owned);
    *state.account.lock().unwrap() = payload["system_account"].as_str().map(ToOwned::to_owned);
    let claim_credential = random_token("claim-");
    *state.claim_credential.lock().unwrap() = Some(claim_credential.clone());
    drop(current);
    state.state_changed.notify_waiters();
    Json(json!({ "status": "claimed", "claim_credential": claim_credential })).into_response()
}

fn claim_authorized(state: &StubState, payload: &Value) -> bool {
    let expected = state.claim_credential.lock().unwrap().clone();
    let provided = payload.get("claim_credential").and_then(Value::as_str);
    expected.is_some() && provided == expected.as_deref() && payload.get("invite").is_none()
}

async fn status(
    State(state): State<Arc<StubState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    record_request(&state, "/api/daemon/pairing/status", &headers);
    state
        .request_bodies
        .lock()
        .unwrap()
        .push(("/api/daemon/pairing/status".to_owned(), payload.clone()));
    if !claim_authorized(&state, &payload) {
        return error(StatusCode::NOT_FOUND, "claim_unavailable");
    }
    Json(json!({ "status": state.status() })).into_response()
}

async fn complete(
    State(state): State<Arc<StubState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    record_request(&state, "/api/daemon/pairing/complete", &headers);
    state
        .request_bodies
        .lock()
        .unwrap()
        .push(("/api/daemon/pairing/complete".to_owned(), payload.clone()));
    if !claim_authorized(&state, &payload) {
        return error(StatusCode::NOT_FOUND, "claim_unavailable");
    }
    let mut issued = state.issued.lock().unwrap();
    if state.status() != "approved" || *issued {
        return error(StatusCode::CONFLICT, "invitation_unavailable");
    }
    *issued = true;
    state.set_status("consumed");
    Json(json!({
        "environment_id": state.environment_id,
        "credential": state.credential,
        "device_name": state.device.lock().unwrap().clone().unwrap_or_default(),
        "system_account": state.account.lock().unwrap().clone().unwrap_or_default(),
    }))
    .into_response()
}

async fn ws(
    State(state): State<Arc<StubState>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    record_request(&state, "/api/daemon/ws", &headers);
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    if authorization != Some(format!("Bearer {}", state.credential)) {
        return error(StatusCode::UNAUTHORIZED, "invalid_credential");
    }
    if state.ws_unavailable.load(Ordering::SeqCst) != 0 {
        state.ws_rejections.fetch_add(1, Ordering::SeqCst);
        state.state_changed.notify_waiters();
        return error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");
    }
    upgrade.on_upgrade(move |socket| ws_handler(socket, state))
}

async fn ws_handler(mut socket: WebSocket, state: Arc<StubState>) {
    // Subscribe before exposing the connection so a control event sent as soon as
    // ws_connections is observed is buffered instead of dropped with zero receivers.
    let mut control = state.control.subscribe();
    state.ws_connections.fetch_add(1, Ordering::SeqCst);
    state.state_changed.notify_waiters();
    if let Some((entered, release)) = state.ready_send_gate.as_ref() {
        entered.notify_one();
        release.notified().await;
    }
    if socket
        .send(Message::Text(
            json!({
                "type": "daemon_ready",
                "protocol": 1,
                "environment_id": state.environment_id,
            })
            .to_string()
            .into(),
        ))
        .await
        .is_err()
    {
        return;
    }
    state.ws_subscribed.fetch_add(1, Ordering::SeqCst);
    state.state_changed.notify_waiters();
    loop {
        tokio::select! {
            event = control.recv() => {
                match event {
                    Ok(WsControl::Drop) | Err(broadcast::error::RecvError::Closed) => return,
                    Ok(WsControl::Close(code, reason)) => {
                        let _ = socket
                            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                code,
                                reason: reason.into(),
                            })))
                            .await;
                        // Drain briefly until the peer acknowledges the close or disconnects.
                        // Dropping the socket while unread ping bytes sit in SO_RCVBUF can emit
                        // a TCP RST and discard the Close(4403) frame before the daemon reads it.
                        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                        loop {
                            let now = tokio::time::Instant::now();
                            if now >= drain_deadline {
                                break;
                            }
                            match tokio::time::timeout(drain_deadline - now, socket.recv()).await {
                                Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => break,
                                Ok(Some(Ok(_))) => continue,
                                Err(_) => break,
                            }
                        }
                        return;
                    }
                    Ok(WsControl::Text(text)) => {
                        if socket
                            .send(Message::Text(text.into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if text.trim() == "ping" {
                            if state.is_muted() {
                                continue;
                            }
                            if socket.send(Message::Text(json!({ "type": "pong" }).to_string().into())).await.is_err() {
                                return;
                            }
                            state.ws_pongs.fetch_add(1, Ordering::SeqCst);
                            state.state_changed.notify_waiters();
                        } else if let Ok(value) = serde_json::from_str::<Value>(&text) {
                            match value.get("type").and_then(Value::as_str) {
                                Some("target_response") => {
                                    state.target_responses.lock().unwrap().push(value);
                                    state.state_changed.notify_waiters();
                                }
                                Some("chat_ack" | "chat_event" | "chat_interaction_ack") => {
                                    state.chat_frames.lock().unwrap().push(value);
                                    state.state_changed.notify_waiters();
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

fn record_request(state: &StubState, path: &str, headers: &HeaderMap) {
    state.record_path(path);
    if path == "/api/daemon/ws" {
        let authorization = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        state.auth_headers.lock().unwrap().push(authorization);
    }
    state.state_changed.notify_waiters();
}

fn error(status: StatusCode, code: &'static str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

fn clean_env(cmd: &mut Command) {
    for key in [
        "CLOWDER_DAEMON_STATE_DIR",
        "CLOWDER_DAEMON_CA_CERT",
        "CLOWDER_DAEMON_PROBE_TIMEOUT_SECS",
        "XDG_STATE_HOME",
        "CLOWDER_PAIRING_TTL_SECS",
    ] {
        cmd.env_remove(key);
    }
}

fn spawn_daemon(args: &[String], envs: &[(&str, &str)]) -> (Child, std::process::ChildStdin) {
    let mut cmd = Command::new(BIN);
    clean_env(&mut cmd);
    cmd.args(args)
        .envs(envs.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let stdin = child.stdin.take().unwrap();
    (child, stdin)
}

async fn wait_child(mut child: Child, timeout: Duration) -> std::process::Output {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match child.try_wait().unwrap() {
            Some(_) => return child.wait_with_output().unwrap(),
            None if tokio::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!(
                    "daemon process did not exit within {timeout:?}: stdout={} stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            None => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
}

async fn wait_until(
    stub: &StubServer,
    timeout: Duration,
    predicate: impl FnMut() -> bool,
    what: &str,
) {
    wait_until_with_child(stub, None, timeout, predicate, what).await;
}

async fn wait_until_with_child(
    stub: &StubServer,
    mut child: Option<&mut Child>,
    timeout: Duration,
    mut predicate: impl FnMut() -> bool,
    what: &str,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if predicate() {
            return;
        }
        if let Some(process) = child.as_deref_mut()
            && let Some(status) = process.try_wait().unwrap()
        {
            panic!(
                "timed out waiting for {what}: daemon exited early with {status}; {}",
                stub.state.diagnostics()
            );
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            panic!(
                "timed out waiting for {what} after {timeout:?}: {}",
                stub.state.diagnostics()
            );
        }
        let wait = (deadline - now).min(Duration::from_millis(10));
        tokio::select! {
            _ = stub.state.state_changed.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

fn pair_args(server_url: &str, ca: &Path, state_dir: &Path) -> Vec<String> {
    vec![
        "pair".into(),
        "--server".into(),
        server_url.into(),
        "--ca-cert".into(),
        ca.display().to_string(),
        "--device".into(),
        "test-laptop".into(),
        "--account".into(),
        "test-account".into(),
        "--state-dir".into(),
        state_dir.display().to_string(),
    ]
}

fn connect_args(server_url: &str, ca: &Path, state_dir: &Path) -> Vec<String> {
    vec![
        "connect".into(),
        "--server".into(),
        server_url.into(),
        "--ca-cert".into(),
        ca.display().to_string(),
        "--state-dir".into(),
        state_dir.display().to_string(),
    ]
}

fn write_identity(dir: &Path, server_url: &str, credential: &str) {
    std::fs::create_dir_all(dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = dir.join("identity.json");
    let body = json!({
        "server": server_url,
        "environment_id": "env-randomized",
        "device_name": "test-laptop",
        "system_account": "test-account",
        "credential": credential,
    });
    std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_rejects_untrusted_ca_and_wrong_hostname_without_saving_identity() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let other_ca_dir = tempfile::tempdir().unwrap();
    let (other_ca, _, _) = generate_server_cert(&["127.0.0.1"]);
    let wrong_ca = other_ca_dir.path().join("other-ca.pem");
    std::fs::write(&wrong_ca, other_ca).unwrap();

    // Untrusted CA: fail before claiming and create no local credential.
    let state_dir = dir.path().join("state-wrong-ca");
    let (child, mut stdin) = spawn_daemon(&pair_args(&stub.url(), &wrong_ca, &state_dir), &[]);
    stdin.write_all(format!("{invite}\n").as_bytes()).unwrap();
    drop(stdin);
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(&invite));
    assert!(!stderr.contains(&invite));
    assert!(!state_dir.join("identity.json").exists());
    assert!(
        stub.state.request_paths.lock().unwrap().is_empty(),
        "TLS failure must happen before claiming the invitation"
    );

    // Trusted CA but wrong hostname ("localhost" is not in the certificate SAN).
    let localhost_url = format!("https://localhost:{}", stub.addr.port());
    let state_dir = dir.path().join("state-wrong-host");
    let (child, mut stdin) =
        spawn_daemon(&pair_args(&localhost_url, &stub.ca_path, &state_dir), &[]);
    stdin.write_all(format!("{invite}\n").as_bytes()).unwrap();
    drop(stdin);
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(&invite));
    assert!(!state_dir.join("identity.json").exists());
    assert!(stub.state.request_paths.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_waits_for_user_approval_and_saves_restricted_identity_without_leaks() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let xdg = dir.path().join("xdg-state");
    let envs = [("XDG_STATE_HOME", xdg.to_str().unwrap())];
    let args = vec![
        "pair".into(),
        "--server".into(),
        stub.url(),
        "--ca-cert".into(),
        stub.ca_path.display().to_string(),
        "--device".into(),
        "test-laptop".into(),
        "--account".into(),
        "test-account".into(),
    ];
    let (child, mut stdin) = spawn_daemon(&args, &envs);
    stdin.write_all(format!("{invite}\n").as_bytes()).unwrap();
    drop(stdin);

    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.status() == "claimed",
        "candidate claim",
    )
    .await;
    let device = stub.state.device.lock().unwrap().clone().unwrap();
    let account = stub.state.account.lock().unwrap().clone().unwrap();
    assert_eq!(device, "test-laptop");
    assert_eq!(account, "test-account");
    // Still waiting: no identity file until the logged-in user approves.
    assert!(!xdg.join("clowder/daemon/identity.json").exists());
    stub.state.set_status("approved");

    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let claim_credential = stub
        .state
        .claim_credential
        .lock()
        .unwrap()
        .clone()
        .expect("claim credential issued");
    let bodies = stub.state.request_bodies.lock().unwrap().clone();
    for (path, body) in &bodies {
        if path == "/api/daemon/pairing/claim" {
            assert_eq!(body["invite"], json!(invite));
            assert!(body.get("claim_credential").is_none());
        } else {
            assert_eq!(body["claim_credential"], json!(claim_credential), "{path}");
            assert!(
                body.get("invite").is_none(),
                "{path} must not reuse the original invitation code"
            );
        }
    }
    let identity_path = xdg.join("clowder/daemon/identity.json");
    assert!(identity_path.is_file());
    let stored: Value = serde_json::from_slice(&std::fs::read(&identity_path).unwrap()).unwrap();
    assert_eq!(stored["environment_id"], json!(stub.state.environment_id));
    assert_eq!(stored["device_name"], json!("test-laptop"));
    assert_eq!(stored["system_account"], json!("test-account"));
    assert_eq!(stored["server"], json!(stub.url()));
    assert_eq!(stored["credential"], json!(stub.state.credential));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(identity_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&identity_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            dir_mode, 0o700,
            "default state directory must be owner-only"
        );
        assert_eq!(file_mode, 0o600, "credential file must be owner-only");
    }

    // Temporary proof and long-term credential never appear in output or request URLs.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for secret in [
        invite.as_str(),
        claim_credential.as_str(),
        stub.state.credential.as_str(),
    ] {
        assert!(!stdout.contains(secret), "daemon stdout leaked a secret");
        assert!(!stderr.contains(secret), "daemon stderr leaked a secret");
    }
    let paths = stub.state.request_paths.lock().unwrap().clone();
    assert!(!paths.is_empty());
    for path in paths {
        assert!(!path.contains(&invite));
        assert!(!path.contains(&claim_credential));
        assert!(!path.contains(&stub.state.credential));
        assert!(!path.contains('?'));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_exits_nonzero_for_rejected_and_expired_invitations_without_identity() {
    let dir = tempfile::tempdir().unwrap();
    for outcome in ["rejected", "expired"] {
        let invite = random_token("inv-");
        let stub = StubServer::start(dir.path(), &invite).await;
        let state_dir = dir.path().join(format!("state-{outcome}"));
        let (child, mut stdin) =
            spawn_daemon(&pair_args(&stub.url(), &stub.ca_path, &state_dir), &[]);
        stdin.write_all(format!("{invite}\n").as_bytes()).unwrap();
        drop(stdin);
        wait_until(
            &stub,
            Duration::from_secs(10),
            || stub.state.status() == "claimed",
            "candidate claim",
        )
        .await;
        stub.state.set_status(outcome);
        let output = wait_child(child, Duration::from_secs(10)).await;
        assert_ne!(output.status.code(), Some(0), "outcome={outcome}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stdout.contains(&invite), "invitation must not be echoed");
        assert!(!stderr.contains(&invite), "invitation must not be echoed");
        assert!(!stderr.contains(&stub.state.credential));
        if let Some(claim) = stub.state.claim_credential.lock().unwrap().clone() {
            assert!(!stdout.contains(&claim));
            assert!(!stderr.contains(&claim));
        }
        assert!(!state_dir.join("identity.json").exists());
    }
}

fn write_identity_with_account(dir: &Path, server_url: &str, credential: &str, account: &str) {
    std::fs::create_dir_all(dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = dir.join("identity.json");
    let body = json!({
        "server": server_url,
        "environment_id": "env-randomized",
        "device_name": "test-laptop",
        "system_account": account,
        "credential": credential,
    });
    std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_uses_stored_credential_reconnects_and_stops_after_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("connect-state");
    write_identity(&state_dir, &stub.url(), &stub.state.credential);

    let (mut child, _stdin) =
        spawn_daemon(&connect_args(&stub.url(), &stub.ca_path, &state_dir), &[]);
    wait_until_with_child(
        &stub,
        Some(&mut child),
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "first websocket connection",
    )
    .await;
    // The credential travels in the Authorization header, never in the URL or browser cookies.
    {
        let paths = stub.state.request_paths.lock().unwrap().clone();
        assert_eq!(
            paths.len(),
            1,
            "one valid connect attempt must issue exactly one WSS request: {paths:?}"
        );
        assert_eq!(stub.state.ws_connections.load(Ordering::SeqCst), 1);
        for path in &paths {
            assert!(!path.contains(&stub.state.credential));
            assert!(!path.contains('?'));
            assert!(path.starts_with("/api/daemon/ws"));
        }
        let headers = stub.state.auth_headers.lock().unwrap().clone();
        assert!(
            headers
                .iter()
                .flatten()
                .all(|header| header == &format!("Bearer {}", stub.state.credential))
        );
        assert!(!headers.is_empty());
    }

    // Simulate a dropped connection/network cut: daemon reconnects with the same stored credential.
    stub.send_control(WsControl::Drop);
    wait_until_with_child(
        &stub,
        Some(&mut child),
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 2,
        "reconnect after drop",
    )
    .await;
    assert_eq!(stub.state.ws_connections.load(Ordering::SeqCst), 2);
    assert_eq!(stub.state.status(), "pending");

    // Revocation closes the active socket with 4403 and the daemon exits without reconnecting.
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for secret in [invite.as_str(), stub.state.credential.as_str()] {
        assert!(!stdout.contains(secret));
        assert!(!stderr.contains(secret));
    }
    assert!(stderr.contains("撤销"), "stderr: {stderr}");
    let connections_after = stub.state.ws_connections.load(Ordering::SeqCst);
    assert_eq!(
        connections_after, 2,
        "revoked daemon must have exactly the initial and reconnected sockets"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        stub.state.ws_connections.load(Ordering::SeqCst),
        connections_after,
        "revoked daemon must not keep reconnecting"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_rejects_invalid_credentials_and_insecure_identity_files() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("state-bad-credential");
    // A well-formed random credential must actually reach the TLS/HTTP layer
    // and receive a real 401 (not be rejected locally for being too short).
    let wrong_credential = random_token("wrong-credential-");
    write_identity(&state_dir, &stub.url(), &wrong_credential);
    let (child, _stdin) = spawn_daemon(&connect_args(&stub.url(), &stub.ca_path, &state_dir), &[]);
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(&wrong_credential));
    assert!(
        stderr.contains("凭据") || stderr.contains("拒绝"),
        "actionable 401 error expected, got: {stderr}"
    );
    assert!(stub.state.ws_connections.load(Ordering::SeqCst) == 0);
    assert_eq!(
        stub.state.request_paths.lock().unwrap().clone(),
        vec!["/api/daemon/ws".to_owned()],
        "real 401 must be requested exactly once (no reconnect loop)"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let loose_dir = dir.path().join("state-loose");
        write_identity(&loose_dir, &stub.url(), &stub.state.credential);
        std::fs::set_permissions(
            loose_dir.join("identity.json"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let (child, _stdin) =
            spawn_daemon(&connect_args(&stub.url(), &stub.ca_path, &loose_dir), &[]);
        let output = wait_child(child, Duration::from_secs(10)).await;
        assert_ne!(output.status.code(), Some(0));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains(&stub.state.credential));
        assert!(stub.state.ws_connections.load(Ordering::SeqCst) == 0);
    }

    // Missing identity file is a clear failure.
    let empty_dir = dir.path().join("state-empty");
    let (child, _stdin) = spawn_daemon(&connect_args(&stub.url(), &stub.ca_path, &empty_dir), &[]);
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));

    // Wrong CA for connect is also rejected with a valid identity file.
    let other_dir = tempfile::tempdir().unwrap();
    let (other_ca, _, _) = generate_server_cert(&["127.0.0.1"]);
    let wrong_ca = other_dir.path().join("other-ca.pem");
    std::fs::write(&wrong_ca, other_ca).unwrap();
    let wrong_ca_state = dir.path().join("state-wrong-ca");
    write_identity(&wrong_ca_state, &stub.url(), &stub.state.credential);
    let requests_before_wrong_ca = stub.state.request_paths.lock().unwrap().len();
    let (child, _stdin) = spawn_daemon(&connect_args(&stub.url(), &wrong_ca, &wrong_ca_state), &[]);
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(&stub.state.credential));
    assert!(
        stderr.contains("证书") || stderr.contains("主机名"),
        "actionable certificate error expected, got: {stderr}"
    );
    assert_eq!(
        read_reconnect_notice(output.stderr.as_slice()),
        Err("TLS verification failed"),
        "a terminal TLS failure must never satisfy the signal test's reconnect gate"
    );
    assert_eq!(stub.state.ws_connections.load(Ordering::SeqCst), 0);
    assert_eq!(
        stub.state.request_paths.lock().unwrap().len(),
        requests_before_wrong_ca,
        "wrong CA must fail during TLS before any HTTP request"
    );

    // Trusted CA but wrong hostname must fail the WSS TLS handshake too.
    let host_mismatch_stub =
        StubServer::start_with_names(dir.path(), &random_token("inv-"), &["other-host.example"])
            .await;
    let wrong_host_state = dir.path().join("state-wrong-host");
    write_identity(
        &wrong_host_state,
        &host_mismatch_stub.url(),
        &host_mismatch_stub.state.credential,
    );
    let (child, _stdin) = spawn_daemon(
        &connect_args(
            &host_mismatch_stub.url(),
            &host_mismatch_stub.ca_path,
            &wrong_host_state,
        ),
        &[],
    );
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(&host_mismatch_stub.state.credential));
    assert!(
        stderr.contains("证书") || stderr.contains("主机名"),
        "actionable hostname error expected, got: {stderr}"
    );
    assert_eq!(
        host_mismatch_stub
            .state
            .ws_connections
            .load(Ordering::SeqCst),
        0
    );
    assert!(
        host_mismatch_stub
            .state
            .request_paths
            .lock()
            .unwrap()
            .is_empty(),
        "wrong hostname must fail during TLS before any HTTP request"
    );
}

// Dropping Child alone leaves a reconnecting daemon alive if an assertion panics.
struct ReapOnDrop<'a>(&'a mut Child);

impl Drop for ReapOnDrop<'_> {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_detects_silent_server_and_reconnects_while_pong_keeps_connection() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("connect-liveness");
    write_identity(&state_dir, &stub.url(), &stub.state.credential);

    let (mut child, _stdin) =
        spawn_daemon(&connect_args(&stub.url(), &stub.ca_path, &state_dir), &[]);
    let guard = ReapOnDrop(&mut child);
    wait_until_with_child(
        &stub,
        Some(guard.0),
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "first websocket connection",
    )
    .await;

    // Normal ping/pong keeps the same connection alive for at least two real
    // heartbeat round trips before the server goes silent.
    wait_until_with_child(
        &stub,
        Some(guard.0),
        Duration::from_secs(10),
        || stub.state.ws_pongs.load(Ordering::SeqCst) >= 2,
        "two pong heartbeat round trips",
    )
    .await;
    assert_eq!(
        stub.state.ws_connections.load(Ordering::SeqCst),
        1,
        "pong response must keep the connection"
    );

    // Silent peer: stop answering daemon pings. The daemon must reconnect within
    // its bounded liveness window without re-pairing or losing its credential.
    stub.state.mute.store(1, Ordering::SeqCst);
    wait_until_with_child(
        &stub,
        Some(guard.0),
        Duration::from_secs(8),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 2,
        "daemon reconnect after silent server timeout",
    )
    .await;
    assert_eq!(stub.state.ws_connections.load(Ordering::SeqCst), 2);
    stub.state.mute.store(0, Ordering::SeqCst);

    // The credential is still the stored one after reconnecting.
    {
        let headers = stub.state.auth_headers.lock().unwrap().clone();
        assert!(
            headers
                .iter()
                .flatten()
                .all(|header| header == &format!("Bearer {}", stub.state.credential))
        );
    }

    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    wait_until(
        &stub,
        Duration::from_secs(10),
        || guard.0.try_wait().unwrap().is_some(),
        "daemon exit after Close(4403) on the reconnected websocket",
    )
    .await;
    drop(guard);
    let output = child.wait_with_output().unwrap();
    assert_ne!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for secret in [invite.as_str(), stub.state.credential.as_str()] {
        assert!(!stdout.contains(secret));
        assert!(!stderr.contains(secret));
    }
    assert!(
        stderr.contains("已被撤销，停止连接"),
        "expected revocation to stop the daemon"
    );
    assert_eq!(
        stub.state.ws_connections.load(Ordering::SeqCst),
        2,
        "revoked daemon must not reconnect again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stub_control_drop_delivered_without_loss_when_ready_send_is_delayed() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let stub = StubServer::start_with_ready_send_gate(
        dir.path(),
        &invite,
        (entered.clone(), release.clone()),
    )
    .await;
    let state_dir = dir.path().join("barrier-state");
    write_identity(&state_dir, &stub.url(), &stub.state.credential);
    let (mut child, _stdin) =
        spawn_daemon(&connect_args(&stub.url(), &stub.ca_path, &state_dir), &[]);
    let kill_guard = ProcessKillGuard::new();
    kill_guard.set(vec![child.id() as i32]);

    // Freeze ws_handler after the connection is exposed but before daemon_ready is sent.
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for first ready-send gate: {}",
                stub.state.diagnostics()
            )
        });
    assert_eq!(stub.state.ws_connections.load(Ordering::SeqCst), 1);
    assert_eq!(
        stub.state.ws_subscribed.load(Ordering::SeqCst),
        0,
        "ws_handler must still be frozen before daemon_ready is sent"
    );

    // Control is sent during the exact race window: the subscription must already exist
    // so the Drop event is buffered and consumed after daemon_ready is flushed.
    stub.send_control(WsControl::Drop);
    release.notify_one();

    // The replacement connection hits the same gate before its daemon_ready.
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for reconnect ready-send gate: {} child={:?}",
                stub.state.diagnostics(),
                child.try_wait()
            )
        });
    assert_eq!(stub.state.ws_connections.load(Ordering::SeqCst), 2);
    assert_eq!(stub.state.ws_subscribed.load(Ordering::SeqCst), 1);
    release.notify_one();
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 2,
        "subscribed reconnect after buffered drop",
    )
    .await;
    assert_eq!(stub.state.ws_connections.load(Ordering::SeqCst), 2);

    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let output = wait_child(child, Duration::from_secs(10)).await;
    kill_guard.set(Vec::new());
    assert_ne!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for secret in [invite.as_str(), stub.state.credential.as_str()] {
        assert!(!stdout.contains(secret));
        assert!(!stderr.contains(secret));
    }
    assert!(stderr.contains("撤销"), "stderr: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_refuses_unsafe_existing_state_dir_and_symlink_without_chmod() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();

    // Existing non-exclusive directory: reject, never chmod, never overwrite marker.
    let loose = dir.path().join("state-loose");
    std::fs::create_dir(&loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
    let marker = loose.join("keep.txt");
    std::fs::write(&marker, b"keep").unwrap();
    std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600)).unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let (child, mut stdin) = spawn_daemon(&pair_args(&stub.url(), &stub.ca_path, &loose), &[]);
    stdin.write_all(format!("{invite}\n").as_bytes()).unwrap();
    drop(stdin);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.status() == "claimed",
        "candidate claim",
    )
    .await;
    stub.state.set_status("approved");
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("权限") && stderr.contains("不会擅自修改"),
        "stderr: {stderr}"
    );
    assert_eq!(
        std::fs::metadata(&loose).unwrap().permissions().mode() & 0o777,
        0o755,
        "existing directory permissions must not be changed"
    );
    assert_eq!(std::fs::read(&marker).unwrap(), b"keep");
    assert!(!loose.join("identity.json").exists());

    // Symlinked state directory: reject without touching the target.
    let target = dir.path().join("state-target");
    std::fs::create_dir(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
    let link = dir.path().join("state-link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let (child, mut stdin) = spawn_daemon(&pair_args(&stub.url(), &stub.ca_path, &link), &[]);
    stdin.write_all(format!("{invite}\n").as_bytes()).unwrap();
    drop(stdin);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.status() == "claimed",
        "candidate claim",
    )
    .await;
    stub.state.set_status("approved");
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("符号链接"), "stderr: {stderr}");
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(!target.join("identity.json").exists());

    // Existing identity file is never overwritten.
    let secure = dir.path().join("state-existing");
    std::fs::create_dir(&secure).unwrap();
    std::fs::set_permissions(&secure, std::fs::Permissions::from_mode(0o700)).unwrap();
    let existing = secure.join("identity.json");
    std::fs::write(&existing, b"original identity bytes").unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o600)).unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let (child, mut stdin) = spawn_daemon(&pair_args(&stub.url(), &stub.ca_path, &secure), &[]);
    stdin.write_all(format!("{invite}\n").as_bytes()).unwrap();
    drop(stdin);
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("不会覆盖"), "stderr: {stderr}");
    assert_eq!(
        std::fs::read(&existing).unwrap(),
        b"original identity bytes"
    );
    assert_eq!(stub.state.status(), "pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pair_publishes_exactly_one_identity_without_leaking_temps() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state-race");
    let invite_a = random_token("inv-");
    let invite_b = random_token("inv-");
    let stub_a = StubServer::start(dir.path(), &invite_a).await;
    let stub_b = StubServer::start(dir.path(), &invite_b).await;
    let (child_a, mut stdin_a) =
        spawn_daemon(&pair_args(&stub_a.url(), &stub_a.ca_path, &state_dir), &[]);
    let (child_b, mut stdin_b) =
        spawn_daemon(&pair_args(&stub_b.url(), &stub_b.ca_path, &state_dir), &[]);
    stdin_a
        .write_all(format!("{invite_a}\n").as_bytes())
        .unwrap();
    stdin_b
        .write_all(format!("{invite_b}\n").as_bytes())
        .unwrap();
    drop(stdin_a);
    drop(stdin_b);
    wait_until(
        &stub_a,
        Duration::from_secs(10),
        || stub_a.state.status() == "claimed" && stub_b.state.status() == "claimed",
        "both candidates claimed",
    )
    .await;
    stub_a.state.set_status("approved");
    stub_b.state.set_status("approved");
    let output_a = wait_child(child_a, Duration::from_secs(10)).await;
    let output_b = wait_child(child_b, Duration::from_secs(10)).await;
    let codes = [output_a.status.code(), output_b.status.code()];
    assert_eq!(
        codes.iter().filter(|code| **code == Some(0)).count(),
        1,
        "exactly one concurrent pair may publish an identity: {codes:?}"
    );
    assert_eq!(
        codes.iter().filter(|code| **code != Some(0)).count(),
        1,
        "the losing concurrent pair must fail: {codes:?}"
    );
    let identity_path = state_dir.join("identity.json");
    let stored: Value = serde_json::from_slice(&std::fs::read(&identity_path).unwrap()).unwrap();
    let stored_credential = stored["credential"].as_str().unwrap();
    assert!(
        stored_credential == stub_a.state.credential
            || stored_credential == stub_b.state.credential,
        "published identity must belong to exactly one completed pair"
    );
    assert_eq!(
        std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&identity_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let leftovers: Vec<_> = std::fs::read_dir(&state_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".identity.tmp")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "temporary identity files must be cleaned up"
    );
}

#[test]
fn cli_help_documents_pair_and_connect_without_echoing_secret_inputs() {
    let help = Command::new(BIN).arg("--help").output().unwrap();
    assert_eq!(help.status.code(), Some(0));
    let text = String::from_utf8(help.stdout).unwrap();
    for expected in [
        "pair",
        "connect",
        "--server",
        "--ca-cert",
        "--state-dir",
        "标准输入",
    ] {
        assert!(text.contains(expected), "help missing {expected}: {text}");
    }
    for command in ["pair", "connect"] {
        let output = Command::new(BIN)
            .args([command, "--help"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{command} --help");
        let sub = String::from_utf8(output.stdout).unwrap();
        assert!(sub.contains("--server"));
        assert!(sub.contains("--ca-cert"));
        assert!(sub.contains("--state-dir"));
    }
    // Invitation input is no longer accepted as a command-line argument.
    let secret = random_token("inv-");
    let output = Command::new(BIN)
        .args(["pair", "--invite", &secret])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains(&secret));
    assert!(stderr.contains("--help"));
}

fn read_reconnect_notice(stderr: impl std::io::BufRead) -> Result<(), &'static str> {
    // Report only known categories. Never echo arbitrary child output on failure.
    let mut reason = "stderr closed without a reconnect notice";
    for line in stderr.lines() {
        let line = line.map_err(|_| "stderr read failed")?;
        if line == "中心服务暂时不可用，正在重连…" {
            return Ok(());
        }
        if line.contains("正在重连") {
            return Err("unexpected reconnect reason");
        }
        if line.contains("无法验证服务器证书") {
            reason = "TLS verification failed";
        } else if line.contains("拒绝了当前运行环境凭据") {
            reason = "credential rejected";
        } else if line.contains("chat_state_") {
            reason = "local state error";
        }
    }
    Err(reason)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_exits_on_single_sigterm_during_reconnect_wait() {
    let dir = tempfile::tempdir().unwrap();
    // Keep ownership of the endpoint. A released port can become an unrelated TLS peer.
    let stub = StubServer::start(dir.path(), &random_token("inv-")).await;
    stub.state.ws_unavailable.store(1, Ordering::SeqCst);
    let state_dir = dir.path().join("signal-state");
    write_identity(&state_dir, &stub.url(), &stub.state.credential);

    let (mut child, _stdin) =
        spawn_daemon(&connect_args(&stub.url(), &stub.ca_path, &state_dir), &[]);
    let guard = ReapOnDrop(&mut child);
    let stderr = guard.0.stderr.take().unwrap();
    let (line_tx, line_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stderr);
        let _ = line_tx.send(read_reconnect_notice(&mut reader));
        // Keep draining so the child never blocks on a full stderr pipe.
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
    });
    let notice = match line_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err("no notice within 5s"),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err("stderr reader stopped"),
    };
    let status = guard.0.try_wait().unwrap();
    let rejections = stub.state.ws_rejections.load(Ordering::SeqCst);
    assert!(
        notice.is_ok() && status.is_none() && rejections == 1,
        "expected live daemon in first 503 reconnect wait: notice={notice:?} child={} {}",
        status.map_or_else(|| "running".to_owned(), |status| status.to_string()),
        stub.state.diagnostics()
    );

    // The signal arrives during the reconnect sleep, outside the connection select.
    assert_eq!(unsafe { libc::kill(guard.0.id() as i32, libc::SIGTERM) }, 0);
    wait_until(
        &stub,
        Duration::from_secs(2),
        || guard.0.try_wait().unwrap().is_some(),
        "daemon exit after a single SIGTERM during reconnect wait",
    )
    .await;
    assert_eq!(guard.0.wait().unwrap().code(), Some(0));
    assert_eq!(
        stub.state.ws_rejections.load(Ordering::SeqCst),
        1,
        "daemon must exit before another reconnect attempt"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_cancels_queued_target_probe_before_it_starts() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("probe-state");
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let mut slow_markers = Vec::new();
    let mut instances = Vec::new();
    for index in 0..4 {
        let marker = dir.path().join(format!("slow-{index}-started"));
        let script = dir.path().join(format!("slow-{index}-probe.sh"));
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho started > '{}'\nsleep 1.0\nexit 1\n",
                marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        slow_markers.push(marker);
        instances.push(json!({
            "id": format!("slow{index}"),
            "tool": "opencode",
            "binary": script,
            "root": dir.path().join(format!("root-slow-{index}")),
            "allowed_directories": [work],
            "system_account": account.clone(),
        }));
    }
    let marker_started = dir.path().join("second-started");
    let marker_script = dir.path().join("second-probe.sh");
    std::fs::write(
        &marker_script,
        format!(
            "#!/bin/sh\necho started > '{}'\nexec sleep 30\n",
            marker_started.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&marker_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    instances.push(json!({
        "id": "second",
        "tool": "opencode",
        "binary": marker_script,
        "root": dir.path().join("root-second"),
        "allowed_directories": [work],
        "system_account": account.clone(),
    }));

    let config = dir.path().join("instances.json");
    std::fs::write(&config, json!({"instances": instances}).to_string()).unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let daemon_log = dir.path().join("daemon-probe.log");
    let mut cmd = Command::new(BIN);
    clean_env(&mut cmd);
    let log_out = std::fs::File::create(&daemon_log).unwrap();
    let log_err = log_out.try_clone().unwrap();
    let child = cmd
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err))
        .spawn()
        .unwrap();
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "first websocket subscription",
    )
    .await;
    let directory = work.display().to_string();
    for index in 0..4 {
        let slow_request = json!({
            "type": "target_request",
            "request_id": format!("tgt_slow_{index}"),
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": format!("slow{index}"),
            "directory": directory,
            "expected_system_account": account.clone(),
        });
        stub.send_control(WsControl::Text(slow_request.to_string()));
    }
    wait_until(
        &stub,
        Duration::from_secs(5),
        || slow_markers.iter().all(|marker| marker.exists()),
        "four slow probes occupy all DAEMON_MAX_CONCURRENT_CHECKS execution slots",
    )
    .await;
    let second_request = json!({
        "type": "target_request",
        "request_id": "tgt_second",
        "environment_id": "env-randomized",
        "action": "check_directory",
        "instance_id": "second",
        "directory": directory,
        "expected_system_account": account.clone(),
    });
    stub.send_control(WsControl::Text(second_request.to_string()));
    // The second request is queued behind the saturated execution semaphore;
    // give the daemon task a bounded scheduling slice before disconnecting.
    tokio::time::sleep(Duration::from_millis(50)).await;
    stub.send_control(WsControl::Drop);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 2,
        "reconnect after dropping the connection",
    )
    .await;
    // Negative observation window: a buggy queued probe would launch after one
    // of the slow scripts finishes (~1.0s) and create the marker.
    let deadline = Instant::now() + Duration::from_millis(1400);
    while !marker_started.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !marker_started.exists(),
        "queued probe must be cancelled after disconnect instead of starting later; marker={} dir={} log={}",
        marker_started.display(),
        dir.path().display(),
        String::from_utf8_lossy(&std::fs::read(&daemon_log).unwrap_or_default())
    );
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(5)).await;
}

fn process_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn process_running(pid: i32) -> bool {
    if !process_alive(pid) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return false;
        };
        !matches!(rest.split_whitespace().next(), Some("Z") | Some("X"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

struct ProcessKillGuard {
    pids: Mutex<Vec<i32>>,
}

impl ProcessKillGuard {
    fn new() -> Self {
        Self {
            pids: Mutex::new(Vec::new()),
        }
    }

    fn set(&self, pids: Vec<i32>) {
        *self
            .pids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = pids;
    }
}

impl Drop for ProcessKillGuard {
    fn drop(&mut self) {
        let pids = self
            .pids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for pid in pids.iter() {
            unsafe {
                libc::kill(*pid, libc::SIGKILL);
            }
        }
    }
}

async fn wait_target_response(stub: &StubServer, request_id: &str, timeout: Duration) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(found) = stub
            .state
            .target_responses
            .lock()
            .unwrap()
            .iter()
            .find(|value| value["request_id"] == json!(request_id))
            .cloned()
        {
            return found;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            panic!(
                "timed out waiting for target response {request_id}: {}",
                stub.state.diagnostics()
            );
        }
        let wait = (deadline - now).min(Duration::from_millis(10));
        tokio::select! {
            _ = stub.state.state_changed.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

async fn wait_chat_frame<F>(stub: &StubServer, description: &str, predicate: F) -> Value
where
    F: Fn(&Value) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(found) = stub
            .state
            .chat_frames
            .lock()
            .unwrap()
            .iter()
            .find(|value| predicate(value))
            .cloned()
        {
            return found;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            panic!(
                "timed out waiting for {description}: {}",
                stub.state.diagnostics()
            );
        }
        let wait = (deadline - now).min(Duration::from_millis(10));
        tokio::select! {
            _ = stub.state.state_changed.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_stops_launched_tool_and_reconnect_revalidates() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("model-state");
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fake = support::start_fake().await;
    let pid_file = dir.path().join("tool.pid");
    let script = dir.path().join("opencode-ok.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            pid_file.display(),
            fake.base_url()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = dir.path().join("instances.json");
    std::fs::write(
        &config,
        json!({"instances": [{
            "id": "opencode-work",
            "tool": "opencode",
            "binary": script,
            "root": dir.path().join("root"),
            "allowed_directories": [work],
            "system_account": account.clone(),
        }]})
        .to_string(),
    )
    .unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "first websocket subscription",
    )
    .await;
    let directory = work.display().to_string();
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_first",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "opencode-work",
            "directory": directory,
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let first = wait_target_response(&stub, "tgt_first", Duration::from_secs(15)).await;
    assert_eq!(first["ok"], json!(true), "{first}");
    let old_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        process_alive(old_pid),
        "tool instance should be running after query"
    );

    // Drop the WSS connection while keeping the Daemon alive; it reconnects automatically.
    stub.send_control(WsControl::Drop);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 2,
        "daemon reconnect after disconnect",
    )
    .await;
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_alive(old_pid),
        "launched tool instance stops after connection teardown",
    )
    .await;
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_after",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "opencode-work",
            "directory": directory,
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let after = wait_target_response(&stub, "tgt_after", Duration::from_secs(15)).await;
    assert_eq!(after["ok"], json!(true), "{after}");
    let new_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(
        new_pid, old_pid,
        "reconnected connection launches a fresh instance"
    );
    assert!(
        process_alive(new_pid),
        "fresh tool instance should be running"
    );

    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(5)).await;
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_alive(new_pid),
        "fresh tool instance stops when daemon exits",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_wss_disconnect_preserves_turn_and_offline_permission_until_explicit_reply() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("chat-disconnect-state");
    let account = clowder_daemon::targets::current_system_account().unwrap();
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("chat-work");
    std::fs::create_dir_all(&work).unwrap();
    let fake = support::start_fake().await;
    let pid_file = dir.path().join("chat-tool.pid");
    let script = dir.path().join("opencode-chat-disconnect.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            pid_file.display(),
            fake.base_url()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut probe_instances = Vec::new();
    let mut slow_markers = Vec::new();
    for index in 0..4 {
        let marker = dir.path().join(format!("chat-target-slow-{index}-started"));
        let slow_script = dir.path().join(format!("chat-target-slow-{index}.sh"));
        std::fs::write(
            &slow_script,
            format!(
                "#!/bin/sh\necho started > '{}'\nexec sleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&slow_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        slow_markers.push(marker);
        probe_instances.push(json!({
            "id": format!("chat-slow-{index}"), "tool": "opencode",
            "binary": slow_script, "root": dir.path().join(format!("chat-slow-root-{index}")),
            "allowed_directories": [work], "system_account": account.clone()
        }));
    }
    let queued_marker = dir.path().join("chat-target-queued-started");
    let queued_script = dir.path().join("chat-target-queued.sh");
    std::fs::write(
        &queued_script,
        format!(
            "#!/bin/sh\necho started > '{}'\nexec sleep 30\n",
            queued_marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&queued_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    probe_instances.push(json!({
        "id": "chat-queued", "tool": "opencode", "binary": queued_script,
        "root": dir.path().join("chat-queued-root"),
        "allowed_directories": [work], "system_account": account.clone()
    }));
    let config = dir.path().join("chat-instances.json");
    let mut all_instances = vec![json!({
        "id":"opencode-work","tool":"opencode","binary":script,
        "root":dir.path().join("chat-root"),"allowed_directories":[work],
        "system_account":account.clone()
    })];
    all_instances.extend(probe_instances);
    std::fs::write(&config, json!({"instances": all_instances}).to_string()).unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "initial chat websocket",
    )
    .await;
    let submit = |request_id: &str, allow_create: bool| {
        json!({
            "type":"chat_submit","request_id":request_id,"session_id":"clw_real_wss",
            "environment_id":"env-randomized","instance_id":"opencode-work",
            "directory":work,"expected_system_account":account.clone(),
            "allow_create_session":allow_create,"provider_id":"litellm",
            "model_id":"glm--glm-5.4","variant":"default","text":"controlled execution"
        })
    };
    stub.send_control(WsControl::Text(
        submit("req_real_wss_turn_001", true).to_string(),
    ));
    let ack = wait_chat_frame(&stub, "first chat ack", |frame| {
        frame["type"] == "chat_ack" && frame["request_id"] == "req_real_wss_turn_001"
    })
    .await;
    assert_eq!(ack["ok"], true);
    assert!(
        fake.wait_for(|state| state.session_prompts.len() == 1)
            .await
    );
    let native = fake.state.lock().unwrap().session_prompts[0].0.clone();
    let inbox = fake.state.lock().unwrap().session_prompts[0].1.clone();
    fake.send_event(json!({
        "type":"session.inbox.delivered","id":"evt_real_wss_delivery_1",
        "data":{"sessionID":native,"inboxID":inbox}
    }));
    wait_chat_frame(&stub, "first running status", |frame| {
        frame["request_id"] == "req_real_wss_turn_001" && frame["event"]["kind"] == "status"
    })
    .await;
    let original_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Occupy all four target execution permits with slow launches and queue
    // one marker probe behind them on the same connection; the WSS disconnect
    // must cancel that queued probe (marker never appears) while the existing
    // chat turn and its adapter continue undisturbed.
    for index in 0..4 {
        stub.send_control(WsControl::Text(
            json!({
                "type": "target_request",
                "request_id": format!("req_chat_target_slow_{index}"),
                "environment_id": "env-randomized",
                "action": "check_directory",
                "instance_id": format!("chat-slow-{index}"),
                "directory": work,
                "expected_system_account": account.clone(),
            })
            .to_string(),
        ));
    }
    for marker in &slow_markers {
        wait_until(
            &stub,
            Duration::from_secs(5),
            || marker.exists(),
            "chat disconnect slow target probe started",
        )
        .await;
    }
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "req_chat_target_queued",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "chat-queued",
            "directory": work,
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!queued_marker.exists());

    stub.state.ws_unavailable.store(1, Ordering::SeqCst);
    stub.send_control(WsControl::Drop);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || {
            stub.state
                .request_paths
                .lock()
                .unwrap()
                .iter()
                .filter(|path| path.as_str() == "/api/daemon/ws")
                .count()
                >= 2
        },
        "rejected reconnect while Server is temporarily unavailable",
    )
    .await;
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_real_wss_offline_delta",
        "data":{"sessionID":native,"assistantMessageID":"msg_real_wss","ordinal":0,"delta":"offline execution continued"}
    }));
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_real_wss_offline_done",
        "data":{"sessionID":native}
    }));
    wait_until(
        &stub,
        Duration::from_secs(10),
        || {
            rusqlite::Connection::open(state_dir.join("chat.sqlite"))
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM chat_outbound_events
                 WHERE request_id = 'req_real_wss_turn_001' AND event_json LIKE '%succeeded%'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
                == 1
        },
        "first terminal persisted across WSS disconnect",
    )
    .await;
    assert!(
        !queued_marker.exists(),
        "disconnect must cancel the queued target probe before it launches"
    );
    assert!(
        process_alive(original_pid),
        "disconnect must not stop the adapter child"
    );
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| { !(method == "POST" && path.ends_with("/interrupt")) })
    );
    stub.state.ws_unavailable.store(0, Ordering::SeqCst);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 2,
        "second websocket after execution disconnect and transient 503",
    )
    .await;

    stub.send_control(WsControl::Text(
        submit("req_real_wss_turn_002", false).to_string(),
    ));
    let second_ack = wait_chat_frame(&stub, "second chat ack", |frame| {
        frame["type"] == "chat_ack" && frame["request_id"] == "req_real_wss_turn_002"
    })
    .await;
    assert_eq!(second_ack["ok"], true);
    assert!(
        fake.wait_for(|state| state.session_prompts.len() == 2)
            .await
    );
    let second_inbox = fake.state.lock().unwrap().session_prompts[1].1.clone();
    fake.send_event(json!({
        "type":"session.inbox.delivered","id":"evt_real_wss_delivery_2",
        "data":{"sessionID":native,"inboxID":second_inbox}
    }));
    wait_chat_frame(&stub, "second running status", |frame| {
        frame["request_id"] == "req_real_wss_turn_002" && frame["event"]["kind"] == "status"
    })
    .await;
    let permission = json!({
        "id":"per_real_wss_offline","sessionID":native,"action":"write",
        "resources":["allowed.txt"],"save":["*"],"message":"explicit approval required",
        "source":{"type":"tool","messageID":"msg_real_wss","id":"call_real_wss"}
    });
    fake.state.lock().unwrap().permission_detail = json!({"data":permission});
    let rejected_before = stub.state.ws_rejections.load(Ordering::SeqCst);
    stub.state.ws_unavailable.store(1, Ordering::SeqCst);
    stub.send_control(WsControl::Drop);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_rejections.load(Ordering::SeqCst) > rejected_before,
        "permission turn enters a newly confirmed 503 rejection window",
    )
    .await;
    fake.send_event(json!({
        "type":"permission.asked","id":"evt_real_wss_permission","data":permission
    }));
    wait_until(
        &stub,
        Duration::from_secs(10),
        || {
            rusqlite::Connection::open(state_dir.join("chat.sqlite"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_outbound_events
                 WHERE request_id = 'req_real_wss_turn_002' AND event_json LIKE '%per_real_wss_offline%'",
                [], |row| row.get::<_, i64>(0),
            ).unwrap() == 1
        },
        "offline permission persisted",
    ).await;
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| { !(method == "POST" && path.ends_with("/reply")) }),
        "offline permission must not be automatically answered"
    );
    assert!(process_alive(original_pid));
    stub.state.ws_unavailable.store(0, Ordering::SeqCst);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 3,
        "third websocket after permission disconnect",
    )
    .await;
    stub.send_control(WsControl::Text(
        json!({
            "type":"chat_interaction_reply","interaction_id":"permission:per_real_wss_offline",
            "request_id":"req_real_wss_turn_002","session_id":"clw_real_wss",
            "environment_id":"env-randomized","expected_system_account":account,
            "kind":"permission","decision":"once"
        })
        .to_string(),
    ));
    let interaction = wait_chat_frame(&stub, "explicit post-reconnect approval", |frame| {
        frame["type"] == "chat_interaction_ack"
            && frame["interaction_id"] == "permission:per_real_wss_offline"
    })
    .await;
    assert_eq!(interaction["outcome"], "applied");
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| {
                method == "POST" && path.ends_with("/permission/per_real_wss_offline/reply")
            })
            .count(),
        1
    );
    assert!(process_alive(original_pid));
    let serialized_frames =
        serde_json::to_string(&stub.state.chat_frames.lock().unwrap().clone()).unwrap();
    assert!(
        !serialized_frames.contains(&native),
        "native session ID must stay local"
    );

    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let output = wait_child(child, Duration::from_secs(5)).await;
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_alive(original_pid),
        "fatal environment revocation stops the active adapter child",
    )
    .await;
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!logs.contains(&stub.state.credential));
    fake.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_after_successful_tool_query_exits_zero_and_stops_tool() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("sigterm-tool-state");
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fake = support::start_fake().await;
    let pid_file = dir.path().join("sigterm-tool.pid");
    let script = dir.path().join("opencode-sigterm.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            pid_file.display(),
            fake.base_url()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = dir.path().join("instances.json");
    std::fs::write(
        &config,
        json!({"instances": [{
            "id": "opencode-work",
            "tool": "opencode",
            "binary": script,
            "root": dir.path().join("root"),
            "allowed_directories": [work],
            "system_account": account.clone(),
        }]})
        .to_string(),
    )
    .unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    let daemon_pid = child.id() as i32;
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "websocket subscription",
    )
    .await;
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_sigterm",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "opencode-work",
            "directory": work.display().to_string(),
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let response = wait_target_response(&stub, "tgt_sigterm", Duration::from_secs(15)).await;
    assert_eq!(response["ok"], json!(true), "{response}");
    let tool_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(process_alive(tool_pid), "tool instance should be running");

    unsafe {
        libc::kill(daemon_pid, libc::SIGTERM);
    }
    let output = wait_child(child, Duration::from_secs(5)).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "SIGTERM with active connection must exit cleanly: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_alive(tool_pid),
        "tool instance stops after SIGTERM",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_awaits_target_registry_shutdown_and_cleans_hermes_gateway_children() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("sigterm-hermes-state");
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(&work).unwrap();

    let config_source_dir = dir.path().join("config-source");
    std::fs::create_dir_all(&config_source_dir).unwrap();
    let config_source = config_source_dir.join("config.yaml");
    std::fs::write(
        &config_source,
        "model:\n  provider: custom\n  base_url: http://127.0.0.1:9\n  api_key: test-placeholder\n  default: fake-model\n",
    )
    .unwrap();
    let config_source = std::fs::canonicalize(&config_source).unwrap();
    let installs_source_dir = dir.path().join("installs-source");
    let installs_source = installs_source_dir.join("installs");
    std::fs::create_dir_all(&installs_source).unwrap();
    let installs_source = std::fs::canonicalize(&installs_source).unwrap();
    let root = dir.path().join("instance-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();

    let pids_file = dir.path().join("hermes-gateway-children.json");
    let handler_script = dir.path().join("fake-hermes-acp.py");
    std::fs::write(
        &handler_script,
        r#"#!/usr/bin/python3
import json
import os
import signal
import subprocess
import sys

PIDS_PATH = sys.argv[1]

def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

def spawn_children():
    children = []
    ordinary = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(120)"],
        env=os.environ.copy(),
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    children.append(ordinary.pid)
    stubborn = subprocess.Popen(
        [sys.executable, "-c", "import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(120)"],
        env=os.environ.copy(),
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    children.append(stubborn.pid)
    tmp = PIDS_PATH + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(json.dumps(children))
    os.replace(tmp, PIDS_PATH)

for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        spawn_children()
        send({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "fake-hermes", "version": "1.0.0"},
                "agentCapabilities": {
                    "loadSession": True,
                    "promptCapabilities": {"image": False},
                    "sessionCapabilities": {"list": {}},
                },
                "authMethods": [],
            },
        })
    elif method == "initialized":
        continue
    elif method == "session/new":
        send({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {
                "sessionId": "fake-session-1",
                "models": {
                    "availableModels": [{"modelId": "custom:fake-model", "name": "Fake Model"}],
                    "currentModelId": "custom:fake-model",
                },
                "configOptions": [],
            },
        })
    elif request_id is not None:
        send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32601, "message": "unknown"}})
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&handler_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let config = dir.path().join("instances.json");
    std::fs::write(
        &config,
        json!({"instances": [{
            "id": "hermes-work",
            "tool": "hermes",
            "binary": handler_script,
            "args": [pids_file.display().to_string()],
            "config_sources": [
                {"kind": "hermes_config_read_only", "path": config_source},
                {"kind": "hermes_installs_read_only_link", "path": installs_source},
                {"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:9"}
            ],
            "root": root,
            "allowed_directories": [work],
            "system_account": account.clone(),
        }]})
        .to_string(),
    )
    .unwrap();

    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    let daemon_pid = child.id() as i32;
    let kill_guard = ProcessKillGuard::new();
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "websocket subscription",
    )
    .await;
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_sigterm_hermes",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "hermes-work",
            "directory": work.display().to_string(),
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let response = wait_target_response(&stub, "tgt_sigterm_hermes", Duration::from_secs(15)).await;
    assert_eq!(response["ok"], json!(true), "{response}");
    let pids: Vec<i32> =
        serde_json::from_str(&std::fs::read_to_string(&pids_file).unwrap()).unwrap();
    assert_eq!(pids.len(), 2);
    kill_guard.set(pids.clone());
    for pid in &pids {
        assert!(
            process_running(*pid),
            "fake hermes gateway child {pid} should be running"
        );
    }
    let sessions = root.join(clowder_daemon::acp::HERMES_SESSIONS_DIR);
    let entries: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .collect();
    assert_eq!(entries.len(), 1, "expected one isolated hermes session");
    let hermes_home = entries[0].path().join("home").join(".hermes");
    assert!(
        clowder_daemon::acp::find_hermes_home_processes(&hermes_home)
            .iter()
            .any(|pid| pids.iter().any(|expected| *expected as u32 == *pid)),
        "fake gateway children must be attributed to the isolated HERMES_HOME"
    );

    unsafe {
        libc::kill(daemon_pid, libc::SIGTERM);
    }
    let output = wait_child(child, Duration::from_secs(12)).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "SIGTERM with online hermes probe must exit cleanly: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for pid in &pids {
        assert!(
            !process_running(*pid),
            "daemon must await TargetRegistry::shutdown before exit; gateway child {pid} survived"
        );
    }
    assert!(
        clowder_daemon::acp::find_hermes_home_processes(&hermes_home).is_empty(),
        "no isolated Hermes_HOME process may remain after SIGTERM cleanup"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_probe_verifies_effective_os_account_and_tool_uid() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    let state_dir = dir.path().join("uid-state");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fake = support::start_fake().await;
    let uid_file = dir.path().join("tool.uid");
    let script = dir.path().join("opencode-uid.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nid -u > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            uid_file.display(),
            fake.base_url()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = dir.path().join("instances.json");
    std::fs::write(
        &config,
        json!({"instances": [{
            "id": "opencode-work",
            "tool": "opencode",
            "binary": script,
            "root": dir.path().join("root"),
            "allowed_directories": [work],
            "system_account": account.clone(),
        }]})
        .to_string(),
    )
    .unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "websocket subscription",
    )
    .await;
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_list_uid",
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let listed = wait_target_response(&stub, "tgt_list_uid", Duration::from_secs(5)).await;
    assert_eq!(listed["ok"], json!(true), "{listed}");
    assert_eq!(listed["instances"][0]["system_account"], json!(account));
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_check_uid",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "opencode-work",
            "directory": work.display().to_string(),
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let checked = wait_target_response(&stub, "tgt_check_uid", Duration::from_secs(15)).await;
    assert_eq!(checked["ok"], json!(true), "{checked}");
    let actual_uid: u32 = std::fs::read_to_string(&uid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(actual_uid, unsafe { libc::geteuid() });
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_probe_rejects_paired_account_mismatch_without_running_tool_or_model_query() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let actual_account =
        clowder_daemon::targets::current_system_account().expect("effective account");
    let paired_account = format!("{actual_account}-mismatch");
    let state_dir = dir.path().join("mismatch-state");
    write_identity_with_account(
        &state_dir,
        &stub.url(),
        &stub.state.credential,
        &paired_account,
    );
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fake = support::start_fake().await;
    let marker = dir.path().join("tool-launched");
    let script = dir.path().join("opencode-mismatch.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho ran > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            marker.display(),
            fake.base_url()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = dir.path().join("instances.json");
    std::fs::write(
        &config,
        json!({"instances": [{
            "id": "opencode-work",
            "tool": "opencode",
            "binary": script,
            "root": dir.path().join("root"),
            "allowed_directories": [work],
            "system_account": paired_account.clone(),
        }]})
        .to_string(),
    )
    .unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "websocket subscription",
    )
    .await;
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_list_mismatch",
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": paired_account.clone(),
        })
        .to_string(),
    ));
    let listed = wait_target_response(&stub, "tgt_list_mismatch", Duration::from_secs(5)).await;
    assert_eq!(listed["ok"], json!(false), "{listed}");
    assert_eq!(listed["error"], json!("execution_account_mismatch"));
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_check_mismatch",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "opencode-work",
            "directory": work.display().to_string(),
            "expected_system_account": paired_account.clone(),
        })
        .to_string(),
    ));
    let checked = wait_target_response(&stub, "tgt_check_mismatch", Duration::from_secs(5)).await;
    assert_eq!(checked["ok"], json!(false), "{checked}");
    assert_eq!(checked["error"], json!("execution_account_mismatch"));
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !marker.exists(),
        "mismatched execution account must not launch tool"
    );
    assert!(
        fake.requests().is_empty(),
        "mismatched execution account must not query model catalog"
    );
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let output = wait_child(child, Duration::from_secs(5)).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let warning = stderr
        .lines()
        .find(|line| line.contains("实际系统账号核对未通过"))
        .unwrap_or_else(|| panic!("local redacted account warning missing: {stderr}"));
    assert_eq!(
        warning.trim(),
        "警告：当前运行环境实际系统账号核对未通过（execution_account_mismatch），已拒绝目标探测。"
    );
    assert!(
        !stderr.lines().any(|line| line.contains(&paired_account)),
        "stderr leaked paired account: {stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn directory_check_rejects_server_expected_account_mismatch_before_tool_launch() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let actual_account =
        clowder_daemon::targets::current_system_account().expect("effective account");
    let server_paired_account = format!("{actual_account}-server-paired");
    let state_dir = dir.path().join("server-account-mismatch-state");
    write_identity_with_account(
        &state_dir,
        &stub.url(),
        &stub.state.credential,
        &actual_account,
    );
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fake = support::start_fake().await;
    let marker = dir.path().join("b24-tool-launched");
    let script = dir.path().join("b24-opencode.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho ran > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            marker.display(),
            fake.base_url()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = dir.path().join("instances.json");
    std::fs::write(
        &config,
        json!({"instances": [{
            "id": "opencode-work",
            "tool": "opencode",
            "binary": script,
            "root": dir.path().join("root"),
            "allowed_directories": [work],
            "system_account": actual_account.clone(),
        }]})
        .to_string(),
    )
    .unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "websocket subscription",
    )
    .await;
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_b24_check",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "opencode-work",
            "directory": work.display().to_string(),
            "expected_system_account": server_paired_account.clone(),
        })
        .to_string(),
    ));
    let checked = wait_target_response(&stub, "tgt_b24_check", Duration::from_secs(5)).await;
    assert_eq!(checked["ok"], json!(false), "{checked}");
    assert_eq!(checked["error"], json!("execution_account_mismatch"));
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_b24_list",
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": server_paired_account.clone(),
        })
        .to_string(),
    ));
    let listed = wait_target_response(&stub, "tgt_b24_list", Duration::from_secs(5)).await;
    assert_eq!(listed["ok"], json!(false), "{listed}");
    assert_eq!(listed["error"], json!("execution_account_mismatch"));

    // S36: omitted expected_system_account must also fail closed on real WSS requests.
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_missing_list",
            "environment_id": "env-randomized",
            "action": "list_instances",
        })
        .to_string(),
    ));
    let missing_list =
        wait_target_response(&stub, "tgt_missing_list", Duration::from_secs(5)).await;
    assert_eq!(missing_list["ok"], json!(false), "{missing_list}");
    assert_eq!(missing_list["error"], json!("execution_account_mismatch"));
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_missing_check",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "opencode-work",
            "directory": work.display().to_string(),
        })
        .to_string(),
    ));
    let missing_check =
        wait_target_response(&stub, "tgt_missing_check", Duration::from_secs(5)).await;
    assert_eq!(missing_check["ok"], json!(false), "{missing_check}");
    assert_eq!(missing_check["error"], json!("execution_account_mismatch"));

    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !marker.exists(),
        "expected-account mismatch/missing must not launch tool"
    );
    assert!(fake.requests().is_empty());
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_model_query_times_out_clears_adapter_and_retry_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    let state_dir = dir.path().join("probe-deadline-state");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fake = support::start_fake().await;
    fake.state
        .lock()
        .unwrap()
        .stall_prefixes
        .push("/api/model".to_owned());
    let pid_file = dir.path().join("deadline-tool.pid");
    let script = dir.path().join("opencode-deadline.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            pid_file.display(),
            fake.base_url()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = dir.path().join("instances.json");
    std::fs::write(
        &config,
        json!({"instances": [{
            "id": "opencode-work",
            "tool": "opencode",
            "binary": script,
            "root": dir.path().join("root"),
            "allowed_directories": [work],
            "system_account": account.clone(),
        }]})
        .to_string(),
    )
    .unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[("CLOWDER_DAEMON_PROBE_TIMEOUT_SECS", "1")]);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "websocket subscription",
    )
    .await;
    let directory = work.display().to_string();
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_hang",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "opencode-work",
            "directory": directory,
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let hung = wait_target_response(&stub, "tgt_hang", Duration::from_secs(10)).await;
    assert_eq!(hung["ok"], json!(false), "{hung}");
    assert_eq!(hung["error"], json!("query_failed"));
    let first_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_alive(first_pid),
        "timed out adapter process cleared",
    )
    .await;
    fake.state.lock().unwrap().stall_prefixes.clear();
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_retry",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "opencode-work",
            "directory": directory,
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let retried = wait_target_response(&stub, "tgt_retry", Duration::from_secs(10)).await;
    assert_eq!(retried["ok"], json!(true), "{retried}");
    let second_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(second_pid, first_pid);
    assert!(process_alive(second_pid));
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(5)).await;
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_alive(second_pid),
        "retried tool stops on daemon exit",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extreme_probe_timeout_configuration_does_not_panic() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    let state_dir = dir.path().join("extreme-timeout-state");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let config = dir.path().join("instances.json");
    std::fs::write(&config, json!({"instances": []}).to_string()).unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(
        &args,
        &[("CLOWDER_DAEMON_PROBE_TIMEOUT_SECS", &u64::MAX.to_string())],
    );
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "websocket subscription",
    )
    .await;
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "tgt_extreme",
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": account,
        })
        .to_string(),
    ));
    let response = wait_target_response(&stub, "tgt_extreme", Duration::from_secs(5)).await;
    assert_eq!(response["ok"], json!(true), "{response}");
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_reports_independent_safe_local_state_error_without_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("state-bad-chat-db");
    write_identity(&state_dir, &stub.url(), &stub.state.credential);
    {
        let conn = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE keep_me (id INTEGER PRIMARY KEY);
             PRAGMA user_version = 6;",
        )
        .unwrap();
    }
    std::fs::set_permissions(
        state_dir.join("chat.sqlite"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let before = std::fs::read(state_dir.join("chat.sqlite")).unwrap();
    let (child, _stdin) = spawn_daemon(&connect_args(&stub.url(), &stub.ca_path, &state_dir), &[]);
    let output = wait_child(child, Duration::from_secs(10)).await;
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("chat_state_unsupported_version"),
        "stderr: {stderr}"
    );
    assert!(
        !stderr.contains("协议不兼容"),
        "local state error misclassified: {stderr}"
    );
    assert_eq!(
        std::fs::read(state_dir.join("chat.sqlite")).unwrap(),
        before
    );
    assert_eq!(stub.state.request_paths.lock().unwrap().len(), 0);
}

fn unix_script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_wss_slow_probe_does_not_block_list_or_other_instance_and_target_cancel_stops_queued_probe()
 {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("slow-state");
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fake = support::start_fake().await;

    let mut slow_markers = Vec::new();
    let mut slow_pids = Vec::new();
    let mut instances = Vec::new();
    for index in 0..4 {
        let pid_file = dir.path().join(format!("slow-{index}.pid"));
        let marker = dir.path().join(format!("slow-{index}-started"));
        let script = dir.path().join(format!("slow-{index}.sh"));
        unix_script(
            &script,
            &format!(
                "#!/bin/sh\necho $$ > '{}'\necho started > '{}'\nexec sleep 30\n",
                pid_file.display(),
                marker.display()
            ),
        );
        slow_markers.push(marker);
        slow_pids.push(pid_file);
        instances.push(json!({
            "id": format!("slow{index}"),
            "tool": "opencode",
            "binary": script,
            "root": dir.path().join(format!("root-slow-{index}")),
            "allowed_directories": [work],
            "system_account": account.clone(),
        }));
    }
    let fast_pid = dir.path().join("fast.pid");
    let fast_script = dir.path().join("fast-opencode.sh");
    unix_script(
        &fast_script,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            fast_pid.display(),
            fake.base_url()
        ),
    );
    instances.push(json!({
        "id": "fast",
        "tool": "opencode",
        "binary": fast_script,
        "root": dir.path().join("root-fast"),
        "allowed_directories": [work],
        "system_account": account.clone(),
    }));
    let queued_marker = dir.path().join("queued-started");
    let queued_script = dir.path().join("queued-opencode.sh");
    unix_script(
        &queued_script,
        &format!(
            "#!/bin/sh\necho started > '{}'\nexec sleep 30\n",
            queued_marker.display()
        ),
    );
    instances.push(json!({
        "id": "queued-fast",
        "tool": "opencode",
        "binary": queued_script,
        "root": dir.path().join("root-queued"),
        "allowed_directories": [work],
        "system_account": account.clone(),
    }));
    let config = dir.path().join("instances.json");
    std::fs::write(&config, json!({"instances": instances}).to_string()).unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "websocket subscription",
    )
    .await;
    let directory = work.display().to_string();

    let send_request = |request_id: &str, instance: &str| {
        stub.send_control(WsControl::Text(
            json!({
                "type": "target_request",
                "request_id": request_id,
                "environment_id": "env-randomized",
                "action": "check_directory",
                "instance_id": instance,
                "directory": directory,
                "expected_system_account": account.clone(),
            })
            .to_string(),
        ));
    };
    let send_cancel = |request_id: &str| {
        stub.send_control(WsControl::Text(
            json!({
                "type": "target_cancel",
                "request_id": request_id,
                "environment_id": "env-randomized",
            })
            .to_string(),
        ));
    };

    // Phase 1: one slow launch must not block list_instances or another instance.
    send_request("req_slow0", "slow0");
    wait_until(
        &stub,
        Duration::from_secs(5),
        || slow_markers[0].exists(),
        "slow0 launch started",
    )
    .await;
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "req_list1",
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let listed = wait_target_response(&stub, "req_list1", Duration::from_secs(5)).await;
    assert_eq!(listed["ok"], json!(true), "{listed}");
    send_request("req_fast", "fast");
    let fast = wait_target_response(&stub, "req_fast", Duration::from_secs(10)).await;
    assert_eq!(fast["ok"], json!(true), "{fast}");

    // Phase 2: occupy all four execution permits, queue a marker probe, cancel
    // it and then free one execution permit so a missed cancellation would start it.
    for index in 1..4 {
        send_request(&format!("req_slow{index}"), &format!("slow{index}"));
    }
    for marker in slow_markers.iter().skip(1) {
        wait_until(
            &stub,
            Duration::from_secs(5),
            || marker.exists(),
            "slow probe launch started",
        )
        .await;
    }
    send_request("req_queued", "queued-fast");
    send_cancel("req_queued");
    send_cancel("req_slow0");
    let slow0_pid: i32 = std::fs::read_to_string(&slow_pids[0])
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_alive(slow0_pid),
        "cancelled running launch child process stopped",
    )
    .await;
    let deadline = Instant::now() + Duration::from_millis(600);
    while !queued_marker.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !queued_marker.exists(),
        "target_cancel must stop the queued probe before launch"
    );
    assert!(
        !stub
            .state
            .target_responses
            .lock()
            .unwrap()
            .iter()
            .any(|value| value["request_id"] == json!("req_queued")),
        "cancelled request must not emit a response"
    );

    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(5)).await;
    for pid_file in slow_pids.iter().skip(1) {
        let pid: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        wait_until(
            &stub,
            Duration::from_secs(5),
            || !process_alive(pid),
            "slow probe child stopped on daemon exit",
        )
        .await;
    }
    let fast_pid_value: i32 = std::fs::read_to_string(&fast_pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_alive(fast_pid_value),
        "fast probe child stopped on daemon exit",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_wss_probe_queue_overflow_and_reconnect_reset_without_orphan_processes() {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("overflow-state");
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let fake = support::start_fake().await;

    let mut slow_markers = Vec::new();
    let mut slow_pid_files = Vec::new();
    let mut instances = Vec::new();
    for index in 0..5 {
        let pid_file = dir.path().join(format!("overflow-slow-{index}.pid"));
        let marker = dir.path().join(format!("overflow-slow-{index}-started"));
        let script = dir.path().join(format!("overflow-slow-{index}.sh"));
        unix_script(
            &script,
            &format!(
                "#!/bin/sh\necho $$ > '{}'\necho started > '{}'\nexec sleep 30\n",
                pid_file.display(),
                marker.display()
            ),
        );
        slow_markers.push(marker);
        slow_pid_files.push(pid_file);
        instances.push(json!({
            "id": format!("slow{index}"),
            "tool": "opencode",
            "binary": script,
            "root": dir.path().join(format!("root-overflow-{index}")),
            "allowed_directories": [work],
            "system_account": account.clone(),
        }));
    }
    let fast_pid = dir.path().join("overflow-fast.pid");
    let fast_script = dir.path().join("overflow-fast.sh");
    unix_script(
        &fast_script,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            fast_pid.display(),
            fake.base_url()
        ),
    );
    instances.push(json!({
        "id": "fast",
        "tool": "opencode",
        "binary": fast_script,
        "root": dir.path().join("root-overflow-fast"),
        "allowed_directories": [work],
        "system_account": account.clone(),
    }));
    let config = dir.path().join("instances.json");
    std::fs::write(&config, json!({"instances": instances}).to_string()).unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    let daemon_pid = child.id() as i32;
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "first websocket subscription",
    )
    .await;
    let directory = work.display().to_string();

    // 4 instances * 4 admitted requests each = 16 check_admit slots (one running
    // launch per instance, three queued per instance).
    for index in 0..4 {
        for slot in 0..4 {
            stub.send_control(WsControl::Text(
                json!({
                    "type": "target_request",
                    "request_id": format!("req_admit_{index}_{slot}"),
                    "environment_id": "env-randomized",
                    "action": "check_directory",
                    "instance_id": format!("slow{index}"),
                    "directory": directory,
                    "expected_system_account": account.clone(),
                })
                .to_string(),
            ));
        }
    }
    for marker in slow_markers.iter().take(4) {
        wait_until(
            &stub,
            Duration::from_secs(5),
            || marker.exists(),
            "running slow probe launch started",
        )
        .await;
    }
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "req_overflow",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "slow4",
            "directory": directory,
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let overflow = wait_target_response(&stub, "req_overflow", Duration::from_secs(5)).await;
    assert_eq!(overflow["ok"], json!(false), "{overflow}");
    assert_eq!(
        overflow["error"],
        json!("concurrency_limit_exceeded"),
        "{overflow}"
    );
    assert!(
        !slow_markers[4].exists(),
        "overflow request must not launch a tool"
    );
    let old_pids: Vec<i32> = slow_pid_files[..4]
        .iter()
        .map(|pid_file| {
            std::fs::read_to_string(pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        })
        .collect();
    for pid in &old_pids {
        assert!(
            process_alive(*pid),
            "slow probe child {pid} must be running"
        );
    }

    stub.send_control(WsControl::Drop);
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 2,
        "reconnect after drop",
    )
    .await;
    for (index, pid) in old_pids.iter().enumerate() {
        wait_until(
            &stub,
            Duration::from_secs(5),
            || !process_alive(*pid),
            "old probe child must be reaped after disconnect",
        )
        .await;
        let _ = index;
    }

    // Reconnected connection starts with full quota and can list/check again.
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "req_after_list",
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let listed = wait_target_response(&stub, "req_after_list", Duration::from_secs(5)).await;
    assert_eq!(listed["ok"], json!(true), "{listed}");
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "req_after_fast",
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "fast",
            "directory": directory,
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let after_fast = wait_target_response(&stub, "req_after_fast", Duration::from_secs(10)).await;
    assert_eq!(after_fast["ok"], json!(true), "{after_fast}");
    let fresh_fast_pid: i32 = std::fs::read_to_string(&fast_pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(process_alive(fresh_fast_pid));

    unsafe {
        libc::kill(daemon_pid, libc::SIGTERM);
    }
    let output = wait_child(child, Duration::from_secs(5)).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "daemon exit code must be 0: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_alive(fresh_fast_pid),
        "fresh fast probe child stopped on daemon exit",
    )
    .await;
    let _ = fake;
}

async fn run_blocking_hermes_initialize_case(scenario: &str, probe_timeout: Option<&str>) {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("hermes-blocked-state");
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(&work).unwrap();
    let config_source_dir = dir.path().join("config-source");
    std::fs::create_dir_all(&config_source_dir).unwrap();
    let config_source = config_source_dir.join("config.yaml");
    std::fs::write(
        &config_source,
        "model:\n  provider: custom\n  base_url: http://127.0.0.1:9\n  api_key: test-placeholder\n  default: fake-model\n",
    )
    .unwrap();
    let config_source = std::fs::canonicalize(&config_source).unwrap();
    let installs_source_dir = dir.path().join("installs-source");
    let installs_source = installs_source_dir.join("installs");
    std::fs::create_dir_all(&installs_source).unwrap();
    let installs_source = std::fs::canonicalize(&installs_source).unwrap();
    let root = dir.path().join("instance-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();

    let pids_file = dir.path().join("hermes-blocked-children.json");
    let agent_pid_file = dir.path().join("hermes-blocked-agent.pid");
    let handler_script = dir.path().join("fake-hermes-blocking.py");
    let body = r#"#!/usr/bin/python3
import json, os, subprocess, sys, time

PIDS_PATH = sys.argv[1]
AGENT_PID_PATH = sys.argv[2]
with open(AGENT_PID_PATH, "w", encoding="utf-8") as handle:
    handle.write(str(os.getpid()))

def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

def spawn_children():
    children = []
    ordinary = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(120)"],
        env=os.environ.copy(),
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    children.append(ordinary.pid)
    stubborn = subprocess.Popen(
        [sys.executable, "-c", "import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(120)"],
        env=os.environ.copy(),
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    children.append(stubborn.pid)
    tmp = PIDS_PATH + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(json.dumps(children))
    os.replace(tmp, PIDS_PATH)

for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    if message.get("method") == "initialize":
        spawn_children()
        # Block the initialize handshake indefinitely without replying.
        time.sleep(120)
"#;
    std::fs::write(&handler_script, body).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&handler_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = dir.path().join("instances.json");
    std::fs::write(
        &config,
        json!({"instances": [{
            "id": "hermes-work",
            "tool": "hermes",
            "binary": handler_script,
            "args": [pids_file.display().to_string(), agent_pid_file.display().to_string()],
            "config_sources": [
                {"kind": "hermes_config_read_only", "path": config_source},
                {"kind": "hermes_installs_read_only_link", "path": installs_source},
                {"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:9"}
            ],
            "root": root,
            "allowed_directories": [work],
            "system_account": account.clone(),
        }]})
        .to_string(),
    )
    .unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let envs: Vec<(&str, &str)> = probe_timeout
        .map(|value| vec![("CLOWDER_DAEMON_PROBE_TIMEOUT_SECS", value)])
        .unwrap_or_default();
    let (child, _stdin) = spawn_daemon(&args, &envs);
    let kill_guard = ProcessKillGuard::new();
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "hermes blocked websocket subscription",
    )
    .await;
    let request_id = format!("hermes_blocked_{scenario}");
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": request_id,
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "hermes-work",
            "directory": work.display().to_string(),
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    wait_until(
        &stub,
        Duration::from_secs(10),
        || {
            agent_pid_file.exists()
                && pids_file.exists()
                && std::fs::read_to_string(&pids_file)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Vec<i32>>(&text).ok())
                    .is_some_and(|pids| pids.len() == 2)
        },
        "blocking initialize children spawned",
    )
    .await;
    let agent_pid: i32 = std::fs::read_to_string(&agent_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let child_pids: Vec<i32> =
        serde_json::from_str(&std::fs::read_to_string(&pids_file).unwrap()).unwrap();
    let mut all_pids = vec![agent_pid];
    all_pids.extend(child_pids.iter().copied());
    kill_guard.set(all_pids.clone());
    for pid in &all_pids {
        assert!(
            process_running(*pid),
            "{scenario}: pid {pid} should be running"
        );
    }
    let sessions = root.join(clowder_daemon::acp::HERMES_SESSIONS_DIR);
    let entries: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "{scenario}: expected one isolated hermes session"
    );
    let hermes_home = entries[0].path().join("home").join(".hermes");

    match scenario {
        "cancel" => {
            stub.send_control(WsControl::Text(
                json!({
                    "type": "target_cancel",
                    "request_id": request_id,
                    "environment_id": "env-randomized",
                })
                .to_string(),
            ));
            wait_until(
                &stub,
                Duration::from_secs(8),
                || all_pids.iter().all(|pid| !process_running(*pid)),
                "target_cancel cleans blocked Hermes gateway children and agent",
            )
            .await;
            assert!(
                stub.state
                    .target_responses
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|value| value["request_id"] != json!(request_id)),
                "cancelled blocked initialize must not emit a response"
            );
        }
        "disconnect" => {
            stub.send_control(WsControl::Drop);
            wait_until(
                &stub,
                Duration::from_secs(10),
                || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 2,
                "reconnect after disconnect during blocked Hermes initialize",
            )
            .await;
            wait_until(
                &stub,
                Duration::from_secs(8),
                || all_pids.iter().all(|pid| !process_running(*pid)),
                "disconnect cleans blocked Hermes gateway children and agent",
            )
            .await;
            assert!(
                stub.state
                    .target_responses
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|value| value["request_id"] != json!(request_id)),
                "disconnected blocked initialize must not emit a response"
            );
        }
        "timeout" => {
            let response = wait_target_response(&stub, &request_id, Duration::from_secs(8)).await;
            assert_eq!(response["ok"], json!(false), "{response}");
            assert_eq!(response["error"], json!("query_failed"), "{response}");
            wait_until(
                &stub,
                Duration::from_secs(8),
                || all_pids.iter().all(|pid| !process_running(*pid)),
                "timeout cleans blocked Hermes gateway children and agent",
            )
            .await;
        }
        other => panic!("unknown scenario {other}"),
    }
    assert!(
        clowder_daemon::acp::find_hermes_home_processes(&hermes_home).is_empty(),
        "{scenario}: no isolated HERMES_HOME process may remain"
    );
    // Daemon remains healthy and capacity is restored after the cancelled or
    // timed-out launch: a fresh list request succeeds.
    let list_id = format!("hermes_blocked_list_{scenario}");
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": list_id,
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let listed = wait_target_response(&stub, &list_id, Duration::from_secs(5)).await;
    assert_eq!(listed["ok"], json!(true), "{listed}");
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(8)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_blocked_initialize_cancel_reaps_gateway_processes() {
    run_blocking_hermes_initialize_case("cancel", None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_blocked_initialize_disconnect_reaps_gateway_processes() {
    run_blocking_hermes_initialize_case("disconnect", None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_blocked_initialize_timeout_reaps_gateway_processes() {
    run_blocking_hermes_initialize_case("timeout", Some("1")).await;
}

async fn run_post_init_hermes_shutdown_case(scenario: &str) {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("hermes-post-init-state");
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(&work).unwrap();
    let config_source_dir = dir.path().join("post-init-config");
    std::fs::create_dir_all(&config_source_dir).unwrap();
    let config_source = config_source_dir.join("config.yaml");
    std::fs::write(
        &config_source,
        "model:\n  provider: custom\n  base_url: http://127.0.0.1:9\n  api_key: test-placeholder\n  default: fake-model\n",
    )
    .unwrap();
    let config_source = std::fs::canonicalize(&config_source).unwrap();
    let installs_source_dir = dir.path().join("post-init-installs");
    let installs_source = installs_source_dir.join("installs");
    std::fs::create_dir_all(&installs_source).unwrap();
    let installs_source = std::fs::canonicalize(&installs_source).unwrap();
    let root = dir.path().join("post-init-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();

    let pids_file = dir.path().join("post-init-pids.json");
    let agent_pid_file = dir.path().join("post-init-agent.pid");
    let session_new_marker = dir.path().join("post-init-session-new");
    let eof_marker = dir.path().join("post-init-eof");
    let mode = match scenario {
        "timeout_disconnect" => "block",
        _ => "error",
    };
    let handler_script = dir.path().join("fake-hermes-post-init.py");
    std::fs::write(
        &handler_script,
        r#"#!/usr/bin/python3
import json, os, signal, subprocess, sys, time

PIDS_PATH = sys.argv[1]
AGENT_PID_PATH = sys.argv[2]
SESSION_NEW_PATH = sys.argv[3]
EOF_PATH = sys.argv[4]
MODE = sys.argv[5]
signal.signal(signal.SIGTERM, signal.SIG_IGN)
with open(AGENT_PID_PATH, "w", encoding="utf-8") as handle:
    handle.write(str(os.getpid()))

def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

def spawn_children():
    children = []
    ordinary = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(120)"],
        env=os.environ.copy(),
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    children.append(ordinary.pid)
    stubborn = subprocess.Popen(
        [sys.executable, "-c", "import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(120)"],
        env=os.environ.copy(),
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    children.append(stubborn.pid)
    tmp = PIDS_PATH + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(json.dumps(children))
    os.replace(tmp, PIDS_PATH)

for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        spawn_children()
        send({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "fake-hermes", "version": "1.0.0"},
                "agentCapabilities": {"loadSession": True},
                "authMethods": [],
            },
        })
    elif method == "initialized":
        continue
    elif method == "session/new":
        with open(SESSION_NEW_PATH, "w", encoding="utf-8") as handle:
            handle.write("seen")
        if MODE == "error":
            send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32601, "message": "blocked"}})
    elif method == "session/cancel":
        continue
    elif request_id is not None:
        send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32601, "message": "unknown"}})
with open(EOF_PATH, "w", encoding="utf-8") as handle:
    handle.write("eof")
time.sleep(10)
"#,
    )
    .unwrap();
    std::fs::set_permissions(&handler_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = dir.path().join("instances.json");
    std::fs::write(
        &config,
        json!({"instances": [{
            "id": "hermes-work",
            "tool": "hermes",
            "binary": handler_script,
            "args": [
                pids_file.display().to_string(),
                agent_pid_file.display().to_string(),
                session_new_marker.display().to_string(),
                eof_marker.display().to_string(),
                mode,
            ],
            "config_sources": [
                {"kind": "hermes_config_read_only", "path": config_source},
                {"kind": "hermes_installs_read_only_link", "path": installs_source},
                {"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:9"}
            ],
            "root": root,
            "allowed_directories": [work],
            "system_account": account.clone(),
        }]})
        .to_string(),
    )
    .unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let envs: Vec<(&str, &str)> = if scenario == "timeout_disconnect" {
        vec![("CLOWDER_DAEMON_PROBE_TIMEOUT_SECS", "1")]
    } else {
        Vec::new()
    };
    let (mut child, _stdin) = spawn_daemon(&args, &envs);
    let kill_guard = ProcessKillGuard::new();
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "post-init hermes websocket subscription",
    )
    .await;
    let request_id = format!("hermes_post_init_{scenario}");
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": request_id,
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "hermes-work",
            "directory": work.display().to_string(),
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    wait_until(
        &stub,
        Duration::from_secs(10),
        || {
            agent_pid_file.exists()
                && pids_file.exists()
                && session_new_marker.exists()
                && std::fs::read_to_string(&pids_file)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Vec<i32>>(&text).ok())
                    .is_some_and(|pids| pids.len() == 2)
        },
        "initialized Hermes reached blocked session/new",
    )
    .await;
    let agent_pid: i32 = std::fs::read_to_string(&agent_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let child_pids: Vec<i32> =
        serde_json::from_str(&std::fs::read_to_string(&pids_file).unwrap()).unwrap();
    let mut all_pids = vec![agent_pid];
    all_pids.extend(child_pids.iter().copied());
    kill_guard.set(all_pids.clone());
    for pid in &all_pids {
        assert!(
            process_running(*pid),
            "{scenario}: pid {pid} should be running after successful initialize"
        );
    }
    let sessions = root.join(clowder_daemon::acp::HERMES_SESSIONS_DIR);
    let entries: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "{scenario}: expected one isolated hermes session"
    );
    let hermes_home = entries[0].path().join("home").join(".hermes");

    // `client.shutdown()` closes stdin before its term grace; the EOF marker
    // proves the coordinator is inside the asynchronous adapter shutdown.
    wait_until(
        &stub,
        Duration::from_secs(8),
        || eof_marker.exists(),
        "Hermes teardown started and closed stdin",
    )
    .await;
    let mut terminal_exit = false;
    match scenario {
        "error_cancel" => {
            stub.send_control(WsControl::Text(
                json!({
                    "type": "target_cancel",
                    "request_id": request_id,
                    "environment_id": "env-randomized",
                })
                .to_string(),
            ));
            // A new probe queued behind the cancelled request must not run or
            // answer while the old process is still being torn down.
            let second_id = format!("hermes_post_init_reuse_{scenario}");
            stub.send_control(WsControl::Text(
                json!({
                    "type": "target_request",
                    "request_id": second_id,
                    "environment_id": "env-randomized",
                    "action": "check_directory",
                    "instance_id": "hermes-work",
                    "directory": work.display().to_string(),
                    "expected_system_account": account.clone(),
                })
                .to_string(),
            ));
            let deadline = Instant::now() + Duration::from_secs(25);
            loop {
                let old_alive = all_pids.iter().any(|pid| process_running(*pid));
                let responded = stub
                    .state
                    .target_responses
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|value| value["request_id"] == json!(second_id));
                if responded {
                    assert!(
                        !old_alive,
                        "next probe completed before old process was reaped"
                    );
                    break;
                }
                if old_alive {
                    assert!(
                        Instant::now() < deadline,
                        "old process did not converge after cancel"
                    );
                } else {
                    assert!(
                        Instant::now() < deadline,
                        "queued next probe never answered after old process reaped"
                    );
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let second = stub
                .state
                .target_responses
                .lock()
                .unwrap()
                .iter()
                .find(|value| value["request_id"] == json!(second_id))
                .cloned()
                .expect("second probe response");
            assert_eq!(second["ok"], json!(false), "{second}");
            assert_eq!(second["error"], json!("query_failed"), "{second}");
            let mut refreshed = all_pids.clone();
            if let Ok(agent_text) = std::fs::read_to_string(&agent_pid_file)
                && let Ok(pid) = agent_text.trim().parse::<i32>()
            {
                refreshed.push(pid);
            }
            if let Ok(pids_text) = std::fs::read_to_string(&pids_file)
                && let Ok(pids) = serde_json::from_str::<Vec<i32>>(&pids_text)
            {
                refreshed.extend(pids);
            }
            kill_guard.set(refreshed.clone());
            wait_until(
                &stub,
                Duration::from_secs(8),
                || refreshed.iter().all(|pid| !process_running(*pid)),
                "post-init Hermes shutdown converges after cancel",
            )
            .await;
        }
        "timeout_disconnect" => {
            stub.send_control(WsControl::Drop);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(
                stub.state.ws_subscribed.load(Ordering::SeqCst),
                1,
                "reconnect completed while old Hermes teardown process was alive"
            );
            assert!(
                all_pids.iter().any(|pid| process_running(*pid)),
                "teardown should still be inside its grace window before reconnect"
            );
            wait_until(
                &stub,
                Duration::from_secs(15),
                || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 2,
                "reconnect after disconnect during post-init Hermes shutdown",
            )
            .await;
            assert!(
                all_pids.iter().all(|pid| !process_running(*pid)),
                "reconnect completed before old Hermes process was reaped"
            );
        }
        "error_4403" | "error_4409" => {
            let code = if scenario == "error_4403" { 4403 } else { 4409 };
            let reason = if scenario == "error_4403" {
                "environment_revoked"
            } else {
                "replaced"
            };
            stub.send_control(WsControl::Close(code, reason));
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                child.try_wait().unwrap().is_none(),
                "{scenario}: daemon exited before old process was reaped"
            );
            assert!(
                all_pids.iter().any(|pid| process_running(*pid)),
                "{scenario}: teardown grace window not exercised"
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(
                        all_pids.iter().all(|pid| !process_running(*pid)),
                        "{scenario}: daemon exited with live Hermes process"
                    );
                    assert_ne!(
                        status.code(),
                        Some(0),
                        "{scenario}: revoked/replaced daemon should exit nonzero"
                    );
                    let _ = child.wait().unwrap();
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{scenario}: daemon did not exit after close"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            terminal_exit = true;
        }
        "error_sigterm" => {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                child.try_wait().unwrap().is_none(),
                "SIGTERM exited daemon before old Hermes process was reaped"
            );
            assert!(
                all_pids.iter().any(|pid| process_running(*pid)),
                "SIGTERM teardown grace window not exercised"
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(
                        all_pids.iter().all(|pid| !process_running(*pid)),
                        "SIGTERM daemon exited with live Hermes process"
                    );
                    assert_eq!(status.code(), Some(0), "SIGTERM exit status");
                    let _ = child.wait().unwrap();
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "daemon did not exit after SIGTERM"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            terminal_exit = true;
        }
        other => panic!("unknown scenario {other}"),
    }
    if !terminal_exit {
        wait_until(
            &stub,
            Duration::from_secs(15),
            || all_pids.iter().all(|pid| !process_running(*pid)),
            "post-init Hermes shutdown converges after abort/disconnect",
        )
        .await;
    }
    assert!(
        clowder_daemon::acp::find_hermes_home_processes(&hermes_home).is_empty(),
        "{scenario}: no isolated HERMES_HOME process may remain"
    );
    assert!(
        stub.state
            .target_responses
            .lock()
            .unwrap()
            .iter()
            .all(|value| value["request_id"] != json!(request_id)),
        "{scenario}: aborted/timed-out shutdown must not emit a stale response"
    );
    if terminal_exit {
        return;
    }
    let list_id = format!("hermes_post_init_list_{scenario}");
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": list_id,
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let listed = wait_target_response(&stub, &list_id, Duration::from_secs(5)).await;
    assert_eq!(listed["ok"], json!(true), "{listed}");
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(8)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_initialized_session_new_error_cancel_drains_teardown_and_gateway() {
    run_post_init_hermes_shutdown_case("error_cancel").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_initialized_session_new_timeout_disconnect_drains_teardown_and_gateway() {
    run_post_init_hermes_shutdown_case("timeout_disconnect").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_initialized_session_new_error_4403_waits_teardown_and_leaves_no_residual() {
    run_post_init_hermes_shutdown_case("error_4403").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_initialized_session_new_error_4409_waits_teardown_and_leaves_no_residual() {
    run_post_init_hermes_shutdown_case("error_4409").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_initialized_session_new_error_sigterm_waits_teardown_and_leaves_no_residual() {
    run_post_init_hermes_shutdown_case("error_sigterm").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hermes_concurrent_cancel_cleanup_keeps_list_and_cross_instance_responsive_and_reports_residuals()
 {
    let dir = tempfile::tempdir().unwrap();
    let invite = random_token("inv-");
    let stub = StubServer::start(dir.path(), &invite).await;
    let state_dir = dir.path().join("hermes-concurrent-cancel-state");
    let account = clowder_daemon::targets::current_system_account().expect("effective account");
    write_identity_with_account(&state_dir, &stub.url(), &stub.state.credential, &account);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(&work).unwrap();
    let fake = support::start_fake().await;
    let fast_pid_file = dir.path().join("hermes-fast.pid");
    let fast_script = dir.path().join("hermes-fast.sh");
    unix_script(
        &fast_script,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            fast_pid_file.display(),
            fake.base_url()
        ),
    );

    let config_source_dir = dir.path().join("concurrent-config");
    std::fs::create_dir_all(&config_source_dir).unwrap();
    let config_source = config_source_dir.join("config.yaml");
    std::fs::write(
        &config_source,
        "model:\n  provider: custom\n  base_url: http://127.0.0.1:9\n  api_key: test-placeholder\n  default: fake-model\n",
    )
    .unwrap();
    let config_source = std::fs::canonicalize(&config_source).unwrap();
    let installs_source_dir = dir.path().join("concurrent-installs");
    let installs_source = installs_source_dir.join("installs");
    std::fs::create_dir_all(&installs_source).unwrap();
    let installs_source = std::fs::canonicalize(&installs_source).unwrap();

    let mut instances = Vec::new();
    let mut hermes_pids_files = Vec::new();
    let mut sigterm_markers = Vec::new();
    let mut roots = Vec::new();
    for index in 0..2 {
        let root = dir.path().join(format!("concurrent-hermes-root-{index}"));
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let pids_file = dir.path().join(format!("concurrent-pids-{index}.json"));
        let agent_pid_file = dir.path().join(format!("concurrent-agent-{index}.pid"));
        let sigterm_marker = dir
            .path()
            .join(format!("concurrent-sigterm-{index}.marker"));
        let script = dir
            .path()
            .join(format!("fake-hermes-concurrent-{index}.py"));
        std::fs::write(
            &script,
            r#"#!/usr/bin/python3
import json, os, signal, subprocess, sys, time
PIDS_PATH = sys.argv[1]
AGENT_PID_PATH = sys.argv[2]
SIGTERM_MARKER = sys.argv[3]
signal.signal(signal.SIGTERM, signal.SIG_IGN)
with open(AGENT_PID_PATH, "w", encoding="utf-8") as handle:
    handle.write(str(os.getpid()))
def spawn_children():
    ordinary = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(120)"],
        env=os.environ.copy(), start_new_session=True,
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    stubborn = subprocess.Popen(
        [sys.executable, "-c",
         "import signal,sys,time\n"
         "marker=sys.argv[1]\n"
         "def handler(*args):\n"
         "    open(marker,'w').write('sigterm')\n"
         "    time.sleep(120)\n"
         "signal.signal(signal.SIGTERM, handler)\n"
         "open(marker + '.ready', 'x').close()\n"
         "while True: time.sleep(1)\n",
         SIGTERM_MARKER],
        env=os.environ.copy(), start_new_session=True,
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    children = [ordinary.pid, stubborn.pid]
    tmp = PIDS_PATH + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(json.dumps(children))
    os.replace(tmp, PIDS_PATH)
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    if message.get("method") == "initialize":
        spawn_children()
        time.sleep(120)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        instances.push(json!({
            "id": format!("hermes-{index}"),
            "tool": "hermes",
            "binary": script,
            "args": [
                pids_file.display().to_string(),
                agent_pid_file.display().to_string(),
                sigterm_marker.display().to_string(),
            ],
            "config_sources": [
                {"kind": "hermes_config_read_only", "path": config_source},
                {"kind": "hermes_installs_read_only_link", "path": installs_source},
                {"kind": "credential_broker_loopback", "endpoint": "http://127.0.0.1:9"}
            ],
            "root": root,
            "allowed_directories": [work],
            "system_account": account.clone(),
        }));
        hermes_pids_files.push(pids_file);
        sigterm_markers.push(sigterm_marker);
        roots.push(root);
    }
    instances.push(json!({
        "id": "fast",
        "tool": "opencode",
        "binary": fast_script,
        "root": dir.path().join("concurrent-fast-root"),
        "allowed_directories": [work],
        "system_account": account.clone(),
    }));
    let config = dir.path().join("instances.json");
    std::fs::write(&config, json!({"instances": instances}).to_string()).unwrap();
    let mut args = connect_args(&stub.url(), &stub.ca_path, &state_dir);
    args.push("--instances".into());
    args.push(config.display().to_string());
    let (child, _stdin) = spawn_daemon(&args, &[]);
    let kill_guard = ProcessKillGuard::new();
    wait_until(
        &stub,
        Duration::from_secs(10),
        || stub.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
        "concurrent hermes websocket subscription",
    )
    .await;
    for index in 0..2 {
        stub.send_control(WsControl::Text(
            json!({
                "type": "target_request",
                "request_id": format!("concurrent_hermes_{index}"),
                "environment_id": "env-randomized",
                "action": "check_directory",
                "instance_id": format!("hermes-{index}"),
                "directory": work.display().to_string(),
                "expected_system_account": account.clone(),
            })
            .to_string(),
        ));
    }
    let startup_deadline = Instant::now() + Duration::from_secs(10);
    wait_until(
        &stub,
        startup_deadline.saturating_duration_since(Instant::now()),
        || {
            hermes_pids_files.iter().all(|path| {
                std::fs::read_to_string(path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Vec<i32>>(&text).ok())
                    .is_some_and(|pids| pids.len() == 2)
            })
        },
        "both concurrent Hermes fixtures spawned gateway children",
    )
    .await;
    let mut all_pids = Vec::new();
    for path in &hermes_pids_files {
        let pids: Vec<i32> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        all_pids.extend(pids);
    }
    let agent_pid_paths: Vec<_> = (0..2)
        .map(|index| dir.path().join(format!("concurrent-agent-{index}.pid")))
        .collect();
    for path in &agent_pid_paths {
        let pid: i32 = std::fs::read_to_string(path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        all_pids.push(pid);
    }
    kill_guard.set(all_pids.clone());
    // Popen can publish a PID while the gateway still inherits SIG_IGN.
    // Keep the PID guard armed if handler setup times out.
    wait_until(
        &stub,
        startup_deadline.saturating_duration_since(Instant::now()),
        || {
            sigterm_markers
                .iter()
                .all(|path| path.with_added_extension("ready").exists())
        },
        "both concurrent Hermes gateways installed SIGTERM handlers",
    )
    .await;
    for marker in &sigterm_markers {
        assert!(!marker.exists(), "unexpected SIGTERM before cancellation");
    }
    for pid in &all_pids {
        assert!(process_running(*pid), "fixture pid {pid} should be running");
    }
    // Cancel both blocked launches concurrently.
    for index in 0..2 {
        stub.send_control(WsControl::Text(
            json!({
                "type": "target_cancel",
                "request_id": format!("concurrent_hermes_{index}"),
                "environment_id": "env-randomized",
            })
            .to_string(),
        ));
    }
    wait_until(
        &stub,
        Duration::from_secs(8),
        || sigterm_markers.iter().all(|path| path.exists()),
        "background Hermes cleanup sent SIGTERM to both stubborn gateways",
    )
    .await;
    // Both background cleanups are now inside their bounded grace window
    // (stubborn gateways ignore SIGTERM and stay alive). The single-threaded
    // daemon runtime must still answer list_instances and another instance.
    let stubborn_pids: Vec<i32> = hermes_pids_files
        .iter()
        .map(|path| {
            let pids: Vec<i32> =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            pids[1]
        })
        .collect();
    for pid in &stubborn_pids {
        assert!(
            process_running(*pid),
            "stubborn gateway {pid} should still be in cleanup grace"
        );
    }
    let list_id = "concurrent_cleanup_list";
    let list_started = Instant::now();
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": list_id,
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let listed = wait_target_response(&stub, list_id, Duration::from_secs(2)).await;
    assert_eq!(listed["ok"], json!(true), "{listed}");
    let list_elapsed = list_started.elapsed();
    let check_id = "concurrent_cleanup_fast";
    let check_started = Instant::now();
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": check_id,
            "environment_id": "env-randomized",
            "action": "check_directory",
            "instance_id": "fast",
            "directory": work.display().to_string(),
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let checked = wait_target_response(&stub, check_id, Duration::from_secs(5)).await;
    assert_eq!(checked["ok"], json!(true), "{checked}");
    let check_elapsed = check_started.elapsed();
    assert!(
        list_elapsed < Duration::from_millis(450),
        "list response waited for blocking cleanup: {list_elapsed:?}"
    );
    assert!(
        check_elapsed < Duration::from_millis(1500),
        "cross-instance check waited for blocking cleanup: {check_elapsed:?}"
    );
    for pid in &stubborn_pids {
        assert!(
            process_running(*pid),
            "runtime responses must arrive while cleanup is still converging (pid {pid})"
        );
    }
    wait_until(
        &stub,
        Duration::from_secs(8),
        || all_pids.iter().all(|pid| !process_running(*pid)),
        "concurrent Hermes launch cleanup converged with no residual processes",
    )
    .await;
    for root in &roots {
        let sessions = root.join(clowder_daemon::acp::HERMES_SESSIONS_DIR);
        let entries: Vec<_> = std::fs::read_dir(&sessions)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(entries.len(), 1);
        let home = entries[0].path().join("home").join(".hermes");
        assert!(
            clowder_daemon::acp::find_hermes_home_processes(&home).is_empty(),
            "no residual process may remain for {home:?}"
        );
    }
    // Daemon stays healthy and its capacity is restored after both cancels.
    stub.send_control(WsControl::Text(
        json!({
            "type": "target_request",
            "request_id": "concurrent_cleanup_list_after",
            "environment_id": "env-randomized",
            "action": "list_instances",
            "expected_system_account": account.clone(),
        })
        .to_string(),
    ));
    let listed_after = wait_target_response(
        &stub,
        "concurrent_cleanup_list_after",
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(listed_after["ok"], json!(true), "{listed_after}");
    stub.send_control(WsControl::Close(4403, "environment_revoked"));
    let _output = wait_child(child, Duration::from_secs(8)).await;
    let fast_pid: i32 = std::fs::read_to_string(&fast_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_until(
        &stub,
        Duration::from_secs(5),
        || !process_running(fast_pid),
        "fast instance stops on daemon exit",
    )
    .await;
    let _ = fake;
}
