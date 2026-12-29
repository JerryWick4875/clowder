#[allow(dead_code)]
mod support;

use clowder_daemon::adapter::AdapterCapabilities;
use clowder_daemon::chat::ChatService;
use clowder_daemon::targets::{InstanceDef, current_system_account};
use clowder_protocol::{
    CHAT_STOP_ACK_TYPE, ChatInteractionAck, ChatInteractionReply, ChatStop, ChatStopAck,
    ChatSubmit, InteractionDecision, InteractionKind, StopOutcome,
};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use support::{FakeHandle, start_fake};
use tempfile::TempDir;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

fn account() -> String {
    current_system_account().unwrap()
}

fn launcher(work: &Path, base_url: &str) -> PathBuf {
    let path = work.join("fake-opencode-stop.sh");
    std::fs::write(
        &path,
        format!("#!/bin/sh\nprintf 'server listening on %s\\n' '{base_url}'\nexec sleep 30\n"),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

struct Running {
    chat: Arc<ChatService>,
    native_session_id: String,
    tx: UnboundedSender<Message>,
    rx: UnboundedReceiver<Message>,
    submit_task: Option<tokio::task::JoinHandle<()>>,
}

impl Running {
    async fn finish_turn(&mut self) {
        if let Some(task) = self.submit_task.take() {
            task.await.expect("turn task must finish cleanly");
        }
    }
}

fn request_id() -> &'static str {
    "req_daemon_stop_00001"
}

fn session_id() -> &'static str {
    "clw_ses_daemon_stop"
}

fn default_stop() -> ChatStop {
    ChatStop {
        message_type: "chat_stop".into(),
        request_id: request_id().into(),
        session_id: session_id().into(),
        environment_id: "env_pair".into(),
        connection_generation: 7,
        expected_system_account: account(),
    }
}

async fn start_service(fake: &FakeHandle, work: &TempDir) -> (Arc<ChatService>, PathBuf) {
    let state = work.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let definitions = vec![InstanceDef {
        id: "opencode-work".into(),
        tool: "opencode".into(),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        binary: launcher(work.path(), &fake.base_url()),
        root: work.path().join("instance-root"),
        allowed_directories: vec![work.path().to_path_buf()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account()),
    }];
    let chat = Arc::new(ChatService::new("env_pair", account(), definitions, &state).unwrap());
    chat.set_instance_adapter_capabilities(
        "opencode-work",
        AdapterCapabilities {
            supports_interrupt: true,
            ..AdapterCapabilities::default()
        },
    );
    let canonical = std::fs::canonicalize(project).unwrap();
    (chat, canonical)
}

fn submit(canonical: &Path) -> ChatSubmit {
    ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: request_id().into(),
        session_id: session_id().into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: canonical.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "run until stopped".into(),

        references: Vec::new(),
    }
}

async fn recv_frame(rx: &mut UnboundedReceiver<Message>) -> Value {
    let frame = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("frame timeout")
        .expect("channel closed");
    match frame {
        Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        _ => panic!("expected text frame"),
    }
}

async fn recv_type(rx: &mut UnboundedReceiver<Message>, expected: &str) -> Value {
    loop {
        let frame = recv_frame(rx).await;
        if frame["type"] == json!(expected) {
            return frame;
        }
    }
}

async fn recv_chat_kind(rx: &mut UnboundedReceiver<Message>, kind: &str) -> Value {
    loop {
        let frame = recv_type(rx, "chat_event").await;
        if frame["event"]["kind"] == json!(kind) {
            return frame;
        }
    }
}

async fn start_turn(fake: &FakeHandle, work: &TempDir) -> Running {
    let (chat, canonical) = start_service(fake, work).await;
    let (tx, rx) = mpsc::unbounded_channel();
    let submit_task = tokio::spawn({
        let chat = Arc::clone(&chat);
        let replies = tx.clone();
        let submit = submit(&canonical);
        async move { chat.handle_submit(submit, replies).await }
    });
    let mut running = Running {
        chat,
        native_session_id: String::new(),
        tx,
        rx,
        submit_task: Some(submit_task),
    };
    let ack = recv_type(&mut running.rx, "chat_ack").await;
    assert_eq!(ack["ok"], true);
    let state_dir = work.path().join("state");
    let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
    running.native_session_id = db
        .query_row(
            "SELECT native_session_id FROM chat_sessions WHERE clowder_session_id = ?1",
            rusqlite::params![session_id()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        fake.wait_for(|state| !state.session_prompts.is_empty())
            .await,
        "timed out waiting for prompt"
    );
    let inbox = fake.state.lock().unwrap().session_prompts[0].1.clone();
    fake.send_event(json!({
        "type": "session.inbox.delivered",
        "id": "evt_delivered",
        "data": {"sessionID": running.native_session_id, "inboxID": inbox}
    }));
    recv_chat_kind(&mut running.rx, "status").await;
    running
}

async fn apply_stop(running: &mut Running, stop: ChatStop) -> ChatStopAck {
    running.chat.handle_stop(stop, running.tx.clone()).await;
    let value = recv_type(&mut running.rx, "chat_stop_ack").await;
    serde_json::from_value(value).unwrap()
}

fn interrupt_calls(fake: &FakeHandle) -> usize {
    fake.requests()
        .iter()
        .filter(|(method, path, _)| method == "POST" && path.ends_with("/interrupt"))
        .count()
}

fn permission(native: &str, id: &str) -> Value {
    json!({
        "id": id,
        "sessionID": native,
        "action": "write",
        "resources": ["allowed.txt"],
        "save": ["*"],
        "source": {"type": "tool", "messageID": "msg_1", "id": "call_1"},
        "message": "Write allowed.txt"
    })
}

#[tokio::test]
async fn daemon_stop_forwards_abort_and_only_emits_interrupted_after_upstream_confirmation() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    let stop = default_stop();
    let ack = apply_stop(&mut running, stop.clone()).await;
    assert_eq!(ack.message_type, CHAT_STOP_ACK_TYPE);
    assert!(ack.ok);
    assert_eq!(ack.outcome, StopOutcome::Accepted);
    assert_eq!(ack.request_id, stop.request_id);
    assert_eq!(ack.session_id, stop.session_id);
    assert_eq!(ack.environment_id, stop.environment_id);
    assert_eq!(ack.connection_generation, stop.connection_generation);
    assert_eq!(ack.expected_system_account, stop.expected_system_account);
    assert_eq!(interrupt_calls(&fake), 1);
    assert!(fake.requests().iter().any(|(method, path, _)| {
        method == "POST" && path == &format!("/api/session/{}/interrupt", running.native_session_id)
    }));

    // The stop ACK only confirms forwarding. No terminal may be invented before
    // the upstream agent actually reports the interruption; this bounded quiet
    // window is an inherently negative assertion.
    let early = timeout(Duration::from_millis(150), running.rx.recv()).await;
    assert!(
        early.is_err(),
        "daemon must not emit a terminal before upstream confirms interrupt: {early:?}"
    );

    fake.send_event(json!({
        "type": "session.execution.interrupted",
        "id": "evt_interrupted",
        "data": {"sessionID": running.native_session_id, "reason": "user"}
    }));
    let terminal = recv_chat_kind(&mut running.rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], "interrupted");
    assert_eq!(terminal["event"]["error"], "user");
    assert!(!terminal.to_string().contains(&running.native_session_id));
    assert_eq!(interrupt_calls(&fake), 1);
}

#[tokio::test]
async fn daemon_stop_race_with_natural_completion_preserves_succeeded_terminal() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    let ack = apply_stop(&mut running, default_stop()).await;
    assert_eq!(ack.outcome, StopOutcome::Accepted);

    fake.send_event(json!({
        "type": "session.execution.succeeded",
        "id": "evt_natural_success",
        "data": {"sessionID": running.native_session_id}
    }));
    let terminal = recv_chat_kind(&mut running.rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], "succeeded");
    assert!(terminal["event"]["error"].is_null());

    // A late interrupt confirmation after the natural completion must not
    // overwrite the already confirmed terminal.
    fake.send_event(json!({
        "type": "session.execution.interrupted",
        "id": "evt_late_interrupt",
        "data": {"sessionID": running.native_session_id, "reason": "user"}
    }));
    // Negative quiet window: a second terminal must not be emitted.
    assert!(
        timeout(Duration::from_millis(120), running.rx.recv())
            .await
            .is_err()
    );
    assert_eq!(interrupt_calls(&fake), 1);

    // Await the turn task so active_requests cleanup is deterministic before
    // checking that another stop reports not_active.
    running.finish_turn().await;
    let late = apply_stop(&mut running, default_stop()).await;
    assert!(!late.ok);
    assert_eq!(late.outcome, StopOutcome::NotActive);
    assert_eq!(interrupt_calls(&fake), 1);

    // Natural completion arriving before the stop frame behaves the same way.
    let work_two = TempDir::new().unwrap();
    let fake_two = start_fake().await;
    let mut second = start_turn(&fake_two, &work_two).await;
    fake_two.send_event(json!({
        "type": "session.execution.succeeded",
        "id": "evt_success_first",
        "data": {"sessionID": second.native_session_id}
    }));
    let terminal_two = recv_chat_kind(&mut second.rx, "terminal").await;
    assert_eq!(terminal_two["event"]["status"], "succeeded");
    second.finish_turn().await;
    let rejected = apply_stop(&mut second, default_stop()).await;
    assert_eq!(rejected.outcome, StopOutcome::NotActive);
    assert_eq!(interrupt_calls(&fake_two), 0);
}

#[tokio::test]
async fn daemon_stop_during_cold_continuation_waits_for_adapter_and_forwards() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let (chat_first, canonical) = start_service(&fake, &work).await;
    let (tx_first, mut rx_first) = mpsc::unbounded_channel();
    let first_submit = submit(&canonical);
    let first_task = tokio::spawn({
        let chat = Arc::clone(&chat_first);
        let replies = tx_first.clone();
        async move { chat.handle_submit(first_submit, replies).await }
    });
    let ack = recv_type(&mut rx_first, "chat_ack").await;
    assert_eq!(ack["ok"], true);
    let state_dir = work.path().join("state");
    let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
    let native_session_id: String = db
        .query_row(
            "SELECT native_session_id FROM chat_sessions WHERE clowder_session_id = ?1",
            rusqlite::params![session_id()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        fake.wait_for(|state| !state.session_prompts.is_empty())
            .await
    );
    let first_inbox = fake.state.lock().unwrap().session_prompts[0].1.clone();
    fake.send_event(json!({
        "type": "session.inbox.delivered",
        "id": "evt_first_delivered",
        "data": {"sessionID": native_session_id, "inboxID": first_inbox}
    }));
    recv_chat_kind(&mut rx_first, "status").await;
    fake.send_event(json!({
        "type": "session.execution.succeeded",
        "id": "evt_first_done",
        "data": {"sessionID": native_session_id}
    }));
    let terminal = recv_chat_kind(&mut rx_first, "terminal").await;
    assert_eq!(terminal["event"]["status"], "succeeded");
    first_task.await.unwrap();
    drop(chat_first);
    drop(rx_first);
    drop(tx_first);

    // Cold daemon restart: rewrite the launcher to delay the isolated instance
    // startup, then continue the persisted session. The continuation ACK is
    // sent before run_turn launches the adapter, creating the stop window.
    let binary = work.path().join("fake-opencode-stop.sh");
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\nsleep 0.25\nprintf 'server listening on %s\\n' '{}'\nexec sleep 30\n",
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
        system_account: Some(account()),
    }];
    // Real OpenCode reports interrupted:false for a session with no active prompt.
    fake.state.lock().unwrap().interrupt_requires_prompt = true;
    let chat = Arc::new(ChatService::new("env_pair", account(), definitions, &state_dir).unwrap());
    chat.set_instance_adapter_capabilities(
        "opencode-work",
        AdapterCapabilities {
            supports_interrupt: true,
            ..AdapterCapabilities::default()
        },
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let continuation_id = "req_daemon_stop_00002";
    let continuation = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: continuation_id.into(),
        session_id: session_id().into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: canonical.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: false,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "continue while adapter is cold".into(),

        references: Vec::new(),
    };
    let continuation_task = tokio::spawn({
        let chat = Arc::clone(&chat);
        let replies = tx.clone();
        async move { chat.handle_submit(continuation, replies).await }
    });
    let ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ack["ok"], true);
    let mut stop = default_stop();
    stop.request_id = continuation_id.into();
    let stop_task = tokio::spawn({
        let chat = Arc::clone(&chat);
        let replies = tx.clone();
        async move { chat.handle_stop(stop, replies).await }
    });
    let ack_value = recv_type(&mut rx, "chat_stop_ack").await;
    let stop_ack: ChatStopAck = serde_json::from_value(ack_value).unwrap();
    assert_eq!(stop_ack.outcome, StopOutcome::Accepted);
    assert!(stop_ack.ok);
    assert_eq!(interrupt_calls(&fake), 1);
    // Readiness is published only after open_turn queued the prompt, so the
    // interrupt cannot precede the prompt and receive idle interrupted:false.
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 2);
    let requests = fake.requests();
    let prompt_index = requests
        .iter()
        .position(|(method, path, _)| {
            method == "POST" && path == &format!("/api/session/{native_session_id}/prompt")
        })
        .expect("continuation prompt request");
    let interrupt_index = requests
        .iter()
        .position(|(method, path, _)| {
            method == "POST" && path == &format!("/api/session/{native_session_id}/interrupt")
        })
        .expect("interrupt request");
    assert!(prompt_index < interrupt_index);

    assert!(
        fake.wait_for(|state| state.session_prompts.len() >= 2)
            .await
    );
    let inbox = fake.state.lock().unwrap().session_prompts[1].1.clone();
    fake.send_event(json!({
        "type": "session.inbox.delivered",
        "id": "evt_second_delivered",
        "data": {"sessionID": native_session_id, "inboxID": inbox}
    }));
    fake.send_event(json!({
        "type": "session.execution.interrupted",
        "id": "evt_second_interrupted",
        "data": {"sessionID": native_session_id, "reason": "user"}
    }));
    let terminal = recv_chat_kind(&mut rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], "interrupted");
    continuation_task.await.unwrap();
    stop_task.await.unwrap();
}

#[tokio::test]
async fn daemon_stop_while_waiting_approval_clears_pending_and_emits_interrupted() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    let approval = permission(&running.native_session_id, "per_waiting");
    fake.state.lock().unwrap().permission_detail = json!({"data": approval});
    fake.send_event(json!({"type": "permission.asked", "id": "evt_permission", "data": approval}));
    let permission_event = recv_chat_kind(&mut running.rx, "permission").await;
    assert_eq!(permission_event["event"]["permission_id"], "per_waiting");

    // Repeated stop frames are idempotent while the same turn is active.
    let first = apply_stop(&mut running, default_stop()).await;
    assert_eq!(first.outcome, StopOutcome::Accepted);
    let second = apply_stop(&mut running, default_stop()).await;
    assert_eq!(second.outcome, StopOutcome::Accepted);
    assert_eq!(interrupt_calls(&fake), 1);

    fake.send_event(json!({
        "type": "session.execution.interrupted",
        "id": "evt_waiting_interrupted",
        "data": {"sessionID": running.native_session_id, "reason": "user"}
    }));
    let terminal = recv_chat_kind(&mut running.rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], "interrupted");

    // The pending approval was converged locally and cannot be authorised
    // after the stop; no upstream reply is ever sent.
    let reply = ChatInteractionReply {
        message_type: "chat_interaction_reply".into(),
        interaction_id: "permission:per_waiting".into(),
        request_id: request_id().into(),
        session_id: session_id().into(),
        environment_id: "env_pair".into(),
        expected_system_account: account(),
        kind: InteractionKind::Permission,
        decision: InteractionDecision::Once,
        answer: None,
        message: None,
    };
    running
        .chat
        .handle_interaction(reply, running.tx.clone())
        .await;
    let ack_value = recv_type(&mut running.rx, "chat_interaction_ack").await;
    let ack: ChatInteractionAck = serde_json::from_value(ack_value).unwrap();
    assert_eq!(
        ack.outcome,
        clowder_protocol::InteractionOutcome::NotPending
    );
    assert!(!ack.ok);
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| !(method == "POST" && path.ends_with("/reply")))
    );
}

#[tokio::test]
async fn daemon_stop_rejects_bad_binding_and_maps_upstream_errors_without_leaking() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;

    let mut wrong_generation = default_stop();
    wrong_generation.connection_generation = 0;
    let ack = apply_stop(&mut running, wrong_generation).await;
    assert_eq!(ack.outcome, StopOutcome::Conflict);

    let mut wrong_account = default_stop();
    wrong_account.expected_system_account = "mallory".into();
    let ack = apply_stop(&mut running, wrong_account).await;
    assert_eq!(ack.outcome, StopOutcome::Unauthorized);

    let mut wrong_environment = default_stop();
    wrong_environment.environment_id = "env_other".into();
    let ack = apply_stop(&mut running, wrong_environment).await;
    assert_eq!(ack.outcome, StopOutcome::Unauthorized);

    let mut wrong_session = default_stop();
    wrong_session.session_id = "clw_ses_other".into();
    let ack = apply_stop(&mut running, wrong_session).await;
    assert_eq!(ack.outcome, StopOutcome::Unauthorized);

    let mut wrong_request = default_stop();
    wrong_request.request_id = "req_other_request_001".into();
    let ack = apply_stop(&mut running, wrong_request).await;
    assert_eq!(ack.outcome, StopOutcome::NotActive);
    assert_eq!(interrupt_calls(&fake), 0);

    // Upstream errors fold to the failed outcome without leaking the body.
    fake.state.lock().unwrap().interrupt_status = 500;
    let ack = apply_stop(&mut running, default_stop()).await;
    assert!(!ack.ok);
    assert_eq!(ack.outcome, StopOutcome::Failed);
    let serialized = serde_json::to_string(&ack).unwrap();
    assert!(!serialized.contains("UPSTREAM_INTERRUPT_SECRET"));
    assert!(!serialized.contains("UPSTREAM_INTERRUPT_BODY_SECRET"));
    assert_eq!(interrupt_calls(&fake), 1);
    assert!(
        timeout(Duration::from_millis(120), running.rx.recv())
            .await
            .is_err()
    );

    // A retry after an upstream error is allowed and upstream false maps to
    // not_active without fabricating an interrupted terminal.
    fake.state.lock().unwrap().interrupt_status = 200;
    fake.state.lock().unwrap().interrupt = json!({"interrupted": false});
    let ack = apply_stop(&mut running, default_stop()).await;
    assert_eq!(ack.outcome, StopOutcome::NotActive);
    assert_eq!(interrupt_calls(&fake), 2);
    assert!(
        timeout(Duration::from_millis(120), running.rx.recv())
            .await
            .is_err()
    );
    fake.state.lock().unwrap().interrupt = json!({"interrupted": true});
    fake.send_event(json!({
        "type": "session.execution.succeeded",
        "id": "evt_after_false",
        "data": {"sessionID": running.native_session_id}
    }));
    let terminal = recv_chat_kind(&mut running.rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], "succeeded");
}

#[tokio::test]
async fn daemon_and_server_rate_limited_failure_never_switches_account_or_leaks_upstream_body() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    fake.state.lock().unwrap().prompt_status = 429;
    let (chat, canonical) = start_service(&fake, &work).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task = tokio::spawn({
        let chat = Arc::clone(&chat);
        let replies = tx.clone();
        let submit = submit(&canonical);
        async move { chat.handle_submit(submit, replies).await }
    });
    let ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ack["ok"], true);
    let terminal = recv_chat_kind(&mut rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], "failed");
    assert_eq!(terminal["event"]["error"], "rate_limited");
    let serialized = terminal.to_string();
    assert!(!serialized.contains("UPSTREAM_PROMPT_SECRET"));
    assert!(!serialized.contains("UPSTREAM_PROMPT_BODY_SECRET"));
    let prompt_calls = fake
        .requests()
        .iter()
        .filter(|(method, path, _)| method == "POST" && path.ends_with("/prompt"))
        .count();
    assert_eq!(prompt_calls, 1, "429 must fail fast without retrying");
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path == "/api/session")
            .count(),
        1,
        "429 must not create another account/model session"
    );
    task.await.unwrap();

    // Execution-level 429 errors keep only the safe category and never leak
    // provider messages, response bodies or headers.
    let work_two = TempDir::new().unwrap();
    let fake_two = start_fake().await;
    let mut running = start_turn(&fake_two, &work_two).await;
    fake_two.send_event(json!({
        "type": "session.execution.failed",
        "id": "evt_rate_limited",
        "data": {
            "sessionID": running.native_session_id,
            "error": {
                "type": "RateLimitError",
                "status": 429,
                "message": "UPSTREAM_EXEC_FAIL_SECRET",
                "response": {
                    "body": "UPSTREAM_EXEC_BODY_SECRET",
                    "headers": {"authorization": "Bearer UPSTREAM_EXEC_HEADER_SECRET"}
                }
            }
        }
    }));
    let terminal = recv_chat_kind(&mut running.rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], "failed");
    assert_eq!(terminal["event"]["error"], "rate_limited");
    let serialized = terminal.to_string();
    for secret in [
        "UPSTREAM_EXEC_FAIL_SECRET",
        "UPSTREAM_EXEC_BODY_SECRET",
        "UPSTREAM_EXEC_HEADER_SECRET",
    ] {
        assert!(!serialized.contains(secret));
    }
    assert_eq!(
        fake_two
            .requests()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path.ends_with("/prompt"))
            .count(),
        1,
        "execution 429 must not trigger an automatic retry or account switch"
    );
    assert_eq!(
        fake_two
            .requests()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path == "/api/session")
            .count(),
        1
    );
}

#[tokio::test]
async fn daemon_quota_exhausted_error_maps_to_safe_category() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    fake.send_event(json!({
        "type": "session.execution.failed",
        "id": "evt_quota",
        "data": {
            "sessionID": running.native_session_id,
            "error": {
                "name": "QuotaExceededError",
                "message": "UPSTREAM_QUOTA_SECRET",
                "response": {"body": "UPSTREAM_QUOTA_BODY"}
            }
        }
    }));
    let terminal = recv_chat_kind(&mut running.rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], "failed");
    assert_eq!(terminal["event"]["error"], "quota_exhausted");
    assert!(!terminal.to_string().contains("UPSTREAM_QUOTA"));
}
