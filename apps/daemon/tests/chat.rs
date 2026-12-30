// The shared fake-server helper exposes more methods than this test binary uses.
#[allow(dead_code)]
mod support;

use clowder_daemon::adapter::AdapterCapabilities;
use clowder_daemon::chat::{ChatService, ChatStoreError};
use clowder_daemon::codex::{CodexAdapter, CodexInstanceConfig};
use clowder_daemon::targets::{
    ConfigSource, ConfigSourceKind, InstanceDef, current_system_account,
};
use clowder_protocol::{
    CHAT_ACK_TYPE, CHAT_EVENT_TYPE, CHAT_STOP_ACK_TYPE, ChatEventData, ChatEventFrame, ChatStop,
    ChatSubmit,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use support::{FakeHandle, start_fake};
use tempfile::TempDir;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

const CURRENT_AUXILIARY_SCHEMA: &str = "
    CREATE TABLE chat_event_sequence (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        next_daemon_seq INTEGER NOT NULL CHECK (next_daemon_seq > 0)
    );
    INSERT INTO chat_event_sequence (id, next_daemon_seq) VALUES (1, 1);
    CREATE TABLE chat_outbound_events (
        event_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        request_id TEXT NOT NULL,
        daemon_seq INTEGER NOT NULL UNIQUE CHECK (daemon_seq > 0),
        event_json TEXT NOT NULL,
        acked INTEGER NOT NULL DEFAULT 0 CHECK (acked IN (0, 1)),
        created_at INTEGER NOT NULL
    );
    CREATE INDEX idx_chat_outbound_events_session
        ON chat_outbound_events(session_id, daemon_seq);
    CREATE TABLE chat_session_buffers (
        session_id TEXT PRIMARY KEY,
        truncated INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0, 1)),
        needs_review INTEGER NOT NULL DEFAULT 0 CHECK (needs_review IN (0, 1)),
        updated_at INTEGER NOT NULL
    );
";

fn effective_account() -> String {
    current_system_account().expect("effective OS account")
}

fn script_for(work: &Path, base_url: &str) -> PathBuf {
    let script = work.join("fake-opencode-chat.sh");
    let body = format!(
        "#!/bin/sh\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
        base_url
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn submit(request_id: &str, session_id: &str, directory: &Path, text: &str) -> ChatSubmit {
    submit_with_allow(request_id, session_id, directory, text, true)
}

fn submit_with_allow(
    request_id: &str,
    session_id: &str,
    directory: &Path,
    text: &str,
    allow_create_session: bool,
) -> ChatSubmit {
    ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: request_id.into(),
        session_id: session_id.into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: directory.to_string_lossy().into_owned(),
        expected_system_account: Some(effective_account()),
        allow_create_session,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: text.into(),

        references: Vec::new(),
    }
}

async fn start_chat_in(
    fake: &FakeHandle,
    work: &TempDir,
    turn_timeout: Option<Duration>,
) -> (Arc<ChatService>, PathBuf, PathBuf) {
    start_chat_full(fake, work, turn_timeout, None).await
}

async fn start_chat_with_wait(
    fake: &FakeHandle,
    work: &TempDir,
    pending_wait: Duration,
) -> (Arc<ChatService>, PathBuf, PathBuf) {
    start_chat_full(fake, work, None, Some(pending_wait)).await
}

async fn start_chat_full(
    fake: &FakeHandle,
    work: &TempDir,
    turn_timeout: Option<Duration>,
    pending_wait: Option<Duration>,
) -> (Arc<ChatService>, PathBuf, PathBuf) {
    let state_dir = work.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let binary = script_for(work.path(), &fake.base_url());
    let definitions = vec![InstanceDef {
        id: "opencode-work".into(),
        tool: "opencode".into(),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        binary,
        root: work.path().join("instance-root"),
        allowed_directories: vec![work.path().to_path_buf()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(effective_account()),
    }];
    let mut chat =
        ChatService::new("env_pair", effective_account(), definitions, &state_dir).unwrap();
    if let Some(turn_timeout) = turn_timeout {
        chat = chat.with_turn_timeout(turn_timeout);
    }
    if let Some(pending_wait) = pending_wait {
        chat = chat.with_pending_wait(pending_wait);
    }
    let canonical = std::fs::canonicalize(&project).unwrap();
    (Arc::new(chat), canonical, state_dir)
}

async fn start_chat(fake: &FakeHandle, work: &TempDir) -> (Arc<ChatService>, PathBuf, PathBuf) {
    start_chat_in(fake, work, None).await
}

fn spawn_submit(chat: &Arc<ChatService>, replies: &UnboundedSender<Message>, request: ChatSubmit) {
    let chat = Arc::clone(chat);
    let replies = replies.clone();
    tokio::spawn(async move {
        chat.handle_submit(request, replies).await;
    });
}

async fn recv_frame(rx: &mut UnboundedReceiver<Message>) -> Value {
    loop {
        let message = timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("chat frame timeout")
            .expect("chat channel closed");
        match message {
            Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
            _ => continue,
        }
    }
}

async fn recv_ack(rx: &mut UnboundedReceiver<Message>, request_id: &str) -> Value {
    loop {
        let value = recv_frame(rx).await;
        if value["type"] == json!(CHAT_ACK_TYPE) && value["request_id"] == json!(request_id) {
            return value;
        }
    }
}

async fn wait_launch_marker(path: &Path, expected_lines: usize) {
    for _ in 0..200 {
        if std::fs::read_to_string(path)
            .is_ok_and(|content| content.lines().count() >= expected_lines)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "timed out waiting for launch marker {} with {expected_lines} line(s)",
        path.display()
    );
}

/// Collect ACKs for concurrent requests in whatever order they finish. Using
/// `recv_ack` sequentially would discard ACKs for other request ids from the
/// shared channel and turn normal out-of-order completion into a timeout.
async fn recv_acks_for(
    rx: &mut UnboundedReceiver<Message>,
    request_ids: &[&str],
) -> HashMap<String, Value> {
    let mut remaining: Vec<&str> = request_ids.to_vec();
    let mut acks = HashMap::new();
    while !remaining.is_empty() {
        let value = recv_frame(rx).await;
        if value["type"] != json!(CHAT_ACK_TYPE) {
            continue;
        }
        let Some(request_id) = value["request_id"].as_str() else {
            continue;
        };
        if let Some(index) = remaining.iter().position(|id| *id == request_id) {
            remaining.remove(index);
            acks.insert(request_id.to_owned(), value);
        }
    }
    acks
}

async fn recv_event(rx: &mut UnboundedReceiver<Message>) -> ChatEventFrame {
    loop {
        let value = recv_frame(rx).await;
        if value["type"] == json!(CHAT_EVENT_TYPE) {
            return serde_json::from_value(value).unwrap();
        }
    }
}

fn envelope(event_type: &str, id: &str, data: Value) -> Value {
    json!({"type": event_type, "id": id, "data": data})
}

async fn wait_prompts(fake: &FakeHandle, count: usize) -> Vec<(String, String)> {
    for _ in 0..400 {
        let prompts = fake.state.lock().unwrap().session_prompts.clone();
        if prompts.len() >= count {
            return prompts;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {count} prompt requests");
}

fn local_native(state_dir: &Path, clowder_session_id: &str) -> Option<String> {
    let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).ok()?;
    db.query_row(
        "SELECT native_session_id FROM chat_sessions WHERE clowder_session_id = ?1",
        rusqlite::params![clowder_session_id],
        |row| row.get(0),
    )
    .ok()
}

async fn wait_native(state_dir: &Path, clowder_session_id: &str) -> String {
    for _ in 0..200 {
        if let Some(native) = local_native(state_dir, clowder_session_id) {
            return native;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("native mapping not persisted for {clowder_session_id}");
}

fn db_count(state_dir: &Path, table: &str) -> i64 {
    let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
    db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[tokio::test]
async fn parallel_sessions_two_turn_chinese_retransmit_and_isolated_events() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    let req_a1 = "req_a1_chat_0000000001";
    let req_b1 = "req_b1_chat_0000000002";
    let text_a1 = "第一路中文请求：只处理会话甲的受控输入。";
    let text_b1 = "第二路中文请求：只处理会话乙的受控输入。";
    let submit_a1 = submit(req_a1, "clw_ses_a", &canonical, text_a1);
    spawn_submit(&chat, &tx, submit_a1.clone());
    let ack_a1 = recv_ack(&mut rx, req_a1).await;
    assert_eq!(ack_a1["ok"], json!(true), "{ack_a1}");
    assert_eq!(ack_a1["session_id"], json!("clw_ses_a"));
    assert!(ack_a1.get("native_session_id").is_none());
    let native_a = wait_native(&state_dir, "clw_ses_a").await;
    assert!(native_a.starts_with("ses_fake"));

    let submit_b1 = submit(req_b1, "clw_ses_b", &canonical, text_b1);
    spawn_submit(&chat, &tx, submit_b1.clone());
    let ack_b1 = recv_ack(&mut rx, req_b1).await;
    assert_eq!(ack_b1["ok"], json!(true), "{ack_b1}");
    let native_b = wait_native(&state_dir, "clw_ses_b").await;
    assert!(native_b.starts_with("ses_fake"));
    assert_ne!(
        native_a, native_b,
        "parallel sessions need distinct local native ids"
    );

    let prompts = wait_prompts(&fake, 2).await;
    let inbox_a = prompts
        .iter()
        .find(|(sid, _)| sid == &native_a)
        .map(|(_, id)| id.clone())
        .expect("prompt for session A");
    let inbox_b = prompts
        .iter()
        .find(|(sid, _)| sid == &native_b)
        .map(|(_, id)| id.clone())
        .expect("prompt for session B");
    assert_ne!(inbox_a, inbox_b);

    let requests = fake.requests();
    assert!(requests.iter().any(|(m, p, b)| {
        m == "POST"
            && p.ends_with(&format!("/session/{native_a}/prompt"))
            && b.as_ref().and_then(|v| v["text"].as_str()) == Some(text_a1)
    }));
    assert!(requests.iter().any(|(m, p, b)| {
        m == "POST"
            && p.ends_with(&format!("/session/{native_b}/prompt"))
            && b.as_ref().and_then(|v| v["text"].as_str()) == Some(text_b1)
    }));

    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_a_d",
        json!({"sessionID": native_a, "inboxID": inbox_a}),
    ));
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_b_d",
        json!({"sessionID": native_b, "inboxID": inbox_b}),
    ));
    fake.send_event(envelope(
        "session.text.delta",
        "evt_a_td",
        json!({"sessionID": native_a, "assistantMessageID": "msg_a1", "ordinal": 0, "delta": "甲"}),
    ));
    fake.send_event(envelope(
        "session.text.delta",
        "evt_b_td",
        json!({"sessionID": native_b, "assistantMessageID": "msg_b1", "ordinal": 0, "delta": "乙"}),
    ));
    fake.send_event(envelope(
        "session.text.ended",
        "evt_a_te",
        json!({"sessionID": native_a, "assistantMessageID": "msg_a1", "ordinal": 0, "text": "会话甲中文完成"}),
    ));
    fake.send_event(envelope(
        "session.text.ended",
        "evt_b_te",
        json!({"sessionID": native_b, "assistantMessageID": "msg_b1", "ordinal": 0, "text": "会话乙中文完成"}),
    ));
    fake.send_event(envelope(
        "session.tool.input.started",
        "evt_a_ts",
        json!({"sessionID": native_a, "assistantMessageID": "msg_a1", "id": "call_a", "name": "write"}),
    ));
    fake.send_event(envelope(
        "session.tool.success",
        "evt_a_tok",
        json!({"sessionID": native_a, "assistantMessageID": "msg_a1", "id": "call_a", "content": [{"type": "text", "text": "ok"}]}),
    ));
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_a_done",
        json!({"sessionID": native_a}),
    ));
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_b_done",
        json!({"sessionID": native_b}),
    ));

    let mut per_request: HashMap<String, Vec<ChatEventData>> = HashMap::new();
    let mut terminals = 0;
    while terminals < 2 {
        let frame = recv_event(&mut rx).await;
        assert_eq!(frame.message_type, CHAT_EVENT_TYPE);
        if matches!(frame.event, ChatEventData::Terminal { .. }) {
            terminals += 1;
        }
        per_request
            .entry(frame.request_id)
            .or_default()
            .push(frame.event);
    }
    let events_a = per_request.get(req_a1).expect("events for A");
    let events_b = per_request.get(req_b1).expect("events for B");
    assert!(events_a.iter().all(|event| match event {
        ChatEventData::Text { text, .. } => text.contains('甲') && !text.contains('乙'),
        ChatEventData::Delta { delta, .. } => delta == "甲",
        _ => true,
    }));
    assert!(events_b.iter().all(|event| match event {
        ChatEventData::Text { text, .. } => text.contains('乙') && !text.contains('甲'),
        ChatEventData::Delta { delta, .. } => delta == "乙",
        _ => true,
    }));
    assert!(matches!(
        events_a.last(),
        Some(ChatEventData::Terminal { status, .. }) if status == "succeeded"
    ));
    assert!(matches!(
        events_b.last(),
        Some(ChatEventData::Terminal { status, .. }) if status == "succeeded"
    ));
    assert!(events_a.iter().any(|event| matches!(
        event,
        ChatEventData::Tool { tool_call_id, name, state, .. }
            if tool_call_id == "call_a" && name.as_deref() == Some("write") && state == "succeeded"
    )));
    assert!(
        events_b
            .iter()
            .all(|event| !matches!(event, ChatEventData::Tool { .. }))
    );

    // Same request retransmit is answered from local persistence and never
    // creates a second prompt or session.
    spawn_submit(&chat, &tx, submit_a1.clone());
    let duplicate_ack = recv_ack(&mut rx, req_a1).await;
    assert_eq!(duplicate_ack["ok"], json!(true));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 2);

    // Second turn on session A re-adopts the persisted local native mapping.
    let req_a2 = "req_a2_chat_0000000003";
    let text_a2 = "第二轮继续同一原生上下文。";
    spawn_submit(&chat, &tx, submit(req_a2, "clw_ses_a", &canonical, text_a2));
    let ack_a2 = recv_ack(&mut rx, req_a2).await;
    assert_eq!(ack_a2["ok"], json!(true), "{ack_a2}");
    let prompts = wait_prompts(&fake, 3).await;
    let inbox_a2 = prompts
        .iter()
        .filter(|(sid, _)| sid == &native_a)
        .map(|(_, id)| id.clone())
        .nth(1)
        .expect("second prompt on session A");
    assert_ne!(inbox_a2, inbox_a);
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_a2_d",
        json!({"sessionID": native_a, "inboxID": inbox_a2}),
    ));
    fake.send_event(envelope(
        "session.text.ended",
        "evt_a2_te",
        json!({"sessionID": native_a, "assistantMessageID": "msg_a2", "ordinal": 0, "text": "第二轮仍为同一原生上下文"}),
    ));
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_a2_done",
        json!({"sessionID": native_a}),
    ));
    let mut a2_events = Vec::new();
    loop {
        let frame = recv_event(&mut rx).await;
        if frame.request_id != req_a2 {
            continue;
        }
        let terminal = matches!(frame.event, ChatEventData::Terminal { .. });
        a2_events.push(frame.event);
        if terminal {
            break;
        }
    }
    assert!(a2_events.iter().any(|event| matches!(
        event,
        ChatEventData::Text { text, .. } if text == "第二轮仍为同一原生上下文"
    )));
    assert!(fake.requests().iter().any(|(method, path, _)| {
        method == "GET" && path == &format!("/api/session/{native_a}")
    }));

    assert_eq!(db_count(&state_dir, "chat_sessions"), 2);
    assert_eq!(db_count(&state_dir, "chat_requests"), 3);
    assert_eq!(
        local_native(&state_dir, "clw_ses_a").as_deref(),
        Some(native_a.as_str())
    );

    // Accepted request survives deletion of its directory: retransmit returns
    // the persisted accepted result without checking current directory state.
    std::fs::rename(&canonical, work.path().join("project-renamed")).unwrap();
    spawn_submit(&chat, &tx, submit_a1.clone());
    let after_delete = recv_ack(&mut rx, req_a1).await;
    assert_eq!(after_delete["ok"], json!(true));
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 3);
    assert_eq!(db_count(&state_dir, "chat_sessions"), 2);
}

#[tokio::test]
async fn pending_permission_is_preserved_without_auto_reply_or_duplicate_execution() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_permission_0000001";
    let submit_frame = submit(req, "clw_ses_perm", &canonical, "需要授权的一轮");
    spawn_submit(&chat, &tx, submit_frame.clone());
    let ack = recv_ack(&mut rx, req).await;
    assert_eq!(ack["ok"], json!(true));
    let native = wait_native(&state_dir, "clw_ses_perm").await;
    let prompts = wait_prompts(&fake, 1).await;
    let inbox = prompts[0].1.clone();
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_p_d",
        json!({"sessionID": native, "inboxID": inbox}),
    ));
    fake.send_event(envelope(
        "permission.asked",
        "evt_p_a",
        json!({
            "id": "per_1",
            "sessionID": native,
            "action": "write",
            "resources": ["allowed.txt"],
            "save": ["*"],
            "source": {"type": "tool", "messageID": "msg_a1", "id": "call_1"}
        }),
    ));
    let mut saw_permission = false;
    for _ in 0..10 {
        let frame = recv_event(&mut rx).await;
        if frame.request_id != req {
            continue;
        }
        if let ChatEventData::Permission {
            permission_id,
            action,
            ..
        } = frame.event
        {
            assert_eq!(permission_id, "per_1");
            assert_eq!(action, "write");
            saw_permission = true;
            break;
        }
    }
    assert!(saw_permission, "pending permission should be surfaced");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fake.requests().iter().all(|(method, path, _)| {
        !(method == "POST" && (path.ends_with("/reply") || path.ends_with("/interrupt")))
    }));
    spawn_submit(&chat, &tx, submit_frame);
    let duplicate = recv_ack(&mut rx, req).await;
    assert_eq!(duplicate["ok"], json!(true));
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
}

#[tokio::test]
async fn disconnected_stream_reports_incomplete_and_never_cancels_upstream() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_disconnect_00000001";
    spawn_submit(
        &chat,
        &tx,
        submit(req, "clw_ses_disc", &canonical, "断流测试"),
    );
    let ack = recv_ack(&mut rx, req).await;
    assert_eq!(ack["ok"], json!(true));
    let native = wait_native(&state_dir, "clw_ses_disc").await;
    let prompts = wait_prompts(&fake, 1).await;
    let inbox = prompts[0].1.clone();
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_d_d",
        json!({"sessionID": native, "inboxID": inbox}),
    ));
    fake.send_event(envelope(
        "session.text.delta",
        "evt_d_td",
        json!({"sessionID": native, "assistantMessageID": "msg_a1", "ordinal": 0, "delta": "半截输出"}),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    fake.abort_sse_connections();
    let mut terminal = None;
    for _ in 0..20 {
        let frame = recv_event(&mut rx).await;
        if frame.request_id != req {
            continue;
        }
        if let ChatEventData::Terminal { status, error } = frame.event {
            terminal = Some((status, error));
            break;
        }
    }
    let (status, error) = terminal.expect("terminal frame after stream disconnect");
    assert_eq!(
        status, "incomplete",
        "abrupt stream close must not be success"
    );
    assert!(error.is_some());
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| { !(method == "POST" && path.ends_with("/interrupt")) })
    );
}

#[tokio::test]
async fn concurrent_same_request_with_create_barrier_creates_one_native_session() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (entered_tx, mut entered_rx) = watch::channel(false);
    let (release_tx, release_rx) = watch::channel(false);
    fake.state.lock().unwrap().session_create_gate = Some((entered_tx, release_rx));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_concurrent_0000001";
    let request = submit(req, "clw_ses_concurrent", &canonical, "并发同一请求");
    spawn_submit(&chat, &tx, request.clone());
    // Wait until the first submit is blocked inside the upstream create call.
    timeout(Duration::from_secs(5), entered_rx.wait_for(|value| *value))
        .await
        .expect("create gate reached")
        .unwrap();
    spawn_submit(&chat, &tx, request);
    tokio::time::sleep(Duration::from_millis(120)).await;
    release_tx.send(true).unwrap();
    let ack_one = recv_ack(&mut rx, req).await;
    let ack_two = recv_ack(&mut rx, req).await;
    assert_eq!(ack_one["ok"], json!(true), "{ack_one}");
    assert_eq!(ack_two["ok"], json!(true), "{ack_two}");
    assert_eq!(ack_one["session_id"], ack_two["session_id"]);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let creates = fake
        .requests()
        .iter()
        .filter(|(method, path, _)| method == "POST" && path == "/api/session")
        .count();
    assert_eq!(
        creates, 1,
        "only one upstream native session may be created"
    );
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
    assert_eq!(db_count(&state_dir, "chat_sessions"), 1);
    assert_eq!(db_count(&state_dir, "chat_requests"), 1);
    assert!(local_native(&state_dir, "clw_ses_concurrent").is_some());
}

#[tokio::test]
async fn concurrent_different_requests_for_same_new_session_share_one_native_mapping() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (entered_tx, mut entered_rx) = watch::channel(false);
    let (release_tx, release_rx) = watch::channel(false);
    fake.state.lock().unwrap().session_create_gate = Some((entered_tx, release_rx));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req_one = "req_same_session_0001";
    let req_two = "req_same_session_0002";
    spawn_submit(
        &chat,
        &tx,
        submit(req_one, "clw_ses_shared", &canonical, "第一问"),
    );
    timeout(Duration::from_secs(5), entered_rx.wait_for(|value| *value))
        .await
        .expect("create gate reached")
        .unwrap();
    spawn_submit(
        &chat,
        &tx,
        submit(req_two, "clw_ses_shared", &canonical, "第二问"),
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    release_tx.send(true).unwrap();
    let ack_one = recv_ack(&mut rx, req_one).await;
    let ack_two = recv_ack(&mut rx, req_two).await;
    assert_eq!(ack_one["ok"], json!(true), "{ack_one}");
    assert_eq!(ack_two["ok"], json!(true), "{ack_two}");
    let creates = fake
        .requests()
        .iter()
        .filter(|(method, path, _)| method == "POST" && path == "/api/session")
        .count();
    assert_eq!(creates, 1);
    assert_eq!(db_count(&state_dir, "chat_sessions"), 1);
    assert_eq!(db_count(&state_dir, "chat_requests"), 2);
}

#[tokio::test]
async fn controllable_turn_timeout_marks_permission_wait_and_silent_stream_incomplete() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) =
        start_chat_in(&fake, &work, Some(Duration::from_millis(140))).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_timeout_permission_1";
    spawn_submit(
        &chat,
        &tx,
        submit(req, "clw_ses_timeout", &canonical, "等待授权超时"),
    );
    assert_eq!(recv_ack(&mut rx, req).await["ok"], json!(true));
    let native = wait_native(&state_dir, "clw_ses_timeout").await;
    let prompts = wait_prompts(&fake, 1).await;
    let inbox = prompts[0].1.clone();
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_t_d",
        json!({"sessionID": native, "inboxID": inbox}),
    ));
    fake.send_event(envelope(
        "permission.asked",
        "evt_t_p",
        json!({
            "id": "per_timeout",
            "sessionID": native,
            "action": "read",
            "resources": ["allowed.txt"],
            "save": ["*"],
            "source": {"type": "tool", "messageID": "msg_a1", "id": "call_1"}
        }),
    ));
    let mut saw_permission = false;
    let mut terminal = None;
    for _ in 0..20 {
        let frame = recv_event(&mut rx).await;
        if frame.request_id != req {
            continue;
        }
        match frame.event {
            ChatEventData::Permission { permission_id, .. } if permission_id == "per_timeout" => {
                saw_permission = true;
            }
            ChatEventData::Terminal { status, error } => {
                terminal = Some((status, error));
                break;
            }
            _ => {}
        }
    }
    assert!(saw_permission);
    let (status, error) = terminal.expect("timeout terminal");
    assert_eq!(status, "incomplete");
    assert_eq!(error.as_deref(), Some("timeout"));
    assert!(fake.requests().iter().all(|(method, path, _)| {
        !(method == "POST" && (path.ends_with("/reply") || path.ends_with("/interrupt")))
    }));

    // Silent stream without any event also times out conservatively.
    let work2 = TempDir::new().unwrap();
    let fake2 = start_fake().await;
    let (chat2, canonical2, _state2) =
        start_chat_in(&fake2, &work2, Some(Duration::from_millis(80))).await;
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    let req2 = "req_timeout_silent_001";
    spawn_submit(
        &chat2,
        &tx2,
        submit(req2, "clw_ses_silent", &canonical2, "静默超时"),
    );
    assert_eq!(recv_ack(&mut rx2, req2).await["ok"], json!(true));
    let _ = wait_prompts(&fake2, 1).await;
    let mut terminal2 = None;
    for _ in 0..10 {
        let frame = recv_event(&mut rx2).await;
        if frame.request_id == req2
            && let ChatEventData::Terminal { status, error } = frame.event
        {
            terminal2 = Some((status, error));
            break;
        }
    }
    let (status2, error2) = terminal2.expect("silent timeout terminal");
    assert_eq!(status2, "incomplete");
    assert_eq!(error2.as_deref(), Some("timeout"));
}

#[tokio::test]
async fn pending_wait_timeout_returns_in_progress_then_original_succeeds_single_execution() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) =
        start_chat_with_wait(&fake, &work, Duration::from_millis(60)).await;
    let (entered_tx, mut entered_rx) = watch::channel(false);
    let (release_tx, release_rx) = watch::channel(false);
    fake.state.lock().unwrap().session_create_gate = Some((entered_tx, release_rx));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_pending_timeout_01";
    let request = submit(req, "clw_ses_pending", &canonical, "同代次等待超时");
    spawn_submit(&chat, &tx, request.clone());
    timeout(Duration::from_secs(5), entered_rx.wait_for(|value| *value))
        .await
        .expect("create gate reached")
        .unwrap();
    // Second same-request submit sees the persisted pending placeholder and
    // times out waiting; it must report in-progress, not a definite failure.
    spawn_submit(&chat, &tx, request.clone());
    let in_progress = recv_ack(&mut rx, req).await;
    assert_eq!(in_progress["ok"], json!(false), "{in_progress}");
    assert_eq!(in_progress["error"], json!("request_in_progress"));
    release_tx.send(true).unwrap();
    let accepted = recv_ack(&mut rx, req).await;
    assert_eq!(accepted["ok"], json!(true), "{accepted}");
    let prompts = wait_prompts(&fake, 1).await;
    assert_eq!(prompts.len(), 1);
    let inbox = prompts[0].1.clone();
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_pt_d",
        json!({"sessionID": prompts[0].0, "inboxID": inbox}),
    ));
    fake.send_event(envelope(
        "session.text.ended",
        "evt_pt_te",
        json!({"sessionID": prompts[0].0, "assistantMessageID": "msg_pt", "ordinal": 0, "text": "等待后完成"}),
    ));
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_pt_done",
        json!({"sessionID": prompts[0].0}),
    ));
    let mut terminal_status = None;
    for _ in 0..20 {
        let frame = recv_event(&mut rx).await;
        if frame.request_id != req {
            continue;
        }
        if let ChatEventData::Terminal { status, .. } = frame.event {
            terminal_status = Some(status);
            break;
        }
    }
    assert_eq!(terminal_status.as_deref(), Some("succeeded"));
    tokio::time::sleep(Duration::from_millis(80)).await;
    let creates = fake
        .requests()
        .iter()
        .filter(|(method, path, _)| method == "POST" && path == "/api/session")
        .count();
    assert_eq!(creates, 1);
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
    assert_eq!(db_count(&state_dir, "chat_sessions"), 1);
    assert_eq!(db_count(&state_dir, "chat_requests"), 1);
    let native = local_native(&state_dir, "clw_ses_pending").unwrap();
    assert!(native.starts_with("ses_fake"));
    // Later retransmit of the same request returns the accepted result only.
    spawn_submit(&chat, &tx, request);
    assert_eq!(recv_ack(&mut rx, req).await["ok"], json!(true));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path == "/api/session")
            .count(),
        1
    );
}

#[tokio::test]
async fn daemon_query_failure_reports_unverified_without_creating_native_session() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    {
        let conn = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
        conn.execute_batch("DROP TABLE chat_requests;").unwrap();
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_query_failure_001";
    spawn_submit(
        &chat,
        &tx,
        submit(req, "clw_ses_qfail", &canonical, "查询失败"),
    );
    let ack = recv_ack(&mut rx, req).await;
    assert_eq!(ack["ok"], json!(false));
    assert_eq!(ack["error"], json!("request_unverified"));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(fake.requests().is_empty());
    assert!(!state_dir.join("does-not-matter").exists());
}

#[tokio::test]
async fn continuation_without_local_mapping_is_rejected_without_creating_new_context() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let first = "req_mapping_first_001";
    let first_submit = submit(first, "clw_ses_mapping", &canonical, "首条消息");
    spawn_submit(&chat, &tx, first_submit.clone());
    assert_eq!(recv_ack(&mut rx, first).await["ok"], json!(true));
    let _ = wait_prompts(&fake, 1).await;
    assert!(local_native(&state_dir, "clw_ses_mapping").is_some());
    {
        let conn = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
        conn.execute_batch(
            "DELETE FROM chat_sessions WHERE clowder_session_id = 'clw_ses_mapping';",
        )
        .unwrap();
    }
    let second = "req_mapping_second_01";
    spawn_submit(
        &chat,
        &tx,
        submit_with_allow(second, "clw_ses_mapping", &canonical, "缺失映射续聊", false),
    );
    let ack = recv_ack(&mut rx, second).await;
    assert_eq!(ack["ok"], json!(false), "{ack}");
    assert_eq!(ack["error"], json!("session_mapping_missing"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path == "/api/session")
            .count(),
        1,
        "missing continuation mapping must not create a second native session"
    );
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
    assert_eq!(db_count(&state_dir, "chat_sessions"), 0);
    // First message retransmit still uses persisted request identity/result.
    spawn_submit(&chat, &tx, first_submit);
    let first_again = recv_ack(&mut rx, first).await;
    assert_eq!(first_again["ok"], json!(true), "{first_again}");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path == "/api/session")
            .count(),
        1
    );
}

fn assert_unchanged_rejected(
    state_dir: &Path,
    db_path: &Path,
    expected: ChatStoreError,
    expected_mode: u32,
) {
    let before = std::fs::read(db_path).unwrap();
    let err = ChatService::new("env_pair", effective_account(), Vec::new(), state_dir)
        .err()
        .expect("malformed existing chat database must be rejected");
    assert_eq!(err, expected);
    assert_eq!(std::fs::read(db_path).unwrap(), before);
    assert_eq!(
        std::fs::metadata(db_path).unwrap().permissions().mode() & 0o777,
        expected_mode
    );
}

#[test]
fn local_chat_state_rejects_wrong_index_uniqueness_partial_and_check_definition() {
    let work = TempDir::new().unwrap();
    // Build a valid database once, then mutate its index definition.
    let unique_dir = make_state_dir(&work, "unique-index");
    drop(ChatService::new("env_pair", effective_account(), Vec::new(), &unique_dir).unwrap());
    let unique_db = unique_dir.join("chat.sqlite");
    {
        let conn = rusqlite::Connection::open(&unique_db).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_chat_requests_session;
             CREATE UNIQUE INDEX idx_chat_requests_session
                 ON chat_requests(clowder_session_id);",
        )
        .unwrap();
    }
    assert_unchanged_rejected(
        &unique_dir,
        &unique_db,
        ChatStoreError::InvalidSchema,
        0o600,
    );

    let partial_dir = make_state_dir(&work, "partial-index");
    drop(ChatService::new("env_pair", effective_account(), Vec::new(), &partial_dir).unwrap());
    let partial_db = partial_dir.join("chat.sqlite");
    {
        let conn = rusqlite::Connection::open(&partial_db).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_chat_requests_session;
             CREATE INDEX idx_chat_requests_session
                 ON chat_requests(clowder_session_id) WHERE clowder_session_id IS NOT NULL;",
        )
        .unwrap();
    }
    assert_unchanged_rejected(
        &partial_dir,
        &partial_db,
        ChatStoreError::InvalidSchema,
        0o600,
    );

    for (name, check_clause) in [
        (
            "wrong-check-extra",
            "CHECK (status IN ('pending', 'accepted', 'failed') AND length(status) > 0)",
        ),
        (
            "wrong-check-case",
            "CHECK (status IN ('pending', 'ACCEPTED', 'failed'))",
        ),
        (
            "wrong-check-space",
            "CHECK (status IN ('pending', 'accepted ', 'failed'))",
        ),
    ] {
        let check_dir = make_state_dir(&work, name);
        let check_db = check_dir.join("chat.sqlite");
        {
            let conn = rusqlite::Connection::open(&check_db).unwrap();
            let ddl = format!(
                "CREATE TABLE chat_sessions (
                    clowder_session_id TEXT PRIMARY KEY,
                    environment_id TEXT NOT NULL,
                    instance_id TEXT NOT NULL,
                    native_session_id TEXT NOT NULL,
                    directory TEXT NOT NULL,
                    provider_id TEXT NOT NULL,
                    model_id TEXT NOT NULL,
                    variant TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    bot_memory TEXT CHECK (length(bot_memory) <= 256)
                 );
                 CREATE TABLE chat_requests (
                    request_id TEXT PRIMARY KEY,
                    clowder_session_id TEXT NOT NULL,
                    environment_id TEXT NOT NULL,
                    instance_id TEXT NOT NULL,
                    native_session_id TEXT,
                    inbox_id TEXT,
                    directory TEXT NOT NULL,
                    provider_id TEXT NOT NULL,
                    model_id TEXT NOT NULL,
                    variant TEXT NOT NULL,
                    text TEXT NOT NULL,
                    references_json TEXT NOT NULL CHECK (length(references_json) <= 32768),
                    status TEXT NOT NULL {check_clause},
                    error TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    bot_memory TEXT CHECK (length(bot_memory) <= 256)
                 );
                 CREATE INDEX idx_chat_requests_session ON chat_requests(clowder_session_id);
                 {CURRENT_AUXILIARY_SCHEMA}
                 PRAGMA user_version = 5;"
            );
            conn.execute_batch(&ddl).unwrap();
        }
        std::fs::set_permissions(&check_db, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_unchanged_rejected(&check_dir, &check_db, ChatStoreError::InvalidSchema, 0o600);
    }
}

fn make_state_dir(work: &TempDir, name: &str) -> PathBuf {
    let dir = work.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[test]
fn local_chat_state_creation_mode_and_rejection_are_safe() {
    let work = TempDir::new().unwrap();
    let fresh = make_state_dir(&work, "fresh");
    let service = ChatService::new("env_pair", effective_account(), Vec::new(), &fresh).unwrap();
    drop(service);
    let db_path = fresh.join("chat.sqlite");
    let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "new chat.sqlite must be private 0600");
    let reopened = ChatService::new("env_pair", effective_account(), Vec::new(), &fresh).unwrap();
    drop(reopened);

    let unrelated = make_state_dir(&work, "unrelated");
    let unrelated_db = unrelated.join("chat.sqlite");
    {
        let conn = rusqlite::Connection::open(&unrelated_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE keep_me (id INTEGER PRIMARY KEY, note TEXT);
             INSERT INTO keep_me (note) VALUES ('untouched');",
        )
        .unwrap();
    }
    std::fs::set_permissions(&unrelated_db, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = std::fs::read(&unrelated_db).unwrap();
    let err = ChatService::new("env_pair", effective_account(), Vec::new(), &unrelated)
        .err()
        .expect("overly permissive database must be rejected");
    assert_eq!(err, ChatStoreError::Permission);
    assert_eq!(std::fs::read(&unrelated_db).unwrap(), before);
    assert_eq!(
        std::fs::metadata(&unrelated_db)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    std::fs::set_permissions(&unrelated_db, std::fs::Permissions::from_mode(0o600)).unwrap();
    let err = ChatService::new("env_pair", effective_account(), Vec::new(), &unrelated)
        .err()
        .expect("v0 database must be rejected");
    assert_eq!(err, ChatStoreError::UnsupportedSchema);
    assert_eq!(err.category(), "chat_state_unsupported_version");
    assert_eq!(std::fs::read(&unrelated_db).unwrap(), before);

    let future = make_state_dir(&work, "future");
    let future_db = future.join("chat.sqlite");
    {
        let conn = rusqlite::Connection::open(&future_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE keep_me (id INTEGER PRIMARY KEY);
             PRAGMA user_version = 6;",
        )
        .unwrap();
    }
    std::fs::set_permissions(&future_db, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = std::fs::read(&future_db).unwrap();
    let err = ChatService::new("env_pair", effective_account(), Vec::new(), &future)
        .err()
        .expect("unknown version must be rejected");
    assert_eq!(err, ChatStoreError::UnsupportedSchema);
    assert_eq!(std::fs::read(&future_db).unwrap(), before);

    let malformed = make_state_dir(&work, "malformed");
    let malformed_db = malformed.join("chat.sqlite");
    {
        let conn = rusqlite::Connection::open(&malformed_db).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE chat_sessions (id TEXT PRIMARY KEY);
             CREATE TABLE chat_requests (id TEXT PRIMARY KEY);
             CREATE INDEX idx_chat_requests_session ON chat_requests(id);
             {CURRENT_AUXILIARY_SCHEMA}
             PRAGMA user_version = 5;",
        ))
        .unwrap();
    }
    std::fs::set_permissions(&malformed_db, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = std::fs::read(&malformed_db).unwrap();
    let err = ChatService::new("env_pair", effective_account(), Vec::new(), &malformed)
        .err()
        .expect("malformed v2 schema must be rejected");
    assert_eq!(err, ChatStoreError::InvalidSchema);
    assert_eq!(err.category(), "chat_state_invalid_schema");
    assert_eq!(std::fs::read(&malformed_db).unwrap(), before);

    let unchecked = make_state_dir(&work, "unchecked");
    let unchecked_db = unchecked.join("chat.sqlite");
    {
        let conn = rusqlite::Connection::open(&unchecked_db).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE chat_sessions (
                clowder_session_id TEXT PRIMARY KEY,
                environment_id TEXT NOT NULL,
                instance_id TEXT NOT NULL,
                native_session_id TEXT NOT NULL,
                directory TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                variant TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                bot_memory TEXT CHECK (length(bot_memory) <= 256)
             );
             CREATE TABLE chat_requests (
                request_id TEXT PRIMARY KEY,
                clowder_session_id TEXT NOT NULL,
                environment_id TEXT NOT NULL,
                instance_id TEXT NOT NULL,
                native_session_id TEXT,
                inbox_id TEXT,
                directory TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                variant TEXT NOT NULL,
                text TEXT NOT NULL,
                references_json TEXT NOT NULL CHECK (length(references_json) <= 32768),
                status TEXT NOT NULL,
                error TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                bot_memory TEXT CHECK (length(bot_memory) <= 256)
             );
             CREATE INDEX idx_chat_requests_session ON chat_requests(clowder_session_id);
             {CURRENT_AUXILIARY_SCHEMA}
             PRAGMA user_version = 5;",
        ))
        .unwrap();
    }
    std::fs::set_permissions(&unchecked_db, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = std::fs::read(&unchecked_db).unwrap();
    let err = ChatService::new("env_pair", effective_account(), Vec::new(), &unchecked)
        .err()
        .expect("missing status constraint must be rejected");
    assert_eq!(err, ChatStoreError::InvalidSchema);
    assert_eq!(std::fs::read(&unchecked_db).unwrap(), before);

    let linked = make_state_dir(&work, "linked");
    let target = work.path().join("outside-chat.sqlite");
    rusqlite::Connection::open(&target)
        .unwrap()
        .execute_batch("PRAGMA user_version = 1;")
        .unwrap();
    std::os::unix::fs::symlink(&target, linked.join("chat.sqlite")).unwrap();
    let err = ChatService::new("env_pair", effective_account(), Vec::new(), &linked)
        .err()
        .expect("symlink database must be rejected");
    assert_eq!(err, ChatStoreError::UnsafePath);
}

#[tokio::test]
async fn adapter_create_failure_does_not_break_native_session_turn_mutex() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    // Session A starts its first turn and stays active (no terminal yet).
    let req_a1 = "req_adapter_mutex_a01";
    spawn_submit(
        &chat,
        &tx,
        submit(req_a1, "clw_ses_mutex_a", &canonical, "甲第一轮"),
    );
    assert_eq!(recv_ack(&mut rx, req_a1).await["ok"], json!(true));
    let native_a = wait_native(&state_dir, "clw_ses_mutex_a").await;
    let prompts = wait_prompts(&fake, 1).await;
    let inbox_a1 = prompts[0].1.clone();
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_ma1_d",
        json!({"sessionID": native_a, "inboxID": inbox_a1}),
    ));

    // A new session B fails in create_session; the shared adapter must not be
    // evicted and session A must remain usable.
    fake.state.lock().unwrap().fail_session_create_once = true;
    let req_b = "req_adapter_mutex_b01";
    spawn_submit(
        &chat,
        &tx,
        submit(req_b, "clw_ses_mutex_b", &canonical, "乙创建失败"),
    );
    let ack_b = recv_ack(&mut rx, req_b).await;
    assert_eq!(ack_b["ok"], json!(false), "{ack_b}");
    assert_eq!(db_count(&state_dir, "chat_sessions"), 1);

    // A second turn on session A is accepted but must not send a concurrent
    // prompt while A's first turn is still waiting for its terminal.
    let req_a2 = "req_adapter_mutex_a02";
    spawn_submit(
        &chat,
        &tx,
        submit_with_allow(req_a2, "clw_ses_mutex_a", &canonical, "甲第二轮", false),
    );
    assert_eq!(recv_ack(&mut rx, req_a2).await["ok"], json!(true));
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert_eq!(
        fake.state.lock().unwrap().session_prompts.len(),
        1,
        "second turn must wait for first turn on the same native session"
    );

    // Finish first turn; then second prompt is issued and events stay attributed.
    fake.send_event(envelope(
        "session.text.ended",
        "evt_ma1_te",
        json!({"sessionID": native_a, "assistantMessageID": "msg_ma1", "ordinal": 0, "text": "甲第一轮完成"}),
    ));
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_ma1_done",
        json!({"sessionID": native_a}),
    ));
    let mut a1_events = Vec::new();
    loop {
        let frame = recv_event(&mut rx).await;
        if frame.request_id != req_a1 {
            continue;
        }
        let terminal = matches!(frame.event, ChatEventData::Terminal { .. });
        a1_events.push(frame.event);
        if terminal {
            break;
        }
    }
    assert!(matches!(
        a1_events.last(),
        Some(ChatEventData::Terminal { status, .. }) if status == "succeeded"
    ));
    assert!(a1_events.iter().any(|event| matches!(
        event,
        ChatEventData::Text { text, .. } if text == "甲第一轮完成"
    )));

    let prompts = wait_prompts(&fake, 2).await;
    assert_eq!(prompts.len(), 2);
    let inbox_a2 = prompts[1].1.clone();
    assert_eq!(prompts[1].0, native_a);
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_ma2_d",
        json!({"sessionID": native_a, "inboxID": inbox_a2}),
    ));
    fake.send_event(envelope(
        "session.text.ended",
        "evt_ma2_te",
        json!({"sessionID": native_a, "assistantMessageID": "msg_ma2", "ordinal": 0, "text": "甲第二轮完成"}),
    ));
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_ma2_done",
        json!({"sessionID": native_a}),
    ));
    let mut a2_events = Vec::new();
    loop {
        let frame = recv_event(&mut rx).await;
        if frame.request_id != req_a2 {
            continue;
        }
        let terminal = matches!(frame.event, ChatEventData::Terminal { .. });
        a2_events.push(frame.event);
        if terminal {
            break;
        }
    }
    assert!(a2_events.iter().any(|event| matches!(
        event,
        ChatEventData::Text { text, .. } if text == "甲第二轮完成"
    )));
    assert!(a2_events.iter().all(|event| match event {
        ChatEventData::Text { text, .. } => !text.contains("甲第一轮"),
        _ => true,
    }));
    assert_eq!(fake.state.lock().unwrap().sessions.len(), 1);
}

#[test]
fn local_chat_state_rejects_wal_sidecars_before_creating_main_database() {
    let work = TempDir::new().unwrap();
    for (name, suffix) in [("only-wal", "-wal"), ("only-shm", "-shm")] {
        let dir = make_state_dir(&work, name);
        let sidecar = PathBuf::from(format!("{}{}", dir.join("chat.sqlite").display(), suffix));
        std::fs::write(&sidecar, b"sidecar-bytes").unwrap();
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = std::fs::read(&sidecar).unwrap();
        let err = ChatService::new("env_pair", effective_account(), Vec::new(), &dir)
            .err()
            .expect("existing WAL sidecar must reject even without main database");
        assert_eq!(err, ChatStoreError::WalUnsupported);
        assert_eq!(err.category(), "chat_state_wal_unsupported");
        assert!(
            !dir.join("chat.sqlite").exists(),
            "main database must not be created when sidecar exists"
        );
        assert_eq!(std::fs::read(&sidecar).unwrap(), before);
        assert_eq!(
            std::fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    // Symlinked sidecar is also rejected without following or modifying it.
    let dir = make_state_dir(&work, "symlink-wal");
    let target = work.path().join("sidecar-target");
    std::fs::write(&target, b"target-bytes").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link = dir.join("chat.sqlite-wal");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let target_before = std::fs::read(&target).unwrap();
    let err = ChatService::new("env_pair", effective_account(), Vec::new(), &dir)
        .err()
        .expect("symlinked WAL sidecar must be rejected");
    assert_eq!(err, ChatStoreError::WalUnsupported);
    assert!(!dir.join("chat.sqlite").exists());
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(&target).unwrap(), target_before);
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[tokio::test]
async fn first_create_rechecks_directory_after_adapter_launch_rejects_symlink_swap() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let state_dir = make_state_dir(&work, "state");
    let dir_a = work.path().join("project-a");
    let dir_b = work.path().join("project-b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let canonical_a = std::fs::canonicalize(&dir_a).unwrap();
    let started = work.path().join("launch-started");
    let release = work.path().join("launch-release");
    let binary = work.path().join("blocking-opencode.sh");
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\necho started > '{}'\nwhile [ ! -f '{}' ]; do sleep 0.02; done\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
            started.display(),
            release.display(),
            fake.base_url()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let definitions = vec![InstanceDef {
        id: "opencode-work".into(),
        tool: "opencode".into(),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        binary,
        root: work.path().join("instance-root"),
        allowed_directories: vec![work.path().to_path_buf()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(effective_account()),
    }];
    let chat = Arc::new(
        ChatService::new("env_pair", effective_account(), definitions, &state_dir).unwrap(),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_dir_launch_swap_1";
    spawn_submit(
        &chat,
        &tx,
        submit(req, "clw_ses_dir_swap", &canonical_a, "目录切换"),
    );
    for _ in 0..200 {
        if started.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(started.exists(), "adapter launch must have started");
    // Replace A with a symlink to another allowed directory B while launch waits.
    std::fs::remove_dir(&dir_a).unwrap();
    std::os::unix::fs::symlink(&dir_b, &dir_a).unwrap();
    std::fs::write(&release, b"go").unwrap();
    let ack = recv_ack(&mut rx, req).await;
    assert_eq!(ack["ok"], json!(false), "{ack}");
    assert_eq!(ack["error"], json!("invalid_directory"));
    tokio::time::sleep(Duration::from_millis(80)).await;
    let requests = fake.requests();
    assert!(
        requests
            .iter()
            .all(|(method, path, _)| { !(method == "POST" && path == "/api/session") }),
        "must not create native session for swapped directory: {requests:?}"
    );
    assert!(prompt_count(&fake) == 0);
    assert_eq!(db_count(&state_dir, "chat_sessions"), 0);
    let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
    let status: String = db
        .query_row(
            "SELECT status FROM chat_requests WHERE request_id = ?1",
            [req],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(std::fs::read_dir(&dir_b).unwrap().count(), 0);
}

fn prompt_count(fake: &FakeHandle) -> usize {
    fake.state.lock().unwrap().session_prompts.len()
}

#[tokio::test]
async fn continuation_adopt_session_rejects_symlink_swap_without_prompting_new_directory() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let first = "req_dir_adopt_first_1";
    spawn_submit(
        &chat,
        &tx,
        submit(first, "clw_ses_adopt_swap", &canonical, "首轮"),
    );
    assert_eq!(recv_ack(&mut rx, first).await["ok"], json!(true));
    let native = wait_native(&state_dir, "clw_ses_adopt_swap").await;
    let prompts = wait_prompts(&fake, 1).await;
    let inbox = prompts[0].1.clone();
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_as_d",
        json!({"sessionID": native, "inboxID": inbox}),
    ));
    // First turn remains active; second continuation passes initial directory
    // validation, receives ACK and blocks on the native session turn lock.
    let second = "req_dir_adopt_second";
    spawn_submit(
        &chat,
        &tx,
        submit_with_allow(second, "clw_ses_adopt_swap", &canonical, "续聊", false),
    );
    assert_eq!(recv_ack(&mut rx, second).await["ok"], json!(true));
    let other = work.path().join("other-allowed");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::remove_dir(&canonical).unwrap();
    std::os::unix::fs::symlink(&other, &canonical).unwrap();
    // Finish first turn; second reaches adopt_session and must fail binding.
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_as_done",
        json!({"sessionID": native}),
    ));
    let mut first_terminal = false;
    let mut second_terminal = None;
    for _ in 0..30 {
        let frame = recv_event(&mut rx).await;
        if frame.request_id == first && matches!(frame.event, ChatEventData::Terminal { .. }) {
            first_terminal = true;
        }
        if frame.request_id == second
            && let ChatEventData::Terminal { status, error } = frame.event
        {
            second_terminal = Some((status, error));
        }
        if first_terminal && second_terminal.is_some() {
            break;
        }
    }
    assert!(first_terminal);
    let (status, error) = second_terminal.expect("terminal after binding rejection");
    assert_eq!(status, "failed");
    assert_eq!(error.as_deref(), Some("session_binding_changed"));
    assert_eq!(
        prompt_count(&fake),
        1,
        "must not send prompt into swapped directory"
    );
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path == "/api/session")
            .count(),
        1
    );
    assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
}

#[tokio::test]
async fn adapter_launches_are_serialized_per_key_and_parallel_across_keys() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let state_dir = make_state_dir(&work, "state");
    let make_binary = |name: &str| -> (PathBuf, PathBuf, PathBuf) {
        let started = work.path().join(format!("{name}-started"));
        let release = work.path().join(format!("{name}-release"));
        let script = work.path().join(format!("{name}.sh"));
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho started >> '{}'\nwhile [ ! -f '{}' ]; do sleep 0.02; done\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
                started.display(),
                release.display(),
                fake.base_url()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (script, started, release)
    };
    let (bin_a, started_a, release_a) = make_binary("inst-a");
    let (bin_b, started_b, release_b) = make_binary("inst-b");
    let definitions = vec![
        InstanceDef {
            id: "inst-a".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: bin_a,
            root: work.path().join("root-a"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        },
        InstanceDef {
            id: "inst-b".into(),
            tool: "opencode".into(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            binary: bin_b,
            root: work.path().join("root-b"),
            allowed_directories: vec![work.path().to_path_buf()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(effective_account()),
        },
    ];
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let canonical = std::fs::canonicalize(&project).unwrap();
    let chat = Arc::new(
        ChatService::new("env_pair", effective_account(), definitions, &state_dir).unwrap(),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let make = |req: &str, session: &str, instance: &str| {
        let mut submit = submit(req, session, &canonical, "并行启动");
        submit.instance_id = instance.into();
        submit
    };
    spawn_submit(&chat, &tx, make("req_parallel_launch1", "clw_la", "inst-a"));
    wait_launch_marker(&started_a, 1).await;
    // A second session on the same adapter key must wait for the same launch
    // and later reuse the launched adapter instead of starting another process.
    spawn_submit(
        &chat,
        &tx,
        make("req_parallel_launch2", "clw_la2", "inst-a"),
    );
    spawn_submit(&chat, &tx, make("req_parallel_launch3", "clw_lb", "inst-b"));
    wait_launch_marker(&started_b, 1).await;
    assert_eq!(
        std::fs::read_to_string(&started_a).unwrap().lines().count(),
        1,
        "same adapter key must not launch twice"
    );
    std::fs::write(&release_a, b"go").unwrap();
    std::fs::write(&release_b, b"go").unwrap();
    let acks = recv_acks_for(
        &mut rx,
        &[
            "req_parallel_launch1",
            "req_parallel_launch2",
            "req_parallel_launch3",
        ],
    )
    .await;
    for request_id in [
        "req_parallel_launch1",
        "req_parallel_launch2",
        "req_parallel_launch3",
    ] {
        assert_eq!(acks[request_id]["ok"], json!(true), "{}", acks[request_id]);
    }
    let prompts = wait_prompts(&fake, 3).await;
    assert_eq!(prompts.len(), 3);
    assert_eq!(
        std::fs::read_to_string(&started_a).unwrap().lines().count(),
        1,
        "same adapter key must be reused"
    );
}

#[tokio::test]
async fn oversized_final_text_reports_incomplete_instead_of_sending_unusable_frame() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_oversize_00000001";
    spawn_submit(
        &chat,
        &tx,
        submit(req, "clw_ses_limit", &canonical, "长回复"),
    );
    assert_eq!(recv_ack(&mut rx, req).await["ok"], json!(true));
    let native = wait_native(&state_dir, "clw_ses_limit").await;
    let prompts = wait_prompts(&fake, 1).await;
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_delivery",
        json!({"sessionID":native,"inboxID":prompts[0].1}),
    ));
    fake.send_event(envelope(
        "session.text.ended", "evt_long",
        json!({"sessionID":native,"assistantMessageID":"msg_long","ordinal":0,"text":"x".repeat(512*1024+1)}),
    ));
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_done",
        json!({"sessionID":native}),
    ));
    loop {
        let frame = recv_event(&mut rx).await;
        assert_eq!(frame.request_id, req);
        match frame.event {
            ChatEventData::Status { .. } => continue,
            ChatEventData::Terminal { status, error } => {
                assert_eq!(status, "incomplete");
                assert_eq!(error.as_deref(), Some("stream_error"));
                break;
            }
            _ => panic!("unexpected content for oversized reply"),
        }
    }

    // The failed send path must still release the active turn so the same
    // session can accept another prompt.
    let req2 = "req_oversize_00000002";
    spawn_submit(
        &chat,
        &tx,
        submit(req2, "clw_ses_limit", &canonical, "第二轮正常回复"),
    );
    let ack2 = recv_ack(&mut rx, req2).await;
    assert_eq!(ack2["ok"], json!(true), "{ack2}");
    let prompts = wait_prompts(&fake, 2).await;
    let inbox2 = prompts[1].1.clone();
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_delivery_2",
        json!({"sessionID": native, "inboxID": inbox2}),
    ));
    fake.send_event(envelope(
        "session.text.ended",
        "evt_second_text",
        json!({"sessionID": native, "assistantMessageID": "msg_second", "ordinal": 0, "text": "第二轮成功"}),
    ));
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_done_2",
        json!({"sessionID": native}),
    ));
    let mut second_text = None;
    loop {
        let frame = recv_event(&mut rx).await;
        if frame.request_id != req2 {
            continue;
        }
        match frame.event {
            ChatEventData::Status { .. } | ChatEventData::Delta { .. } => continue,
            ChatEventData::Text { text, .. } => second_text = Some(text),
            ChatEventData::Terminal { status, error } => {
                assert_eq!(status, "succeeded");
                assert_eq!(error, None);
                break;
            }
            _ => continue,
        }
    }
    assert_eq!(second_text.as_deref(), Some("第二轮成功"));
}

#[tokio::test]
async fn running_status_send_failure_releases_active_turn_for_same_session() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let req = "req_running_fail_0001";
    let req2 = "req_running_fail_0002";

    // With the durable outbound buffer, dropping the live reply endpoint only
    // creates a socket gap and the event stays buffered; send_event still
    // returns true because persistence succeeded. Force the exact StoreStopped
    // outcome that makes send_event(Status) return false for only the first
    // request so the running-status failure branch is exercised deterministically.
    {
        let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
        db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER fail_first_turn_outbound
             BEFORE INSERT ON chat_outbound_events
             WHEN NEW.request_id = '{req}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected outbound store failure');
             END;"
        ))
        .unwrap();
    }

    let (tx1, mut rx1) = mpsc::unbounded_channel();
    spawn_submit(
        &chat,
        &tx1,
        submit(
            req,
            "clw_ses_running_fail",
            &canonical,
            "第一轮 running 发送失败",
        ),
    );
    assert_eq!(recv_ack(&mut rx1, req).await["ok"], json!(true));
    let native = wait_native(&state_dir, "clw_ses_running_fail").await;
    let prompts = wait_prompts(&fake, 1).await;
    assert_eq!(prompts[0].0, native);
    // Drop the first reply endpoint to mirror the original scenario; the
    // trigger above is what fails the running-status send. ActiveTurn must
    // still release so the same session can submit again.
    drop(rx1);

    let (tx2, mut rx2) = mpsc::unbounded_channel();
    chat.attach_outbound(tx2.clone());
    spawn_submit(
        &chat,
        &tx2,
        submit(req2, "clw_ses_running_fail", &canonical, "第二轮正常回复"),
    );
    let ack2 = recv_ack(&mut rx2, req2).await;
    assert_eq!(ack2["ok"], json!(true), "{ack2}");
    let prompts = wait_prompts(&fake, 2).await;
    assert_eq!(prompts[1].0, native);
    let inbox2 = prompts[1].1.clone();
    fake.send_event(envelope(
        "session.inbox.delivered",
        "evt_running_fail_delivery_2",
        json!({"sessionID": native, "inboxID": inbox2}),
    ));
    fake.send_event(envelope(
        "session.text.ended",
        "evt_running_fail_text_2",
        json!({"sessionID": native, "assistantMessageID": "msg_running_fail_2", "ordinal": 0, "text": "第二轮成功"}),
    ));
    fake.send_event(envelope(
        "session.execution.succeeded",
        "evt_running_fail_done_2",
        json!({"sessionID": native}),
    ));
    let mut second_text = None;
    loop {
        let frame = recv_event(&mut rx2).await;
        if frame.request_id != req2 {
            continue;
        }
        match frame.event {
            ChatEventData::Status { .. } | ChatEventData::Delta { .. } => continue,
            ChatEventData::Text { text, .. } => second_text = Some(text),
            ChatEventData::Terminal { status, error } => {
                assert_eq!(status, "succeeded");
                assert_eq!(error, None);
                break;
            }
            _ => continue,
        }
    }
    assert_eq!(second_text.as_deref(), Some("第二轮成功"));
}

fn pid_reaped(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state == "Z" || state == "X"),
    }
}

async fn wait_pid_reaped(pid: u32, what: &str) {
    for _ in 0..400 {
        if pid_reaped(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what}: pid {pid} was not reaped");
}

async fn wait_pid_file(path: &Path, what: &str) -> u32 {
    for _ in 0..400 {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what}: pid file timeout");
}

async fn recv_terminal(rx: &mut UnboundedReceiver<Message>, request_id: &str) -> Value {
    loop {
        let frame = recv_event(rx).await;
        if frame.request_id == request_id
            && let ChatEventData::Terminal { status, error } = frame.event
        {
            return json!({"status": status, "error": error});
        }
    }
}

async fn recv_stop_acks_and_terminal(
    rx: &mut UnboundedReceiver<Message>,
    request_id: &str,
    count: usize,
) -> (Vec<Value>, Value) {
    let mut acks = Vec::new();
    let mut terminal = None;
    while acks.len() < count || terminal.is_none() {
        let value = recv_frame(rx).await;
        if value["type"] == json!(CHAT_STOP_ACK_TYPE) {
            acks.push(value);
        } else if value["type"] == json!(CHAT_EVENT_TYPE)
            && value["request_id"] == json!(request_id)
            && let Ok(ChatEventData::Terminal { status, error }) =
                serde_json::from_value(value["event"].clone())
        {
            assert!(terminal.is_none(), "duplicate terminal");
            terminal = Some(json!({"status": status, "error": error}));
        }
    }
    (acks, terminal.expect("terminal"))
}

#[path = "support/prebuilt_codex.rs"]
mod prebuilt_codex;

#[tokio::test]
async fn codex_stopped_stdin_turn_start_chat_converges_stop_concurrent_and_next_session_recovers() {
    codex_stall(false, false).await;
}
#[tokio::test]
async fn codex_opened_turn_missing_terminal_does_not_stall_runtime() {
    codex_stall(true, false).await;
}
#[tokio::test]
async fn codex_partial_prompt_recovers_original_session() {
    codex_stall(false, true).await;
}
async fn codex_stall(opened: bool, retry: bool) {
    let work = TempDir::new().unwrap();
    let state_dir = work.path().join("codex-state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = std::fs::canonicalize(&project).unwrap();
    let root = work.path().join("codex-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let auth = work.path().join("auth.json");
    std::fs::write(&auth, "{\"token\":\"fixture\"}").unwrap();
    let auth = std::fs::canonicalize(&auth).unwrap();
    let launch_log = work.path().join("codex-chat-launch.log");
    let script = work.path().join("codex-chat-stopped.py");
    std::fs::write(
        &script,
        format!(
            r#"#!/usr/bin/python3
import fcntl, json, os, sys, time
if '--version' in sys.argv:
    print('codex-cli 0.179.0', flush=True)
    sys.exit(0)
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
LOG = {log:?}
with open(LOG, 'a', encoding='utf-8') as handle:
    handle.write(str(os.getpid()) + '\n')
with open(LOG, encoding='utf-8') as handle:
    launch = sum(1 for line in handle if line.strip())
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'codexHome': os.environ.get('CODEX_HOME', '')}}}})
    elif method == 'initialized':
        continue
    elif method == 'model/list':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'data': [{{'id': 'gpt-5', 'displayName': 'GPT-5', 'isDefault': True, 'hidden': False, 'defaultReasoningEffort': 'high', 'supportedReasoningEfforts': [{{'reasoningEffort': 'high'}}]}}]}}}})
    elif method == 'thread/resume':
        assert message['params']['threadId']=='thr_native_chat_stop'
        open(LOG+'.resumed','w').close()
        send({{'id':mid,'result':{{'thread':{{'id':'thr_native_chat_stop'}},'cwd':{cwd:?},'model':'gpt-5'}}}})
    elif method == 'thread/start':
        params = message.get('params', {{}})
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'thread': {{'id': 'thr_native_chat_stop', 'historyMode': 'paginated', 'ephemeral': False}}, 'model': params.get('model'), 'cwd': params.get('cwd'), 'approvalPolicy': 'on-request', 'sandbox': {{'type': 'readOnly', 'networkAccess': False}}}}}})
        if launch == 1 and not {opened}:
            break
    elif method == 'turn/start':
        turn_id = 'turn_native_1'
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'turn': {{'id': turn_id}}}}}})
        send({{'jsonrpc': '2.0', 'method': 'turn/started', 'params': {{'threadId': 'thr_native_chat_stop', 'turn': {{'id': turn_id}}}}}})
        if launch == 1:
            import signal
            signal.signal(signal.SIGTERM,signal.SIG_IGN)
            open(LOG+'.opened','w').close()
            break
        send({{'jsonrpc': '2.0', 'method': 'turn/completed', 'params': {{'threadId': 'thr_native_chat_stop', 'turn': {{'id': turn_id, 'status': 'completed'}}}}}})
    elif mid is not None:
        send({{'jsonrpc': '2.0', 'id': mid, 'error': {{'code': -32601, 'message': 'unknown'}}}})
if launch == 1:
    time.sleep(120)
"#,
            cwd=project.to_str().unwrap(),opened=if opened{"True"}else{"False"}, log = launch_log.display().to_string()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let script = std::fs::canonicalize(&script).unwrap();
    let def = InstanceDef {
        id: "codex-chat-stopped".into(),
        tool: "codex".into(),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: vec![ConfigSource {
            kind: ConfigSourceKind::CodexAuthReadOnlyMount,
            path: Some(auth),
            endpoint: None,
        }],
        binary: script,
        root,
        allowed_directories: vec![std::fs::canonicalize(work.path()).unwrap()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(effective_account()),
    };
    let mut chat = ChatService::new(
        "env_pair",
        effective_account(),
        vec![def.clone()],
        &state_dir,
    )
    .unwrap()
    .with_turn_timeout(Duration::from_millis(600));
    let (retiring, retirement) = tokio::sync::oneshot::channel();
    if opened {
        let mut config = CodexInstanceConfig::new(
            def.id,
            def.binary,
            &def.root,
            def.root.join("sessions/opened"),
            def.allowed_directories,
            def.config_sources[0].path.clone(),
        );
        config.persistent_session = true;
        let adapter = CodexAdapter::launch(config).await.unwrap();
        let owned_pid = adapter.child_pid().expect("live Codex child");
        // A queued terminal does not order the receiver before the cleanup worker.
        // Hold only this adapter's retirement until the runtime observes both.
        adapter.set_retire_test_hook(move || {
            let (release, wait) = std::sync::mpsc::channel();
            if retiring.send((owned_pid, release)).is_ok() {
                let _ = wait.recv_timeout(Duration::from_secs(2));
            }
        });
        chat = chat.with_adapter_registry(prebuilt_codex::registry(adapter));
    }
    let chat = Arc::new(chat);
    chat.set_instance_adapter_capabilities(
        "codex-chat-stopped",
        AdapterCapabilities {
            supports_interrupt: true,
            ..AdapterCapabilities::default()
        },
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_codex_chat_stop_1";
    let session = "clw_ses_codex_stop";
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: req.into(),
        session_id: session.into(),
        environment_id: "env_pair".into(),
        instance_id: "codex-chat-stopped".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(effective_account()),
        allow_create_session: true,
        provider_id: "codex".into(),
        model_id: "gpt-5".into(),
        variant: "default".into(),
        text: "x".repeat(16384),
        references: Vec::new(),
    };
    let task = tokio::spawn(Arc::clone(&chat).handle_submit(submit, tx.clone()));
    let ack = recv_frame(&mut rx).await;
    assert_eq!(ack["type"], CHAT_ACK_TYPE, "{ack}");
    assert_eq!(ack["request_id"], req, "{ack}");
    assert_eq!(ack["ok"], json!(true), "{ack}");
    let pid = wait_pid_file(&launch_log, "codex chat launch pid").await;
    if opened {
        let start = std::time::Instant::now();
        let (owned_pid, release) = timeout(Duration::from_secs(2), async {
            let running = recv_event(&mut rx).await;
            assert_eq!(running.request_id, req);
            assert!(
                matches!(running.event, ChatEventData::Status { status } if status == "running")
            );
            assert!(!pid_reaped(pid));
            let terminal = recv_terminal(&mut rx, req).await;
            assert_eq!(terminal["status"], "incomplete", "{terminal}");
            assert_eq!(terminal["error"], "timeout", "{terminal}");
            task.await.expect("submit finished while cleanup is paused");
            retirement.await.expect("cleanup started")
        })
        .await
        .expect("terminal delivery and retirement");
        assert_eq!(pid, owned_pid);
        assert!(work.path().join("codex-chat-launch.log.opened").exists());
        assert!(
            start.elapsed() < Duration::from_millis(1400),
            "finish blocked runtime for {:?}",
            start.elapsed()
        );
        assert!(!pid_reaped(pid));
        release.send(()).expect("cleanup still paused");
        chat.shutdown().await;
        wait_pid_reaped(pid, "opened codex").await;
        assert!(!Path::new(&format!("/proc/{pid}")).try_exists().unwrap());
        assert!(rx.is_empty(), "unexpected frame after timeout terminal");
        return;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!pid_reaped(pid));
    let stop = ChatStop {
        message_type: "chat_stop".into(),
        request_id: req.into(),
        session_id: session.into(),
        environment_id: "env_pair".into(),
        connection_generation: 1,
        expected_system_account: effective_account(),
    };
    let stop_one = tokio::spawn({
        let chat = Arc::clone(&chat);
        let replies = tx.clone();
        let stop = stop.clone();
        async move { chat.handle_stop(stop, replies).await }
    });
    let stop_two = tokio::spawn({
        let chat = Arc::clone(&chat);
        let replies = tx.clone();
        let stop = stop.clone();
        async move { chat.handle_stop(stop, replies).await }
    });
    let (acks, terminal) = timeout(
        Duration::from_secs(3),
        recv_stop_acks_and_terminal(&mut rx, req, 2),
    )
    .await
    .expect("concurrent stop acknowledgements and terminal must converge");
    assert_eq!(acks.len(), 2);
    for ack in &acks {
        assert_eq!(ack["request_id"], json!(req));
        assert_eq!(ack["ok"], false, "{ack}");
        assert_eq!(ack["outcome"], "failed", "{ack}");
    }
    assert_eq!(terminal["status"], json!("incomplete"), "{terminal}");
    assert_eq!(terminal["error"], json!("timeout"), "{terminal}");
    stop_one.await.unwrap();
    stop_two.await.unwrap();
    wait_pid_reaped(pid, "first codex chat stopped-reader process").await;

    let second_req = "req_codex_chat_stop_2";
    let second_session = if retry {
        session
    } else {
        "clw_ses_codex_recover"
    };
    let second = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: second_req.into(),
        session_id: second_session.into(),
        environment_id: "env_pair".into(),
        instance_id: "codex-chat-stopped".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(effective_account()),
        allow_create_session: true,
        provider_id: "codex".into(),
        model_id: "gpt-5".into(),
        variant: "default".into(),
        text: "second session".into(),
        references: Vec::new(),
    };
    spawn_submit(&chat, &tx, second);
    let second_ack = recv_ack(&mut rx, second_req).await;
    assert_eq!(second_ack["ok"], json!(true), "{second_ack}");
    let second_terminal = timeout(Duration::from_secs(5), recv_terminal(&mut rx, second_req))
        .await
        .expect("recovered second session terminal");
    assert_eq!(
        second_terminal["status"],
        json!("succeeded"),
        "{second_terminal}"
    );
    if retry {
        assert!(work.path().join("codex-chat-launch.log.resumed").exists());
    }
    let launches = std::fs::read_to_string(&launch_log)
        .unwrap()
        .lines()
        .count();
    assert_eq!(launches, 2, "next session did not relaunch fresh adapter");
    let latest_pid: u32 = std::fs::read_to_string(&launch_log)
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    chat.shutdown().await;
    wait_pid_reaped(latest_pid, "second codex chat process").await;
}

#[tokio::test]
async fn hermes_stopped_stdin_prompt_chat_converges_stop_concurrent_and_next_session_recovers() {
    hermes_stall("prompt", false).await;
}
#[tokio::test]
async fn hermes_prompt_timeout_sweeps_gateway_and_recovers_original_session() {
    hermes_stall("prompt", true).await;
}
#[tokio::test]
async fn hermes_immediate_retry_waits_for_previous_gateway_before_launch() {
    hermes_stall("immediate", true).await;
}
#[tokio::test]
async fn hermes_reverse_request_during_load_cannot_stall_stops() {
    hermes_stall("reverse", true).await;
}
#[tokio::test]
async fn hermes_ready_stops_converge_after_normal_terminal_with_full_pipe() {
    hermes_stall("ready", true).await;
}
async fn hermes_stall(mode: &str, retry: bool) {
    let work = TempDir::new().unwrap();
    let state_dir = work.path().join("hermes-state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = std::fs::canonicalize(&project).unwrap();
    let root = work.path().join("hermes-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let config_dir = work.path().join("config-source");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config_source = config_dir.join("config.yaml");
    std::fs::write(
        &config_source,
        "model:\n  provider: custom\n  base_url: http://127.0.0.1:9\n  api_key: test-placeholder\n  default: fake-model\n",
    )
    .unwrap();
    let config_source = std::fs::canonicalize(&config_source).unwrap();
    let installs_dir = work.path().join("installs-source");
    let installs_source = installs_dir.join("installs");
    std::fs::create_dir_all(&installs_source).unwrap();
    let installs_source = std::fs::canonicalize(&installs_source).unwrap();
    let launch_log = work.path().join("hermes-chat-launch.log");
    let script = work.path().join("hermes-chat-stopped.py");
    std::fs::write(
        &script,
        format!(
            r#"#!/usr/bin/python3
import fcntl, json, os, sys, time
try:
    fcntl.fcntl(0, 1031, 4096)
except Exception:
    pass
LOG = {log:?}
with open(LOG, 'a', encoding='utf-8') as handle:
    handle.write(str(os.getpid()) + '\n')
with open(LOG, encoding='utf-8') as handle:
    launch = sum(1 for line in handle if line.strip())
if launch==2 and {mode:?}=='immediate':
    # Relaunch must wait for the old home sweep, even on immediate retry.
    for path in (LOG, LOG+'.gateway'):
        pid=open(path).readline().strip()
        try:
            assert open('/proc/'+pid+'/stat').read().split()[2]=='Z'
        except FileNotFoundError:
            pass
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
for line in sys.stdin:
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get('method')
    mid = message.get('id')
    if method == 'initialize':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{
            'protocolVersion': 1,
            'agentInfo': {{'name': 'fake-hermes', 'version': '1.0.0'}},
            'agentCapabilities': {{'loadSession': True}},
            'authMethods': [],
        }}}})
    elif method == 'initialized':
        continue
    elif method == 'session/new':
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{
            'sessionId': 'fake-native-session',
            'models': {{'currentModelId': 'fake-model', 'availableModels': [{{'modelId': 'fake-model', 'name': 'Fake'}}]}},
            'configOptions': [],
        }}}})
    elif method == 'session/list':
        send({{'jsonrpc':'2.0','id':mid,'result':{{'sessions':[{{'sessionId':'fake-native-session','cwd':{cwd:?}}}]}}}})
    elif method == 'session/load':
        if launch==1:
            import subprocess
            gateway=subprocess.Popen(['sleep','12'],start_new_session=True,stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            open(LOG+'.home','w').write(os.environ['HERMES_HOME'])
            open(LOG+'.gateway','w').write(str(gateway.pid))
            if {mode:?}=='reverse':
                send({{'jsonrpc':'2.0','method':'unknown','id':'r'*8192}})
                break
        elif message['params']['sessionId']=='fake-native-session':
            open(LOG+'.loaded','w').close()
            for kind in ('user_message_chunk','agent_message_chunk'):
                update={{'sessionUpdate':kind,'content':{{'type':'text','text':'prior'}}}}
                send({{'jsonrpc':'2.0','method':'session/update','params':{{'sessionId':'fake-native-session','update':update}}}})
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'sessionId': 'fake-native-session'}}}})
        if launch == 1 and {mode:?}!='ready':
            break
    elif method == 'session/prompt':
        if launch==1:
            fd=os.open('/proc/self/fd/0',os.O_WRONLY|os.O_NONBLOCK)
            assert os.write(fd,b'p'*4096)==4096
            os.close(fd)
            open(LOG+'.full','w').close()
            while not os.path.exists(LOG+'.complete'):
                time.sleep(0.005)
        send({{'jsonrpc': '2.0', 'id': mid, 'result': {{'stopReason': 'end_turn'}}}})
        if launch==1: break
    elif method == 'session/cancel':
        continue
    elif mid is not None:
        send({{'jsonrpc': '2.0', 'id': mid, 'error': {{'code': -32601, 'message': 'unknown'}}}})
if launch == 1:
    time.sleep(120)
"#,
            cwd=project.to_str().unwrap(),log = launch_log.display().to_string()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let script = std::fs::canonicalize(&script).unwrap();
    let def = InstanceDef {
        id: "hermes-chat-stopped".into(),
        tool: "hermes".into(),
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
                path: Some(installs_source),
                endpoint: None,
            },
            ConfigSource {
                kind: ConfigSourceKind::CredentialBrokerLoopback,
                path: None,
                endpoint: Some("http://127.0.0.1:9".into()),
            },
        ],
        binary: script,
        root,
        allowed_directories: vec![std::fs::canonicalize(work.path()).unwrap()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(effective_account()),
    };
    let chat = Arc::new(
        ChatService::new("env_pair", effective_account(), vec![def], &state_dir)
            .unwrap()
            .with_turn_timeout(Duration::from_millis(600)),
    );
    chat.set_instance_adapter_capabilities(
        "hermes-chat-stopped",
        AdapterCapabilities {
            supports_interrupt: true,
            ..AdapterCapabilities::default()
        },
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let req = "req_hermes_chat_stop_1";
    let session = "clw_ses_hermes_stop";
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: req.into(),
        session_id: session.into(),
        environment_id: "env_pair".into(),
        instance_id: "hermes-chat-stopped".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(effective_account()),
        allow_create_session: true,
        provider_id: "hermes".into(),
        model_id: "fake-model".into(),
        variant: "default".into(),
        text: "x".repeat(16384),
        references: Vec::new(),
    };
    spawn_submit(&chat, &tx, submit);
    let ack = recv_ack(&mut rx, req).await;
    assert_eq!(ack["ok"], json!(true), "{ack}");
    let pid = wait_pid_file(&launch_log, "hermes chat launch pid").await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!pid_reaped(pid));
    let gateway = wait_pid_file(
        &work.path().join("hermes-chat-launch.log.gateway"),
        "gateway",
    )
    .await;
    if mode == "ready" {
        timeout(Duration::from_secs(1), async {
            while !work.path().join("hermes-chat-launch.log.full").exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    let stop = ChatStop {
        message_type: "chat_stop".into(),
        request_id: req.into(),
        session_id: session.into(),
        environment_id: "env_pair".into(),
        connection_generation: 1,
        expected_system_account: effective_account(),
    };
    let stop_one = tokio::spawn({
        let chat = Arc::clone(&chat);
        let replies = tx.clone();
        let stop = stop.clone();
        async move { chat.handle_stop(stop, replies).await }
    });
    let stop_two = tokio::spawn({
        let chat = Arc::clone(&chat);
        let replies = tx.clone();
        let stop = stop.clone();
        async move { chat.handle_stop(stop, replies).await }
    });
    if mode == "ready" {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!stop_one.is_finished() && !stop_two.is_finished());
        std::fs::write(work.path().join("hermes-chat-launch.log.complete"), "done").unwrap();
    }
    let (acks, terminal) = timeout(
        Duration::from_secs(3),
        recv_stop_acks_and_terminal(&mut rx, req, 2),
    )
    .await
    .expect("concurrent stop acknowledgements and terminal must converge");
    assert_eq!(acks.len(), 2);
    for ack in &acks {
        assert_eq!(ack["request_id"], json!(req));
        assert_eq!(ack["ok"], false, "{ack}");
        assert_eq!(ack["outcome"], "failed", "{ack}");
    }
    if mode == "ready" {
        assert_eq!(terminal["status"], "succeeded", "{terminal}");
    } else {
        assert_eq!(terminal["status"], json!("incomplete"), "{terminal}");
        assert_eq!(terminal["error"], json!("timeout"), "{terminal}");
    }
    stop_one.await.unwrap();
    stop_two.await.unwrap();
    let check_cleanup = async {
        wait_pid_reaped(pid, "first hermes chat stopped-reader process").await;

        wait_pid_reaped(gateway, "isolated Hermes gateway").await;
        let home =
            std::fs::read_to_string(work.path().join("hermes-chat-launch.log.home")).unwrap();
        assert!(clowder_daemon::acp::find_hermes_home_processes(Path::new(&home)).is_empty());
    };
    tokio::pin!(check_cleanup);
    if mode != "immediate" {
        check_cleanup.as_mut().await;
    }
    assert!(rx.try_recv().is_err());
    let second_req = "req_hermes_chat_stop_2";
    let second_session = if retry {
        session
    } else {
        "clw_ses_hermes_recover"
    };
    let second = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: second_req.into(),
        session_id: second_session.into(),
        environment_id: "env_pair".into(),
        instance_id: "hermes-chat-stopped".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(effective_account()),
        allow_create_session: true,
        provider_id: "hermes".into(),
        model_id: "fake-model".into(),
        variant: "default".into(),
        text: "second session".into(),
        references: Vec::new(),
    };
    spawn_submit(&chat, &tx, second);
    let second_ack = recv_ack(&mut rx, second_req).await;
    assert_eq!(second_ack["ok"], json!(true), "{second_ack}");
    let second_terminal = timeout(Duration::from_secs(5), recv_terminal(&mut rx, second_req))
        .await
        .expect("recovered second Hermes session terminal");
    assert_eq!(
        second_terminal["status"],
        json!("succeeded"),
        "{second_terminal}"
    );
    if retry {
        assert!(work.path().join("hermes-chat-launch.log.loaded").exists());
    }
    let launches = std::fs::read_to_string(&launch_log)
        .unwrap()
        .lines()
        .count();
    assert_eq!(
        launches, 2,
        "next Hermes session did not relaunch fresh adapter"
    );
    let latest_pid: u32 = std::fs::read_to_string(&launch_log)
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    chat.shutdown().await;
    wait_pid_reaped(latest_pid, "second hermes chat process").await;
    if mode == "immediate" {
        check_cleanup.await;
    }
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn invalid_bot_prompt_or_unsupported_memory_rejected_before_native_session() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    for (i, (prompt, error)) in [
        ("x\0y".to_owned(), "invalid_request"),
        ("责".repeat(1366), "invalid_request"),
        ("x".repeat(4097), "invalid_request"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("req_bot_prompt_000{i}");
        let mut request = submit(&id, "clw_ses_bot", &canonical, "user");
        request.bot_prompt = Some(prompt);
        spawn_submit(&chat, &tx, request);
        let ack = recv_ack(&mut rx, &id).await;
        assert_eq!(ack["error"], error);
        assert_eq!(ack["ok"], false);
        assert_eq!(db_count(&state_dir, "chat_sessions"), 0);
    }
    let id = "req_opencode_memory";
    let mut request = submit(id, "clw_ses_bot", &canonical, "user");
    request.bot_memory = Some(clowder_protocol::BotMemory {
        mode: clowder_protocol::BotMemoryMode::Off,
        scope: "a".repeat(64),
        proof: "b".repeat(64),
    });
    spawn_submit(&chat, &tx, request);
    assert_eq!(
        recv_ack(&mut rx, id).await["error"],
        "capability_unsupported"
    );
    assert_eq!(db_count(&state_dir, "chat_sessions"), 0);
    chat.shutdown().await;
}

#[tokio::test]
async fn resumed_turn_keeps_snapshot() {
    let prompt = "🪴".repeat(1024);
    let message = "问".repeat(2000);
    let json_input = r#"{"bot_prompt":"literal"}"#;
    let inputs = opencode_turns([Some(&prompt), Some(&prompt)], [&message, json_input]).await;
    for (input, expected) in inputs.iter().zip([message.as_str(), json_input]) {
        assert_eq!(
            serde_json::from_str::<Value>(input).unwrap(),
            json!({"bot_prompt":prompt,"user_message":expected})
        );
    }
}

#[tokio::test]
async fn plain_turn_is_unchanged() {
    let messages = ["  Hello\n世界  ", r#"{"user_message":"原文"}"#];
    assert_eq!(opencode_turns([None, Some("")], messages).await, messages);
}

async fn opencode_turns(prompts: [Option<&str>; 2], messages: [&str; 2]) -> Vec<String> {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat, canonical, state_dir) = start_chat(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    for (i, text) in messages.into_iter().enumerate() {
        let id = format!("req_bot_open_turn_{i}");
        let mut request = submit_with_allow(&id, "clw_ses_bot", &canonical, text, i == 0);
        request.bot_prompt = prompts[i].map(str::to_owned);
        spawn_submit(&chat, &tx, request.clone());
        assert_eq!(recv_ack(&mut rx, &id).await["ok"], true);
        let (sid, inbox) = wait_prompts(&fake, i + 1).await[i].clone();
        fake.send_event(envelope(
            "session.inbox.delivered",
            &format!("evt_delivered_{i}"),
            json!({"sessionID":sid,"inboxID":inbox}),
        ));
        fake.send_event(envelope(
            "session.execution.succeeded",
            &format!("evt_done_{i}"),
            json!({"sessionID":sid}),
        ));
        assert_eq!(recv_terminal(&mut rx, &id).await["status"], "succeeded");
        Arc::clone(&chat).handle_submit(request, tx.clone()).await;
        assert_eq!(recv_ack(&mut rx, &id).await["ok"], true);
    }
    chat.shutdown().await;
    assert_eq!(db_count(&state_dir, "chat_sessions"), 1);
    assert_eq!(db_count(&state_dir, "chat_requests"), 2);
    assert_eq!(prompt_count(&fake), 2);
    fake.requests()
        .into_iter()
        .filter(|(method, path, _)| method == "POST" && path.ends_with("/prompt"))
        .map(|(_, _, body)| body.unwrap()["text"].as_str().unwrap().to_owned())
        .collect()
}
