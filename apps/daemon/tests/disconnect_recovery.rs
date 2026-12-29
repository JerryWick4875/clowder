#[allow(dead_code)]
mod support;

use clowder_daemon::chat::{ChatService, ChatStoreError};
use clowder_daemon::targets::{InstanceDef, TargetRegistry, current_system_account};
use clowder_protocol::{
    CHAT_EVENT_ACK_TYPE, CHAT_SUBMIT_TYPE, CHAT_SYNC_REQUEST_TYPE, ChatEventAck,
    ChatInteractionReply, ChatSubmit, ChatSyncRequest, ChatSyncSessionCursor,
    DAEMON_WS_MAX_MESSAGE_BYTES, InteractionAnswerValue, InteractionDecision, InteractionKind,
    TARGET_ACTION_CHECK_DIRECTORY, TARGET_REQUEST_TYPE, TargetRequest,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use support::{FakeHandle, start_fake};
use tempfile::TempDir;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

fn account() -> String {
    current_system_account().unwrap()
}

fn process_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn state_dir(work: &TempDir, name: &str) -> std::path::PathBuf {
    let path = work.path().join(name);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn open_service(state: &Path) -> Result<ChatService, ChatStoreError> {
    ChatService::new("env_pair", account(), Vec::new(), state)
}

#[test]
fn daemon_chat_sqlite_schema_validation_rejects_old_version_and_wal_sidecars() {
    let work = TempDir::new().unwrap();
    let current = state_dir(&work, "current");
    drop(open_service(&current).unwrap());
    let db_path = current.join("chat.sqlite");
    let db = rusqlite::Connection::open(&db_path).unwrap();
    let version: i64 = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 5);
    for table in ["chat_outbound_events", "chat_session_buffers"] {
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "missing {table}");
    }
    drop(db);
    assert_eq!(
        std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let current_before = std::fs::read(&db_path).unwrap();
    std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(
        open_service(&current).err().unwrap(),
        ChatStoreError::Permission
    );
    assert_eq!(std::fs::read(&db_path).unwrap(), current_before);
    assert_eq!(
        std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    drop(open_service(&current).unwrap());

    for old_version in [1, 2, 3] {
        let old = state_dir(&work, &format!("old-v{old_version}"));
        let old_path = old.join("chat.sqlite");
        let old_db = rusqlite::Connection::open(&old_path).unwrap();
        old_db
            .execute_batch(&format!(
                "CREATE TABLE legacy_chat (id TEXT PRIMARY KEY); PRAGMA user_version = {old_version};"
            ))
            .unwrap();
        drop(old_db);
        std::fs::set_permissions(&old_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let before = std::fs::read(&old_path).unwrap();
        assert_eq!(
            open_service(&old).err().unwrap(),
            ChatStoreError::UnsupportedSchema
        );
        assert_eq!(std::fs::read(&old_path).unwrap(), before);
    }

    for suffix in ["-wal", "-shm"] {
        let rejected = state_dir(&work, &format!("sidecar{suffix}"));
        let sidecar = rejected
            .join("chat.sqlite")
            .with_extension(format!("sqlite{suffix}"));
        std::fs::write(&sidecar, b"controlled-sidecar").unwrap();
        assert_eq!(
            open_service(&rejected).err().unwrap(),
            ChatStoreError::WalUnsupported
        );
        assert!(!rejected.join("chat.sqlite").exists());
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"controlled-sidecar");
    }
}

fn assert_v2_tampering_rejected(
    work: &TempDir,
    name: &str,
    mutate: impl FnOnce(&rusqlite::Connection),
) {
    let state = state_dir(work, name);
    drop(open_service(&state).unwrap());
    let path = state.join("chat.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    mutate(&db);
    drop(db);
    let before = std::fs::read(&path).unwrap();
    assert_eq!(
        open_service(&state).err().unwrap(),
        ChatStoreError::InvalidSchema,
        "tampered v2 fixture {name} must be rejected"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn daemon_v2_schema_rejects_bad_indexes_checks_and_sequence_rollback() {
    let work = TempDir::new().unwrap();
    assert_v2_tampering_rejected(&work, "outbound-unique-session-index", |db| {
        db.execute_batch(
            "DROP INDEX idx_chat_outbound_events_session;
             CREATE UNIQUE INDEX idx_chat_outbound_events_session
                 ON chat_outbound_events(session_id, daemon_seq);",
        )
        .unwrap();
    });
    assert_v2_tampering_rejected(&work, "outbound-nonunique-wrong-index", |db| {
        db.execute_batch(
            "DROP INDEX idx_chat_outbound_events_session;
             CREATE INDEX idx_chat_outbound_events_session ON chat_outbound_events(daemon_seq);",
        )
        .unwrap();
    });
    assert_v2_tampering_rejected(&work, "outbound-bad-check", |db| {
        db.execute_batch(
            "DROP INDEX idx_chat_outbound_events_session;
             ALTER TABLE chat_outbound_events RENAME TO old_chat_outbound_events;
             CREATE TABLE chat_outbound_events (
                 event_id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 request_id TEXT NOT NULL,
                 daemon_seq INTEGER NOT NULL UNIQUE CHECK (daemon_seq > 0),
                 event_json TEXT NOT NULL,
                 acked INTEGER NOT NULL DEFAULT 0 CHECK (acked IN (0, 1, 2)),
                 created_at INTEGER NOT NULL
             );
             DROP TABLE old_chat_outbound_events;
             CREATE INDEX idx_chat_outbound_events_session
                 ON chat_outbound_events(session_id, daemon_seq);",
        )
        .unwrap();
    });
    assert_v2_tampering_rejected(&work, "session-buffer-bad-check", |db| {
        db.execute_batch(
            "ALTER TABLE chat_session_buffers RENAME TO old_chat_session_buffers;
             CREATE TABLE chat_session_buffers (
                 session_id TEXT PRIMARY KEY,
                 truncated INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0, 1, 2)),
                 needs_review INTEGER NOT NULL DEFAULT 0 CHECK (needs_review IN (0, 1)),
                 updated_at INTEGER NOT NULL
             );
             DROP TABLE old_chat_session_buffers;",
        )
        .unwrap();
    });
    assert_v2_tampering_rejected(&work, "sequence-empty", |db| {
        db.execute("DELETE FROM chat_event_sequence WHERE id = 1", [])
            .unwrap();
    });
    assert_v2_tampering_rejected(&work, "sequence-rollback", |db| {
        db.execute(
            "INSERT INTO chat_outbound_events
                (event_id, session_id, request_id, daemon_seq, event_json, acked, created_at)
             VALUES ('req_sequence_rollback:10', 'clw_sequence', 'req_sequence_rollback',
                     10, '{\"kind\":\"status\",\"status\":\"running\"}', 0, 1)",
            [],
        )
        .unwrap();
    });
}

struct RunningTurn {
    chat: Arc<ChatService>,
    state: PathBuf,
    native_session_id: String,
    tx: mpsc::UnboundedSender<Message>,
    rx: mpsc::UnboundedReceiver<Message>,
    submit_task: Option<tokio::task::JoinHandle<()>>,
}

fn launcher(work: &Path, base_url: &str) -> PathBuf {
    let path = work.join("fake-opencode-disconnect.sh");
    std::fs::write(
        &path,
        format!("#!/bin/sh\necho $$ > '{}'\nprintf 'server listening on %s\\n' '{base_url}'\nexec sleep 30\n", work.join("adapter.pid").display()),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

async fn recv_frame(rx: &mut mpsc::UnboundedReceiver<Message>) -> Value {
    loop {
        if let Message::Text(text) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for daemon frame")
            .expect("daemon channel closed")
        {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

async fn recv_type(rx: &mut mpsc::UnboundedReceiver<Message>, kind: &str) -> Value {
    loop {
        let frame = recv_frame(rx).await;
        if frame["type"] == kind {
            return frame;
        }
    }
}

async fn recv_event_kind(rx: &mut mpsc::UnboundedReceiver<Message>, kind: &str) -> Value {
    loop {
        let frame = recv_type(rx, "chat_event").await;
        if frame["event"]["kind"] == kind {
            return frame;
        }
    }
}

async fn start_turn(fake: &FakeHandle, work: &TempDir, request_id: &str) -> RunningTurn {
    start_turn_configured(fake, work, request_id, None).await
}

async fn start_turn_configured(
    fake: &FakeHandle,
    work: &TempDir,
    request_id: &str,
    buffer_limits: Option<(usize, usize)>,
) -> RunningTurn {
    let state = state_dir(work, "state");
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
    let mut service = ChatService::new("env_pair", account(), definitions, &state).unwrap();
    if let Some((max_events, max_bytes)) = buffer_limits {
        service = service.with_event_buffer_limits(max_events, max_bytes);
    }
    let chat = Arc::new(service);
    let canonical = std::fs::canonicalize(project).unwrap();
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: request_id.into(),
        session_id: "clw_ses_disconnect".into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: canonical.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "continue only within the original authorization".into(),

        references: Vec::new(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let mut running = RunningTurn {
        chat: Arc::clone(&chat),
        state,
        native_session_id: String::new(),
        tx: tx.clone(),
        rx,
        submit_task: None,
    };
    running.submit_task = Some(tokio::spawn(
        async move { chat.handle_submit(submit, tx).await },
    ));
    assert_eq!(recv_type(&mut running.rx, "chat_ack").await["ok"], true);
    assert!(
        fake.wait_for(|state| !state.session_prompts.is_empty())
            .await
    );
    running.native_session_id = fake.state.lock().unwrap().session_prompts[0].0.clone();
    let inbox = fake.state.lock().unwrap().session_prompts[0].1.clone();
    fake.send_event(json!({
        "type":"session.inbox.delivered","id":"evt_delivered",
        "data":{"sessionID":running.native_session_id,"inboxID":inbox}
    }));
    running
}

async fn wait_for_buffered_terminal(state: &Path, request_id: &str) -> Vec<(i64, String, String)> {
    for _ in 0..250 {
        let rows = {
            let db = rusqlite::Connection::open(state.join("chat.sqlite")).unwrap();
            let mut stmt = db
                .prepare(
                    "SELECT daemon_seq, event_id, event_json FROM chat_outbound_events
                 WHERE request_id = ?1 ORDER BY daemon_seq",
                )
                .unwrap();
            stmt.query_map([request_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
        };
        if rows.iter().any(|(_, _, event)| event.contains("succeeded")) {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for buffered terminal event");
}

#[tokio::test]
async fn daemon_disconnect_preserves_running_turn_and_buffers_events_locally() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_disconnect_buffer_001";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;

    // Closing the consumer models the WSS writer disappearing. The upstream SSE
    // stream and child process must remain usable while subsequent events spill.
    drop(running.rx);
    running.submit_task.take().unwrap().abort();
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_offline_delta",
        "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_offline","ordinal":0,"delta":"offline progress"}
    }));
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_offline_done",
        "data":{"sessionID":running.native_session_id}
    }));

    let rows = wait_for_buffered_terminal(&running.state, request_id).await;
    assert!(
        rows.len() >= 3,
        "status, delta and terminal must be persisted: {rows:?}"
    );
    assert!(rows.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert!(
        rows.iter()
            .all(|(seq, id, _)| id == &format!("{request_id}:{seq}"))
    );
    let unacknowledged: i64 = rusqlite::Connection::open(running.state.join("chat.sqlite"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM chat_outbound_events WHERE request_id = ?1 AND acked = 0",
            [request_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unacknowledged, rows.len() as i64);
    assert!(
        rows.iter()
            .any(|(_, _, event)| event.contains("offline progress"))
    );
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| { !(method == "POST" && path.ends_with("/interrupt")) })
    );
}

#[tokio::test]
async fn daemon_reconnect_switches_live_outbound_channel_without_canceling_active_turn() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_reconnect_channel_001";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    let old_generation = running.chat.attach_outbound(running.tx.clone());
    running.chat.detach_outbound(old_generation);
    drop(running.rx);
    running.submit_task.take().unwrap().abort();

    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_reconnect_offline",
        "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_reconnect","ordinal":0,"delta":"buffered while offline"}
    }));
    let mut buffered = 0;
    for _ in 0..250 {
        buffered = rusqlite::Connection::open(running.state.join("chat.sqlite"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_outbound_events
                 WHERE request_id = ?1 AND event_json LIKE '%buffered while offline%'",
                [request_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        if buffered == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        buffered, 1,
        "offline delta must be durable before reconnect"
    );

    let (new_tx, mut new_rx) = mpsc::unbounded_channel();
    let new_generation = running.chat.attach_outbound(new_tx);
    assert_ne!(new_generation, old_generation);
    // A late close callback from the replaced connection must not clear the
    // new generation or cancel the service-owned turn.
    running.chat.detach_outbound(old_generation);
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_reconnect_done",
        "data":{"sessionID":running.native_session_id}
    }));
    let terminal = recv_frame(&mut new_rx).await;
    assert_eq!(terminal["type"], "chat_event");
    assert_eq!(terminal["event"]["kind"], "terminal");
    assert_eq!(terminal["event"]["status"], "succeeded");
    assert_eq!(terminal["request_id"], request_id);
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| { !(method == "POST" && path.ends_with("/interrupt")) })
    );
}

#[tokio::test]
async fn daemon_disconnect_pauses_new_permission_or_form_without_auto_approving() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_offline_interaction1";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    let generation = running.chat.attach_outbound(running.tx.clone());
    running.chat.detach_outbound(generation);
    drop(running.rx);
    running.submit_task.take().unwrap().abort();

    let permission = json!({
        "id":"per_offline","sessionID":running.native_session_id,"action":"write",
        "resources":["allowed.txt"],"save":["*"],"message":"Needs an explicit decision",
        "source":{"type":"tool","messageID":"msg_1","id":"call_1"}
    });
    let form = json!({
        "id":"frm_offline","sessionID":running.native_session_id,"title":"Choose",
        "metadata":{"secret":"must not cross the adapter boundary"},
        "fields":[{"key":"color","title":"Color","description":"Pick one","type":"string",
                   "required":true,"custom":false,"options":[{"value":"blue","label":"Blue"}]}]
    });
    fake.state.lock().unwrap().permission_detail = json!({"data":permission});
    fake.state.lock().unwrap().form_detail = json!({
        "data":{"id":"frm_offline","sessionID":running.native_session_id,"title":"Choose",
                "fields":form["fields"],"state":{"status":"pending"}}
    });
    fake.send_event(
        json!({"type":"permission.asked","id":"evt_offline_permission","data":permission}),
    );
    fake.send_event(json!({"type":"form.created","id":"evt_offline_form","data":{"form":form}}));

    let mut persisted = 0;
    for _ in 0..250 {
        persisted = rusqlite::Connection::open(running.state.join("chat.sqlite"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_outbound_events WHERE request_id = ?1
                 AND (event_json LIKE '%per_offline%' OR event_json LIKE '%frm_offline%')",
                [request_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        if persisted == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        persisted, 2,
        "both offline interaction events must be durable"
    );
    let event_json = rusqlite::Connection::open(running.state.join("chat.sqlite"))
        .unwrap()
        .prepare(
            "SELECT event_json FROM chat_outbound_events WHERE request_id = ?1
             AND (event_json LIKE '%per_offline%' OR event_json LIKE '%frm_offline%')",
        )
        .unwrap()
        .query_map([request_id], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join("\n");
    assert!(event_json.contains("per_offline") && event_json.contains("frm_offline"));
    assert!(!event_json.contains("metadata") && !event_json.contains("must not cross"));
    assert!(fake.requests().iter().all(|(method, path, _)| {
        !((method == "POST" && path.ends_with("/reply"))
            || (method == "DELETE" && path.contains("/form/"))
            || (method == "POST" && path.ends_with("/interrupt")))
    }));

    let (new_tx, mut new_rx) = mpsc::unbounded_channel();
    running.chat.attach_outbound(new_tx.clone());
    let mut approval = ChatInteractionReply {
        message_type: "chat_interaction_reply".into(),
        interaction_id: "permission:per_offline".into(),
        request_id: request_id.into(),
        session_id: "clw_ses_disconnect".into(),
        environment_id: "env_pair".into(),
        expected_system_account: account(),
        kind: InteractionKind::Permission,
        decision: InteractionDecision::Once,
        answer: None,
        message: None,
    };
    running
        .chat
        .handle_interaction(approval.clone(), new_tx.clone())
        .await;
    assert_eq!(
        recv_type(&mut new_rx, "chat_interaction_ack").await["outcome"],
        "applied"
    );

    approval.interaction_id = "question:frm_offline".into();
    approval.kind = InteractionKind::Question;
    approval.decision = InteractionDecision::Reply;
    approval.answer = Some(BTreeMap::from([(
        "color".into(),
        InteractionAnswerValue::Text("blue".into()),
    )]));
    running.chat.handle_interaction(approval, new_tx).await;
    assert_eq!(
        recv_type(&mut new_rx, "chat_interaction_ack").await["outcome"],
        "applied"
    );
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| {
                method == "POST" && path.ends_with("/permission/per_offline/reply")
            })
            .count(),
        1
    );
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| {
                method == "POST" && path.ends_with("/form/frm_offline/reply")
            })
            .count(),
        1
    );
}

#[tokio::test]
async fn daemon_local_event_buffer_enforces_bounds_and_marks_truncation_safely() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_bounded_buffer_001";
    let mut running = start_turn_configured(&fake, &work, request_id, Some((2, 16 * 1024))).await;
    recv_event_kind(&mut running.rx, "status").await;
    let generation = running.chat.attach_outbound(running.tx.clone());
    running.chat.detach_outbound(generation);
    drop(running.rx);
    running.submit_task.take().unwrap().abort();

    for (id, text) in [
        ("evt_bound_a", "first retained payload"),
        ("evt_bound_b", "second retained payload"),
    ] {
        fake.send_event(json!({
            "type":"session.text.delta","id":id,
            "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_bound","ordinal":0,"delta":text}
        }));
    }
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_bound_done",
        "data":{"sessionID":running.native_session_id}
    }));
    let rows = wait_for_buffered_terminal(&running.state, request_id).await;
    assert_eq!(
        rows.len(),
        2,
        "event count must never exceed the configured window"
    );
    assert!(rows[0].0 < rows[1].0);
    let db = rusqlite::Connection::open(running.state.join("chat.sqlite")).unwrap();
    let bytes: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(LENGTH(CAST(event_json AS BLOB))), 0) FROM chat_outbound_events",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(bytes <= 16 * 1024);
    let (truncated, needs_review): (i64, i64) = db.query_row(
        "SELECT truncated, needs_review FROM chat_session_buffers WHERE session_id = 'clw_ses_disconnect'",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!((truncated, needs_review), (1, 1));
    let buffered_sequences = rows.iter().map(|row| row.0).collect::<Vec<_>>();
    let previous_sequence = *buffered_sequences.last().unwrap();
    drop(db);
    for sequence in buffered_sequences {
        running
            .chat
            .acknowledge_buffered_events("clw_ses_disconnect", sequence)
            .unwrap();
    }
    let remaining: i64 = rusqlite::Connection::open(running.state.join("chat.sqlite"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM chat_outbound_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        remaining, 0,
        "explicit ACK window must prune confirmed rows"
    );

    // A continuation also proves truncation/terminal cleanup released the
    // active turn. Its first event must not reuse the pruned high-water ID.
    let (next_tx, mut next_rx) = mpsc::unbounded_channel();
    running.chat.attach_outbound(next_tx.clone());
    let next_request = "req_after_buffer_ack01";
    let next_submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: next_request.into(),
        session_id: "clw_ses_disconnect".into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: std::fs::canonicalize(work.path().join("project"))
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: false,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "next authorized turn".into(),

        references: Vec::new(),
    };
    let chat = Arc::clone(&running.chat);
    tokio::spawn(async move { chat.handle_submit(next_submit, next_tx).await });
    assert_eq!(recv_type(&mut next_rx, "chat_ack").await["ok"], true);
    assert!(
        fake.wait_for(|state| state.session_prompts.len() >= 2)
            .await
    );
    let inbox = fake.state.lock().unwrap().session_prompts[1].1.clone();
    fake.send_event(json!({
        "type":"session.inbox.delivered","id":"evt_after_ack_delivered",
        "data":{"sessionID":running.native_session_id,"inboxID":inbox}
    }));
    recv_event_kind(&mut next_rx, "status").await;
    let latest_sequence: i64 = rusqlite::Connection::open(running.state.join("chat.sqlite"))
        .unwrap()
        .query_row(
            "SELECT daemon_seq FROM chat_outbound_events WHERE request_id = ?1",
            [next_request],
            |row| row.get(0),
        )
        .unwrap();
    assert!(latest_sequence > previous_sequence);

    let byte_work = TempDir::new().unwrap();
    let byte_fake = start_fake().await;
    let byte_request = "req_byte_buffer_limit1";
    let mut byte_running =
        start_turn_configured(&byte_fake, &byte_work, byte_request, Some((8, 128))).await;
    recv_event_kind(&mut byte_running.rx, "status").await;
    let byte_generation = byte_running.chat.attach_outbound(byte_running.tx.clone());
    byte_running.chat.detach_outbound(byte_generation);
    drop(byte_running.rx);
    byte_fake.send_event(json!({
        "type":"session.text.delta","id":"evt_byte_too_large",
        "data":{"sessionID":byte_running.native_session_id,"assistantMessageID":"msg_byte","ordinal":0,
                "delta":"x".repeat(256)}
    }));
    byte_running.submit_task.take().unwrap().await.unwrap();
    byte_fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_byte_late_success",
        "data":{"sessionID":byte_running.native_session_id}
    }));
    let db = rusqlite::Connection::open(byte_running.state.join("chat.sqlite")).unwrap();
    let (truncated, needs_review): (i64, i64) = db
        .query_row(
            "SELECT truncated, needs_review FROM chat_session_buffers WHERE session_id = 'clw_ses_disconnect'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((truncated, needs_review), (1, 1));
    let bytes: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(LENGTH(CAST(event_json AS BLOB))), 0) FROM chat_outbound_events",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(bytes <= 128);
    let events = db
        .prepare("SELECT event_json FROM chat_outbound_events")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(events.iter().all(|event| !event.contains("xxx")));
    assert!(events.iter().all(|event| !event.contains("succeeded")));
}

#[tokio::test]
async fn daemon_shared_buffer_eviction_marks_only_the_truncated_session() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_a = "req_shared_buffer_a001";
    let mut first = start_turn_configured(&fake, &work, request_a, Some((2, 16 * 1024))).await;
    recv_event_kind(&mut first.rx, "status").await;
    let request_b = "req_shared_buffer_b001";
    let second = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: request_b.into(),
        session_id: "clw_ses_shared_buffer_b".into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: std::fs::canonicalize(work.path().join("project"))
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "second independent session".into(),

        references: Vec::new(),
    };
    first.chat.spawn_submit(second, first.tx.clone());
    assert_eq!(recv_type(&mut first.rx, "chat_ack").await["ok"], true);
    assert!(
        fake.wait_for(|state| state.session_prompts.len() == 2)
            .await
    );
    let native_b = fake.state.lock().unwrap().session_prompts[1].0.clone();
    let inbox_b = fake.state.lock().unwrap().session_prompts[1].1.clone();
    fake.send_event(json!({
        "type":"session.inbox.delivered","id":"evt_shared_buffer_b_delivery",
        "data":{"sessionID":native_b,"inboxID":inbox_b}
    }));
    loop {
        let event = recv_event_kind(&mut first.rx, "status").await;
        if event["request_id"] == request_b {
            break;
        }
    }

    let generation = first.chat.attach_outbound(first.tx.clone());
    first.chat.detach_outbound(generation);
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_shared_buffer_b_delta",
        "data":{"sessionID":native_b,"assistantMessageID":"msg_shared_b","ordinal":0,
                "delta":"only B receives new output"}
    }));
    wait_for_buffered_event(&first.state, request_b, "only B receives new output").await;
    let db = rusqlite::Connection::open(first.state.join("chat.sqlite")).unwrap();
    let flags = |session: &str| {
        db.query_row(
            "SELECT truncated, needs_review FROM chat_session_buffers WHERE session_id = ?1",
            [session],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap()
    };
    assert_eq!(flags("clw_ses_disconnect"), (1, 1));
    assert_eq!(flags("clw_ses_shared_buffer_b"), (0, 0));
    first.chat.shutdown().await;
}

#[tokio::test]
async fn daemon_snapshot_self_eviction_rolls_back_rows_flags_and_realtime_frames() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_recovery_seed_0001";
    let mut running = start_turn_configured(&fake, &work, request_id, Some((1, 16 * 1024))).await;
    let first_sent_frame = recv_event_kind(&mut running.rx, "status").await;
    assert_eq!(first_sent_frame["request_id"], request_id);
    assert_eq!(first_sent_frame["event_id"], format!("{request_id}:1"));
    assert_eq!(first_sent_frame["daemon_seq"], 1);
    let inbox_id = fake.state.lock().unwrap().session_prompts[0].1.clone();
    let generation = running.chat.attach_outbound(running.tx.clone());
    running.chat.detach_outbound(generation);
    drop(running.rx);
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_self_evict_delta",
        "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_self_evict","ordinal":0,"delta":"buffered old delta"}
    }));
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_self_evict_done",
        "data":{"sessionID":running.native_session_id}
    }));
    let _ = wait_for_buffered_terminal(&running.state, request_id).await;
    running.submit_task.take().unwrap().await.unwrap();
    fake.state.lock().unwrap().history = json!({
        "data": [
            {"id": inbox_id, "type": "user", "text": "continue"},
            {"id": "msg_self_evict", "type": "assistant", "content": [{"type": "text", "text": "snapshot answer"}]},
            {"id": "idle_self_evict", "type": "idle", "outcome": "succeeded"}
        ]
    });
    let db = rusqlite::Connection::open(running.state.join("chat.sqlite")).unwrap();
    let before_rows = db
        .prepare("SELECT event_id, daemon_seq, event_json, acked FROM chat_outbound_events WHERE request_id = ?1 ORDER BY daemon_seq")
        .unwrap()
        .query_map([request_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?, row.get::<_, i64>(3)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let before_flags: (i64, i64) = db
        .query_row("SELECT truncated, needs_review FROM chat_session_buffers WHERE session_id = 'clw_ses_disconnect'", [], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    drop(db);

    let (sync_tx, mut sync_rx) = mpsc::unbounded_channel();
    running
        .chat
        .attach_outbound_with_server_generation(sync_tx.clone(), Some(2));
    running
        .chat
        .handle_sync_request(
            ChatSyncRequest {
                message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                environment_id: "env_pair".into(),
                connection_generation: 2,
                expected_system_account: account(),
                sync_round_id: None,
                chunk_index: None,
                chunk_count: None,
                final_chunk: None,
                sessions: vec![ChatSyncSessionCursor {
                    session_id: "clw_ses_disconnect".into(),
                    last_daemon_seq: 0,
                    active_request_id: Some(request_id.into()),
                    unverified_request_id: None,
                    has_accepted_request: true,
                }],
            },
            sync_tx,
        )
        .await;
    let done = recv_type(&mut sync_rx, "chat_sync_done").await;
    assert_eq!(done["sessions"][0]["state"], "needs_verification");
    assert_eq!(done["sessions"][0]["reason"], "buffer_truncated");
    assert_eq!(done["sessions"][0]["unverified_request_id"], request_id);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sync_rx.recv())
            .await
            .is_err()
    );
    let ordered_daemon_fixture = [
        json!({
            "type": "chat_event",
            "request_id": request_id,
            "event_id": first_sent_frame["event_id"],
            "daemon_seq": first_sent_frame["daemon_seq"],
            "event": {"kind": "status", "status": "running"},
        }),
        json!({
            "type": "chat_sync_done",
            "request_id": request_id,
            "reason": done["sessions"][0]["reason"],
        }),
    ];
    assert_eq!(
        ordered_daemon_fixture[0]["event_id"],
        format!("{request_id}:1")
    );
    assert_eq!(ordered_daemon_fixture[0]["daemon_seq"], 1);
    assert_eq!(ordered_daemon_fixture[1]["reason"], "buffer_truncated");
    let db = rusqlite::Connection::open(running.state.join("chat.sqlite")).unwrap();
    let after_rows = db
        .prepare("SELECT event_id, daemon_seq, event_json, acked FROM chat_outbound_events WHERE request_id = ?1 ORDER BY daemon_seq")
        .unwrap()
        .query_map([request_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?, row.get::<_, i64>(3)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let after_flags: (i64, i64) = db
        .query_row("SELECT truncated, needs_review FROM chat_session_buffers WHERE session_id = 'clw_ses_disconnect'", [], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    assert_eq!(
        after_rows, before_rows,
        "self-eviction must restore every old row field"
    );
    assert_eq!(
        after_flags, before_flags,
        "self-eviction must restore both buffer flags"
    );
    assert_eq!(after_rows.len(), 1);
    assert!(after_rows.iter().all(|row| row.3 == 0));
    running.chat.shutdown().await;
}

#[tokio::test]
async fn daemon_high_water_read_failure_keeps_barrier_until_fresh_sync_retry() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_high_water_failure01";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    let generation = running.chat.attach_outbound(running.tx.clone());
    running.chat.detach_outbound(generation);
    drop(running.rx);
    let (sync_tx, mut sync_rx) = mpsc::unbounded_channel();
    running
        .chat
        .attach_outbound_with_server_generation(sync_tx.clone(), Some(3));
    running.chat.inject_round_start_high_water_failure();
    let request = || ChatSyncRequest {
        message_type: CHAT_SYNC_REQUEST_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 3,
        expected_system_account: account(),
        sync_round_id: None,
        chunk_index: None,
        chunk_count: None,
        final_chunk: None,
        sessions: vec![ChatSyncSessionCursor {
            session_id: "clw_ses_disconnect".into(),
            last_daemon_seq: 0,
            active_request_id: None,
            unverified_request_id: None,
            has_accepted_request: false,
        }],
    };
    running
        .chat
        .handle_sync_request(request(), sync_tx.clone())
        .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sync_rx.recv())
            .await
            .is_err()
    );
    let old_unacked: i64 = rusqlite::Connection::open(running.state.join("chat.sqlite"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM chat_outbound_events WHERE request_id = ?1 AND acked = 0",
            [request_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(old_unacked > 0);
    let old_event_ids: Vec<String> = rusqlite::Connection::open(running.state.join("chat.sqlite"))
        .unwrap()
        .prepare("SELECT event_id FROM chat_outbound_events WHERE request_id = ?1 AND acked = 0 ORDER BY daemon_seq")
        .unwrap()
        .query_map([request_id], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(old_event_ids.len() as i64, old_unacked);
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_after_high_water_failure",
        "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_after_failure","ordinal":0,"delta":"persisted after failed capture"}
    }));
    wait_for_buffered_event(&running.state, request_id, "persisted after failed capture").await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sync_rx.recv())
            .await
            .is_err()
    );
    let db = rusqlite::Connection::open(running.state.join("chat.sqlite")).unwrap();
    for event_id in &old_event_ids {
        let acked: i64 = db
            .query_row(
                "SELECT acked FROM chat_outbound_events WHERE event_id = ?1",
                [event_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            acked, 0,
            "failed high-water capture must retain old row unacked"
        );
    }
    running.chat.handle_sync_request(request(), sync_tx).await;
    let batch = recv_type(&mut sync_rx, "chat_sync_batch").await;
    let matching = batch["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event"]["delta"] == "persisted after failed capture")
        .count();
    assert_eq!(
        matching, 1,
        "fresh sync must replay the post-failure event once"
    );
    let _done = recv_type(&mut sync_rx, "chat_sync_done").await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sync_rx.recv())
            .await
            .is_err()
    );
    let db = rusqlite::Connection::open(running.state.join("chat.sqlite")).unwrap();
    let unacked: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM chat_outbound_events WHERE request_id = ?1 AND acked = 0",
            [request_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(unacked >= old_unacked);
    running.chat.shutdown().await;
}

#[tokio::test]
async fn daemon_production_chunk_interleave_delayed_ack_drains_new_event_once() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_chunk_interleave_0001";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    let generation = running.chat.attach_outbound(running.tx.clone());
    running.chat.detach_outbound(generation);
    drop(running.rx);
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_chunk_old",
        "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_chunk","ordinal":0,"delta":"old before high water"}
    }));
    wait_for_buffered_event(&running.state, request_id, "old before high water").await;
    let high_water_before_chunk0: i64 =
        rusqlite::Connection::open(running.state.join("chat.sqlite"))
            .unwrap()
            .query_row(
                "SELECT COALESCE(MAX(daemon_seq), 0) FROM chat_outbound_events",
                [],
                |row| row.get(0),
            )
            .unwrap();
    let (sync_tx, mut sync_rx) = mpsc::unbounded_channel();
    running
        .chat
        .attach_outbound_with_server_generation(sync_tx.clone(), Some(4));
    let request = |index: u32, final_chunk: bool, sessions| ChatSyncRequest {
        message_type: CHAT_SYNC_REQUEST_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 4,
        expected_system_account: account(),
        sync_round_id: Some("round-production-interleave".into()),
        chunk_index: Some(index),
        chunk_count: Some(2),
        final_chunk: Some(final_chunk),
        sessions,
    };
    running
        .chat
        .handle_sync_request(request(0, false, Vec::new()), sync_tx.clone())
        .await;
    let _chunk0_done = recv_type(&mut sync_rx, "chat_sync_done").await;
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_chunk_new",
        "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_chunk_new","ordinal":0,"delta":"new after high water"}
    }));
    wait_for_buffered_event(&running.state, request_id, "new after high water").await;
    let new_sequence: i64 = rusqlite::Connection::open(running.state.join("chat.sqlite"))
        .unwrap()
        .query_row("SELECT daemon_seq FROM chat_outbound_events WHERE event_json LIKE '%new after high water%'", [], |row| row.get(0))
        .unwrap();
    assert!(new_sequence > high_water_before_chunk0);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sync_rx.recv())
            .await
            .is_err()
    );
    let sessions = vec![ChatSyncSessionCursor {
        session_id: "clw_ses_disconnect".into(),
        last_daemon_seq: 0,
        active_request_id: None,
        unverified_request_id: None,
        has_accepted_request: false,
    }];
    running
        .chat
        .handle_sync_request(request(1, true, sessions), sync_tx)
        .await;
    let batch = recv_type(&mut sync_rx, "chat_sync_batch").await;
    let events = batch["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event["event"]["delta"] == "old before high water")
    );
    assert!(
        !events
            .iter()
            .any(|event| event["event"]["delta"] == "new after high water")
    );
    let _done = recv_type(&mut sync_rx, "chat_sync_done").await;
    let drained = recv_type(&mut sync_rx, "chat_event").await;
    assert_eq!(drained["event"]["delta"], "new after high water");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sync_rx.recv())
            .await
            .is_err()
    );
    running.chat.shutdown().await;
}

#[tokio::test]
async fn daemon_disconnect_during_session_create_converges_retry_without_stuck_pending() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let state = state_dir(&work, "state");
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
    let chat = Arc::new(
        ChatService::new("env_pair", account(), definitions, &state)
            .unwrap()
            .with_pending_wait(Duration::from_secs(2)),
    );
    let (entered_tx, mut entered_rx) = watch::channel(false);
    let (release_tx, release_rx) = watch::channel(false);
    fake.state.lock().unwrap().session_create_gate = Some((entered_tx, release_rx));
    let request = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: "req_disconnect_create_001".into(),
        session_id: "clw_disconnect_create".into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: std::fs::canonicalize(&project)
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "controlled create".into(),

        references: Vec::new(),
    };
    let (old_tx, mut old_rx) = mpsc::unbounded_channel();
    let old_generation = chat.attach_outbound(old_tx.clone());
    chat.spawn_submit(request.clone(), old_tx);
    tokio::time::timeout(
        Duration::from_secs(5),
        entered_rx.wait_for(|entered| *entered),
    )
    .await
    .expect("first request must reach the create gate")
    .unwrap();

    // The production disconnect path detaches this generation but does not
    // abort the service-owned submit operation.
    chat.detach_outbound(old_generation);
    release_tx.send(true).unwrap();
    let (new_tx, mut new_rx) = mpsc::unbounded_channel();
    chat.attach_outbound(new_tx.clone());
    chat.spawn_submit(request.clone(), new_tx);
    let ack = recv_type(&mut new_rx, "chat_ack").await;
    assert_eq!(
        ack["ok"], true,
        "retry must converge instead of request_in_progress"
    );
    assert!(
        fake.wait_for(|state| state.session_prompts.len() == 1)
            .await
    );
    assert_eq!(fake.state.lock().unwrap().sessions.len(), 1);
    assert!(
        old_rx.try_recv().is_ok(),
        "original operation also converged to an ACK"
    );
    chat.shutdown().await;
}

#[tokio::test]
async fn daemon_disconnect_during_interaction_reply_does_not_leave_claimed_pending() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_interaction_disconnect1";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    let permission = json!({
        "id":"per_disconnect_reply","sessionID":running.native_session_id,"action":"write",
        "resources":["allowed.txt"],"save":["*"],"message":"controlled decision",
        "source":{"type":"tool","messageID":"msg_1","id":"call_1"}
    });
    fake.state.lock().unwrap().permission_detail = json!({"data":permission});
    fake.send_event(json!({
        "type":"permission.asked","id":"evt_disconnect_reply","data":permission
    }));
    recv_event_kind(&mut running.rx, "permission").await;
    let (entered_tx, mut entered_rx) = watch::channel(false);
    let (release_tx, release_rx) = watch::channel(false);
    fake.state.lock().unwrap().interaction_reply_gate = Some((entered_tx, release_rx));
    let reply = ChatInteractionReply {
        message_type: "chat_interaction_reply".into(),
        interaction_id: "permission:per_disconnect_reply".into(),
        request_id: request_id.into(),
        session_id: "clw_ses_disconnect".into(),
        environment_id: "env_pair".into(),
        expected_system_account: account(),
        kind: InteractionKind::Permission,
        decision: InteractionDecision::Once,
        answer: None,
        message: None,
    };
    let generation = running.chat.attach_outbound(running.tx.clone());
    running
        .chat
        .spawn_interaction(reply.clone(), running.tx.clone());
    tokio::time::timeout(
        Duration::from_secs(5),
        entered_rx.wait_for(|entered| *entered),
    )
    .await
    .expect("first reply must reach the upstream gate")
    .unwrap();
    running.chat.detach_outbound(generation);
    release_tx.send(true).unwrap();
    assert_eq!(
        recv_type(&mut running.rx, "chat_interaction_ack").await["outcome"],
        "applied"
    );

    let (new_tx, mut new_rx) = mpsc::unbounded_channel();
    running.chat.attach_outbound(new_tx.clone());
    running.chat.spawn_interaction(reply, new_tx);
    let retry = recv_type(&mut new_rx, "chat_interaction_ack").await;
    assert_eq!(retry["outcome"], "not_pending");
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| {
                method == "POST" && path.ends_with("/permission/per_disconnect_reply/reply")
            })
            .count(),
        1
    );
    running.chat.shutdown().await;
}

#[tokio::test]
async fn daemon_fatal_shutdown_aborts_turn_and_stops_adapter_without_interrupt() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_fatal_shutdown_001";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    let pid: i32 = std::fs::read_to_string(work.path().join("adapter.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(process_alive(pid));

    running.chat.shutdown().await;
    tokio::time::timeout(Duration::from_secs(5), running.submit_task.take().unwrap())
        .await
        .expect("shutdown must close the turn completion wait")
        .unwrap();
    for _ in 0..250 {
        if !process_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !process_alive(pid),
        "adapter child must not survive shutdown"
    );
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| { !(method == "POST" && path.ends_with("/interrupt")) })
    );

    // Once terminal shutdown starts, no new service-owned operation can run.
    let (tx, mut rx) = mpsc::unbounded_channel();
    running.chat.spawn_interaction(
        ChatInteractionReply {
            message_type: "chat_interaction_reply".into(),
            interaction_id: "permission:no_such".into(),
            request_id: request_id.into(),
            session_id: "clw_ses_disconnect".into(),
            environment_id: "env_pair".into(),
            expected_system_account: account(),
            kind: InteractionKind::Permission,
            decision: InteractionDecision::Once,
            answer: None,
            message: None,
        },
        tx,
    );
    assert!(matches!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv()).await,
        Ok(None)
    ));
}

#[tokio::test]
async fn daemon_wire_oversized_tool_event_falls_back_to_incomplete_without_storing_raw_event() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_wire_oversize_tool1";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    let oversized_name = "tool".repeat(DAEMON_WS_MAX_MESSAGE_BYTES);
    fake.send_event(json!({
        "type":"session.tool.input.started","id":"evt_wire_oversize_tool",
        "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_wire_tool",
                "id":"call_wire_tool","name":oversized_name}
    }));
    let terminal = recv_event_kind(&mut running.rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], "incomplete");
    assert_eq!(terminal["event"]["error"], "stream_error");
    running.submit_task.take().unwrap().await.unwrap();
    let db = rusqlite::Connection::open(running.state.join("chat.sqlite")).unwrap();
    let events = db
        .prepare("SELECT event_json FROM chat_outbound_events WHERE request_id = ?1")
        .unwrap()
        .query_map([request_id], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        events
            .iter()
            .any(|event| { event.contains("incomplete") && event.contains("stream_error") })
    );
    assert!(
        events
            .iter()
            .all(|event| event.len() < DAEMON_WS_MAX_MESSAGE_BYTES)
    );
    assert!(events.iter().all(|event| !event.contains("tooltooltool")));
}

#[tokio::test]
async fn daemon_bounded_outbound_full_or_closed_never_drops_buffered_events() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_bounded_outbound_01";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    let (bounded_tx, bounded_rx) = mpsc::channel(1);
    running.chat.attach_bounded_outbound(bounded_tx);
    // Do not consume: one event fills the queue and later try_send calls fail.
    let _keep_queue_full = bounded_rx;
    for (id, delta) in [("evt_queue_a", "queued"), ("evt_queue_b", "spilled")] {
        fake.send_event(json!({
            "type":"session.text.delta","id":id,
            "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_queue","ordinal":0,"delta":delta}
        }));
    }
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_queue_done",
        "data":{"sessionID":running.native_session_id}
    }));
    let rows = wait_for_buffered_terminal(&running.state, request_id).await;
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().any(|(_, _, event)| event.contains("queued")));
    assert!(rows.iter().any(|(_, _, event)| event.contains("spilled")));
}

#[tokio::test]
async fn daemon_buffered_failures_exclude_upstream_bodies_and_credentials() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_buffer_redaction_01";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    let generation = running.chat.attach_outbound(running.tx.clone());
    running.chat.detach_outbound(generation);
    drop(running.rx);
    running.submit_task.take().unwrap().abort();
    fake.send_event(json!({
        "type":"session.execution.failed","id":"evt_buffer_secret",
        "data":{"sessionID":running.native_session_id,"error":{
            "type":"RateLimitError","status":429,"message":"UPSTREAM_BUFFER_SECRET",
            "response":{"body":"UPSTREAM_BUFFER_BODY","headers":{"authorization":"Bearer UPSTREAM_BUFFER_TOKEN"}}
        }}
    }));
    for _ in 0..250 {
        let found = rusqlite::Connection::open(running.state.join("chat.sqlite"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_outbound_events WHERE request_id = ?1
                 AND event_json LIKE '%rate_limited%'",
                [request_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        if found == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let db_bytes = std::fs::read(running.state.join("chat.sqlite")).unwrap();
    let searchable = String::from_utf8_lossy(&db_bytes);
    for secret in [
        "UPSTREAM_BUFFER_SECRET",
        "UPSTREAM_BUFFER_BODY",
        "UPSTREAM_BUFFER_TOKEN",
    ] {
        assert!(!searchable.contains(secret));
    }
    let events = wait_for_buffered_event(&running.state, request_id, "rate_limited").await;
    assert!(
        events
            .iter()
            .all(|event| !event.contains("UPSTREAM_BUFFER"))
    );
}

async fn wait_for_buffered_event(state: &Path, request_id: &str, needle: &str) -> Vec<String> {
    for _ in 0..250 {
        let events = {
            let db = rusqlite::Connection::open(state.join("chat.sqlite")).unwrap();
            let mut stmt = db.prepare(
                "SELECT event_json FROM chat_outbound_events WHERE request_id = ?1 ORDER BY daemon_seq",
            ).unwrap();
            stmt.query_map([request_id], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        if events.iter().any(|event| event.contains(needle)) {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for buffered event containing {needle}");
}

#[tokio::test]
async fn daemon_buffer_store_failure_releases_active_turn_for_next_request() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_store_failure_0001";
    let mut running = start_turn(&fake, &work, request_id).await;
    recv_event_kind(&mut running.rx, "status").await;
    rusqlite::Connection::open(running.state.join("chat.sqlite"))
        .unwrap()
        .execute_batch("DROP TABLE chat_outbound_events;")
        .unwrap();
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_store_failure",
        "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_store","ordinal":0,"delta":"cannot persist"}
    }));
    running.submit_task.take().unwrap().await.unwrap();

    let (next_tx, mut next_rx) = mpsc::unbounded_channel();
    running.chat.attach_outbound(next_tx.clone());
    let next_submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: "req_store_failure_0002".into(),
        session_id: "clw_ses_disconnect".into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: std::fs::canonicalize(work.path().join("project"))
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: false,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "must not remain blocked".into(),

        references: Vec::new(),
    };
    let chat = Arc::clone(&running.chat);
    tokio::spawn(async move { chat.handle_submit(next_submit, next_tx).await });
    assert_eq!(recv_type(&mut next_rx, "chat_ack").await["ok"], true);
    assert!(
        fake.wait_for(|state| state.session_prompts.len() >= 2)
            .await
    );
}

#[tokio::test]
async fn disconnect_during_submit_approval_and_delivery_executes_counted_operation_once() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let state = state_dir(&work, "state");
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let canonical = std::fs::canonicalize(&project).unwrap();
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
    let chat = Arc::new(
        ChatService::new("env_pair", account(), definitions, &state)
            .unwrap()
            .with_pending_wait(Duration::from_secs(2)),
    );

    // Phase 1: Disconnect DURING SUBMIT (gated inside POST /api/session).
    let (entered_create, mut entered_create_rx) = watch::channel(false);
    let (release_create, release_create_rx) = watch::channel(false);
    fake.state.lock().unwrap().session_create_gate = Some((entered_create, release_create_rx));
    let request_id = "req_three_phase_0001";
    let session_id = "clw_ses_three_phase";
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: request_id.into(),
        session_id: session_id.into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: canonical.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "counted harmless operation".into(),

        references: Vec::new(),
    };
    let (tx1, mut rx1) = mpsc::unbounded_channel();
    let gen1 = chat.attach_outbound(tx1.clone());
    chat.spawn_submit(submit.clone(), tx1);
    tokio::time::timeout(
        Duration::from_secs(5),
        entered_create_rx.wait_for(|entered| *entered),
    )
    .await
    .expect("submit must reach session create gate")
    .unwrap();
    // Cut WSS connection while submit is in flight, then release upstream.
    chat.detach_outbound(gen1);
    release_create.send(true).unwrap();
    assert_eq!(recv_type(&mut rx1, "chat_ack").await["ok"], true);
    drop(rx1);

    // Reconnect (gen 2) and explicitly retry the SAME request_id: must
    // deduplicate from local chat_requests without executing a second create/prompt.
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    let gen2 = chat.attach_outbound_with_server_generation(tx2.clone(), Some(2));
    chat.spawn_submit(submit.clone(), tx2.clone());
    assert_eq!(recv_type(&mut rx2, "chat_ack").await["ok"], true);
    assert!(fake.wait_for(|s| s.session_prompts.len() == 1).await);
    let native_id = fake.state.lock().unwrap().session_prompts[0].0.clone();
    let inbox_id = fake.state.lock().unwrap().session_prompts[0].1.clone();
    fake.send_event(json!({
        "type":"session.inbox.delivered","id":"evt_3p_delivered",
        "data":{"sessionID":native_id,"inboxID":inbox_id}
    }));
    let status_evt = recv_event_kind(&mut rx2, "status").await;
    let seq1 = status_evt["daemon_seq"].as_u64().unwrap();
    assert_eq!(
        status_evt["event_id"],
        json!(format!("{request_id}:{seq1}"))
    );
    chat.handle_event_ack(ChatEventAck {
        message_type: CHAT_EVENT_ACK_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 2,
        session_id: session_id.into(),
        event_id: None,
        through_daemon_seq: seq1,
    });

    // Phase 2: Disconnect DURING APPROVAL (permission asked offline + gated reply).
    chat.detach_outbound(gen2);
    drop(rx2);
    let permission = json!({
        "id":"per_3p","sessionID":native_id,"action":"write",
        "resources":["counter.txt"],"save":["*"],"message":"Increment counter once",
        "source":{"type":"tool","messageID":"msg_3p","id":"call_3p"}
    });
    fake.state.lock().unwrap().permission_detail = json!({"data": permission});
    fake.send_event(json!({
        "type":"permission.asked","id":"evt_3p_perm","data": permission
    }));
    wait_for_buffered_event(&state, request_id, "per_3p").await;

    // Reconnect (gen 3) and sync: Daemon replays permission event + reports active_interactions.
    let (tx3, mut rx3) = mpsc::unbounded_channel();
    let gen3 = chat.attach_outbound(tx3.clone());
    chat.handle_sync_request(
        ChatSyncRequest {
            message_type: CHAT_SYNC_REQUEST_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: 3,
            expected_system_account: account(),
            sync_round_id: None,
            chunk_index: None,
            chunk_count: None,
            final_chunk: None,
            sessions: vec![ChatSyncSessionCursor {
                session_id: session_id.into(),
                last_daemon_seq: seq1,
                active_request_id: Some(request_id.into()),
                unverified_request_id: None,
                has_accepted_request: true,
            }],
        },
        tx3.clone(),
    )
    .await;
    let batch3 = recv_type(&mut rx3, "chat_sync_batch").await;
    let perm_seq = batch3["events"][0]["daemon_seq"].as_u64().unwrap();
    assert_eq!(batch3["events"][0]["event"]["kind"], "permission");
    let done3 = recv_type(&mut rx3, "chat_sync_done").await;
    assert_eq!(done3["sessions"][0]["state"], "synced");
    assert_eq!(
        done3["sessions"][0]["active_interactions"],
        json!(["permission:per_3p"])
    );
    chat.handle_event_ack(ChatEventAck {
        message_type: CHAT_EVENT_ACK_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 3,
        session_id: session_id.into(),
        event_id: None,
        through_daemon_seq: perm_seq,
    });

    // Gate upstream reply, disconnect mid-reply, verify decision applies ONCE.
    let (entered_reply, mut entered_reply_rx) = watch::channel(false);
    let (release_reply, release_reply_rx) = watch::channel(false);
    fake.state.lock().unwrap().interaction_reply_gate = Some((entered_reply, release_reply_rx));
    let approval = ChatInteractionReply {
        message_type: "chat_interaction_reply".into(),
        interaction_id: "permission:per_3p".into(),
        request_id: request_id.into(),
        session_id: session_id.into(),
        environment_id: "env_pair".into(),
        expected_system_account: account(),
        kind: InteractionKind::Permission,
        decision: InteractionDecision::Once,
        answer: None,
        message: None,
    };
    chat.spawn_interaction(approval.clone(), tx3.clone());
    tokio::time::timeout(
        Duration::from_secs(5),
        entered_reply_rx.wait_for(|entered| *entered),
    )
    .await
    .expect("approval must reach upstream gate")
    .unwrap();
    chat.detach_outbound(gen3);
    release_reply.send(true).unwrap();
    assert_eq!(
        recv_type(&mut rx3, "chat_interaction_ack").await["outcome"],
        "applied"
    );
    drop(rx3);

    // Phase 3: Disconnect DURING RESULT DELIVERY (delta + text + terminal arrive offline).
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_3p_delta",
        "data":{"sessionID":native_id,"assistantMessageID":"msg_3p","ordinal":0,"delta":"counted=1"}
    }));
    fake.send_event(json!({
        "type":"session.text.ended","id":"evt_3p_text",
        "data":{"sessionID":native_id,"assistantMessageID":"msg_3p","ordinal":0,"text":"counted=1"}
    }));
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_3p_done",
        "data":{"sessionID":native_id}
    }));
    wait_for_buffered_terminal(&state, request_id).await;

    // Reconnect (gen 4): replay missing delivery events once, ACK & prune, and
    // verify duplicate interaction reply is rejected as not_pending.
    let (tx4, mut rx4) = mpsc::unbounded_channel();
    chat.attach_outbound(tx4.clone());
    chat.handle_sync_request(
        ChatSyncRequest {
            message_type: CHAT_SYNC_REQUEST_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: 4,
            expected_system_account: account(),
            sync_round_id: None,
            chunk_index: None,
            chunk_count: None,
            final_chunk: None,
            sessions: vec![ChatSyncSessionCursor {
                session_id: session_id.into(),
                last_daemon_seq: perm_seq,
                active_request_id: Some(request_id.into()),
                unverified_request_id: None,
                has_accepted_request: true,
            }],
        },
        tx4.clone(),
    )
    .await;
    let batch4 = recv_type(&mut rx4, "chat_sync_batch").await;
    let events4 = batch4["events"].as_array().unwrap();
    assert_eq!(events4.len(), 3);
    assert_eq!(events4[0]["event"]["kind"], "delta");
    assert_eq!(events4[1]["event"]["kind"], "text");
    assert_eq!(events4[2]["event"]["kind"], "terminal");
    assert_eq!(events4[2]["event"]["status"], "succeeded");
    let final_seq = events4[2]["daemon_seq"].as_u64().unwrap();
    let done4 = recv_type(&mut rx4, "chat_sync_done").await;
    assert_eq!(done4["sessions"][0]["state"], "synced");
    for event in events4 {
        chat.handle_event_ack(ChatEventAck {
            message_type: CHAT_EVENT_ACK_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: 4,
            session_id: session_id.into(),
            event_id: event["event_id"].as_str().map(str::to_owned),
            through_daemon_seq: event["daemon_seq"].as_u64().unwrap(),
        });
    }
    // Second sync on a fresh reconnect (gen 5) after ACK emits ZERO batches
    // (buffer fully pruned).
    let (tx5, mut rx5) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx5.clone(), Some(5));
    chat.handle_sync_request(
        ChatSyncRequest {
            message_type: CHAT_SYNC_REQUEST_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: 5,
            expected_system_account: account(),
            sync_round_id: None,
            chunk_index: None,
            chunk_count: None,
            final_chunk: None,
            sessions: vec![ChatSyncSessionCursor {
                session_id: session_id.into(),
                last_daemon_seq: final_seq,
                active_request_id: None,
                unverified_request_id: None,
                has_accepted_request: true,
            }],
        },
        tx5.clone(),
    )
    .await;
    let done5 = recv_frame(&mut rx5).await;
    assert_eq!(done5["type"], "chat_sync_done");
    assert_eq!(done5["sessions"][0]["state"], "synced");

    // Duplicate approval attempt after delivery must never hit upstream again.
    chat.handle_interaction(approval, tx5).await;
    assert_eq!(
        recv_type(&mut rx5, "chat_interaction_ack").await["outcome"],
        "not_pending"
    );

    // Exact upstream execution counts: 1 session create, 1 prompt, 1 approval reply, 0 interrupts.
    let requests = fake.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|(m, p, _)| m == "POST" && p == "/api/session")
            .count(),
        1
    );
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
    assert_eq!(
        requests
            .iter()
            .filter(|(m, p, _)| m == "POST" && p.ends_with("/permission/per_3p/reply"))
            .count(),
        1
    );
    assert_eq!(
        requests
            .iter()
            .filter(|(m, p, _)| m == "POST" && p.ends_with("/interrupt"))
            .count(),
        0
    );
    chat.shutdown().await;
}

#[tokio::test]
async fn reconnect_truncation_or_daemon_restart_uses_snapshot_or_marks_needs_verification() {
    // Part A: Buffer truncation with unambiguous OpenCode history recovers via snapshot.
    {
        let work = TempDir::new().unwrap();
        let fake = start_fake().await;
        let request_id = "req_trunc_snapshot_01";
        let mut running =
            start_turn_configured(&fake, &work, request_id, Some((3, 16 * 1024))).await;
        let status_evt = recv_event_kind(&mut running.rx, "status").await;
        let last_server_seq = status_evt["daemon_seq"].as_u64().unwrap();
        let native_id = running.native_session_id.clone();
        let inbox_id = fake.state.lock().unwrap().session_prompts[0].1.clone();
        let generation = running.chat.attach_outbound(running.tx.clone());
        running.chat.detach_outbound(generation);
        drop(running.rx);

        for (id, delta) in [
            ("evt_t1", "chunk-1"),
            ("evt_t2", "chunk-2"),
            ("evt_t3", "chunk-3"),
        ] {
            fake.send_event(json!({
                "type":"session.text.delta","id":id,
                "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_t","ordinal":0,"delta":delta}
            }));
        }
        fake.send_event(json!({
            "type":"session.execution.succeeded","id":"evt_t_done",
            "data":{"sessionID":running.native_session_id}
        }));
        wait_for_buffered_terminal(&running.state, request_id).await;
        running.submit_task.take().unwrap().await.unwrap();
        let high_water_before_snapshot: i64 =
            rusqlite::Connection::open(running.state.join("chat.sqlite"))
                .unwrap()
                .query_row(
                    "SELECT COALESCE(MAX(daemon_seq), 0) FROM chat_outbound_events",
                    [],
                    |row| row.get(0),
                )
                .unwrap();

        fake.state.lock().unwrap().history = json!({
            "data": [
                {"id": inbox_id, "type": "user", "text": "continue"},
                {
                    "id": "msg_t",
                    "type": "assistant",
                    "content": [
                        {"type": "tool", "id": "call_snap", "name": "read", "state": {"status": "completed", "content": "UPSTREAM_RAW_TOOL_SECRET"}},
                        {"type": "text", "text": "snapshot verified answer"}
                    ]
                },
                {"id": "idle_t", "type": "idle", "outcome": "succeeded"}
            ]
        });

        let (sync_tx, mut sync_rx) = mpsc::unbounded_channel();
        running.chat.attach_outbound(sync_tx.clone());
        running
            .chat
            .handle_sync_request(
                ChatSyncRequest {
                    message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                    environment_id: "env_pair".into(),
                    connection_generation: 2,
                    expected_system_account: account(),
                    sync_round_id: None,
                    chunk_index: None,
                    chunk_count: None,
                    final_chunk: None,
                    sessions: vec![ChatSyncSessionCursor {
                        session_id: "clw_ses_disconnect".into(),
                        last_daemon_seq: last_server_seq,
                        active_request_id: Some(request_id.into()),
                        unverified_request_id: None,
                        has_accepted_request: true,
                    }],
                },
                sync_tx,
            )
            .await;
        let batch = recv_type(&mut sync_rx, "chat_sync_batch").await;
        let batch_text = batch.to_string();
        assert!(!batch_text.contains(&native_id));
        assert!(!batch_text.contains("UPSTREAM_RAW_TOOL_SECRET"));
        let events = batch["events"].as_array().unwrap();
        assert!(events.iter().any(|e| e["event"]["kind"] == "tool"));
        assert!(events.iter().any(|e| {
            e["event"]["kind"] == "text" && e["event"]["text"] == "snapshot verified answer"
        }));
        assert!(
            events.iter().any(|e| {
                e["event"]["kind"] == "terminal" && e["event"]["status"] == "succeeded"
            })
        );
        let done = recv_type(&mut sync_rx, "chat_sync_done").await;
        assert_eq!(done["sessions"][0]["state"], "synced");
        let snapshot_ids: Vec<String> = events
            .iter()
            .map(|event| event["event_id"].as_str().unwrap().to_owned())
            .collect();
        assert!(
            events.iter().all(|event| {
                event["daemon_seq"].as_i64().unwrap() > high_water_before_snapshot
            })
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), sync_rx.recv())
                .await
                .is_err()
        );
        let db = rusqlite::Connection::open(running.state.join("chat.sqlite")).unwrap();
        for event_id in snapshot_ids {
            let acked: i64 = db
                .query_row(
                    "SELECT acked FROM chat_outbound_events WHERE event_id = ?1",
                    [event_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                acked, 0,
                "snapshot rows remain unacked when Server delays ACK"
            );
        }
        assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
        running.chat.shutdown().await;
    }

    // Part B: Buffer truncation with ambiguous/overlapping history marks needs_verification
    // (never fakes success or re-prompts).
    {
        let work = TempDir::new().unwrap();
        let fake = start_fake().await;
        let request_id = "req_trunc_ambig_0001";
        let mut running =
            start_turn_configured(&fake, &work, request_id, Some((2, 16 * 1024))).await;
        let status_evt = recv_event_kind(&mut running.rx, "status").await;
        let last_server_seq = status_evt["daemon_seq"].as_u64().unwrap();
        let inbox_id = fake.state.lock().unwrap().session_prompts[0].1.clone();
        let generation = running.chat.attach_outbound(running.tx.clone());
        running.chat.detach_outbound(generation);
        drop(running.rx);

        for (id, delta) in [("evt_a1", "a1"), ("evt_a2", "a2")] {
            fake.send_event(json!({
                "type":"session.text.delta","id":id,
                "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_a","ordinal":0,"delta":delta}
            }));
        }
        fake.send_event(json!({
            "type":"session.execution.succeeded","id":"evt_a_done",
            "data":{"sessionID":running.native_session_id}
        }));
        wait_for_buffered_terminal(&running.state, request_id).await;
        running.submit_task.take().unwrap().await.unwrap();

        // Two delivered user prompts in one idle segment -> ADR-0014 Incomplete!
        fake.state.lock().unwrap().history = json!({
            "data": [
                {"id": inbox_id, "type": "user", "text": "first"},
                {"id": "msg_user_overlap", "type": "user", "text": "overlap"},
                {"id": "msg_a", "type": "assistant", "content": [{"type": "text", "text": "ambiguous"}]},
                {"id": "idle_a", "type": "idle", "outcome": "succeeded"}
            ]
        });

        let (sync_tx, mut sync_rx) = mpsc::unbounded_channel();
        running.chat.attach_outbound(sync_tx.clone());
        running
            .chat
            .handle_sync_request(
                ChatSyncRequest {
                    message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                    environment_id: "env_pair".into(),
                    connection_generation: 2,
                    expected_system_account: account(),
                    sync_round_id: None,
                    chunk_index: None,
                    chunk_count: None,
                    final_chunk: None,
                    sessions: vec![ChatSyncSessionCursor {
                        session_id: "clw_ses_disconnect".into(),
                        last_daemon_seq: last_server_seq,
                        active_request_id: Some(request_id.into()),
                        unverified_request_id: None,
                        has_accepted_request: true,
                    }],
                },
                sync_tx,
            )
            .await;
        // Must NOT emit a batch claiming succeeded; goes straight to NeedsVerification.
        let done = recv_frame(&mut sync_rx).await;
        assert_eq!(done["type"], "chat_sync_done");
        assert_eq!(done["sessions"][0]["state"], "needs_verification");
        assert_eq!(done["sessions"][0]["reason"], "history_incomplete");
        assert_eq!(done["sessions"][0]["unverified_request_id"], request_id);
        // The rows intentionally suppressed by failed snapshot verification
        // remain local and unacked. They must never be re-emitted as realtime
        // events after the conservative terminal and sync barrier release.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), sync_rx.recv())
                .await
                .is_err()
        );
        let db = rusqlite::Connection::open(running.state.join("chat.sqlite")).unwrap();
        let (suppressed, unacked): (i64, i64) = db
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(acked = 0), 0)
                 FROM chat_outbound_events WHERE request_id = ?1",
                [request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(suppressed > 0);
        assert_eq!(unacked, suppressed);
        assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
        running.chat.shutdown().await;
    }

    // Part C: Real Daemon restart (new ChatService on persisted chat.sqlite v3):
    // C1 recovers via snapshot when idle marker is present; C2 marks needs_verification
    // when no idle marker exists, never re-sending the prompt.
    {
        let work = TempDir::new().unwrap();
        let fake = start_fake().await;
        let request_id = "req_daemon_restart01";
        let mut running = start_turn(&fake, &work, request_id).await;
        let status_evt = recv_event_kind(&mut running.rx, "status").await;
        let last_server_seq = status_evt["daemon_seq"].as_u64().unwrap();
        let native_id = running.native_session_id.clone();
        let inbox_id = fake.state.lock().unwrap().session_prompts[0].1.clone();
        let state_path = running.state.clone();
        running.chat.shutdown().await;
        drop(running);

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
        let restarted =
            Arc::new(ChatService::new("env_pair", account(), definitions, &state_path).unwrap());

        // C2 first: no idle marker in upstream history -> conservative NeedsVerification.
        fake.state.lock().unwrap().history = json!({
            "data": [
                {"id": inbox_id, "type": "user", "text": "in progress"}
            ]
        });
        let (tx_unverified, mut rx_unverified) = mpsc::unbounded_channel();
        restarted.attach_outbound(tx_unverified.clone());
        restarted
            .handle_sync_request(
                ChatSyncRequest {
                    message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                    environment_id: "env_pair".into(),
                    connection_generation: 2,
                    expected_system_account: account(),
                    sync_round_id: None,
                    chunk_index: None,
                    chunk_count: None,
                    final_chunk: None,
                    sessions: vec![ChatSyncSessionCursor {
                        session_id: "clw_ses_disconnect".into(),
                        last_daemon_seq: last_server_seq,
                        active_request_id: Some(request_id.into()),
                        unverified_request_id: None,
                        has_accepted_request: true,
                    }],
                },
                tx_unverified,
            )
            .await;
        let done_unverified = recv_type(&mut rx_unverified, "chat_sync_done").await;
        assert_eq!(
            done_unverified["sessions"][0]["state"],
            "needs_verification"
        );
        assert_eq!(
            done_unverified["sessions"][0]["reason"],
            "history_incomplete"
        );
        assert_eq!(
            done_unverified["sessions"][0]["unverified_request_id"],
            request_id
        );

        // C1: clean upstream history is recovered through the verified snapshot.
        fake.state.lock().unwrap().history = json!({
            "data": [
                {"id": inbox_id, "type": "user", "text": "in progress"},
                {"id": "msg_r", "type": "assistant", "content": [{"type": "text", "text": "recovered after restart"}]},
                {"id": "idle_r", "type": "idle", "outcome": "succeeded"}
            ]
        });
        let (tx_recovered, mut rx_recovered) = mpsc::unbounded_channel();
        restarted.attach_outbound(tx_recovered.clone());
        restarted
            .handle_sync_request(
                ChatSyncRequest {
                    message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                    environment_id: "env_pair".into(),
                    connection_generation: 3,
                    expected_system_account: account(),
                    sync_round_id: None,
                    chunk_index: None,
                    chunk_count: None,
                    final_chunk: None,
                    sessions: vec![ChatSyncSessionCursor {
                        session_id: "clw_ses_disconnect".into(),
                        last_daemon_seq: last_server_seq,
                        active_request_id: Some(request_id.into()),
                        unverified_request_id: None,
                        has_accepted_request: true,
                    }],
                },
                tx_recovered,
            )
            .await;
        let batch = recv_type(&mut rx_recovered, "chat_sync_batch").await;
        let batch_text = batch.to_string();
        assert!(!batch_text.contains(&native_id));
        assert!(!batch_text.contains("UPSTREAM_RAW_TOOL_SECRET"));
        let events = batch["events"].as_array().unwrap();
        assert!(events.iter().any(|e| {
            e["event"]["kind"] == "text" && e["event"]["text"] == "recovered after restart"
        }));
        assert!(
            events.iter().any(|e| {
                e["event"]["kind"] == "terminal" && e["event"]["status"] == "succeeded"
            })
        );
        let done_recovered = recv_type(&mut rx_recovered, "chat_sync_done").await;
        assert_eq!(done_recovered["sessions"][0]["state"], "synced");
        // Never automatically re-submitted the prompt across restart!
        assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 1);
        restarted.shutdown().await;
    }
}

#[tokio::test]
async fn recovery_allows_same_native_session_continuation_or_explains_why_continuation_unavailable()
{
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let first_req = "req_cont_recover_001";
    let mut running = start_turn(&fake, &work, first_req).await;
    recv_event_kind(&mut running.rx, "status").await;
    let native_id = running.native_session_id.clone();
    let state_path = running.state.clone();
    let canonical = std::fs::canonicalize(work.path().join("project")).unwrap();
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_cont_first_done",
        "data":{"sessionID":native_id}
    }));
    recv_event_kind(&mut running.rx, "terminal").await;
    running.submit_task.take().unwrap().await.unwrap();
    // Simulate Daemon restart before continuation.
    running.chat.shutdown().await;
    drop(running);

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
    let restarted =
        Arc::new(ChatService::new("env_pair", account(), definitions, &state_path).unwrap());
    let (tx, mut rx) = mpsc::unbounded_channel();
    restarted.attach_outbound(tx.clone());

    let make_continuation = |req_id: &str| ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: req_id.into(),
        session_id: "clw_ses_disconnect".into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: canonical.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: false,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "continue same native session".into(),

        references: Vec::new(),
    };

    // 1. Valid native mapping and binding -> continuation succeeds on the SAME native session.
    restarted.spawn_submit(make_continuation("req_cont_valid_0001"), tx.clone());
    let ok_ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ok_ack["ok"], true);
    assert!(!ok_ack.to_string().contains(&native_id));
    assert!(fake.wait_for(|s| s.session_prompts.len() == 2).await);
    assert_eq!(fake.state.lock().unwrap().session_prompts[1].0, native_id);
    let inbox2 = fake.state.lock().unwrap().session_prompts[1].1.clone();
    fake.send_event(json!({
        "type":"session.inbox.delivered","id":"evt_cont_2_delivered",
        "data":{"sessionID":native_id,"inboxID":inbox2}
    }));
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_cont_2_done",
        "data":{"sessionID":native_id}
    }));
    recv_event_kind(&mut rx, "terminal").await;
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(m, p, _)| m == "POST" && p == "/api/session")
            .count(),
        1,
        "continuation must reuse the existing native session"
    );

    // 2. Upstream binding drifted (model changed) -> rejected synchronously with session_binding_changed.
    {
        let mut st = fake.state.lock().unwrap();
        st.session["model"]["id"] = json!("different-model");
        if let Some(entry) = st.sessions.get_mut(&native_id) {
            entry["model"]["id"] = json!("different-model");
        }
    }
    restarted.spawn_submit(make_continuation("req_cont_drift_0001"), tx.clone());
    let drift_ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(drift_ack["ok"], false);
    assert_eq!(drift_ack["error"], "session_binding_changed");
    assert!(!drift_ack.to_string().contains(&native_id));
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 2);

    // 3. Upstream native session vanished (HTTP 404) -> rejected with session_mapping_missing.
    fake.state.lock().unwrap().session_get_status = 404;
    restarted.spawn_submit(make_continuation("req_cont_gone_00001"), tx.clone());
    let gone_ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(gone_ack["ok"], false);
    assert_eq!(gone_ack["error"], "session_mapping_missing");
    assert!(!gone_ack.to_string().contains("UPSTREAM_SESSION_GET_SECRET"));
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 2);

    // 4. Local mapping deleted from chat.sqlite -> rejected with session_mapping_missing.
    fake.state.lock().unwrap().session_get_status = 200;
    rusqlite::Connection::open(state_path.join("chat.sqlite"))
        .unwrap()
        .execute(
            "DELETE FROM chat_sessions WHERE clowder_session_id = 'clw_ses_disconnect'",
            [],
        )
        .unwrap();
    restarted.spawn_submit(make_continuation("req_cont_missing_01"), tx.clone());
    let missing_ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(missing_ack["ok"], false);
    assert_eq!(missing_ack["error"], "session_mapping_missing");
    assert_eq!(fake.state.lock().unwrap().session_prompts.len(), 2);
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(m, p, _)| m == "POST" && p == "/api/session")
            .count(),
        1
    );
    restarted.shutdown().await;
}

#[tokio::test]
async fn reconnect_sync_reports_probed_capabilities_and_fails_closed_when_unconfirmed_or_non_interruptible()
 {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let first_req = "req_cap_sync_test_01";
    let mut running = start_turn(&fake, &work, first_req).await;
    let status_evt = recv_event_kind(&mut running.rx, "status").await;
    let last_seq = status_evt["daemon_seq"].as_u64().unwrap();
    let canonical = std::fs::canonicalize(work.path().join("project")).unwrap();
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

    // 1. Without a prior target probe, reconnect sync MUST fail closed:
    // empty interactions and supports_interrupt=false (never hardcoded true).
    let (tx1, mut rx1) = mpsc::unbounded_channel();
    running
        .chat
        .attach_outbound_with_server_generation(tx1.clone(), Some(2));
    running
        .chat
        .handle_sync_request(
            ChatSyncRequest {
                message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                environment_id: "env_pair".into(),
                connection_generation: 2,
                expected_system_account: account(),
                sync_round_id: None,
                chunk_index: None,
                chunk_count: None,
                final_chunk: None,
                sessions: vec![ChatSyncSessionCursor {
                    session_id: "clw_ses_disconnect".into(),
                    last_daemon_seq: last_seq,
                    active_request_id: Some(first_req.into()),
                    unverified_request_id: None,
                    has_accepted_request: true,
                }],
            },
            tx1,
        )
        .await;
    let done_unprobed = recv_type(&mut rx1, "chat_sync_done").await;
    assert!(done_unprobed["sessions"][0].get("capabilities").is_none());
    assert_eq!(done_unprobed["sessions"][0]["state"], "synced");
    assert!(
        done_unprobed["sessions"][0]
            .get("interactions")
            .is_none_or(|v| v == &json!([]))
    );
    assert!(
        done_unprobed["sessions"][0]
            .get("supports_interrupt")
            .is_none()
    );

    // 2. Attach generation 3 and run normal target probing via TargetRegistry
    // sharing ChatService's capabilities cache: reconnect sync on generation 3
    // reports the probed real capabilities.
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    running
        .chat
        .attach_outbound_with_server_generation(tx2.clone(), Some(3));
    let mut registry = TargetRegistry::new("env_pair", account(), definitions.clone())
        .with_capabilities_cache(running.chat.capabilities_cache());
    let probe_ok = registry
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_probe_cap_ok_001".into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("opencode-work".into()),
            directory: Some(canonical.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(probe_ok.ok);
    assert_eq!(probe_ok.interactions, vec!["permission", "question"]);
    assert!(probe_ok.supports_interrupt);

    running
        .chat
        .handle_sync_request(
            ChatSyncRequest {
                message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                environment_id: "env_pair".into(),
                connection_generation: 3,
                expected_system_account: account(),
                sync_round_id: None,
                chunk_index: None,
                chunk_count: None,
                final_chunk: None,
                sessions: vec![ChatSyncSessionCursor {
                    session_id: "clw_ses_disconnect".into(),
                    last_daemon_seq: last_seq,
                    active_request_id: Some(first_req.into()),
                    unverified_request_id: None,
                    has_accepted_request: true,
                }],
            },
            tx2,
        )
        .await;
    let done_probed = recv_type(&mut rx2, "chat_sync_done").await;
    assert_eq!(
        done_probed["sessions"][0]["capabilities"]["supports_interrupt"]["state"],
        "supported"
    );
    assert_eq!(
        done_probed["sessions"][0]["interactions"],
        json!(["permission", "question"])
    );
    assert_eq!(
        done_probed["sessions"][0]["supports_interrupt"],
        json!(true)
    );

    // 3. Switching to a new connection generation clears prior cached
    // capabilities; setting explicit non-interruptible capabilities in
    // generation 4 reports those exact values.
    let (tx3, mut rx3) = mpsc::unbounded_channel();
    running
        .chat
        .attach_outbound_with_server_generation(tx3.clone(), Some(4));
    assert!(
        registry.probed_capabilities("opencode-work").is_none(),
        "switching connection generation must clear prior cached capabilities"
    );
    running
        .chat
        .set_instance_capabilities("opencode-work", Vec::new(), false);
    running
        .chat
        .handle_sync_request(
            ChatSyncRequest {
                message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                environment_id: "env_pair".into(),
                connection_generation: 4,
                expected_system_account: account(),
                sync_round_id: None,
                chunk_index: None,
                chunk_count: None,
                final_chunk: None,
                sessions: vec![ChatSyncSessionCursor {
                    session_id: "clw_ses_disconnect".into(),
                    last_daemon_seq: last_seq,
                    active_request_id: Some(first_req.into()),
                    unverified_request_id: None,
                    has_accepted_request: true,
                }],
            },
            tx3,
        )
        .await;
    let done_non_interruptible = recv_type(&mut rx3, "chat_sync_done").await;
    assert_eq!(
        done_non_interruptible["sessions"][0]["capabilities"]["supports_interrupt"]["state"],
        "unsupported"
    );
    assert!(
        done_non_interruptible["sessions"][0]
            .get("interactions")
            .is_none_or(|v| v == &json!([]))
    );
    assert!(
        done_non_interruptible["sessions"][0]
            .get("supports_interrupt")
            .is_none_or(|v| v == &json!(false))
    );

    // 4. After a subsequent probe failure (tool not installed) within the
    // active generation, cache is cleared and reconnect sync stays fail-closed.
    let (tx4, mut rx4) = mpsc::unbounded_channel();
    running
        .chat
        .attach_outbound_with_server_generation(tx4.clone(), Some(5));
    running
        .chat
        .set_instance_capabilities("opencode-work", vec!["permission".into()], true);
    let missing_defs = vec![InstanceDef {
        id: "opencode-work".into(),
        tool: "opencode".into(),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        binary: work.path().join("missing-opencode-bin"),
        root: work.path().join("instance-root"),
        allowed_directories: vec![work.path().to_path_buf()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account()),
    }];
    let mut failing_registry = TargetRegistry::new("env_pair", account(), missing_defs)
        .with_capabilities_cache(running.chat.capabilities_cache());
    let probe_failed = failing_registry
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_probe_cap_fail_1".into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("opencode-work".into()),
            directory: Some(canonical.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(!probe_failed.ok);
    assert_eq!(probe_failed.error.as_deref(), Some("not_installed"));

    running
        .chat
        .handle_sync_request(
            ChatSyncRequest {
                message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                environment_id: "env_pair".into(),
                connection_generation: 5,
                expected_system_account: account(),
                sync_round_id: None,
                chunk_index: None,
                chunk_count: None,
                final_chunk: None,
                sessions: vec![ChatSyncSessionCursor {
                    session_id: "clw_ses_disconnect".into(),
                    last_daemon_seq: last_seq,
                    active_request_id: Some(first_req.into()),
                    unverified_request_id: None,
                    has_accepted_request: true,
                }],
            },
            tx4,
        )
        .await;
    let done_after_fail = recv_type(&mut rx4, "chat_sync_done").await;
    assert!(done_after_fail["sessions"][0].get("capabilities").is_none());
    assert!(
        done_after_fail["sessions"][0]
            .get("interactions")
            .is_none_or(|v| v == &json!([]))
    );
    assert!(
        done_after_fail["sessions"][0]
            .get("supports_interrupt")
            .is_none()
    );

    running.chat.shutdown().await;
}

#[tokio::test]
async fn stale_or_missing_generation_event_ack_does_not_prune_buffer_while_current_generation_prunes()
 {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let request_id = "req_ack_gen_gate_001";
    let mut running = start_turn(&fake, &work, request_id).await;
    let status_evt = recv_event_kind(&mut running.rx, "status").await;
    let seq1 = status_evt["daemon_seq"].as_u64().unwrap();
    fake.send_event(json!({
        "type":"session.text.delta","id":"evt_ack_g_d1",
        "data":{"sessionID":running.native_session_id,"assistantMessageID":"msg_ag","ordinal":0,"delta":"part1"}
    }));
    let delta_evt = recv_event_kind(&mut running.rx, "delta").await;
    let seq2 = delta_evt["daemon_seq"].as_u64().unwrap();
    fake.send_event(json!({
        "type":"session.execution.succeeded","id":"evt_ack_g_done",
        "data":{"sessionID":running.native_session_id}
    }));
    let term_evt = recv_event_kind(&mut running.rx, "terminal").await;
    let seq3 = term_evt["daemon_seq"].as_u64().unwrap();
    running.submit_task.take().unwrap().await.unwrap();
    assert!(seq1 < seq2 && seq2 < seq3);

    let unacked_count = |state: &Path| -> i64 {
        rusqlite::Connection::open(state.join("chat.sqlite"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_outbound_events WHERE session_id = 'clw_ses_disconnect'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(unacked_count(&running.state), 3);

    // 1. Missing server_generation (unmanaged / legacy DaemonReady without
    // connection_generation): ACK must be ignored fail-closed.
    running.chat.handle_event_ack(ChatEventAck {
        message_type: CHAT_EVENT_ACK_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 1,
        session_id: "clw_ses_disconnect".into(),
        event_id: None,
        through_daemon_seq: seq3,
    });
    assert_eq!(unacked_count(&running.state), 3);

    // 2. Attach outbound with Server generation 5 (distinct from local outbound
    // generation counter): stale gen 4 and wrong gen 6 ACKs must NOT prune.
    let (tx5, _rx5) = mpsc::unbounded_channel();
    let local_gen5 = running
        .chat
        .attach_outbound_with_server_generation(tx5, Some(5));
    assert_ne!(local_gen5, 5);

    for wrong_gen in [1u64, 4, 6] {
        running.chat.handle_event_ack(ChatEventAck {
            message_type: CHAT_EVENT_ACK_TYPE.into(),
            environment_id: "env_pair".into(),
            connection_generation: wrong_gen,
            session_id: "clw_ses_disconnect".into(),
            event_id: None,
            through_daemon_seq: seq3,
        });
    }
    assert_eq!(unacked_count(&running.state), 3);

    // 3. Matching current Server generation 5 prunes only the exact seq2 row.
    running.chat.handle_event_ack(ChatEventAck {
        message_type: CHAT_EVENT_ACK_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 5,
        session_id: "clw_ses_disconnect".into(),
        event_id: None,
        through_daemon_seq: seq2,
    });
    assert_eq!(unacked_count(&running.state), 2);

    // 4. After detaching, a late ACK carrying the previous generation 5 must
    // NOT prune the remaining row.
    running.chat.detach_outbound(local_gen5);
    running.chat.handle_event_ack(ChatEventAck {
        message_type: CHAT_EVENT_ACK_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 5,
        session_id: "clw_ses_disconnect".into(),
        event_id: None,
        through_daemon_seq: seq3,
    });
    assert_eq!(unacked_count(&running.state), 2);

    // 5. After Server restart, Server connection_generation resets to 1 while
    // Daemon local outbound generation continues increasing: gen 1 ACK prunes.
    let (tx_restarted, _rx_restarted) = mpsc::unbounded_channel();
    let local_gen_after_restart = running
        .chat
        .attach_outbound_with_server_generation(tx_restarted, Some(1));
    assert!(local_gen_after_restart > local_gen5);
    running.chat.handle_event_ack(ChatEventAck {
        message_type: CHAT_EVENT_ACK_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 5,
        session_id: "clw_ses_disconnect".into(),
        event_id: None,
        through_daemon_seq: seq3,
    });
    assert_eq!(unacked_count(&running.state), 2);
    running.chat.handle_event_ack(ChatEventAck {
        message_type: CHAT_EVENT_ACK_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 1,
        session_id: "clw_ses_disconnect".into(),
        event_id: None,
        through_daemon_seq: seq3,
    });
    assert_eq!(unacked_count(&running.state), 1);
    running.chat.handle_event_ack(ChatEventAck {
        message_type: CHAT_EVENT_ACK_TYPE.into(),
        environment_id: "env_pair".into(),
        connection_generation: 1,
        session_id: "clw_ses_disconnect".into(),
        event_id: None,
        through_daemon_seq: seq1,
    });
    assert_eq!(unacked_count(&running.state), 0);

    running.chat.shutdown().await;
}

#[tokio::test]
async fn chat_ack_and_sync_fail_closed_when_unprobed_and_follow_real_adapter_probe_capabilities() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let canonical = std::fs::canonicalize(&project).unwrap();
    let state_dir = state_dir(&work, "state");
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
    let chat =
        Arc::new(ChatService::new("env_pair", account(), definitions.clone(), &state_dir).unwrap());
    let mut registry = TargetRegistry::new("env_pair", account(), definitions)
        .with_capabilities_cache(chat.capabilities_cache());

    let (tx_active, mut rx_active) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx_active.clone(), Some(1));

    #[allow(clippy::too_many_arguments)]
    async fn submit_and_finish(
        chat: Arc<ChatService>,
        fake: FakeHandle,
        canonical: PathBuf,
        session_id: String,
        request_id: String,
        allow_create: bool,
        expected_prompts: usize,
        tx: mpsc::UnboundedSender<Message>,
        rx: &mut mpsc::UnboundedReceiver<Message>,
    ) -> (Value, u64) {
        let submit_frame = ChatSubmit {
            bot_memory: None,
            delegation_generation: None,
            bot_prompt: None,
            message_type: CHAT_SUBMIT_TYPE.into(),
            request_id: request_id.clone(),
            session_id: session_id.clone(),
            environment_id: "env_pair".into(),
            instance_id: "opencode-work".into(),
            directory: canonical.to_string_lossy().into_owned(),
            expected_system_account: Some(account()),
            allow_create_session: allow_create,
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            text: format!("turn {request_id}"),

            references: Vec::new(),
        };
        let task = tokio::spawn({
            let chat = Arc::clone(&chat);
            let replies = tx.clone();
            async move { chat.handle_submit(submit_frame, replies).await }
        });
        let ack = recv_type(rx, "chat_ack").await;
        assert_eq!(ack["ok"], true, "{ack}");
        assert!(
            fake.wait_for(|st| st.session_prompts.len() >= expected_prompts)
                .await
        );
        let (native_id, inbox_id) =
            fake.state.lock().unwrap().session_prompts[expected_prompts - 1].clone();
        fake.send_event(json!({
            "type": "session.inbox.delivered",
            "id": format!("evt_del_{request_id}"),
            "data": {"sessionID": native_id, "inboxID": inbox_id}
        }));
        let status_evt = recv_event_kind(rx, "status").await;
        fake.send_event(json!({
            "type": "session.execution.succeeded",
            "id": format!("evt_done_{request_id}"),
            "data": {"sessionID": native_id}
        }));
        let term_evt = recv_event_kind(rx, "terminal").await;
        task.await.unwrap();
        let last_seq = term_evt["daemon_seq"]
            .as_u64()
            .or_else(|| status_evt["daemon_seq"].as_u64())
            .unwrap();
        (ack, last_seq)
    }

    async fn sync_session(
        chat: Arc<ChatService>,
        generation: u64,
        last_seq: u64,
        tx: mpsc::UnboundedSender<Message>,
        rx: &mut mpsc::UnboundedReceiver<Message>,
    ) -> Value {
        chat.handle_sync_request(
            ChatSyncRequest {
                message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                environment_id: "env_pair".into(),
                connection_generation: generation,
                expected_system_account: account(),
                sync_round_id: None,
                chunk_index: None,
                chunk_count: None,
                final_chunk: None,
                sessions: vec![ChatSyncSessionCursor {
                    session_id: "clw_ses_ack_cap".into(),
                    last_daemon_seq: last_seq,
                    active_request_id: None,
                    unverified_request_id: None,
                    has_accepted_request: true,
                }],
            },
            tx,
        )
        .await;
        recv_type(rx, "chat_sync_done").await
    }

    // 1. Unprobed instance: `chat_ack` MUST fail closed (interactions=[], supports_interrupt=false).
    let (ack_unprobed, seq1) = submit_and_finish(
        Arc::clone(&chat),
        fake.clone(),
        canonical.clone(),
        "clw_ses_ack_cap".into(),
        "req_ack_cap_0001".into(),
        true,
        1,
        tx_active.clone(),
        &mut rx_active,
    )
    .await;
    assert!(
        ack_unprobed
            .get("interactions")
            .is_none_or(|v| v == &json!([])),
        "unprobed chat_ack must fail closed with empty interactions: {ack_unprobed}"
    );
    assert!(
        ack_unprobed
            .get("supports_interrupt")
            .is_none_or(|v| v == &json!(false)),
        "unprobed chat_ack must fail closed with supports_interrupt=false: {ack_unprobed}"
    );

    // 2. Real probe with healthy OpenCode v2 (`tools: true`, interrupt supported):
    // `chat_ack` within the same connection generation reflects the probed capabilities.
    let probe_ok = registry
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_probe_ack_0001".into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("opencode-work".into()),
            directory: Some(canonical.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(probe_ok.ok);
    assert_eq!(probe_ok.interactions, vec!["permission", "question"]);
    assert!(probe_ok.supports_interrupt);

    let (ack_probed, seq2) = submit_and_finish(
        Arc::clone(&chat),
        fake.clone(),
        canonical.clone(),
        "clw_ses_ack_cap".into(),
        "req_ack_cap_0002".into(),
        false,
        2,
        tx_active.clone(),
        &mut rx_active,
    )
    .await;
    assert_eq!(
        ack_probed["interactions"],
        json!(["permission", "question"])
    );
    assert_eq!(ack_probed["supports_interrupt"], json!(true));

    // 3. Real probe with all models `tools=false`: both `chat_ack` and
    // `chat_sync_done` report `interactions=[]` while preserving probed interrupt.
    fake.state.lock().unwrap().models = json!({"data": [{
        "id": "glm--glm-5.4",
        "modelID": "glm--glm-5.4",
        "providerID": "litellm",
        "name": "GLM 5.4",
        "enabled": true,
        "status": "active",
        "variants": [],
        "capabilities": {"tools": false}
    }]});
    let probe_no_tools = registry
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_probe_ack_0002".into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("opencode-work".into()),
            directory: Some(canonical.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(probe_no_tools.ok);
    assert!(probe_no_tools.interactions.is_empty());
    assert!(probe_no_tools.supports_interrupt);

    let (ack_no_tools, seq3) = submit_and_finish(
        Arc::clone(&chat),
        fake.clone(),
        canonical.clone(),
        "clw_ses_ack_cap".into(),
        "req_ack_cap_0003".into(),
        false,
        3,
        tx_active.clone(),
        &mut rx_active,
    )
    .await;
    assert!(
        ack_no_tools
            .get("interactions")
            .is_none_or(|v| v == &json!([]))
    );
    assert_eq!(ack_no_tools["supports_interrupt"], json!(true));
    let sync_no_tools = sync_session(
        Arc::clone(&chat),
        1,
        seq3,
        tx_active.clone(),
        &mut rx_active,
    )
    .await;
    assert!(
        sync_no_tools["sessions"][0]
            .get("interactions")
            .is_none_or(|v| v == &json!([]))
    );
    assert_eq!(
        sync_no_tools["sessions"][0]["supports_interrupt"],
        json!(true)
    );

    // 4. Real probe with `/api/info` declaring `capabilities.interrupt=false`
    // and `tools=true`: both `chat_ack` and `chat_sync_done` report `supports_interrupt=false`.
    fake.state.lock().unwrap().models = json!({"data": [{
        "id": "glm--glm-5.4",
        "modelID": "glm--glm-5.4",
        "providerID": "litellm",
        "name": "GLM 5.4",
        "enabled": true,
        "status": "active",
        "variants": [],
        "capabilities": {"tools": true}
    }]});
    fake.state.lock().unwrap().info = json!({
        "version": "2.5.1",
        "pid": 1234,
        "capabilities": {"interrupt": false}
    });
    let probe_no_interrupt = registry
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_probe_ack_0003".into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("opencode-work".into()),
            directory: Some(canonical.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(probe_no_interrupt.ok);
    assert_eq!(
        probe_no_interrupt.interactions,
        vec!["permission", "question"]
    );
    assert!(!probe_no_interrupt.supports_interrupt);

    let (ack_no_interrupt, seq4) = submit_and_finish(
        Arc::clone(&chat),
        fake.clone(),
        canonical.clone(),
        "clw_ses_ack_cap".into(),
        "req_ack_cap_0004".into(),
        false,
        4,
        tx_active.clone(),
        &mut rx_active,
    )
    .await;
    assert_eq!(
        ack_no_interrupt["interactions"],
        json!(["permission", "question"])
    );
    assert!(
        ack_no_interrupt
            .get("supports_interrupt")
            .is_none_or(|v| v == &json!(false))
    );
    let sync_no_interrupt = sync_session(
        Arc::clone(&chat),
        1,
        seq4,
        tx_active.clone(),
        &mut rx_active,
    )
    .await;
    assert_eq!(
        sync_no_interrupt["sessions"][0]["interactions"],
        json!(["permission", "question"])
    );
    assert!(
        sync_no_interrupt["sessions"][0]
            .get("supports_interrupt")
            .is_none_or(|v| v == &json!(false))
    );

    // 5. Subsequent probe failure (`/api/info` 500) clears cached capabilities so
    // both `chat_sync_done` and `chat_ack` fail closed (`[]`, `false`).
    fake.state.lock().unwrap().info_status = 500;
    let probe_failed = registry
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_probe_ack_0004".into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("opencode-work".into()),
            directory: Some(canonical.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(!probe_failed.ok);
    assert!(probe_failed.interactions.is_empty());
    assert!(!probe_failed.supports_interrupt);
    assert!(registry.probed_capabilities("opencode-work").is_none());

    let sync_after_fail = sync_session(
        Arc::clone(&chat),
        1,
        seq4,
        tx_active.clone(),
        &mut rx_active,
    )
    .await;
    assert!(
        sync_after_fail["sessions"][0]
            .get("interactions")
            .is_none_or(|v| v == &json!([]))
    );
    assert!(
        sync_after_fail["sessions"][0]
            .get("supports_interrupt")
            .is_none_or(|v| v == &json!(false))
    );

    // Restore upstream `/api/info` so `adopt_session` can run, without re-probing
    // via `check_directory`: cache remains empty, so `chat_ack` MUST fail closed.
    fake.state.lock().unwrap().info_status = 200;
    fake.state.lock().unwrap().info = json!({"version": "2.5.1", "pid": 1234});
    let (ack_after_clear, _seq5) = submit_and_finish(
        Arc::clone(&chat),
        fake.clone(),
        canonical.clone(),
        "clw_ses_ack_cap".into(),
        "req_ack_cap_0005".into(),
        false,
        5,
        tx_active.clone(),
        &mut rx_active,
    )
    .await;
    assert!(
        ack_after_clear
            .get("interactions")
            .is_none_or(|v| v == &json!([]))
    );
    assert!(
        ack_after_clear
            .get("supports_interrupt")
            .is_none_or(|v| v == &json!(false))
    );
    assert!(seq1 < seq2 && seq2 < seq3 && seq3 < seq4);

    chat.shutdown().await;
}
