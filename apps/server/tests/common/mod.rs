// Shared helpers: each integration-test binary compiles this module separately and uses only a subset.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::CertificateDer;

pub const BIN: &str = env!("CARGO_BIN_EXE_clowder-server");

pub fn clean_env(cmd: &mut Command) {
    for key in [
        "CLOWDER_DATABASE",
        "CLOWDER_BIND",
        "CLOWDER_PORT",
        "CLOWDER_TLS_CERT",
        "CLOWDER_TLS_KEY",
        "CLOWDER_WEB_DIR",
        "CLOWDER_SESSION_TTL_SECS",
        "CLOWDER_PAIRING_TTL_SECS",
    ] {
        cmd.env_remove(key);
    }
}

pub fn local_non_loopback_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // TEST-NET-1 address; UDP connect only selects the outbound interface.
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 80)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

pub struct CertAuthority {
    pub ca_pem: String,
    pub ca_der: CertificateDer<'static>,
}

pub struct ServerCert {
    pub cert_pem: String,
    pub key_pem: String,
}

/// Generate a CA plus a server certificate signed by that CA.
pub fn generate_ca_and_server() -> (CertAuthority, ServerCert) {
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate().unwrap();
    let issuer = CertifiedIssuer::self_signed(ca_params, ca_key).unwrap();
    let ca_pem = issuer.pem();
    let ca_der = issuer.der().clone();

    let mut names = vec!["localhost".to_owned(), "127.0.0.1".to_owned()];
    if let Some(ip) = local_non_loopback_ip() {
        names.push(ip.to_string());
    }
    let mut params = CertificateParams::new(names).unwrap();
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &issuer).unwrap();
    (
        CertAuthority { ca_pem, ca_der },
        ServerCert {
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        },
    )
}

pub fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

pub fn init_account(db: &Path, username: &str, password: &str) {
    let mut cmd = Command::new(BIN);
    clean_env(&mut cmd);
    let mut child = cmd
        .arg("init")
        .arg("--database")
        .arg(db)
        .arg("--username")
        .arg(username)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(password.as_bytes());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "init failed: {} {} stderr={}",
        init_directory_status(db),
        output.status,
        String::from_utf8_lossy(&output.stderr)
            .replace(db.to_string_lossy().as_ref(), "[database]")
    );
}

fn init_directory_status(db: &Path) -> String {
    let dir = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match std::fs::metadata(dir) {
        Err(err) => return format!("directory_error={:?}", err.kind()),
        Ok(meta) if !meta.is_dir() => return "directory=not_directory".to_owned(),
        Ok(_) => {}
    }
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Resource, getrlimit};
        let capacity = match rustix::fs::statvfs(dir) {
            Ok(stats) => format!(
                "available_bytes={} available_inodes={}",
                stats.f_bavail.saturating_mul(stats.f_frsize),
                stats.f_favail
            ),
            Err(err) => format!("statvfs_errno={}", err.raw_os_error()),
        };
        let limit = getrlimit(Resource::Fsize)
            .current
            .map_or_else(|| "unlimited".to_owned(), |n| n.to_string());
        format!("directory=present {capacity} file_limit_bytes={limit}")
    }
    #[cfg(not(target_os = "linux"))]
    "directory=present".to_owned()
}

pub fn write_web_fixture(dir: &Path) {
    write_file(
        &dir.join("index.html"),
        "<!doctype html><html lang=\"zh-CN\"><head><title>Clowder Test</title></head><body><div id=\"root\">Clowder fixture</div><script type=\"module\" src=\"/assets/app.js\"></script></body></html>",
    );
    write_file(
        &dir.join("assets/app.js"),
        "export const fixture = 'clowder-asset';\n",
    );
}

pub struct StartOptions {
    pub database: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub web_dir: PathBuf,
    pub bind: Option<String>,
    pub port: Option<String>,
    pub extra_args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub ca_pem: String,
}

impl StartOptions {
    pub fn new(
        database: PathBuf,
        cert: PathBuf,
        key: PathBuf,
        web_dir: PathBuf,
        ca_pem: String,
    ) -> Self {
        Self {
            database,
            cert,
            key,
            web_dir,
            bind: None,
            port: Some("0".to_owned()),
            extra_args: Vec::new(),
            env: Vec::new(),
            ca_pem,
        }
    }
}

pub struct TestServer {
    child: Option<Child>,
    pub addr: SocketAddr,
    pub logs: Arc<Mutex<String>>,
    pub ca_pem: String,
    pub stdout: Arc<Mutex<String>>,
}

impl TestServer {
    pub fn start(options: StartOptions) -> Self {
        let mut cmd = Command::new(BIN);
        clean_env(&mut cmd);
        cmd.arg("serve")
            .arg("--database")
            .arg(&options.database)
            .arg("--web-dir")
            .arg(&options.web_dir);
        let use_env_tls = options.extra_args.iter().any(|arg| arg == "--use-env-tls");
        if !use_env_tls {
            cmd.arg("--cert")
                .arg(&options.cert)
                .arg("--key")
                .arg(&options.key);
        }
        if let Some(bind) = &options.bind {
            cmd.arg("--bind").arg(bind);
        }
        if let Some(port) = &options.port {
            cmd.arg("--port").arg(port);
        }
        for arg in &options.extra_args {
            if arg != "--use-env-tls" {
                cmd.arg(arg);
            }
        }
        for (key, value) in &options.env {
            cmd.env(key, value);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let logs = Arc::new(Mutex::new(String::new()));
        let stdout_buf = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = mpsc::channel::<String>();

        let log_clone = logs.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Ok(mut guard) = log_clone.lock() {
                    guard.push_str(&line);
                    guard.push('\n');
                }
                let _ = tx.send(line);
            }
        });
        let out_clone = stdout_buf.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(mut guard) = out_clone.lock() {
                    guard.push_str(&line);
                    guard.push('\n');
                }
            }
        });

        let marker = if options.extra_args.iter().any(|arg| arg == "--http") {
            "listening on http://"
        } else {
            "listening on https://"
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut addr = None;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(500))) {
                Ok(line) => {
                    if let Some(rest) = line.split(marker).nth(1) {
                        let text = rest.trim();
                        addr = Some(text.parse::<SocketAddr>().unwrap_or_else(|_| {
                            panic!("cannot parse listening address from {line:?}")
                        }));
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        let logs_now = logs.lock().unwrap().clone();
                        panic!("server exited early with {status}: {logs_now}");
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let Some(addr) = addr else {
            let _ = child.kill();
            let _ = child.wait();
            let logs_now = logs.lock().unwrap().clone();
            panic!("server did not report listening address: {logs_now}");
        };
        Self {
            child: Some(child),
            addr,
            logs,
            ca_pem: options.ca_pem,
            stdout: stdout_buf,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("https://{}{}", self.addr, path)
    }

    pub fn origin(&self) -> String {
        format!("https://{}", self.addr)
    }

    pub fn logs(&self) -> String {
        let mut text = self.logs.lock().unwrap().clone();
        text.push_str(&self.stdout.lock().unwrap());
        text
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn http_client(ca_pem: &str) -> reqwest::Client {
    let cert = reqwest::Certificate::from_pem(ca_pem.as_bytes()).unwrap();
    reqwest::Client::builder()
        .add_root_certificate(cert)
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

// The test client shares the daemon's rustls builder. `ring` is the only
// enabled provider and its convenience helper is deprecated for lacking
// post-quantum support, so keep the allowance local to that single call.
pub fn rustls_client_config(ca_der: &CertificateDer<'static>) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca_der.clone()).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

pub fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.local_addr().unwrap().port()
}

/// For storage tests only. Use Fixture for CLI, login, network or filesystem behavior.
pub struct DatabaseFixture {
    _dir: tempfile::TempDir,
    pub db: PathBuf,
}

impl DatabaseFixture {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("clowder.db");
        let (store, _) = clowder_server::db::Store::open_for_init(&db).unwrap();
        // Only the owner identity matters here. The placeholder cannot authenticate.
        store.create_initial_account("alice", "hash", 1).unwrap();
        Self { _dir: dir, db }
    }
}

pub struct Fixture {
    pub dir: tempfile::TempDir,
    pub db: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub web: PathBuf,
    pub ca: CertAuthority,
    pub username: String,
    pub password: String,
}

impl Fixture {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (ca, server_cert) = generate_ca_and_server();
        let cert = dir.path().join("server.pem");
        let key = dir.path().join("server.key");
        write_file(&cert, &server_cert.cert_pem);
        write_file(&key, &server_cert.key_pem);
        let web = dir.path().join("web");
        write_web_fixture(&web);
        let db = dir.path().join("clowder.db");
        let username = "alice".to_owned();
        let password = "correct horse battery".to_owned();
        init_account(&db, &username, &password);
        Self {
            dir,
            db,
            cert,
            key,
            web,
            ca,
            username,
            password,
        }
    }

    pub fn start(&self) -> TestServer {
        self.start_with(None, Vec::new())
    }

    pub fn start_with(&self, bind: Option<String>, env: Vec<(String, String)>) -> TestServer {
        TestServer::start(StartOptions {
            bind,
            env,
            ..StartOptions::new(
                self.db.clone(),
                self.cert.clone(),
                self.key.clone(),
                self.web.clone(),
                self.ca.ca_pem.clone(),
            )
        })
    }

    pub fn client(&self) -> reqwest::Client {
        http_client(&self.ca.ca_pem)
    }

    pub fn origin(&self, server: &TestServer) -> String {
        server.origin()
    }
}

pub fn cookie_pair(set_cookies: &[String], name: &str) -> Option<String> {
    for cookie in set_cookies {
        let first = cookie.split(';').next().unwrap_or("");
        if let Some(value) = first.strip_prefix(&format!("{name}=")) {
            return Some(format!("{name}={value}"));
        }
    }
    None
}

pub fn set_cookies(response: &reqwest::Response) -> Vec<String> {
    response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok().map(ToOwned::to_owned))
        .collect()
}

pub async fn login(
    server: &TestServer,
    client: &reqwest::Client,
    username: &str,
    password: &str,
) -> (reqwest::StatusCode, serde_json::Value, Vec<String>) {
    let response = client
        .post(server.url("/api/auth/login"))
        .header("Origin", server.origin())
        .json(&serde_json::json!({ "username": username, "password": password }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let cookies = set_cookies(&response);
    let body = response
        .json::<serde_json::Value>()
        .await
        .unwrap_or(serde_json::Value::Null);
    (status, body, cookies)
}

// stderr is collected asynchronously. Only surface known stages and integer codes.
pub async fn login_storage_failure(server: &TestServer, start: usize) -> String {
    let diagnostic = async {
        loop {
            {
                let logs = server.logs.lock().unwrap();
                for line in logs[start..].lines() {
                    let (message, code) = line
                        .split_once(" sqlite_extended_code=")
                        .map_or((line, None), |(msg, code)| (msg, code.parse::<i32>().ok()));
                    let stage = match message {
                        "ERROR login account lookup failed" => "account_lookup",
                        "ERROR login session creation failed" => "session_create",
                        _ => continue,
                    };
                    return match code {
                        Some(code) => format!("{stage} sqlite_extended_code={code}"),
                        None => stage.to_owned(),
                    };
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(2), diagnostic)
        .await
        .unwrap_or_else(|_| "unclassified".to_owned())
}

pub async fn login_ok(
    server: &TestServer,
    client: &reqwest::Client,
    username: &str,
    password: &str,
) -> (String, String, serde_json::Value) {
    let start = server.logs.lock().unwrap().len();
    let (status, body, cookies) = login(server, client, username, password).await;
    assert_eq!(
        status,
        200,
        "login failed: {}",
        if status == 500 {
            login_storage_failure(server, start).await
        } else {
            "unexpected status".to_owned()
        }
    );
    let session = cookie_pair(&cookies, "clowder_session").expect("missing session cookie");
    let csrf = body
        .get("csrf_token")
        .and_then(|value| value.as_str())
        .expect("csrf token in login response")
        .to_owned();
    (session, csrf, body)
}

pub type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub async fn ws_connect(
    server: &TestServer,
    ca_der: &CertificateDer<'static>,
    cookie: Option<&str>,
    origin: Option<&str>,
    sec_fetch_site: Option<&str>,
) -> Result<
    (
        WsStream,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = format!("wss://{}/api/ws", server.addr);
    let mut request = url.into_client_request().unwrap();
    if let Some(cookie) = cookie {
        request.headers_mut().insert(
            "Cookie",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_str(cookie).unwrap(),
        );
    }
    if let Some(origin) = origin {
        request.headers_mut().insert(
            "Origin",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_str(origin).unwrap(),
        );
    }
    if let Some(site) = sec_fetch_site {
        request.headers_mut().insert(
            "Sec-Fetch-Site",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_str(site).unwrap(),
        );
    }
    let config = rustls_client_config(ca_der);
    let connector = tokio_tungstenite::Connector::Rustls(config);
    tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector)).await
}

pub async fn ws_receive_json(stream: &mut WsStream) -> serde_json::Value {
    ws_receive_json_with_frame_timeout(stream, Duration::from_secs(3)).await
}

pub async fn ws_receive_json_with_frame_timeout(
    stream: &mut WsStream,
    frame_timeout: Duration,
) -> serde_json::Value {
    use futures_util::SinkExt;
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    loop {
        let frame = tokio::time::timeout(frame_timeout, stream.next())
            .await
            .expect("websocket frame timeout")
            .expect("websocket stream ended")
            .expect("websocket frame error");
        match frame {
            Message::Text(text) if text.trim() == "ping" => {
                stream
                    .send(Message::Text(r#"{"type":"pong"}"#.into()))
                    .await
                    .unwrap();
            }
            Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
            Message::Ping(payload) => {
                stream.send(Message::Pong(payload)).await.unwrap();
            }
            Message::Pong(_) => continue,
            other => panic!("expected text frame, got {other:?}"),
        }
    }
}

/// Drive `future` while keeping a daemon websocket alive with client "ping"
/// frames every 500ms (well below the server's 3s liveness timeout). Tests
/// often perform HTTP work while holding a daemon connection without reading
/// it; without this keepalive the server closes the socket and a later helper
/// pong write fails with BrokenPipe.
pub async fn ws_keepalive_while<T>(
    stream: &mut WsStream,
    future: impl std::future::Future<Output = T>,
) -> T {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    tokio::pin!(future);
    let mut heartbeat = tokio::time::interval(Duration::from_millis(500));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat.tick().await;
    loop {
        tokio::select! {
            output = &mut future => return output,
            _ = heartbeat.tick() => {
                stream
                    .send(Message::Text("ping".into()))
                    .await
                    .expect("daemon keepalive ping failed");
            }
        }
    }
}

pub async fn ws_expect_close(stream: &mut WsStream, expected_code: u16) {
    use futures_util::SinkExt;
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("websocket close timeout")
            .expect("websocket stream ended without close frame")
            .expect("websocket read error");
        match frame {
            Message::Close(Some(close)) => {
                assert_eq!(
                    u16::from(close.code),
                    expected_code,
                    "close reason: {}",
                    close.reason
                );
                return;
            }
            Message::Close(None) => panic!("close frame without code"),
            Message::Text(text) if text.trim() == "ping" => {
                stream
                    .send(Message::Text(r#"{"type":"pong"}"#.into()))
                    .await
                    .unwrap();
            }
            Message::Text(text) => panic!("unexpected data after logout: {text}"),
            Message::Ping(payload) => {
                stream.send(Message::Pong(payload)).await.unwrap();
            }
            _ => continue,
        }
    }
}
