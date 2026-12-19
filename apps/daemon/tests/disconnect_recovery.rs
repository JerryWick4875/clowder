#[allow(dead_code)]
mod support;

use clowder_daemon::chat::{ChatService, ChatStoreError};
use clowder_daemon::targets::{InstanceDef, current_system_account};
use clowder_protocol::{
    ChatInteractionReply, ChatSubmit, DAEMON_WS_MAX_MESSAGE_BYTES, InteractionAnswerValue,
    InteractionDecision, InteractionKind,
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
    assert_eq!(version, 2);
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

    let old = state_dir(&work, "old");
    let old_path = old.join("chat.sqlite");
    let old_db = rusqlite::Connection::open(&old_path).unwrap();
    old_db
        .execute_batch("CREATE TABLE legacy_chat (id TEXT PRIMARY KEY); PRAGMA user_version = 1;")
        .unwrap();
    drop(old_db);
    std::fs::set_permissions(&old_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = std::fs::read(&old_path).unwrap();
    assert_eq!(
        open_service(&old).err().unwrap(),
        ChatStoreError::UnsupportedSchema
    );
    assert_eq!(std::fs::read(&old_path).unwrap(), before);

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
        binary: launcher(work.path(), &fake.base_url()),
        root: work.path().join("instance-root"),
        allowed_directories: vec![work.path().to_path_buf()],
        system_account: Some(account()),
    }];
    let mut service = ChatService::new("env_pair", account(), definitions, &state).unwrap();
    if let Some((max_events, max_bytes)) = buffer_limits {
        service = service.with_event_buffer_limits(max_events, max_bytes);
    }
    let chat = Arc::new(service);
    let canonical = std::fs::canonicalize(project).unwrap();
    let submit = ChatSubmit {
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
    let previous_sequence = rows.last().unwrap().0;
    drop(db);
    running
        .chat
        .acknowledge_buffered_events("clw_ses_disconnect", previous_sequence)
        .unwrap();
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
async fn daemon_disconnect_during_session_create_converges_retry_without_stuck_pending() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let state = state_dir(&work, "state");
    let project = work.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let definitions = vec![InstanceDef {
        id: "opencode-work".into(),
        tool: "opencode".into(),
        binary: launcher(work.path(), &fake.base_url()),
        root: work.path().join("instance-root"),
        allowed_directories: vec![work.path().to_path_buf()],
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
    };
    let chat = Arc::clone(&running.chat);
    tokio::spawn(async move { chat.handle_submit(next_submit, next_tx).await });
    assert_eq!(recv_type(&mut next_rx, "chat_ack").await["ok"], true);
    assert!(
        fake.wait_for(|state| state.session_prompts.len() >= 2)
            .await
    );
}
