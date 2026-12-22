//! Minimal fake OpenCode v2 HTTP/SSE server for adapter tests.
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};

pub struct FakeState {
    pub info: Value,
    pub info_status: u16,
    pub models: Value,
    pub models_status: u16,
    pub integrations: Value,
    pub history: Value,
    pub permissions: Value,
    pub permission_detail: Value,
    pub forms: Value,
    pub form_detail: Value,
    pub form_detail_status: u16,
    pub interrupt: Value,
    pub interrupt_status: u16,
    /// When true, mimic real OpenCode returning interrupted:false for an idle
    /// session that has not received any prompt yet.
    pub interrupt_requires_prompt: bool,
    pub interaction_write_status: u16,
    pub session_override: Option<Value>,
    pub session: Value,
    pub sessions: HashMap<String, Value>,
    pub session_create_gate: Option<(watch::Sender<bool>, watch::Receiver<bool>)>,
    pub interaction_reply_gate: Option<(watch::Sender<bool>, watch::Receiver<bool>)>,
    pub fail_session_create_once: bool,
    pub session_prompts: Vec<(String, String)>,
    pub prompt_seq: usize,
    pub requests: Vec<(String, String, Option<Value>)>,
    pub authorizations: Vec<Option<String>>,
    pub redirects: HashMap<String, String>,
    /// Path prefixes whose HTTP response is never written (clients must time out).
    pub stall_prefixes: Vec<String>,
    /// Send SSE headers but never send `server.connected`.
    pub sse_omit_connected: bool,
    pub prompt_status: u16,
    pub prompt_body: Option<Value>,
    pub session_get_status: u16,
    /// Runtime MCP entries per `location[directory]` (V04: volatile until
    /// `location/reload`, restart or evict). Each entry is
    /// `{name, status: {status, error?}}` exactly as `/api/mcp` returns.
    pub mcp_servers: HashMap<String, Vec<Value>>,
    /// Status object recorded for a server after `PUT /api/experimental/mcp/{server}`.
    pub mcp_put_status: Value,
    /// When set, a PUT signals `entered` and blocks until `release` turns
    /// true, modelling the synchronous connect that V04 observed.
    pub mcp_put_gate: Option<(watch::Sender<bool>, watch::Receiver<bool>)>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            info: json!({"version": "2.5.1", "pid": 1234, "hostname": "fake", "urls": []}),
            info_status: 200,
            models: json!({"data": [{
                "id": "glm--glm-5.4",
                "modelID": "glm--glm-5.4",
                "providerID": "litellm",
                "name": "GLM 5.4",
                "enabled": true,
                "status": "active",
                "variants": [],
                "capabilities": {"tools": true, "input": ["text"], "output": ["text"]}
            }]}),
            models_status: 200,
            integrations: json!({"data": [{
                "id": "litellm", "name": "LiteLLM",
                "methods": [{"type": "env", "names": ["LITELLM_API_KEY"]}],
                "connections": [{"type": "env", "name": "LITELLM_API_KEY"}]
            }]}),
            history: json!({"data": [], "cursor": {}}),
            permissions: json!({"data": []}),
            permission_detail: json!({"error": "unset"}),
            forms: json!({"data": []}),
            form_detail: json!({"error": "unset"}),
            form_detail_status: 200,
            interrupt: json!({"interrupted": true}),
            interrupt_status: 200,
            interrupt_requires_prompt: false,
            interaction_write_status: 204,
            session_override: None,
            session: Value::Null,
            sessions: HashMap::new(),
            session_create_gate: None,
            interaction_reply_gate: None,
            fail_session_create_once: false,
            session_prompts: Vec::new(),
            prompt_seq: 0,
            requests: Vec::new(),
            authorizations: Vec::new(),
            redirects: HashMap::new(),
            stall_prefixes: Vec::new(),
            sse_omit_connected: false,
            prompt_status: 200,
            prompt_body: None,
            session_get_status: 200,
            mcp_servers: HashMap::new(),
            mcp_put_status: json!({"status": "connected"}),
            mcp_put_gate: None,
        }
    }
}

#[derive(Clone)]
pub struct FakeHandle {
    pub addr: SocketAddr,
    pub state: Arc<Mutex<FakeState>>,
    pub tx: broadcast::Sender<Vec<Vec<u8>>>,
    pub shutdown: watch::Sender<bool>,
    pub abort_sse: watch::Sender<bool>,
    pub sse_writes: Arc<AtomicUsize>,
}

impl FakeHandle {
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
    pub fn send_event(&self, envelope: Value) {
        let frame = format!(
            "id: {}\ndata: {}\n\n",
            envelope
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("evt_x"),
            envelope
        );
        self.send_raw_frame(frame.into_bytes());
    }
    /// Send each vector as its own HTTP chunk so tests exercise real chunk boundaries.
    pub fn send_chunks(&self, chunks: Vec<Vec<u8>>) {
        let _ = self.tx.send(chunks);
    }
    pub fn send_raw_frame(&self, bytes: Vec<u8>) {
        self.send_chunks(vec![bytes]);
    }
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
    }
    /// Drop active SSE connections abruptly, without a terminating chunk or final event.
    pub fn abort_sse_connections(&self) {
        let _ = self.abort_sse.send(true);
    }
    pub async fn wait_for_sse_writes(&self, expected: usize) -> bool {
        for _ in 0..300 {
            if self.sse_writes.load(Ordering::SeqCst) >= expected {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }
    pub fn requests(&self) -> Vec<(String, String, Option<Value>)> {
        self.state.lock().unwrap().requests.clone()
    }
    pub fn clear_requests(&self) {
        self.state.lock().unwrap().requests.clear();
    }
    pub async fn wait_for<F: Fn(&FakeState) -> bool>(&self, pred: F) -> bool {
        for _ in 0..200 {
            if pred(&self.state.lock().unwrap()) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        false
    }
}

pub async fn start_fake() -> FakeHandle {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(FakeState::default()));
    let (tx, _) = broadcast::channel::<Vec<Vec<u8>>>(256);
    let (shutdown, _) = watch::channel(false);
    let (abort_sse, _) = watch::channel(false);
    let sse_writes = Arc::new(AtomicUsize::new(0));
    let handle = FakeHandle {
        addr,
        state: Arc::clone(&state),
        tx: tx.clone(),
        shutdown,
        abort_sse,
        sse_writes: Arc::clone(&sse_writes),
    };
    let listener_shutdown = handle.shutdown.clone();
    let listener_abort = handle.abort_sse.clone();
    let listener_writes = Arc::clone(&handle.sse_writes);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let state = Arc::clone(&state);
            let tx = tx.clone();
            let shutdown = listener_shutdown.clone();
            let abort = listener_abort.clone();
            let sse_writes = Arc::clone(&listener_writes);
            tokio::spawn(async move {
                handle_connection(stream, state, tx, shutdown, abort, sse_writes).await
            });
        }
    });
    handle
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<Mutex<FakeState>>,
    tx: broadcast::Sender<Vec<Vec<u8>>>,
    shutdown: watch::Sender<bool>,
    abort_sse: watch::Sender<bool>,
    sse_writes: Arc<AtomicUsize>,
) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        match stream.read(&mut tmp).await {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or("").to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }
    let mut body_bytes = buf[header_end..].to_vec();
    while body_bytes.len() < content_length {
        match stream.read(&mut tmp).await {
            Ok(0) => break,
            Ok(n) => body_bytes.extend_from_slice(&tmp[..n]),
            Err(_) => return,
        }
    }
    let body = if body_bytes.is_empty() {
        None
    } else {
        serde_json::from_slice::<Value>(&body_bytes[..content_length.min(body_bytes.len())]).ok()
    };
    let authorization = headers.get("authorization").cloned();
    {
        let mut st = state.lock().unwrap();
        st.requests
            .push((method.clone(), path.clone(), body.clone()));
        st.authorizations.push(authorization);
    }
    if method == "POST" && path == "/api/session" {
        let gate = state.lock().unwrap().session_create_gate.clone();
        if let Some((entered, mut release)) = gate {
            let _ = entered.send(true);
            let _ = release.wait_for(|value| *value).await;
        }
    }
    if method == "POST" && path.ends_with("/reply") {
        let gate = state.lock().unwrap().interaction_reply_gate.clone();
        if let Some((entered, mut release)) = gate {
            let _ = entered.send(true);
            let _ = release.wait_for(|value| *value).await;
        }
    }
    // A runtime MCP PUT blocks until the test releases it: OpenCode 2.5.1 only
    // answers after the server connected, failed or timed out (V04).
    if method == "PUT" && path.starts_with("/api/experimental/mcp/") {
        let gate = state.lock().unwrap().mcp_put_gate.clone();
        if let Some((entered, mut release)) = gate {
            let _ = entered.send(true);
            let _ = release.wait_for(|value| *value).await;
        }
    }
    let path_only = path.split('?').next().unwrap_or(&path).to_string();
    let redirect = state.lock().unwrap().redirects.get(&path_only).cloned();
    if let Some(location) = redirect {
        let out = format!(
            "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        let _ = stream.write_all(out.as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }
    let stalled = {
        let st = state.lock().unwrap();
        st.stall_prefixes
            .iter()
            .any(|prefix| path_only.starts_with(prefix))
    };
    if stalled {
        let mut stop = shutdown.subscribe();
        while !*stop.borrow() {
            if stop.changed().await.is_err() {
                break;
            }
        }
        return;
    }

    if method == "GET" && path == "/api/event" {
        let mut rx = tx.subscribe();
        let mut stop = shutdown.subscribe();
        let mut abort = abort_sse.subscribe();
        let omit_connected = state.lock().unwrap().sse_omit_connected;
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: keep-alive\r\ntransfer-encoding: chunked\r\n\r\n";
        if stream.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        if omit_connected {
            loop {
                tokio::select! {
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() {
                            break;
                        }
                    }
                    changed = abort.changed() => {
                        if changed.is_err() || *abort.borrow() {
                            return;
                        }
                    }
                }
            }
            return;
        }
        let connected =
            json!({"type":"server.connected","data":{"stream":"fake"},"id":"evt_connected"});
        let frame = format!("id: evt_connected\ndata: {connected}\n\n");
        if write_chunk(&mut stream, frame.as_bytes()).await.is_err() {
            return;
        }
        sse_writes.fetch_add(1, Ordering::SeqCst);
        loop {
            if *stop.borrow() {
                break;
            }
            if *abort.borrow() {
                // Drop the TCP stream without a terminating chunk or final event.
                return;
            }
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                changed = abort.changed() => {
                    if changed.is_err() || *abort.borrow() {
                        return;
                    }
                }
                msg = rx.recv() => match msg {
                    Ok(chunks) => {
                        for chunk in chunks {
                            if write_chunk(&mut stream, &chunk).await.is_err() {
                                return;
                            }
                            sse_writes.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n").await;
        let _ = stream.flush().await;
        return;
    }

    let (status, response) = route(&method, &path, body, &state);
    let body_text = response.map(|v| v.to_string()).unwrap_or_default();
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body_text.len()
    );
    out.push_str(&body_text);
    let _ = stream.write_all(out.as_bytes()).await;
    let _ = stream.flush().await;
}

fn route(
    method: &str,
    path: &str,
    body: Option<Value>,
    state: &Arc<Mutex<FakeState>>,
) -> (u16, Option<Value>) {
    let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
    let segments: Vec<&str> = path_only.trim_start_matches('/').split('/').collect();
    let mut st = state.lock().unwrap();
    if method == "GET" && path_only == "/api/info" {
        if st.info_status != 200 {
            return (
                st.info_status,
                Some(json!({
                    "error": {
                        "message": "UPSTREAM_INFO_SECRET",
                        "response": {
                            "body": "UPSTREAM_INFO_BODY_SECRET",
                            "headers": {"authorization": "Bearer UPSTREAM_INFO_HEADER_SECRET"}
                        }
                    }
                })),
            );
        }
        return (200, Some(st.info.clone()));
    }
    if method == "GET" && path_only == "/api/model" {
        if st.models_status != 200 {
            return (
                st.models_status,
                Some(json!({
                    "error": {
                        "message": "UPSTREAM_MODELS_SECRET",
                        "response": {
                            "body": "UPSTREAM_MODELS_BODY_SECRET",
                            "headers": {"authorization": "Bearer UPSTREAM_MODELS_HEADER_SECRET"}
                        }
                    }
                })),
            );
        }
        return (200, Some(st.models.clone()));
    }
    if method == "GET" && path_only == "/api/integration" {
        return (200, Some(st.integrations.clone()));
    }
    if method == "POST" && path_only == "/api/session" {
        let body = body.unwrap_or(Value::Null);
        if st.fail_session_create_once {
            st.fail_session_create_once = false;
            return (
                500,
                Some(json!({"error": {"message": "temporary create failure"}})),
            );
        }
        if let Some(over) = st.session_override.clone() {
            return (200, Some(over));
        }
        let location = body.get("location").cloned().unwrap_or(Value::Null);
        let mut model = body.get("model").cloned().unwrap_or(Value::Null);
        if model.is_object() && model.get("variant").is_none() {
            model["variant"] = json!("default");
        }
        let id = format!("ses_fake{}", st.sessions.len() + 1);
        let session = json!({
            "id": id,
            "model": model,
            "location": location,
            "agent": "build",
            "time": {"created": 1, "updated": 1}
        });
        st.session = session.clone();
        st.sessions.insert(id, session.clone());
        return (200, Some(json!({"data": session})));
    }
    if method == "GET" && segments.len() == 3 && segments[0] == "api" && segments[1] == "session" {
        if st.session_get_status != 200 {
            return (
                st.session_get_status,
                Some(json!({"error": "status", "body": "UPSTREAM_SESSION_GET_SECRET"})),
            );
        }
        let id = segments[2].to_string();
        let response_session = if id == "ses_fake1" && st.sessions.len() <= 1 {
            st.session.clone()
        } else {
            st.sessions
                .get(&id)
                .cloned()
                .unwrap_or_else(|| st.session.clone())
        };
        return (200, Some(json!({"data": response_session})));
    }
    if method == "POST"
        && segments.len() == 4
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "prompt"
    {
        let sid = segments[2].to_string();
        if st.prompt_status != 200 {
            let body = st.prompt_body.clone().unwrap_or_else(|| {
                json!({"error": {"message": "UPSTREAM_PROMPT_SECRET", "response": {"body": "UPSTREAM_PROMPT_BODY_SECRET"}}})
            });
            return (st.prompt_status, Some(body));
        }
        st.prompt_seq += 1;
        let id = format!("msg_user_{}", st.prompt_seq);
        st.session_prompts.push((sid.clone(), id.clone()));
        return (
            200,
            Some(json!({"data": {"id": id, "sessionID": sid, "delivery": "queue"}})),
        );
    }
    if method == "POST"
        && segments.len() == 4
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "interrupt"
    {
        if st.interrupt_status != 200 {
            return (
                st.interrupt_status,
                Some(json!({
                    "error": {
                        "message": "UPSTREAM_INTERRUPT_SECRET",
                        "response": {"body": "UPSTREAM_INTERRUPT_BODY_SECRET"}
                    }
                })),
            );
        }
        if st.interrupt_requires_prompt
            && !st
                .session_prompts
                .iter()
                .any(|(prompt_sid, _)| prompt_sid.as_str() == segments[2])
        {
            return (200, Some(json!({"interrupted": false})));
        }
        return (200, Some(st.interrupt.clone()));
    }
    if method == "GET"
        && segments.len() == 4
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "permission"
    {
        return (200, Some(st.permissions.clone()));
    }
    if method == "GET"
        && segments.len() == 5
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "permission"
    {
        return (200, Some(st.permission_detail.clone()));
    }
    if method == "POST"
        && segments.len() == 6
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "permission"
        && segments[5] == "reply"
    {
        let status = st.interaction_write_status;
        return (
            status,
            (status != 204).then(|| json!({"error":"UPSTREAM_INTERACTION_SECRET"})),
        );
    }
    if method == "GET"
        && segments.len() == 4
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "form"
    {
        return (200, Some(st.forms.clone()));
    }
    if method == "GET"
        && segments.len() == 5
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "form"
    {
        if st.form_detail_status != 200 {
            return (st.form_detail_status, Some(json!({"error":"form status"})));
        }
        return (200, Some(st.form_detail.clone()));
    }
    if method == "POST"
        && segments.len() == 6
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "form"
        && segments[5] == "reply"
    {
        let status = st.interaction_write_status;
        return (
            status,
            (status != 204).then(|| json!({"error":"UPSTREAM_INTERACTION_SECRET"})),
        );
    }
    if method == "DELETE"
        && segments.len() == 5
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "form"
    {
        let _ = query;
        let status = st.interaction_write_status;
        return (
            status,
            (status != 204).then(|| json!({"error":"UPSTREAM_INTERACTION_SECRET"})),
        );
    }
    if method == "GET"
        && segments.len() == 4
        && segments[0] == "api"
        && segments[1] == "session"
        && segments[3] == "message"
    {
        return (200, Some(st.history.clone()));
    }
    // Runtime MCP surface (V04): location-scoped, volatile, synchronous PUT.
    let location = || mcp_location(query);
    if method == "POST" && path_only == "/api/location/reload" {
        st.mcp_servers.clear();
        return (204, None);
    }
    if method == "DELETE" && matches!(path_only, "/api/location" | "/api/debug/location") {
        if let Some(directory) = location() {
            st.mcp_servers.remove(&directory);
        }
        return (204, None);
    }
    if method == "GET" && path_only == "/api/mcp" {
        let directory = location().unwrap_or_default();
        let entries = st.mcp_servers.get(&directory).cloned().unwrap_or_default();
        return (
            200,
            Some(json!({"location": {"directory": directory}, "data": entries})),
        );
    }
    if segments.len() >= 4
        && segments[0] == "api"
        && segments[1] == "experimental"
        && segments[2] == "mcp"
    {
        let server = segments[3].to_string();
        let directory = location().unwrap_or_default();
        match (method, segments.get(4).copied()) {
            ("PUT", None) => {
                let Some(config) = body.as_ref().and_then(|body| body.get("config")) else {
                    return (400, Some(json!({"error": {"_tag": "InvalidRequestError"}})));
                };
                if config.get("type").and_then(Value::as_str) != Some("local")
                    || config.get("command").and_then(Value::as_array).is_none()
                {
                    return (400, Some(json!({"error": {"_tag": "InvalidRequestError"}})));
                }
                let status = st.mcp_put_status.clone();
                let entries = st.mcp_servers.entry(directory).or_default();
                entries.retain(|entry| entry.get("name") != Some(&json!(server)));
                entries.push(json!({"name": server, "status": status}));
                return (204, None);
            }
            ("DELETE", None) => {
                if let Some(entries) = st.mcp_servers.get_mut(&directory) {
                    entries.retain(|entry| entry.get("name") != Some(&json!(server)));
                }
                return (204, None);
            }
            ("POST", Some("disconnect" | "connect")) => {
                let connected = segments[4] == "connect";
                if let Some(entries) = st.mcp_servers.get_mut(&directory) {
                    for entry in entries.iter_mut() {
                        if entry.get("name") == Some(&json!(server)) {
                            entry["status"] = if connected {
                                json!({"status": "connected"})
                            } else {
                                json!({"status": "disabled"})
                            };
                        }
                    }
                }
                return (204, None);
            }
            _ => {}
        }
    }
    (404, Some(json!({"error": "not found"})))
}

/// `location[directory]` query parameter, percent-decoded.
fn mcp_location(query: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        if percent_decode(key)? == "location[directory]" {
            return percent_decode(value);
        }
    }
    None
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

async fn write_chunk(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    stream
        .write_all(format!("{:x}\r\n", bytes.len()).as_bytes())
        .await?;
    stream.write_all(bytes).await?;
    stream.write_all(b"\r\n").await?;
    stream.flush().await
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
