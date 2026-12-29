#[allow(dead_code)]
mod support;

use clowder_daemon::adapter::AdapterCapabilities;
use clowder_daemon::chat::ChatService;
use clowder_daemon::targets::{InstanceDef, current_system_account};
use clowder_protocol::{
    ChatInteractionAck, ChatInteractionReply, ChatSubmit, InteractionAnswerValue,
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
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

fn account() -> String {
    current_system_account().unwrap()
}

fn launcher(work: &Path, base_url: &str) -> PathBuf {
    let path = work.join("fake-opencode-interactions.sh");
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
}

async fn start_turn(fake: &FakeHandle, work: &TempDir) -> Running {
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
            interactions: vec!["permission".into(), "question".into()],
            supports_permission_reject_message: true,
            ..AdapterCapabilities::default()
        },
    );
    let canonical = std::fs::canonicalize(project).unwrap();
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: "req_daemon_interaction_001".into(),
        session_id: "clw_ses_daemon_interaction".into(),
        environment_id: "env_pair".into(),
        instance_id: "opencode-work".into(),
        directory: canonical.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "litellm".into(),
        model_id: "glm--glm-5.4".into(),
        variant: "default".into(),
        text: "wait for a real decision".into(),

        references: Vec::new(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let running = Running {
        chat: Arc::clone(&chat),
        native_session_id: String::new(),
        tx,
        rx,
    };
    let submit_task = tokio::spawn(chat.handle_submit(submit, running.tx.clone()));
    let mut running = running;
    let ack = recv_type(&mut running.rx, "chat_ack").await;
    assert_eq!(ack["ok"], true);
    let db = rusqlite::Connection::open(state.join("chat.sqlite")).unwrap();
    running.native_session_id = db.query_row(
        "SELECT native_session_id FROM chat_sessions WHERE clowder_session_id = 'clw_ses_daemon_interaction'",
        [],
        |row| row.get(0),
    ).unwrap();
    for _ in 0..100 {
        if !fake.state.lock().unwrap().session_prompts.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let inbox = fake.state.lock().unwrap().session_prompts[0].1.clone();
    fake.send_event(json!({"type":"session.inbox.delivered","id":"evt_delivered","data":{"sessionID":running.native_session_id,"inboxID":inbox}}));
    drop(submit_task);
    running
}

async fn recv_frame(rx: &mut UnboundedReceiver<Message>) -> Value {
    let frame = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("frame timeout")
        .expect("channel closed");
    match frame {
        Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        _ => panic!("expected text"),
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

fn permission(native: &str, id: &str) -> Value {
    json!({
        "id":id,"sessionID":native,"action":"write","resources":["allowed.txt"],
        "save":["*"],"source":{"type":"tool","messageID":"msg_1","id":"call_1"},
        "message":"Write allowed.txt"
    })
}

/// Assert no object anywhere in the JSON frame carries a raw upstream "shell" action.
fn assert_no_shell_action_field(value: &Value) {
    match value {
        Value::Object(entries) => {
            assert_ne!(
                entries.get("action").and_then(Value::as_str),
                Some("shell"),
                "raw upstream action must not be forwarded"
            );
            for (key, nested) in entries {
                assert!(
                    !key.contains("shell"),
                    "unexpected shell in object key {key:?}"
                );
                assert_no_shell_action_field(nested);
            }
        }
        Value::Array(values) => {
            for nested in values {
                assert_no_shell_action_field(nested);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

// The native adapter exposes DELETE for forms; REST-level not_cancellable
// coverage uses a controlled shared question event instead of this fixture.
fn form(native: &str, id: &str) -> Value {
    json!({
        "id":id,"sessionID":native,"title":"Choose","metadata":{},
        "fields":[{"key":"color","title":"Color","description":"Pick one","type":"string","required":true,"custom":false,"options":[{"value":"blue","label":"Blue","description":"safe"}]}]
    })
}

fn reply(id: &str, decision: InteractionDecision) -> ChatInteractionReply {
    ChatInteractionReply {
        message_type: "chat_interaction_reply".into(),
        interaction_id: format!("permission:{id}"),
        request_id: "req_daemon_interaction_001".into(),
        session_id: "clw_ses_daemon_interaction".into(),
        environment_id: "env_pair".into(),
        expected_system_account: account(),
        kind: InteractionKind::Permission,
        decision,
        answer: None,
        message: None,
    }
}

async fn apply(running: &mut Running, reply: ChatInteractionReply) -> ChatInteractionAck {
    running
        .chat
        .handle_interaction(reply, running.tx.clone())
        .await;
    let value = recv_type(&mut running.rx, "chat_interaction_ack").await;
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn daemon_interaction_reply_forwards_real_decision_and_never_auto_approves() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    let request = permission(&running.native_session_id, "per_once");
    fake.state.lock().unwrap().permission_detail = json!({"data":request});
    fake.send_event(json!({"type":"permission.asked","id":"evt_permission","data":request}));
    let event = recv_chat_kind(&mut running.rx, "permission").await;
    assert_eq!(event["event"]["kind"], "permission");
    assert_eq!(event["event"]["permission_id"], "per_once");
    assert_eq!(event["event"]["options"], json!(["once", "reject"]));
    assert_eq!(event["event"]["resources"][0]["raw"], "allowed.txt");
    assert!(
        event["event"]["resources"][0]["resolved"]
            .as_str()
            .unwrap()
            .ends_with("/allowed.txt")
    );
    assert_eq!(event["event"]["resources"][0]["outside_workspace"], false);
    assert!(!event.to_string().contains("metadata"));
    assert!(!event.to_string().contains("native_session_id"));
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| !(method == "POST" && path.ends_with("/reply")))
    );

    let ack = apply(&mut running, reply("per_once", InteractionDecision::Once)).await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Applied);
    assert!(ack.ok);
    let calls = fake.requests();
    let writes = calls
        .iter()
        .filter(|(method, path, _)| {
            method == "POST" && path.ends_with("/permission/per_once/reply")
        })
        .collect::<Vec<_>>();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].2.as_ref().unwrap()["decision"], "once");
    assert!(!writes[0].2.as_ref().unwrap().to_string().contains("always"));

    let duplicate = apply(&mut running, reply("per_once", InteractionDecision::Reject)).await;
    assert_eq!(
        duplicate.outcome,
        clowder_protocol::InteractionOutcome::NotPending
    );
    assert!(!duplicate.ok);
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|(method, path, _)| method == "POST"
                && path.ends_with("/permission/per_once/reply"))
            .count(),
        1
    );

    let request = permission(&running.native_session_id, "per_reject");
    fake.state.lock().unwrap().permission_detail = json!({"data":request});
    fake.send_event(json!({"type":"permission.asked","id":"evt_reject","data":request}));
    recv_chat_kind(&mut running.rx, "permission").await;
    let mut rejected = reply("per_reject", InteractionDecision::Reject);
    rejected.message = Some("User rejected this operation".into());
    let ack = apply(&mut running, rejected).await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Applied);
    assert!(
        !serde_json::to_string(&ack)
            .unwrap()
            .contains("User rejected")
    );
    let calls = fake.requests();
    let reject_body = calls
        .iter()
        .find(|(method, path, _)| {
            method == "POST" && path.ends_with("/permission/per_reject/reply")
        })
        .and_then(|(_, _, body)| body.as_ref())
        .unwrap();
    assert_eq!(reject_body["decision"], "reject");
    assert_eq!(reject_body["message"], "User rejected this operation");
}

#[tokio::test]
async fn daemon_permission_outside_workspace_is_displayed_without_auto_reply() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    let mut request = permission(&running.native_session_id, "per_outside");
    request["resources"] = json!(["../outside.txt"]);
    fake.send_event(json!({"type":"permission.asked","id":"evt_outside","data":request}));
    let event = recv_chat_kind(&mut running.rx, "permission").await;
    assert_eq!(event["event"]["resources"][0]["raw"], "../outside.txt");
    assert_eq!(event["event"]["resources"][0]["outside_workspace"], true);
    assert!(event["event"]["resources"][0].get("resolved").is_none());
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| { !(method == "POST" && path.ends_with("/reply")) })
    );
}

#[tokio::test]
async fn daemon_shell_permission_action_maps_to_command_and_preserves_decisions() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;

    fake.send_event(json!({
        "type": "session.tool.input.started",
        "id": "evt_tool_started",
        "data": {
            "sessionID": running.native_session_id,
            "assistantMessageID": "msg_1",
            "id": "call_1",
            "name": "shell"
        }
    }));
    let mut allow = permission(&running.native_session_id, "per_command_once");
    allow["action"] = json!("shell");
    allow["resources"] = json!(["uname -a"]);
    allow["message"] = json!("Run shell command");
    fake.state.lock().unwrap().permission_detail = json!({"data": allow});
    fake.send_event(json!({"type":"permission.asked","id":"evt_command_once","data":allow}));
    let event = recv_chat_kind(&mut running.rx, "permission").await;
    assert_eq!(event["event"]["action"], "command");
    assert_eq!(event["event"]["permission_id"], "per_command_once");
    assert_eq!(event["event"]["resources"][0]["raw"], "uname -a");
    assert_eq!(event["event"]["source_tool"], "shell");
    assert_eq!(event["event"]["message"], "Run shell command");
    assert_no_shell_action_field(&event);
    assert!(
        fake.requests()
            .iter()
            .all(|(method, path, _)| !(method == "POST" && path.ends_with("/reply")))
    );

    let ack = apply(
        &mut running,
        reply("per_command_once", InteractionDecision::Once),
    )
    .await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Applied);
    let calls = fake.requests();
    let allow_body = calls
        .iter()
        .find(|(method, path, _)| {
            method == "POST" && path.ends_with("/permission/per_command_once/reply")
        })
        .and_then(|(_, _, body)| body.as_ref())
        .unwrap();
    assert_eq!(allow_body["decision"], "once");

    let mut reject = permission(&running.native_session_id, "per_command_reject");
    reject["action"] = json!("shell");
    reject["message"] = json!("Run shell command");
    fake.state.lock().unwrap().permission_detail = json!({"data": reject});
    let request_count_before_reject = fake.requests().len();
    fake.send_event(json!({"type":"permission.asked","id":"evt_command_reject","data":reject}));
    let event = recv_chat_kind(&mut running.rx, "permission").await;
    assert_eq!(event["event"]["action"], "command");
    assert_eq!(event["event"]["source_tool"], "shell");
    assert_eq!(event["event"]["message"], "Run shell command");
    assert_no_shell_action_field(&event);
    assert!(
        fake.requests()[request_count_before_reject..]
            .iter()
            .all(|(method, path, _)| !(method == "POST" && path.ends_with("/reply"))),
        "no reply should be sent before an explicit decision"
    );
    let mut rejected = reply("per_command_reject", InteractionDecision::Reject);
    rejected.message = Some("User rejected this operation".into());
    let ack = apply(&mut running, rejected).await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Applied);
    let calls = fake.requests();
    let reject_body = calls
        .iter()
        .find(|(method, path, _)| {
            method == "POST" && path.ends_with("/permission/per_command_reject/reply")
        })
        .and_then(|(_, _, body)| body.as_ref())
        .unwrap();
    assert_eq!(reject_body["decision"], "reject");
    assert_eq!(reject_body["message"], "User rejected this operation");
}

#[tokio::test]
async fn daemon_unknown_permission_action_is_displayed_and_can_be_rejected() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    let mut request = permission(&running.native_session_id, "per_bash");
    request["action"] = json!("bash");
    fake.state.lock().unwrap().permission_detail = json!({"data":request});
    fake.send_event(json!({"type":"permission.asked","id":"evt_bash","data":request}));
    let event = recv_chat_kind(&mut running.rx, "permission").await;
    assert_eq!(event["event"]["action"], "unknown");
    let ack = apply(&mut running, reply("per_bash", InteractionDecision::Reject)).await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Applied);
    assert!(fake.requests().iter().any(|(method, path, body)| {
        method == "POST"
            && path.ends_with("/permission/per_bash/reply")
            && body
                .as_ref()
                .is_some_and(|body| body["decision"] == "reject")
    }));
}

#[tokio::test]
async fn daemon_interaction_rejects_session_binding_drift_and_unknown_interaction_id() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    let request = permission(&running.native_session_id, "per_binding");
    fake.state.lock().unwrap().permission_detail = json!({"data":request});
    fake.send_event(json!({"type":"permission.asked","id":"evt_permission","data":request}));
    recv_chat_kind(&mut running.rx, "permission").await;

    let unknown = reply("per_unknown", InteractionDecision::Reject);
    let ack = apply(&mut running, unknown).await;
    assert_eq!(
        ack.outcome,
        clowder_protocol::InteractionOutcome::NotPending
    );

    let mut wrong_session = reply("per_binding", InteractionDecision::Reject);
    wrong_session.session_id = "clw_ses_other".into();
    let ack = apply(&mut running, wrong_session).await;
    assert_eq!(
        ack.outcome,
        clowder_protocol::InteractionOutcome::Unauthorized
    );

    let mut wrong_request = reply("per_binding", InteractionDecision::Reject);
    wrong_request.request_id = "req_daemon_old_00000001".into();
    let ack = apply(&mut running, wrong_request).await;
    assert_eq!(
        ack.outcome,
        clowder_protocol::InteractionOutcome::NotPending
    );

    let mut wrong_account = reply("per_binding", InteractionDecision::Reject);
    wrong_account.expected_system_account = "not-the-effective-account".into();
    let ack = apply(&mut running, wrong_account).await;
    assert_eq!(
        ack.outcome,
        clowder_protocol::InteractionOutcome::Unauthorized
    );

    let original_directory = fake.state.lock().unwrap().session["location"]["directory"].clone();
    let dir_request = permission(&running.native_session_id, "per_dir_drift");
    fake.state.lock().unwrap().permission_detail = json!({"data":dir_request});
    fake.send_event(json!({"type":"permission.asked","id":"evt_dir_drift","data":dir_request}));
    recv_chat_kind(&mut running.rx, "permission").await;
    fake.state.lock().unwrap().session["location"]["directory"] = json!("/tmp/drifted");
    let request_start = fake.requests().len();
    let ack = apply(
        &mut running,
        reply("per_dir_drift", InteractionDecision::Reject),
    )
    .await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Conflict);
    assert!(
        fake.requests()[request_start..]
            .iter()
            .any(|(method, path, _)| {
                method == "GET" && path == &format!("/api/session/{}", running.native_session_id)
            })
    );
    fake.state.lock().unwrap().session["location"]["directory"] = original_directory;

    let original_model = fake.state.lock().unwrap().session["model"]["id"].clone();
    let model_request = permission(&running.native_session_id, "per_model_drift");
    fake.state.lock().unwrap().permission_detail = json!({"data":model_request});
    fake.send_event(json!({"type":"permission.asked","id":"evt_model_drift","data":model_request}));
    recv_chat_kind(&mut running.rx, "permission").await;
    fake.state.lock().unwrap().session["model"]["id"] = json!("other-model");
    let request_start = fake.requests().len();
    let ack = apply(
        &mut running,
        reply("per_model_drift", InteractionDecision::Reject),
    )
    .await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Conflict);
    assert!(
        fake.requests()[request_start..]
            .iter()
            .any(|(method, path, _)| {
                method == "GET" && path == &format!("/api/session/{}", running.native_session_id)
            })
    );
    fake.state.lock().unwrap().session["model"]["id"] = original_model;

    let detail_request = permission(&running.native_session_id, "per_detail_drift");
    fake.state.lock().unwrap().permission_detail = json!({"data":detail_request});
    fake.send_event(
        json!({"type":"permission.asked","id":"evt_detail_drift","data":detail_request}),
    );
    recv_chat_kind(&mut running.rx, "permission").await;
    let drifted = permission("ses_other_native", "per_detail_drift");
    fake.state.lock().unwrap().permission_detail = json!({"data":drifted});
    let request_start = fake.requests().len();
    let ack = apply(
        &mut running,
        reply("per_detail_drift", InteractionDecision::Reject),
    )
    .await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Conflict);
    assert!(
        fake.requests()[request_start..]
            .iter()
            .any(|(method, path, _)| {
                method == "GET" && path.ends_with("/permission/per_detail_drift")
            })
    );
    assert!(fake.requests().iter().all(|(method, path, body)| {
        !(method == "POST" && path.ends_with("/reply"))
            && !body
                .as_ref()
                .is_some_and(|body| body.to_string().contains("always"))
    }));
}

#[tokio::test]
async fn daemon_interaction_maps_upstream_not_pending_without_leaking_error_body() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    let request = permission(&running.native_session_id, "per_gone");
    fake.state.lock().unwrap().permission_detail = json!({"data":request});
    fake.send_event(json!({"type":"permission.asked","id":"evt_permission","data":request}));
    recv_chat_kind(&mut running.rx, "permission").await;
    fake.state.lock().unwrap().interaction_write_status = 404;
    let ack = apply(&mut running, reply("per_gone", InteractionDecision::Reject)).await;
    assert_eq!(
        ack.outcome,
        clowder_protocol::InteractionOutcome::NotPending
    );
    assert!(!ack.ok);
    assert!(
        !serde_json::to_string(&ack)
            .unwrap()
            .contains("UPSTREAM_INTERACTION_SECRET")
    );
}

#[tokio::test]
async fn daemon_question_reply_and_cancel_require_pending_upstream_forms() {
    let work = TempDir::new().unwrap();
    let fake = start_fake().await;
    let mut running = start_turn(&fake, &work).await;
    for id in ["frm_reply", "frm_cancel"] {
        let info = form(&running.native_session_id, id);
        fake.state.lock().unwrap().form_detail = json!({"data":{"id":info["id"],"sessionID":info["sessionID"],"title":info["title"],"fields":info["fields"],"state":{"status":"pending"}}});
        fake.send_event(
            json!({"type":"form.created","id":format!("evt_{id}"),"data":{"form":info}}),
        );
    }
    let first = recv_chat_kind(&mut running.rx, "question").await;
    let second = recv_chat_kind(&mut running.rx, "question").await;
    assert_eq!(first["event"]["kind"], "question");
    assert_eq!(second["event"]["kind"], "question");

    let info = form(&running.native_session_id, "frm_reply");
    fake.state.lock().unwrap().form_detail = json!({"data":{"id":info["id"],"sessionID":info["sessionID"],"title":info["title"],"fields":info["fields"],"state":{"status":"pending"}}});
    let mut request = reply("frm_reply", InteractionDecision::Reply);
    request.interaction_id = "question:frm_reply".into();
    request.kind = InteractionKind::Question;
    request.answer = Some(BTreeMap::from([(
        "color".into(),
        InteractionAnswerValue::Text("blue".into()),
    )]));
    let ack = apply(&mut running, request).await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Applied);
    assert!(
        fake.requests()
            .iter()
            .any(|(method, path, body)| method == "POST"
                && path.ends_with("/form/frm_reply/reply")
                && body.as_ref().unwrap()["answer"]["color"] == json!("blue"))
    );

    let info = form(&running.native_session_id, "frm_cancel");
    fake.state.lock().unwrap().form_detail = json!({"data":{"id":info["id"],"sessionID":info["sessionID"],"title":info["title"],"fields":info["fields"],"state":{"status":"pending"}}});
    let mut request = reply("frm_cancel", InteractionDecision::Cancel);
    request.interaction_id = "question:frm_cancel".into();
    request.kind = InteractionKind::Question;
    request.message = Some("User cancelled".into());
    let ack = apply(&mut running, request).await;
    assert_eq!(ack.outcome, clowder_protocol::InteractionOutcome::Applied);
    assert!(
        fake.requests()
            .iter()
            .any(|(method, path, _)| method == "DELETE"
                && path.starts_with("/api/session/")
                && path.contains("/form/frm_cancel?message=User%20cancelled"))
    );

    let stale = form(&running.native_session_id, "frm_answered");
    fake.state.lock().unwrap().form_detail = json!({"data":{"id":stale["id"],"sessionID":stale["sessionID"],"title":stale["title"],"fields":stale["fields"],"state":{"status":"pending"}}});
    fake.send_event(json!({"type":"form.created","id":"evt_answered","data":{"form":stale}}));
    recv_chat_kind(&mut running.rx, "question").await;
    fake.state.lock().unwrap().form_detail["data"]["state"] =
        json!({"status":"answered", "answer": {}});
    let mut stale_reply = reply("frm_answered", InteractionDecision::Cancel);
    stale_reply.interaction_id = "question:frm_answered".into();
    stale_reply.kind = InteractionKind::Question;
    let before = fake.requests().len();
    let stale_ack = apply(&mut running, stale_reply).await;
    assert_eq!(
        stale_ack.outcome,
        clowder_protocol::InteractionOutcome::NotPending
    );
    assert_eq!(fake.requests().len(), before + 1);
    assert!(
        fake.requests()
            .last()
            .is_some_and(|(_, path, _)| path.ends_with("/form/frm_answered"))
    );

    let invalid = form(&running.native_session_id, "frm_invalid");
    fake.state.lock().unwrap().form_detail = json!({"data":{"id":invalid["id"],"sessionID":invalid["sessionID"],"title":invalid["title"],"fields":invalid["fields"],"state":{"status":"pending"}}});
    fake.send_event(json!({"type":"form.created","id":"evt_invalid","data":{"form":invalid}}));
    recv_chat_kind(&mut running.rx, "question").await;
    let mut invalid_reply = reply("frm_invalid", InteractionDecision::Reply);
    invalid_reply.interaction_id = "question:frm_invalid".into();
    invalid_reply.kind = InteractionKind::Question;
    invalid_reply.answer = Some(BTreeMap::from([(
        "color".into(),
        InteractionAnswerValue::Text("not-offered".into()),
    )]));
    let before = fake.requests().len();
    let invalid_ack = apply(&mut running, invalid_reply).await;
    assert_eq!(
        invalid_ack.outcome,
        clowder_protocol::InteractionOutcome::Conflict
    );
    assert_eq!(fake.requests().len(), before);

    for (status, id) in [
        (404, "frm_missing_404"),
        (409, "frm_missing_409"),
        (410, "frm_missing_410"),
    ] {
        let missing = form(&running.native_session_id, id);
        fake.state.lock().unwrap().form_detail = json!({"data":{"id":missing["id"],"sessionID":missing["sessionID"],"title":missing["title"],"fields":missing["fields"],"state":{"status":"pending"}}});
        fake.send_event(
            json!({"type":"form.created","id":format!("evt_{id}"),"data":{"form":missing}}),
        );
        recv_chat_kind(&mut running.rx, "question").await;
        fake.state.lock().unwrap().form_detail_status = status;
        let mut missing_reply = reply(id, InteractionDecision::Cancel);
        missing_reply.interaction_id = format!("question:{id}");
        missing_reply.kind = InteractionKind::Question;
        let missing_ack = apply(&mut running, missing_reply).await;
        assert_eq!(
            missing_ack.outcome,
            clowder_protocol::InteractionOutcome::NotPending
        );
        fake.state.lock().unwrap().form_detail_status = 200;
    }
}
