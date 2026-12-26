//! Deterministic and real Codex 0.179.0 recovery tests (#101).
//!
//! Deterministic cases drive the real private `CodexClient` over the system
//! boundary fake transport. Real `codex-cli 0.179.0` tests at the bottom are
//! ignored by default and require a local ChatGPT login and read-only host
//! `auth.json`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use std::collections::VecDeque;

use clowder_daemon::adapter::{
    AdapterFactory, AdapterLaunchOptions, AdapterLaunchRequest, AdapterPurpose, AgentAdapter,
    NativeTurnHandle, SessionAdoptRequest, SessionCreateRequest, TurnRequest,
};
use clowder_daemon::codex::fake_transport::{FakeHandle, FakeTransport};
use clowder_daemon::codex::recovery::{
    FileRecoveryExpectationStore, RECOVERY_MAX_PAGE_SIZE, RecoveryBinding, RecoveryDiagnostic,
    RecoveryExpectation, RecoveryExpectationStore, RecoveryMachine, RecoveryOutcome,
    RecoveryRequest, RecoveryState, VerifiedHistory, classify_recovery_error_frame,
    classify_turn_start_error_frame, hydrate_full_turn_items, recover_turn_from_history,
    validate_resume_binding, verify_history_pages,
};
use clowder_daemon::codex::{
    ApprovalFailClosedPolicy, CodexAdapter, CodexClient, CodexInstanceConfig,
    CodexSessionEnvironment, CodexStubFactory, CodexTransport, EXPECTED_CODEX_VERSION,
    StdioTransport,
};
use clowder_daemon::opencode::{AdapterError, ModelSelection, TurnStatus};
use clowder_daemon::targets::{ConfigSource, ConfigSourceKind, InstanceDef};
use serde_json::{Value, json};
use tempfile::TempDir;

static TEST_SEQ: AtomicUsize = AtomicUsize::new(1);
const MAX_LABEL: &str = "gpt-6.3-astra";
const REVISION: &str = "0123456789abcdef0123456789abcdef";

#[derive(Clone)]
enum Reply {
    Result(Value),
    Error { code: i64, message: String },
}

fn unique_suffix() -> String {
    let seq = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
    format!("{}-{seq}", std::process::id())
}

fn project_dir(work: &TempDir, name: &str) -> PathBuf {
    let path = work.path().join(name);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::canonicalize(path).unwrap()
}

fn binding_for(directory: &Path, model: &str, generation: u64) -> RecoveryBinding {
    RecoveryBinding {
        canonical_directory: directory.to_path_buf(),
        model: model.to_owned(),
        generation,
    }
}

fn request_for(
    thread_id: &str,
    directory: &Path,
    model: &str,
    generation: u64,
    expectation: RecoveryExpectation,
) -> RecoveryRequest {
    RecoveryRequest {
        native_session_id: thread_id.to_owned(),
        binding: binding_for(directory, model, generation),
        current_generation: generation,
        expectation,
        page_size: 2,
    }
}

fn expectation(turn_ids: &[&str]) -> RecoveryExpectation {
    RecoveryExpectation::new(turn_ids.iter().map(|id| (*id).to_owned()).collect())
}

fn page_value(
    thread_id: &str,
    turns: Vec<Value>,
    next: Option<&str>,
    backwards: Option<&str>,
    revision: Option<&str>,
) -> Value {
    json!({
        "threadId": thread_id,
        "data": turns,
        "nextCursor": next,
        "backwardsCursor": backwards,
        "itemsRevision": revision,
    })
}

fn turn_page(thread_id: &str, turns: Vec<Value>, next: Option<&str>) -> Value {
    page_value(thread_id, turns, next, Some("backwards"), Some(REVISION))
}

fn full_turn(id: &str, status: &str, agent_text: Option<&str>) -> Value {
    let mut items = vec![json!({"id": format!("{id}-user"), "type": "userMessage"})];
    if let Some(text) = agent_text {
        items.push(json!({
            "id": format!("{id}-agent"),
            "type": "agentMessage",
            "text": text,
        }));
    }
    json!({
        "id": id,
        "status": status,
        "itemsView": "full",
        "items": items,
    })
}

fn turn_with_items(id: &str, status: &str, items_view: Option<&str>, items: Vec<Value>) -> Value {
    let mut turn = json!({"id": id, "status": status, "items": items});
    if let Some(view) = items_view {
        turn["itemsView"] = json!(view);
    }
    turn
}

fn resume_ok(thread_id: &str, directory: &Path, model: &str) -> Value {
    let cwd = directory.to_str().unwrap();
    json!({
        "thread": {
            "id": thread_id,
            "cwd": cwd,
            "model": model,
            "historyMode": "paginated",
            "status": "idle",
        },
        "cwd": cwd,
        "model": model,
    })
}

fn scripted_client(
    resume: Reply,
    pages: Vec<Reply>,
    resume_notifications: Vec<Value>,
) -> (CodexClient, FakeHandle, Arc<Mutex<Vec<Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let page_index = Arc::new(AtomicUsize::new(0));
    let notifications = Arc::new(Mutex::new(resume_notifications));
    let (transport, handle) = FakeTransport::with_responder(move |frame, handle| {
        let Some(method) = frame.get("method").and_then(Value::as_str) else {
            return;
        };
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        recorded.lock().unwrap().push(frame.clone());
        let reply = match method {
            "thread/resume" => Some(resume.clone()),
            "thread/turns/list" => {
                let index = page_index.fetch_add(1, Ordering::SeqCst);
                pages.get(index).cloned()
            }
            _ => Some(Reply::Error {
                code: -32601,
                message: "unsupported test method".to_owned(),
            }),
        };
        if method == "thread/resume" {
            for notification in notifications.lock().unwrap().drain(..) {
                handle.push_inbound(notification);
            }
        }
        if let Some(reply) = reply {
            let response = match reply {
                Reply::Result(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Reply::Error { code, message } => {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                }
            };
            handle.push_inbound(response);
        }
    });
    let client = CodexClient::new(
        transport,
        Duration::from_secs(2),
        ApprovalFailClosedPolicy::Decline,
    );
    (client, handle, requests)
}

fn sent_methods(handle: &FakeHandle) -> Vec<String> {
    handle
        .sent_frames()
        .iter()
        .filter_map(|frame| {
            frame
                .get("method")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

fn assert_replay_absent(outcome: &RecoveryOutcome) {
    assert_ne!(outcome.state, RecoveryState::Verified);
    assert!(outcome.history.is_none());
    assert!(outcome.adapter_error().is_some());
}

fn assert_no_native_id_leak(error: &AdapterError, raw: &str) {
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains(raw), "diagnostic leaked upstream text");
    assert!(
        !rendered.contains("invalid cursor"),
        "diagnostic leaked cursor text"
    );
    assert!(!rendered.contains("requestedThreadId"));
}

#[tokio::test]
async fn codex_resume_paged_history_no_duplicate_replay() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-replay";
    let resume = Reply::Result(resume_ok(thread_id, &project, MAX_LABEL));
    let page_one = turn_page(
        thread_id,
        vec![
            full_turn("turn-1", "completed", Some("alpha")),
            full_turn("turn-2", "completed", Some("beta")),
        ],
        Some("cursor-1"),
    );
    let page_two = turn_page(
        thread_id,
        vec![full_turn("turn-3", "completed", Some("gamma"))],
        None,
    );
    let status_notification = json!({
        "jsonrpc": "2.0",
        "method": "thread/status/changed",
        "params": {"threadId": thread_id}
    });
    let (client, handle, requests) = scripted_client(
        resume,
        vec![Reply::Result(page_one), Reply::Result(page_two)],
        vec![status_notification],
    );
    let mut notifications = client.subscribe_notifications();
    let mut machine = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        7,
        expectation(&["turn-1", "turn-2", "turn-3"]).with_items_revision(REVISION),
    ));
    assert_eq!(machine.state(), RecoveryState::AdoptStarting);
    let outcome = machine.run(&client).await;
    assert_eq!(outcome.state, RecoveryState::Verified);
    assert_eq!(outcome.public_reason(), None);
    assert_eq!(outcome.diagnostic, None);
    assert!(outcome.adapter_error().is_none());
    assert_eq!(outcome.pages_read, 2);
    assert_eq!(
        outcome.transitions,
        vec![
            RecoveryState::AdoptStarting,
            RecoveryState::HistoryPaging,
            RecoveryState::Verified
        ]
    );
    let history = outcome.history.as_ref().expect("verified history");
    assert_eq!(history.turn_count(), 3);
    assert_eq!(history.page_count(), 2);
    let ids: Vec<&str> = history.turn_ids().collect();
    assert_eq!(ids, vec!["turn-1", "turn-2", "turn-3"]);
    assert_eq!(
        ids.iter()
            .copied()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        3,
        "recovered pages must not duplicate turns"
    );
    assert_eq!(history.turn_status("turn-2"), Some("completed"));

    let sent = handle.sent_frames();
    let methods = sent_methods(&handle);
    assert_eq!(
        methods,
        vec!["thread/resume", "thread/turns/list", "thread/turns/list"]
    );
    assert!(!methods.iter().any(|method| method == "turn/start"));
    let resume_frame = sent
        .iter()
        .find(|frame| frame.get("method").and_then(Value::as_str) == Some("thread/resume"))
        .unwrap();
    assert_eq!(
        resume_frame
            .pointer("/params/threadId")
            .and_then(Value::as_str),
        Some(thread_id)
    );
    assert_eq!(
        resume_frame.pointer("/params/excludeTurns"),
        Some(&json!(true))
    );
    assert!(resume_frame.pointer("/params/path").is_none());
    assert!(resume_frame.pointer("/params/cwd").is_none());
    assert!(resume_frame.pointer("/params/model").is_none());
    let page_requests: Vec<&Value> = sent
        .iter()
        .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("thread/turns/list"))
        .collect();
    assert_eq!(page_requests.len(), 2);
    assert_eq!(
        page_requests[0].pointer("/params/sortDirection"),
        Some(&json!("asc"))
    );
    assert_eq!(
        page_requests[0].pointer("/params/itemsView"),
        Some(&json!("summary"))
    );
    assert_eq!(page_requests[0].pointer("/params/limit"), Some(&json!(2)));
    assert!(page_requests[0].pointer("/params/cursor").is_none());
    assert_eq!(
        page_requests[1]
            .pointer("/params/cursor")
            .and_then(Value::as_str),
        Some("cursor-1")
    );
    assert_eq!(requests.lock().unwrap().len(), 3);

    let mut replay_like = Vec::new();
    while let Ok(frame) = notifications.try_recv() {
        if let Some(method) = frame.get("method").and_then(Value::as_str)
            && (method == "turn/started"
                || method.starts_with("item/")
                || method == "thread/started")
        {
            replay_like.push(method.to_owned());
        }
    }
    assert!(
        replay_like.is_empty(),
        "resume/verification must not replay turn/item notifications: {replay_like:?}"
    );

    let recovered = recover_turn_from_history(history, thread_id, &NativeTurnHandle::new("turn-2"))
        .expect("completed turn with full items recovers once");
    assert!(matches!(recovered.status, TurnStatus::Succeeded));
    assert_eq!(recovered.session_id, thread_id);
    assert_eq!(recovered.inbox_id, "turn-2");
    assert_eq!(recovered.final_texts.len(), 1);
    assert_eq!(recovered.final_texts[0].text, "beta");
    assert_eq!(sent_methods(&handle).len(), 3, "recovery must not re-send");
    client.shutdown().await;
}

#[tokio::test]
async fn codex_history_gap_enters_needs_verification() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-gap";
    let resume = Reply::Result(resume_ok(thread_id, &project, MAX_LABEL));
    // Fault-injected shorter projection: turn-2 silently disappeared.
    let observed = turn_page(
        thread_id,
        vec![
            full_turn("turn-1", "completed", Some("alpha")),
            full_turn("turn-3", "completed", Some("gamma")),
        ],
        None,
    );
    let (client, handle, _requests) =
        scripted_client(resume, vec![Reply::Result(observed)], Vec::new());
    let mut machine = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1", "turn-2", "turn-3"]).with_items_revision(REVISION),
    ));
    let outcome = machine.run(&client).await;
    assert_replay_absent(&outcome);
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(outcome.diagnostic, Some(RecoveryDiagnostic::HistoryGap));
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert_eq!(outcome.pages_read, 1);
    assert_eq!(
        outcome.transitions,
        vec![
            RecoveryState::AdoptStarting,
            RecoveryState::HistoryPaging,
            RecoveryState::NeedsVerification
        ]
    );
    let error = outcome.adapter_error().unwrap();
    assert!(matches!(error, AdapterError::Unsupported(_)));
    assert_eq!(
        sent_methods(&handle),
        vec!["thread/resume", "thread/turns/list"]
    );
    client.shutdown().await;
}

#[tokio::test]
async fn codex_history_overlap_enters_needs_verification() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-overlap";
    let resume = Reply::Result(resume_ok(thread_id, &project, MAX_LABEL));
    let page_one = turn_page(
        thread_id,
        vec![
            full_turn("turn-1", "completed", Some("alpha")),
            full_turn("turn-2", "completed", Some("beta")),
        ],
        Some("cursor-1"),
    );
    let page_two = turn_page(
        thread_id,
        vec![
            full_turn("turn-2", "completed", Some("beta")),
            full_turn("turn-3", "completed", Some("gamma")),
        ],
        None,
    );
    let (client, handle, _requests) = scripted_client(
        resume,
        vec![Reply::Result(page_one), Reply::Result(page_two)],
        Vec::new(),
    );
    let mut machine = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        4,
        expectation(&["turn-1", "turn-2", "turn-3"]).with_items_revision(REVISION),
    ));
    let outcome = machine.run(&client).await;
    assert_replay_absent(&outcome);
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(outcome.diagnostic, Some(RecoveryDiagnostic::HistoryOverlap));
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert_eq!(outcome.pages_read, 1);
    assert_eq!(
        sent_methods(&handle),
        vec!["thread/resume", "thread/turns/list", "thread/turns/list"]
    );
    assert!(
        !sent_methods(&handle)
            .iter()
            .any(|method| method == "turn/start")
    );
    client.shutdown().await;
}

#[tokio::test]
async fn codex_thread_metadata_cannot_prove_completion() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-metadata";
    let resume = Reply::Result(resume_ok(thread_id, &project, MAX_LABEL));
    let observed = turn_page(
        thread_id,
        vec![
            full_turn("turn-1", "completed", Some("alpha")),
            // Interrupted in-flight crash turn: full history exposes no command
            // item and no terminal agent message; metadata must not succeed it.
            turn_with_items(
                "turn-2",
                "interrupted",
                Some("full"),
                vec![json!({"id": "turn-2-user", "type": "userMessage"})],
            ),
            // Completed status but only summary/notLoaded metadata: no proof.
            turn_with_items("turn-3", "completed", Some("notLoaded"), Vec::new()),
            // Completed status with full items but no terminal agent evidence.
            turn_with_items(
                "turn-4",
                "completed",
                Some("full"),
                vec![json!({"id": "turn-4-user", "type": "userMessage"})],
            ),
            // Completed status + agent text but an unfinished command item.
            turn_with_items(
                "turn-5",
                "completed",
                Some("full"),
                vec![
                    json!({"id": "turn-5-user", "type": "userMessage"}),
                    json!({"id": "turn-5-agent", "type": "agentMessage", "text": "alpha"}),
                    json!({"id": "turn-5-cmd", "type": "commandExecution", "status": "inProgress"}),
                ],
            ),
        ],
        None,
    );
    let (client, handle, _requests) =
        scripted_client(resume, vec![Reply::Result(observed)], Vec::new());
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        5,
        expectation(&["turn-1", "turn-2", "turn-3", "turn-4", "turn-5"])
            .with_items_revision(REVISION),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::Verified);
    let history = outcome.history.as_ref().expect("verified paging");
    assert_eq!(history.turn_status("turn-2"), Some("interrupted"));

    let completed = recover_turn_from_history(history, thread_id, &NativeTurnHandle::new("turn-1"))
        .expect("completed full turn recovers");
    assert_eq!(completed.final_texts[0].text, "alpha");

    for unseen_terminal in ["turn-2", "turn-3", "turn-4", "turn-5", "turn-missing"] {
        let error =
            recover_turn_from_history(history, thread_id, &NativeTurnHandle::new(unseen_terminal))
                .expect_err("metadata must not prove a successful terminal");
        assert_replay_absent(&error);
        assert_eq!(error.state, RecoveryState::NeedsVerification);
        assert_eq!(error.public_reason(), Some("history_incomplete"));
        assert_eq!(
            error.diagnostic,
            Some(if unseen_terminal == "turn-missing" {
                RecoveryDiagnostic::HistoryGap
            } else {
                RecoveryDiagnostic::HistoryAmbiguous
            })
        );
        assert!(matches!(
            error.adapter_error().unwrap(),
            AdapterError::Unsupported(_)
        ));
    }
    assert_eq!(
        sent_methods(&handle),
        vec!["thread/resume", "thread/turns/list"]
    );
    assert!(
        handle
            .sent_frames()
            .iter()
            .all(|frame| frame.get("method").and_then(Value::as_str) != Some("turn/start"))
    );
    client.shutdown().await;
}

#[tokio::test]
async fn codex_resume_id_mismatch_has_no_side_effect() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-requested";
    let returned_thread = "thread-returned-by-path";
    let store = FileRecoveryExpectationStore::new(work.path().join("recovery-store")).unwrap();
    let original = expectation(&["turn-1", "turn-2"]).with_items_revision(REVISION);
    store.save(thread_id, &original).unwrap();
    let before = store.load(thread_id).unwrap();

    let mut resume = resume_ok(returned_thread, &project, MAX_LABEL);
    resume["thread"]["id"] = json!(returned_thread);
    let (client, handle, _requests) = scripted_client(
        Reply::Result(resume),
        vec![Reply::Error {
            code: -32600,
            message: "pages must not be requested after binding mismatch".to_owned(),
        }],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        9,
        original.clone(),
    ))
    .run(&client)
    .await;
    assert_replay_absent(&outcome);
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::SessionBindingChanged)
    );
    assert_eq!(outcome.public_reason(), Some("session_binding_changed"));
    assert_eq!(outcome.pages_read, 0);
    assert_eq!(
        outcome.transitions,
        vec![
            RecoveryState::AdoptStarting,
            RecoveryState::NeedsVerification
        ]
    );
    let error = outcome.adapter_error().unwrap();
    assert!(matches!(error, AdapterError::SessionBindingChanged(_)));
    assert_no_native_id_leak(&error, returned_thread);
    let methods = sent_methods(&handle);
    assert_eq!(methods, vec!["thread/resume"]);
    assert!(
        !methods
            .iter()
            .any(|method| method == "thread/turn/list" || method == "turn/start")
    );
    let frames = handle.sent_frames();
    assert!(frames[0].pointer("/params/path").is_none());
    assert!(frames[0].pointer("/params/cwd").is_none());
    assert!(frames[0].pointer("/params/model").is_none());
    assert_eq!(
        frames[0].pointer("/params/excludeTurns"),
        Some(&json!(true))
    );
    assert_eq!(store.load(thread_id).unwrap(), before);
    assert_eq!(
        store.load(thread_id).unwrap().unwrap(),
        original,
        "binding mismatch must not mutate persisted expectation"
    );
    client.shutdown().await;
}

#[tokio::test]
async fn codex_resume_cwd_model_generation_binding_mismatch() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let other = project_dir(&work, "other");
    let thread_id = "thread-binding";

    // Cwd mismatch in resume response.
    let wrong_cwd = Reply::Result(resume_ok(thread_id, &other, MAX_LABEL));
    let (client, handle, _) = scripted_client(wrong_cwd, Vec::new(), Vec::new());
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        2,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::SessionBindingChanged)
    );
    assert_eq!(outcome.public_reason(), Some("session_binding_changed"));
    assert_eq!(outcome.pages_read, 0);
    assert_eq!(sent_methods(&handle), vec!["thread/resume"]);
    client.shutdown().await;

    // Model mismatch: persisted binding expects a different model.
    let right_model_response = Reply::Result(resume_ok(thread_id, &project, MAX_LABEL));
    let (client, handle, _) = scripted_client(right_model_response, Vec::new(), Vec::new());
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        "gpt-other-model",
        2,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::SessionBindingChanged)
    );
    assert_eq!(outcome.public_reason(), Some("session_binding_changed"));
    assert_eq!(outcome.pages_read, 0);
    assert_eq!(sent_methods(&handle), vec!["thread/resume"]);
    client.shutdown().await;

    // Generation mismatch fails closed before touching the wire.
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        Vec::new(),
        Vec::new(),
    );
    let mut request = request_for(thread_id, &project, MAX_LABEL, 6, expectation(&["turn-1"]));
    request.current_generation = 7;
    let outcome = RecoveryMachine::new(request).run(&client).await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::SessionBindingChanged)
    );
    assert_eq!(outcome.public_reason(), Some("session_binding_changed"));
    assert_eq!(outcome.pages_read, 0);
    assert!(sent_methods(&handle).is_empty());
    client.shutdown().await;
}

#[tokio::test]
async fn codex_history_ambiguous_empty_reorder_revision_and_thread_mismatch() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-ambiguous";

    // Empty page is never a valid real Codex page.
    let empty = page_value(thread_id, Vec::new(), None, None, Some(REVISION));
    let (client, _handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(empty)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::HistoryAmbiguous)
    );
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert_eq!(outcome.pages_read, 0);
    client.shutdown().await;

    // Out-of-order page relative to the persisted expected order.
    let reordered = turn_page(
        thread_id,
        vec![
            full_turn("turn-2", "completed", Some("beta")),
            full_turn("turn-1", "completed", Some("alpha")),
        ],
        None,
    );
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(reordered)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1", "turn-2"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::HistoryAmbiguous)
    );
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert_eq!(
        sent_methods(&handle),
        vec!["thread/resume", "thread/turns/list"]
    );
    client.shutdown().await;

    // itemsRevision changes mid-pagination.
    let page_one = page_value(
        thread_id,
        vec![full_turn("turn-1", "completed", Some("alpha"))],
        Some("cursor-1"),
        Some("back"),
        Some(REVISION),
    );
    let page_two = page_value(
        thread_id,
        vec![full_turn("turn-2", "completed", Some("beta"))],
        None,
        Some("back"),
        Some("ffffffffffffffffffffffffffffffff"),
    );
    let (client, _handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(page_one), Reply::Result(page_two)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1", "turn-2"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::HistoryAmbiguous)
    );
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert_eq!(outcome.pages_read, 1);
    client.shutdown().await;

    // Expected itemsRevision differs from the observed revision.
    let changed = page_value(
        thread_id,
        vec![full_turn("turn-1", "completed", Some("alpha"))],
        None,
        Some("back"),
        Some("ffffffffffffffffffffffffffffffff"),
    );
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(changed)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1"]).with_items_revision(REVISION),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(outcome.diagnostic, Some(RecoveryDiagnostic::HistoryGap));
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert!(sent_methods(&handle).iter().all(|m| m != "turn/start"));
    client.shutdown().await;

    // Page response bound to a different thread ID.
    let foreign = page_value(
        "thread-other",
        vec![full_turn("turn-1", "completed", Some("alpha"))],
        None,
        Some("back"),
        Some(REVISION),
    );
    let (client, _handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(foreign)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::HistoryAmbiguous)
    );
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    client.shutdown().await;
}

#[tokio::test]
async fn codex_paging_invalid_cursor_and_overlap_within_page() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-cursor";
    let page_one = turn_page(
        thread_id,
        vec![full_turn("turn-1", "completed", Some("alpha"))],
        Some("cursor-1"),
    );
    let raw_cursor = r#"{"requestedThreadId":"thread-cursor-secret","rolloutOrdinal":0}"#;
    let error_reply = Reply::Error {
        code: -32600,
        message: format!("invalid cursor: {raw_cursor}"),
    };
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(page_one), error_reply],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1", "turn-2"]),
    ))
    .run(&client)
    .await;
    assert_replay_absent(&outcome);
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(outcome.diagnostic, Some(RecoveryDiagnostic::InvalidCursor));
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    let error = outcome.adapter_error().unwrap();
    assert_no_native_id_leak(&error, "thread-cursor-secret");
    assert!(!format!("{error} {error:?}").contains("invalid cursor"));
    assert!(sent_methods(&handle).iter().all(|m| m != "turn/start"));
    client.shutdown().await;

    // Same-page duplicate is overlap.
    let duplicate_page = turn_page(
        thread_id,
        vec![
            full_turn("turn-1", "completed", Some("alpha")),
            full_turn("turn-1", "completed", Some("alpha")),
        ],
        None,
    );
    let (client, _handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(duplicate_page)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(outcome.diagnostic, Some(RecoveryDiagnostic::HistoryOverlap));
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert_eq!(outcome.pages_read, 0);
    client.shutdown().await;

    // Repeated nextCursor is an invalid cursor loop.
    let page_one = page_value(
        thread_id,
        vec![full_turn("turn-1", "completed", Some("alpha"))],
        Some("cursor-loop"),
        Some("back"),
        Some(REVISION),
    );
    let page_two = page_value(
        thread_id,
        vec![full_turn("turn-2", "completed", Some("beta"))],
        Some("cursor-loop"),
        Some("back"),
        Some(REVISION),
    );
    let (client, _handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(page_one), Reply::Result(page_two)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1", "turn-2"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(outcome.diagnostic, Some(RecoveryDiagnostic::InvalidCursor));
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert_eq!(outcome.pages_read, 2);
    client.shutdown().await;
}

#[tokio::test]
async fn codex_zero_turn_missing_rollout_writer_and_unresumed_turn_start_mapping() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-missing";

    // Zero-turn / missing rollout: no rollout found.
    let (client, handle, _) = scripted_client(
        Reply::Error {
            code: -32600,
            message: format!("no rollout found for thread id {thread_id}"),
        },
        Vec::new(),
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&[]),
    ))
    .run(&client)
    .await;
    assert_replay_absent(&outcome);
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::SessionMappingMissing)
    );
    assert_eq!(outcome.public_reason(), Some("session_mapping_missing"));
    let error = outcome.adapter_error().unwrap();
    assert!(matches!(error, AdapterError::SessionNotOwned(_)));
    assert_no_native_id_leak(&error, thread_id);
    assert_eq!(sent_methods(&handle), vec!["thread/resume"]);
    client.shutdown().await;

    // Resume succeeds but paged lineage lost its rollout source.
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Error {
            code: -32600,
            message: format!(
                "invalid paginated history lineage for {thread_id}: missing source rollout"
            ),
        }],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::SessionMappingMissing)
    );
    assert_eq!(outcome.public_reason(), Some("session_mapping_missing"));
    assert_eq!(outcome.pages_read, 0);
    assert_eq!(
        sent_methods(&handle),
        vec!["thread/resume", "thread/turns/list"]
    );
    client.shutdown().await;

    // Active writer lock: binding change, no retry and no stealing.
    let (client, handle, _) = scripted_client(
        Reply::Error {
            code: -32600,
            message: format!("thread {thread_id} already has an active writer"),
        },
        Vec::new(),
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::SessionBindingChanged)
    );
    assert_eq!(outcome.public_reason(), Some("session_binding_changed"));
    assert_eq!(sent_methods(&handle), vec!["thread/resume"]);
    client.shutdown().await;

    // Unresumed turn/start error classification is protocol failure and
    // never exposes the echoed native id.
    let turn_start_error = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "error": {"code": -32600, "message": format!("thread not found: {thread_id}")}
    });
    let diagnostic = classify_turn_start_error_frame(&turn_start_error);
    assert_eq!(diagnostic, RecoveryDiagnostic::ProtocolFailure);
    let error = diagnostic.adapter_error();
    assert!(matches!(error, AdapterError::Protocol(_)));
    assert_no_native_id_leak(&error, thread_id);
    assert_eq!(
        classify_recovery_error_frame(
            &json!({"error": {"code": -32601, "message": "unknown method"}})
        ),
        RecoveryDiagnostic::ProtocolFailure
    );
    for message in [
        format!(
            "thread {thread_id} is not materialized yet; thread/turns/list is unavailable before first user message"
        ),
        "thread/turns/list is unavailable before first user message".to_owned(),
    ] {
        assert_eq!(
            classify_recovery_error_frame(&json!({
                "error": {"code": -32600, "message": message}
            })),
            RecoveryDiagnostic::SessionMappingMissing
        );
        assert_eq!(
            classify_turn_start_error_frame(&json!({
                "error": {"code": -32600, "message": message}
            })),
            RecoveryDiagnostic::SessionMappingMissing
        );
    }
}

#[tokio::test]
async fn codex_protocol_failure_fails_closed_without_retry() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let (client, handle, _) = scripted_client(
        Reply::Error {
            code: -32601,
            message: "thread/resume unsupported".to_owned(),
        },
        Vec::new(),
        Vec::new(),
    );
    let mut machine = RecoveryMachine::new(request_for(
        "thread-protocol",
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1"]),
    ));
    let outcome = machine.run(&client).await;
    assert_eq!(outcome.state, RecoveryState::Failed);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::ProtocolFailure)
    );
    assert_eq!(outcome.public_reason(), None);
    assert!(outcome.history.is_none());
    assert!(matches!(
        outcome.adapter_error().unwrap(),
        AdapterError::Protocol(_)
    ));
    assert_eq!(
        outcome.transitions,
        vec![RecoveryState::AdoptStarting, RecoveryState::Failed]
    );
    assert_eq!(sent_methods(&handle), vec!["thread/resume"]);
    client.shutdown().await;

    // Transport exit fails closed too and never retries.
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok("thread-closed", &project, MAX_LABEL)),
        Vec::new(),
        Vec::new(),
    );
    handle.simulate_exit();
    let outcome = RecoveryMachine::new(request_for(
        "thread-closed",
        &project,
        MAX_LABEL,
        3,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::Failed);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::ProtocolFailure)
    );
    assert_eq!(outcome.public_reason(), None);
    assert!(outcome.history.is_none());
    assert!(sent_methods(&handle).is_empty());
}

#[tokio::test]
async fn codex_expectation_store_round_trips_and_redacts_debug() {
    let work = TempDir::new().unwrap();
    let store = FileRecoveryExpectationStore::new(work.path().join("store")).unwrap();
    let thread_id = "thread-store-secret";
    let expectation = expectation(&["turn-store-1", "turn-store-2"]).with_items_revision(REVISION);
    assert_eq!(store.load(thread_id).unwrap(), None);
    store.save(thread_id, &expectation).unwrap();
    assert_eq!(store.load(thread_id).unwrap(), Some(expectation.clone()));
    let debug_request = request_for(
        thread_id,
        &project_dir(&work, "project"),
        MAX_LABEL,
        3,
        expectation.clone(),
    );
    let debug = format!("{store:?} {expectation:?} {debug_request:?}");
    assert!(!debug.contains(thread_id));
    assert!(!debug.contains("turn-store-1"));
    assert!(!debug.contains(REVISION));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let store_root = work.path().join("store");
        for entry in std::fs::read_dir(&store_root).unwrap() {
            let entry = entry.unwrap();
            let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "expectation files must stay private");
        }
        // Root directory must stay exactly 0700 on reopen.
        std::fs::set_permissions(&store_root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(FileRecoveryExpectationStore::new(&store_root).is_err());
        std::fs::set_permissions(&store_root, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(FileRecoveryExpectationStore::new(&store_root).is_ok());
        // Existing expectation file must stay exactly 0600 on load.
        let entry = std::fs::read_dir(&store_root)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            store.load(thread_id).unwrap_err(),
            RecoveryDiagnostic::ProtocolFailure
        );
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(store.load(thread_id).unwrap(), Some(expectation.clone()));
    }
    assert_eq!(persist_check(&store, thread_id, &expectation), Ok(()));
}

fn persist_check(
    store: &FileRecoveryExpectationStore,
    native_session_id: &str,
    expectation: &RecoveryExpectation,
) -> Result<(), RecoveryDiagnostic> {
    store.save(native_session_id, expectation)
}

#[test]
fn codex_history_verifier_reports_overlap_for_repeated_backwards_anchor() {
    let thread_id = "thread-anchor";
    let anchor = full_turn("turn-1", "completed", Some("alpha"));
    let page_one = page_value(
        thread_id,
        vec![anchor.clone()],
        None,
        Some("backwards-cursor"),
        Some(REVISION),
    );
    let repeated = page_value(
        thread_id,
        vec![anchor],
        None,
        Some("backwards-cursor"),
        Some(REVISION),
    );
    let error = verify_history_pages(thread_id, &expectation(&["turn-1"]), &[page_one, repeated])
        .expect_err("anchor replay is overlap");
    assert_eq!(error, RecoveryDiagnostic::HistoryOverlap);
    assert_eq!(error.public_reason(), Some("history_incomplete"));
}

#[test]
fn codex_empty_page_and_out_of_order_only_fake() {
    let thread_id = "thread-fake-only";
    let empty = page_value(thread_id, Vec::new(), None, None, Some(REVISION));
    assert_eq!(
        verify_history_pages(thread_id, &expectation(&[]), &[empty]).unwrap_err(),
        RecoveryDiagnostic::HistoryAmbiguous
    );
    let reordered = page_value(
        thread_id,
        vec![
            full_turn("turn-2", "completed", Some("beta")),
            full_turn("turn-1", "completed", Some("alpha")),
        ],
        None,
        Some("back"),
        Some(REVISION),
    );
    assert_eq!(
        verify_history_pages(thread_id, &expectation(&["turn-1", "turn-2"]), &[reordered])
            .unwrap_err(),
        RecoveryDiagnostic::HistoryAmbiguous
    );
    let history: VerifiedHistory = verify_history_pages(
        thread_id,
        &expectation(&["turn-1"]),
        &[page_value(
            thread_id,
            vec![full_turn("turn-1", "completed", Some("alpha"))],
            None,
            Some("back"),
            Some(REVISION),
        )],
    )
    .unwrap();
    assert_eq!(history.turn_count(), 1);
    assert_eq!(
        expectation(&["turn-1"]),
        RecoveryExpectation::new(vec!["turn-1".into()])
    );
    // Max page bound constant is part of the exported validation surface.
    assert_eq!(RECOVERY_MAX_PAGE_SIZE, 100);
    // Keep imports/helpers used even if real tests are ignored.
    let _ = EXPECTED_CODEX_VERSION;
}

#[tokio::test]
async fn codex_resume_uses_exclude_turns_without_path_cwd_model_override() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-exclude";
    let page = turn_page(
        thread_id,
        vec![full_turn("turn-1", "completed", Some("alpha"))],
        None,
    );
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(page)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        1,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::Verified);
    let resume = handle
        .sent_frames()
        .into_iter()
        .find(|frame| frame.get("method").and_then(Value::as_str) == Some("thread/resume"))
        .expect("resume frame");
    let params = resume
        .get("params")
        .and_then(Value::as_object)
        .expect("resume params");
    assert_eq!(params.len(), 2, "only threadId + excludeTurns may be sent");
    assert_eq!(params.get("excludeTurns"), Some(&json!(true)));
    assert_eq!(
        params.get("threadId").and_then(Value::as_str),
        Some(thread_id)
    );
    for forbidden in ["path", "cwd", "model"] {
        assert!(params.get(forbidden).is_none(), "must not send {forbidden}");
    }
    client.shutdown().await;
}

#[tokio::test]
async fn codex_resume_response_binding_mismatch_is_needs_verification() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let other = project_dir(&work, "other");
    let thread_id = "thread-binding-response";
    let cases = [
        {
            let mut result = resume_ok(thread_id, &project, MAX_LABEL);
            result["thread"]["id"] = json!("thread-other");
            result
        },
        resume_ok(thread_id, &other, MAX_LABEL),
        resume_ok(thread_id, &project, "gpt-other-model"),
    ];
    for result in cases {
        let (client, handle, _) = scripted_client(
            Reply::Result(result),
            vec![Reply::Error {
                code: -32600,
                message: "paging must not start after mismatch".to_owned(),
            }],
            Vec::new(),
        );
        let outcome = RecoveryMachine::new(request_for(
            thread_id,
            &project,
            MAX_LABEL,
            2,
            expectation(&["turn-1"]),
        ))
        .run(&client)
        .await;
        assert_eq!(outcome.state, RecoveryState::NeedsVerification);
        assert_eq!(
            outcome.diagnostic,
            Some(RecoveryDiagnostic::SessionBindingChanged)
        );
        assert_eq!(outcome.public_reason(), Some("session_binding_changed"));
        assert_eq!(outcome.pages_read, 0);
        assert!(outcome.history.is_none());
        assert_eq!(sent_methods(&handle), vec!["thread/resume"]);
        client.shutdown().await;
    }
}

#[tokio::test]
async fn codex_cursor_cross_process_and_append_is_stable() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-cursor-stable";
    let turns = Arc::new(Mutex::new(vec![
        full_turn("turn-1", "completed", Some("alpha")),
        full_turn("turn-2", "completed", Some("beta")),
        full_turn("turn-3", "completed", Some("gamma")),
    ]));
    let cursors_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let make_transport = |turns: Arc<Mutex<Vec<Value>>>, cursors: Arc<Mutex<Vec<String>>>| {
        let project = project.clone();
        let thread_id = thread_id.to_owned();
        FakeTransport::with_responder(move |frame, handle| {
            let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            let params = frame.get("params").cloned().unwrap_or(Value::Null);
            if method == "thread/resume" {
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": resume_ok(&thread_id, &project, MAX_LABEL)
                }));
            } else if method == "thread/turns/list" {
                let cursor = params
                    .get("cursor")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(cursor) = &cursor {
                    cursors.lock().unwrap().push(cursor.clone());
                }
                let start = cursor
                    .as_deref()
                    .and_then(|value| value.strip_prefix("cursor:"))
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
                let snapshot = turns.lock().unwrap().clone();
                let page_turns: Vec<Value> = snapshot.iter().skip(start).take(2).cloned().collect();
                let end = start + page_turns.len();
                let next = (end < snapshot.len()).then(|| format!("cursor:{end}"));
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": page_value(
                        &thread_id,
                        page_turns,
                        next.as_deref(),
                        Some("back"),
                        Some(REVISION)
                    )
                }));
            }
        })
    };
    let (transport1, _) = make_transport(Arc::clone(&turns), Arc::clone(&cursors_seen));
    let client1 = CodexClient::new(
        transport1,
        Duration::from_secs(2),
        ApprovalFailClosedPolicy::Decline,
    );
    let mut request = request_for(
        thread_id,
        &project,
        MAX_LABEL,
        1,
        expectation(&["turn-1", "turn-2", "turn-3"]),
    );
    request.page_size = 2;
    let outcome1 = RecoveryMachine::new(request).run(&client1).await;
    assert_eq!(outcome1.state, RecoveryState::Verified);
    assert_eq!(outcome1.pages_read, 2);
    client1.shutdown().await;

    // Append a fourth turn while reusing the previously issued cursor in a
    // new client process; the old cursor prefix stays stable.
    turns
        .lock()
        .unwrap()
        .push(full_turn("turn-4", "completed", Some("delta")));
    let (transport2, _) = make_transport(Arc::clone(&turns), Arc::clone(&cursors_seen));
    let client2 = CodexClient::new(
        transport2,
        Duration::from_secs(2),
        ApprovalFailClosedPolicy::Decline,
    );
    let raw_page = client2
        .request_result(
            "thread/turns/list",
            Some(json!({
                "threadId": thread_id,
                "limit": 2,
                "sortDirection": "asc",
                "cursor": "cursor:2",
                "itemsView": "full"
            })),
        )
        .await
        .unwrap();
    let raw_ids: Vec<&str> = raw_page
        .get("data")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|turn| turn.get("id").and_then(Value::as_str))
        .collect();
    assert_eq!(raw_ids, vec!["turn-3", "turn-4"]);
    let mut request = request_for(
        thread_id,
        &project,
        MAX_LABEL,
        2,
        expectation(&["turn-1", "turn-2", "turn-3", "turn-4"]),
    );
    request.page_size = 2;
    let outcome2 = RecoveryMachine::new(request).run(&client2).await;
    assert_eq!(outcome2.state, RecoveryState::Verified);
    assert_eq!(outcome2.history.as_ref().unwrap().turn_count(), 4);
    assert!(
        cursors_seen
            .lock()
            .unwrap()
            .iter()
            .filter(|cursor| cursor.as_str() == "cursor:2")
            .count()
            >= 2
    );
    client2.shutdown().await;
}

#[tokio::test]
async fn codex_backwards_cursor_same_direction_is_overlap() {
    let thread_id = "thread-backwards";
    let anchor = full_turn("turn-1", "completed", Some("alpha"));
    let first = page_value(
        thread_id,
        vec![anchor.clone()],
        None,
        Some("backwards-cursor"),
        Some(REVISION),
    );
    let repeated = page_value(
        thread_id,
        vec![anchor],
        None,
        Some("backwards-cursor"),
        Some(REVISION),
    );
    let error = verify_history_pages(thread_id, &expectation(&["turn-1"]), &[first, repeated])
        .expect_err("same-direction backwardsCursor repeats anchor");
    assert_eq!(error, RecoveryDiagnostic::HistoryOverlap);
    assert_eq!(error.public_reason(), Some("history_incomplete"));
}

#[tokio::test]
async fn codex_active_writer_is_single_writer_fail_closed() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-writer";
    let (client, handle, _) = scripted_client(
        Reply::Error {
            code: -32600,
            message: format!("thread {thread_id} already has an active writer"),
        },
        Vec::new(),
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        4,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::SessionBindingChanged)
    );
    assert_eq!(outcome.public_reason(), Some("session_binding_changed"));
    assert_eq!(outcome.pages_read, 0);
    assert!(outcome.history.is_none());
    assert_eq!(
        sent_methods(&handle),
        vec!["thread/resume"],
        "must not retry or steal the single-writer lock"
    );
    client.shutdown().await;
}

#[tokio::test]
async fn codex_zero_turn_is_not_recoverable() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-zero-turn";
    let (client, handle, _) = scripted_client(
        Reply::Error {
            code: -32600,
            message: format!("no rollout found for thread id {thread_id}"),
        },
        Vec::new(),
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        1,
        expectation(&[]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::SessionMappingMissing)
    );
    assert_eq!(outcome.public_reason(), Some("session_mapping_missing"));
    assert!(outcome.history.is_none());
    assert_eq!(sent_methods(&handle), vec!["thread/resume"]);
    client.shutdown().await;
}

#[tokio::test]
async fn codex_crash_turn_is_interrupted_without_replay() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-crash";
    let page = turn_page(
        thread_id,
        vec![
            full_turn("turn-1", "completed", Some("alpha")),
            turn_with_items(
                "turn-2",
                "interrupted",
                Some("full"),
                vec![json!({"type": "userMessage"})],
            ),
        ],
        None,
    );
    let status_notification = json!({
        "jsonrpc": "2.0",
        "method": "thread/status/changed",
        "params": {"threadId": thread_id}
    });
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(page)],
        vec![status_notification],
    );
    let mut notifications = client.subscribe_notifications();
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        1,
        expectation(&["turn-1", "turn-2"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::Verified);
    let history = outcome.history.as_ref().unwrap();
    assert_eq!(history.turn_status("turn-2"), Some("interrupted"));
    let error = recover_turn_from_history(history, thread_id, &NativeTurnHandle::new("turn-2"))
        .expect_err("interrupted turn cannot become success");
    assert_eq!(error.state, RecoveryState::NeedsVerification);
    assert_eq!(error.public_reason(), Some("history_incomplete"));
    assert!(
        !sent_methods(&handle)
            .iter()
            .any(|method| method == "turn/start")
    );
    let mut replay_like = 0usize;
    while let Ok(frame) = notifications.try_recv() {
        if let Some(method) = frame.get("method").and_then(Value::as_str)
            && (method == "turn/started"
                || method.starts_with("item/")
                || method == "thread/started")
        {
            replay_like += 1;
        }
    }
    assert_eq!(replay_like, 0);
    client.shutdown().await;
}

#[tokio::test]
async fn codex_cursor_error_is_redacted() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-cursor-redact";
    let page_one = turn_page(
        thread_id,
        vec![full_turn("turn-1", "completed", Some("alpha"))],
        Some("cursor-1"),
    );
    let raw_cursor = r#"{"requestedThreadId":"thread-redact-secret","rolloutOrdinal":0}"#;
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![
            Reply::Result(page_one),
            Reply::Error {
                code: -32600,
                message: format!("invalid cursor: {raw_cursor}"),
            },
        ],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        1,
        expectation(&["turn-1", "turn-2"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(outcome.diagnostic, Some(RecoveryDiagnostic::InvalidCursor));
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    let error = outcome.adapter_error().unwrap();
    assert_no_native_id_leak(&error, "thread-redact-secret");
    assert!(!format!("{error} {error:?}").contains("invalid cursor"));
    assert!(
        !sent_methods(&handle)
            .iter()
            .any(|method| method == "turn/start")
    );
    client.shutdown().await;
}

#[tokio::test]
async fn codex_fake_empty_page_is_needs_verification() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-empty-fake";
    let empty = page_value(thread_id, Vec::new(), None, Some("back"), Some(REVISION));
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(empty)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        1,
        expectation(&["turn-1"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::HistoryAmbiguous)
    );
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert_eq!(outcome.pages_read, 0);
    assert_eq!(
        sent_methods(&handle),
        vec!["thread/resume", "thread/turns/list"]
    );
    client.shutdown().await;
}

#[tokio::test]
async fn codex_fake_mid_items_revision_is_needs_verification() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let thread_id = "thread-mid-revision";
    let page_one = page_value(
        thread_id,
        vec![full_turn("turn-1", "completed", Some("alpha"))],
        Some("cursor-1"),
        Some("back"),
        Some("rev-one"),
    );
    let page_two = page_value(
        thread_id,
        vec![full_turn("turn-2", "completed", Some("beta"))],
        None,
        Some("back"),
        Some("rev-two"),
    );
    let (client, handle, _) = scripted_client(
        Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
        vec![Reply::Result(page_one), Reply::Result(page_two)],
        Vec::new(),
    );
    let outcome = RecoveryMachine::new(request_for(
        thread_id,
        &project,
        MAX_LABEL,
        1,
        expectation(&["turn-1", "turn-2"]),
    ))
    .run(&client)
    .await;
    assert_eq!(outcome.state, RecoveryState::NeedsVerification);
    assert_eq!(
        outcome.diagnostic,
        Some(RecoveryDiagnostic::HistoryAmbiguous)
    );
    assert_eq!(outcome.public_reason(), Some("history_incomplete"));
    assert_eq!(outcome.pages_read, 1);
    assert_eq!(
        sent_methods(&handle),
        vec!["thread/resume", "thread/turns/list", "thread/turns/list"],
        "mid-revision mismatch must not retry"
    );
    client.shutdown().await;

    // Later page missing/null, non-string, empty/whitespace/control string
    // must all map to HistoryAmbiguous -> NeedsVerification(history_incomplete),
    // never ProtocolFailure/Failed, with zero retry.
    let make_page = |revision: Option<Value>| {
        let mut page = page_value(
            thread_id,
            vec![full_turn("turn-2", "completed", Some("beta"))],
            None,
            Some("back"),
            Some("rev-one"),
        );
        match revision {
            Some(value) => page["itemsRevision"] = value,
            None => {
                page.as_object_mut().unwrap().remove("itemsRevision");
            }
        }
        page
    };
    for (label, revision) in [
        ("null-later", Some(Value::Null)),
        ("missing-later", None),
        ("non-string-later", Some(json!(123))),
        ("empty-string-later", Some(json!(""))),
        ("whitespace-later", Some(json!(" rev "))),
        ("control-later", Some(json!("rev\u{0001}"))),
    ] {
        let page_one = page_value(
            thread_id,
            vec![full_turn("turn-1", "completed", Some("alpha"))],
            Some("cursor-1"),
            Some("back"),
            Some("rev-one"),
        );
        let page_two = make_page(revision);
        let (client, handle, _) = scripted_client(
            Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
            vec![Reply::Result(page_one), Reply::Result(page_two)],
            Vec::new(),
        );
        let outcome = RecoveryMachine::new(request_for(
            thread_id,
            &project,
            MAX_LABEL,
            1,
            expectation(&["turn-1", "turn-2"]),
        ))
        .run(&client)
        .await;
        assert_eq!(outcome.state, RecoveryState::NeedsVerification, "{label}");
        assert_eq!(
            outcome.diagnostic,
            Some(RecoveryDiagnostic::HistoryAmbiguous),
            "{label}"
        );
        assert_eq!(
            outcome.public_reason(),
            Some("history_incomplete"),
            "{label}"
        );
        assert!(matches!(
            outcome.adapter_error(),
            Some(AdapterError::Unsupported(_))
        ));
        assert_eq!(outcome.pages_read, 1, "{label}");
        assert_eq!(
            sent_methods(&handle),
            vec!["thread/resume", "thread/turns/list", "thread/turns/list"],
            "{label}: no retry"
        );
        client.shutdown().await;
    }

    // First and second pages both missing/null itemsRevision: first page is
    // rejected immediately (never concatenated or silently Verified).
    for (label, first_revision, second_revision) in [
        ("both-null", Some(Value::Null), Some(Value::Null)),
        ("both-missing", None, None),
    ] {
        let page_one = {
            let mut page = page_value(
                thread_id,
                vec![full_turn("turn-1", "completed", Some("alpha"))],
                Some("cursor-1"),
                Some("back"),
                Some("rev-one"),
            );
            match first_revision {
                Some(value) => page["itemsRevision"] = value,
                None => {
                    page.as_object_mut().unwrap().remove("itemsRevision");
                }
            }
            page
        };
        let page_two = make_page(second_revision);
        let (client, handle, _) = scripted_client(
            Reply::Result(resume_ok(thread_id, &project, MAX_LABEL)),
            vec![Reply::Result(page_one), Reply::Result(page_two)],
            Vec::new(),
        );
        let outcome = RecoveryMachine::new(request_for(
            thread_id,
            &project,
            MAX_LABEL,
            1,
            expectation(&["turn-1", "turn-2"]),
        ))
        .run(&client)
        .await;
        assert_eq!(outcome.state, RecoveryState::NeedsVerification, "{label}");
        assert_eq!(
            outcome.diagnostic,
            Some(RecoveryDiagnostic::HistoryAmbiguous),
            "{label}"
        );
        assert_eq!(
            outcome.public_reason(),
            Some("history_incomplete"),
            "{label}"
        );
        assert!(matches!(
            outcome.adapter_error(),
            Some(AdapterError::Unsupported(_))
        ));
        assert_eq!(outcome.pages_read, 0, "{label}");
        assert_eq!(
            sent_methods(&handle),
            vec!["thread/resume", "thread/turns/list"],
            "{label}: stop on first invalid page"
        );
        client.shutdown().await;
    }
}

fn dummy_auth_file(work: &TempDir) -> PathBuf {
    let dir = work.path().join(format!("auth-{}", unique_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("auth.json");
    std::fs::write(&path, b"{\"dummy\":\"not-a-real-credential\"}\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::canonicalize(path).unwrap()
}

fn persistent_adapter_config(
    instance_id: &str,
    base_root: &Path,
    session_root: &Path,
    allowed: &Path,
    auth: &Path,
) -> CodexInstanceConfig {
    let mut config = CodexInstanceConfig::new(
        instance_id,
        PathBuf::from("/nonexistent/codex-for-fake-transport"),
        base_root.to_path_buf(),
        session_root.to_path_buf(),
        vec![allowed.to_path_buf()],
        Some(auth.to_path_buf()),
    );
    config.persistent_session = true;
    config.request_timeout = Duration::from_secs(2);
    config
}

#[derive(Clone)]
struct AdapterTurnSpec {
    id: String,
    status: String,
    items_view: Option<String>,
    agent_text: Option<String>,
    command_status: Option<String>,
}

impl AdapterTurnSpec {
    fn full(id: &str, status: &str, agent_text: Option<&str>) -> Self {
        Self {
            id: id.to_owned(),
            status: status.to_owned(),
            items_view: Some("full".to_owned()),
            agent_text: agent_text.map(str::to_owned),
            command_status: None,
        }
    }
}

struct AdapterScriptState {
    codex_home: String,
    thread_id: String,
    thread_cwd: String,
    thread_model: String,
    turns: Vec<AdapterTurnSpec>,
    revision: Option<String>,
    page_responses: VecDeque<Reply>,
    items_list_responses: VecDeque<Reply>,
    resume_error: Option<(i64, String)>,
    resume_result_override: Option<Value>,
    silent_resume: bool,
    silent_turns_list: bool,
    turn_seq: usize,
    resume_requests: Vec<Value>,
}

impl AdapterScriptState {
    fn new(codex_home: &Path, thread_id: &str, cwd: &Path, model: &str) -> Self {
        Self {
            codex_home: codex_home.to_string_lossy().into_owned(),
            thread_id: thread_id.to_owned(),
            thread_cwd: cwd.to_str().unwrap().to_owned(),
            thread_model: model.to_owned(),
            turns: Vec::new(),
            revision: Some(REVISION.to_owned()),
            page_responses: VecDeque::new(),
            items_list_responses: VecDeque::new(),
            resume_error: None,
            resume_result_override: None,
            silent_resume: false,
            silent_turns_list: false,
            turn_seq: 0,
            resume_requests: Vec::new(),
        }
    }
}

fn adapter_turn_page(turn: &AdapterTurnSpec) -> Value {
    let mut items = Vec::new();
    if turn.items_view.as_deref() != Some("notLoaded") {
        items.push(json!({"type": "userMessage"}));
        if let Some(command_status) = &turn.command_status {
            items.push(json!({"type": "commandExecution", "status": command_status}));
        }
        if let Some(text) = &turn.agent_text {
            items.push(json!({"type": "agentMessage", "text": text}));
        }
    }
    let mut value = json!({
        "id": turn.id,
        "status": turn.status,
        "items": items,
    });
    if let Some(view) = &turn.items_view {
        value["itemsView"] = json!(view);
    }
    value
}

fn adapter_transport(state: Arc<Mutex<AdapterScriptState>>) -> (Arc<FakeTransport>, FakeHandle) {
    let (transport, handle) = FakeTransport::with_responder(move |frame, handle| {
        let Some(method) = frame.get("method").and_then(Value::as_str) else {
            return;
        };
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        let params = frame.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" => {
                let codex_home = state.lock().unwrap().codex_home.clone();
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"codexHome": codex_home}
                }));
            }
            "initialized" => {}
            "model/list" => {
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "data": [{
                            "id": MAX_LABEL,
                            "displayName": "Astra",
                            "isDefault": true,
                            "hidden": false,
                            "defaultReasoningEffort": "medium",
                            "supportedReasoningEfforts": [
                                {"reasoningEffort": "low"},
                                {"reasoningEffort": "medium"},
                                {"reasoningEffort": "high"}
                            ]
                        }],
                        "nextCursor": null
                    }
                }));
            }
            "thread/start" => {
                let model = params
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or(MAX_LABEL)
                    .to_owned();
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let thread_id = {
                    let mut st = state.lock().unwrap();
                    st.thread_cwd = cwd.clone();
                    st.thread_model = model.clone();
                    st.thread_id.clone()
                };
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "thread": {
                            "id": thread_id,
                            "historyMode": "paginated",
                            "ephemeral": false,
                            "path": "/nonexistent/fake-rollout.jsonl"
                        },
                        "cwd": cwd,
                        "model": model
                    }
                }));
            }
            "turn/start" => {
                let input_text = params
                    .pointer("/input/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let agent_text = if input_text.contains("beta") {
                    "beta"
                } else if input_text.contains("gamma") {
                    "gamma"
                } else {
                    "alpha"
                };
                let (turn_id, thread_id) = {
                    let mut st = state.lock().unwrap();
                    st.turn_seq += 1;
                    let turn_id = format!("turn-public-{}", st.turn_seq);
                    st.turns.push(AdapterTurnSpec::full(
                        &turn_id,
                        "completed",
                        Some(agent_text),
                    ));
                    (turn_id, st.thread_id.clone())
                };
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"turn": {"id": turn_id}}
                }));
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "method": "turn/started",
                    "params": {"threadId": thread_id, "turn": {"id": turn_id}}
                }));
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "method": "item/started",
                    "params": {
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "item": {"id": format!("{turn_id}-msg"), "type": "agentMessage"}
                    }
                }));
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "method": "item/agentMessage/delta",
                    "params": {
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "itemId": format!("{turn_id}-msg"),
                        "delta": agent_text
                    }
                }));
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "method": "item/completed",
                    "params": {
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "item": {
                            "id": format!("{turn_id}-msg"),
                            "type": "agentMessage",
                            "text": agent_text
                        }
                    }
                }));
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "method": "turn/completed",
                    "params": {
                        "threadId": thread_id,
                        "turn": {"id": turn_id, "status": "completed"}
                    }
                }));
            }
            "thread/resume" => {
                if state.lock().unwrap().silent_resume {
                    return;
                }
                let requested = params
                    .get("threadId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let (thread_id, cwd, model, resume_error, override_result) = {
                    let mut st = state.lock().unwrap();
                    st.resume_requests.push(frame.clone());
                    (
                        st.thread_id.clone(),
                        st.thread_cwd.clone(),
                        st.thread_model.clone(),
                        st.resume_error.clone(),
                        st.resume_result_override.clone(),
                    )
                };
                if let Some((code, message)) = resume_error {
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": code, "message": message}
                    }));
                } else if let Some(result) = override_result {
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result
                    }));
                } else if requested == thread_id {
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "thread": {
                                "id": thread_id,
                                "cwd": cwd,
                                "model": model,
                                "historyMode": "paginated",
                                "status": "idle"
                            },
                            "cwd": cwd,
                            "model": model
                        }
                    }));
                } else {
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32600,
                            "message": format!("no rollout found for thread id {requested}")
                        }
                    }));
                }
            }
            "thread/turns/list" => {
                if state.lock().unwrap().silent_turns_list {
                    return;
                }
                let queued = state.lock().unwrap().page_responses.pop_front();
                if let Some(reply) = queued {
                    let response = match reply {
                        Reply::Result(result) => {
                            json!({"jsonrpc": "2.0", "id": id, "result": result})
                        }
                        Reply::Error { code, message } => {
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                        }
                    };
                    handle.push_inbound(response);
                    return;
                }
                let (thread_id, turns, revision) = {
                    let st = state.lock().unwrap();
                    (st.thread_id.clone(), st.turns.clone(), st.revision.clone())
                };
                let data: Vec<Value> = turns.iter().map(adapter_turn_page).collect();
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "threadId": thread_id,
                        "data": data,
                        "nextCursor": null,
                        "backwardsCursor": "backwards-public",
                        "itemsRevision": revision
                    }
                }));
            }
            "thread/items/list" => {
                let queued = state.lock().unwrap().items_list_responses.pop_front();
                if let Some(reply) = queued {
                    let response = match reply {
                        Reply::Result(result) => {
                            json!({"jsonrpc": "2.0", "id": id, "result": result})
                        }
                        Reply::Error { code, message } => {
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                        }
                    };
                    handle.push_inbound(response);
                    return;
                }
                let turn_id = params
                    .get("turnId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let turn = state
                    .lock()
                    .unwrap()
                    .turns
                    .iter()
                    .find(|turn| turn.id == turn_id)
                    .cloned();
                let Some(turn) = turn else {
                    handle.push_inbound(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32600, "message": "turn not found"}
                    }));
                    return;
                };
                let mut entries = Vec::new();
                entries.push(json!({
                    "turnId": turn.id,
                    "item": {
                        "id": format!("{}-user", turn.id),
                        "type": "userMessage"
                    }
                }));
                if let Some(status) = &turn.command_status {
                    entries.push(json!({
                        "turnId": turn.id,
                        "item": {
                            "id": format!("{}-cmd", turn.id),
                            "type": "commandExecution",
                            "status": status
                        }
                    }));
                }
                if let Some(text) = &turn.agent_text {
                    entries.push(json!({
                        "turnId": turn.id,
                        "item": {
                            "id": format!("{}-agent", turn.id),
                            "type": "agentMessage",
                            "text": text
                        }
                    }));
                }
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "data": entries,
                        "nextCursor": null,
                        "backwardsCursor": null
                    }
                }));
            }
            _ => {
                handle.push_inbound(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "unsupported test method"}
                }));
            }
        }
    });
    (transport, handle)
}

async fn run_adapter_turn(
    adapter: &CodexAdapter,
    session_id: &str,
    text: &str,
) -> (NativeTurnHandle, TurnStatus, Option<String>) {
    let request = TurnRequest {
        bot_prompt: None,
        text: text.to_owned(),
        model: ModelSelection::new("codex", MAX_LABEL, "default"),
        effort: None,
        config_options: Vec::new(),
    };
    let mut turn = adapter.open_turn(session_id, request).await.unwrap();
    let handle = turn.turn_handle().clone();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), turn.next_event())
            .await
            .expect("adapter turn timeout")
            .expect("adapter turn event error");
        if next.is_none() {
            break;
        }
    }
    let status = turn.terminal().cloned().expect("adapter turn terminal");
    let result = turn.finish(None);
    (handle, status, result.final_text().map(str::to_owned))
}

fn assert_controlled_chat_environment(session_root: &Path, auth: &Path) {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    for directory in [
        session_root.to_path_buf(),
        session_root.join("home"),
        session_root.join("codex-home"),
        session_root.join("tmp"),
    ] {
        let meta = std::fs::symlink_metadata(&directory).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink());
        #[cfg(unix)]
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    }
    let metadata_path = session_root.join(".clowder-session.json");
    let meta = std::fs::symlink_metadata(&metadata_path).unwrap();
    assert!(meta.is_file() && !meta.file_type().is_symlink());
    #[cfg(unix)]
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let auth_link = session_root.join("codex-home").join("auth.json");
    let meta = std::fs::symlink_metadata(&auth_link).unwrap();
    assert!(meta.file_type().is_symlink());
    assert_eq!(std::fs::read_link(&auth_link).unwrap(), auth);
    let mut stack = vec![session_root.join("codex-home")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|name| name.to_str()) == Some("auth.json") {
                assert!(
                    meta.file_type().is_symlink(),
                    "no credential copy may exist below CODEX_HOME"
                );
            }
        }
    }
}

#[tokio::test]
async fn codex_adapter_public_persistent_recovery_and_binding_failures() {
    let work = TempDir::new().unwrap();
    let auth = dummy_auth_file(&work);
    let project = project_dir(&work, "project");
    let other_project = project_dir(&work, "other-project");
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let base_root = work.path().join("adapter-root");
    std::fs::create_dir_all(&base_root).unwrap();
    let base_root = std::fs::canonicalize(base_root).unwrap();
    let session_root = base_root.join("sessions").join("session-public-recovery");
    let codex_home = session_root.join("codex-home");
    let thread_id = "thread-public-recovery";

    // Process 1: create session + two completed turns in a persistent Chat
    // CODEX_HOME; the adapter persists expected turn ids at turn start.
    let config1 =
        persistent_adapter_config("codex-public", &base_root, &session_root, &allowed, &auth);
    let state1 = Arc::new(Mutex::new(AdapterScriptState::new(
        &codex_home,
        thread_id,
        &project,
        MAX_LABEL,
    )));
    let (transport1, _handle1) = adapter_transport(Arc::clone(&state1));
    let adapter1 = CodexAdapter::with_transport(config1, transport1)
        .await
        .unwrap();
    let env1 = adapter1.session_environment().clone();
    assert_eq!(env1.session_root, session_root);
    assert_eq!(env1.codex_home, codex_home);
    assert!(env1.persistent && env1.created);
    let session = adapter1
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", MAX_LABEL, "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    assert_eq!(session.info.id, thread_id);
    assert!(
        session
            .capabilities
            .as_ref()
            .is_some_and(|caps| caps.supports_history_replay)
    );
    let (handle_one, status_one, text_one) =
        run_adapter_turn(&adapter1, &session.info.id, "alpha").await;
    assert!(matches!(status_one, TurnStatus::Succeeded));
    assert_eq!(text_one.as_deref(), Some("alpha"));
    let (handle_two, status_two, text_two) =
        run_adapter_turn(&adapter1, &session.info.id, "beta").await;
    assert!(matches!(status_two, TurnStatus::Succeeded));
    assert_eq!(text_two.as_deref(), Some("beta"));
    let store = FileRecoveryExpectationStore::new(session_root.join("recovery")).unwrap();
    let expected_before_shutdown = store
        .load(&session.info.id)
        .unwrap()
        .expect("persisted expectation");
    assert_eq!(
        expected_before_shutdown.turn_ids,
        vec!["turn-public-1", "turn-public-2"]
    );
    adapter1.shutdown().await;
    assert!(adapter1.process_exited());
    assert!(
        session_root.exists(),
        "Chat persistent CODEX_HOME must survive shutdown"
    );
    assert_controlled_chat_environment(&session_root, &auth);

    // Process 2 (new adapter process over the same persistent directory):
    // public adopt_session + recover_turn paths.
    let state2 = Arc::new(Mutex::new(AdapterScriptState::new(
        &codex_home,
        thread_id,
        &project,
        MAX_LABEL,
    )));
    {
        let mut st = state2.lock().unwrap();
        st.turn_seq = 2;
        st.turns = vec![
            AdapterTurnSpec::full("turn-public-1", "completed", Some("alpha")),
            AdapterTurnSpec::full("turn-public-2", "completed", Some("beta")),
        ];
    }
    let (transport2, handle2) = adapter_transport(Arc::clone(&state2));
    let config2 =
        persistent_adapter_config("codex-public", &base_root, &session_root, &allowed, &auth);
    let adapter2 = CodexAdapter::with_transport(config2, transport2)
        .await
        .unwrap();
    assert!(adapter2.session_environment().persistent);
    assert!(!adapter2.session_environment().created);
    let adopted = adapter2
        .adopt_session(SessionAdoptRequest {
            native_session_id: thread_id.to_owned(),
            directory: project.clone(),
            model: ModelSelection::new("codex", MAX_LABEL, "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap()
        .expect("adopt returns capabilities");
    assert!(adopted.supports_history_replay);
    assert!(adopted.supports_interrupt);
    assert!(!adopted.supports_steer);
    assert!(!adopted.supports_config_options);
    assert!(!adopted.supports_permission_reject_message);
    assert_eq!(adopted.interactions, vec!["permission".to_owned()]);
    let methods = sent_methods(&handle2);
    assert!(methods.iter().any(|method| method == "thread/resume"));
    assert!(!methods.iter().any(|method| method == "turn/start"));
    let resume_frame = handle2
        .sent_frames()
        .into_iter()
        .find(|frame| frame.get("method").and_then(Value::as_str) == Some("thread/resume"))
        .expect("resume request");
    assert_eq!(
        resume_frame.pointer("/params/excludeTurns"),
        Some(&json!(true))
    );
    assert!(resume_frame.pointer("/params/path").is_none());
    assert!(resume_frame.pointer("/params/cwd").is_none());
    assert!(resume_frame.pointer("/params/model").is_none());

    let recovered_one = adapter2
        .recover_turn(&session.info.id, &handle_one)
        .await
        .expect("first completed turn recovers");
    assert!(
        sent_methods(&handle2)
            .iter()
            .any(|method| method == "thread/turns/list")
    );
    assert!(matches!(recovered_one.status, TurnStatus::Succeeded));
    assert_eq!(recovered_one.session_id, session.info.id);
    assert_eq!(recovered_one.inbox_id, handle_one.as_str());
    assert_eq!(recovered_one.final_texts.last().unwrap().text, "alpha");
    let recovered_two = adapter2
        .recover_turn(&session.info.id, &handle_two)
        .await
        .expect("second completed turn recovers");
    assert_eq!(recovered_two.final_texts.last().unwrap().text, "beta");
    let persisted = store.load(&session.info.id).unwrap().unwrap();
    assert_eq!(persisted.turn_ids, vec!["turn-public-1", "turn-public-2"]);
    assert_eq!(persisted.items_revision.as_deref(), Some(REVISION));

    // recover_turn failure paths through the public adapter entry.
    {
        let mut st = state2.lock().unwrap();
        st.turns = vec![AdapterTurnSpec::full(
            "turn-public-1",
            "completed",
            Some("alpha"),
        )];
    }
    let gap = adapter2
        .recover_turn(&session.info.id, &handle_one)
        .await
        .unwrap_err();
    assert!(matches!(gap, AdapterError::Unsupported(_)));
    assert_eq!(store.load(&session.info.id).unwrap().unwrap(), persisted);

    {
        let mut st = state2.lock().unwrap();
        st.turns = vec![
            AdapterTurnSpec::full("turn-public-1", "completed", Some("alpha")),
            AdapterTurnSpec::full("turn-public-1", "completed", Some("alpha")),
            AdapterTurnSpec::full("turn-public-2", "completed", Some("beta")),
        ];
    }
    let overlap = adapter2
        .recover_turn(&session.info.id, &handle_one)
        .await
        .unwrap_err();
    assert!(matches!(overlap, AdapterError::Unsupported(_)));

    {
        let mut st = state2.lock().unwrap();
        st.turns = vec![
            AdapterTurnSpec::full("turn-public-1", "completed", Some("alpha")),
            AdapterTurnSpec::full("turn-public-2", "interrupted", None),
        ];
    }
    let interrupted = adapter2
        .recover_turn(&session.info.id, &handle_two)
        .await
        .unwrap_err();
    assert!(matches!(interrupted, AdapterError::Unsupported(_)));

    {
        let mut st = state2.lock().unwrap();
        let mut metadata = AdapterTurnSpec::full("turn-public-2", "completed", None);
        metadata.items_view = Some("notLoaded".to_owned());
        st.turns = vec![
            AdapterTurnSpec::full("turn-public-1", "completed", Some("alpha")),
            metadata,
        ];
    }
    let metadata = adapter2
        .recover_turn(&session.info.id, &handle_two)
        .await
        .unwrap_err();
    assert!(matches!(metadata, AdapterError::Unsupported(_)));

    {
        let mut st = state2.lock().unwrap();
        st.turns = vec![
            AdapterTurnSpec::full("turn-public-1", "completed", Some("alpha")),
            AdapterTurnSpec::full("turn-public-2", "completed", Some("beta")),
        ];
        st.page_responses = VecDeque::from([
            Reply::Result(page_value(
                thread_id,
                vec![adapter_turn_page(&st.turns[0])],
                Some("cursor-mid"),
                Some("back"),
                Some("rev-a"),
            )),
            Reply::Result(page_value(
                thread_id,
                vec![adapter_turn_page(&st.turns[1])],
                None,
                Some("back"),
                Some("rev-b"),
            )),
        ]);
    }
    let before_mid = sent_methods(&handle2);
    let mid_revision = adapter2
        .recover_turn(&session.info.id, &handle_one)
        .await
        .unwrap_err();
    assert!(matches!(mid_revision, AdapterError::Unsupported(_)));
    let after_mid = sent_methods(&handle2);
    assert_eq!(
        after_mid.len() - before_mid.len(),
        3,
        "resume + two pages, no retry"
    );
    state2.lock().unwrap().page_responses.clear();

    let turns_snapshot = {
        let st = state2.lock().unwrap();
        (
            adapter_turn_page(&st.turns[0]),
            adapter_turn_page(&st.turns[1]),
        )
    };
    let page_with = |turn: Value, next: Option<&str>, revision: Option<Value>| {
        let mut page = page_value(thread_id, vec![turn], next, Some("back"), Some(REVISION));
        match revision {
            Some(value) => page["itemsRevision"] = value,
            None => {
                page.as_object_mut().unwrap().remove("itemsRevision");
            }
        }
        page
    };
    for (label, pages, expected_requests) in [
        (
            "non-string-later",
            vec![
                Reply::Result(page_with(
                    turns_snapshot.0.clone(),
                    Some("cursor-public"),
                    Some(json!(REVISION)),
                )),
                Reply::Result(page_with(turns_snapshot.1.clone(), None, Some(json!(123)))),
            ],
            3usize,
        ),
        (
            "empty-string-later",
            vec![
                Reply::Result(page_with(
                    turns_snapshot.0.clone(),
                    Some("cursor-public"),
                    Some(json!(REVISION)),
                )),
                Reply::Result(page_with(turns_snapshot.1.clone(), None, Some(json!("")))),
            ],
            3usize,
        ),
        (
            "both-missing-and-null",
            vec![
                Reply::Result(page_with(
                    turns_snapshot.0.clone(),
                    Some("cursor-public"),
                    None,
                )),
                Reply::Result(page_with(turns_snapshot.1.clone(), None, Some(Value::Null))),
            ],
            2usize,
        ),
    ] {
        {
            let mut st = state2.lock().unwrap();
            st.page_responses = VecDeque::from(pages);
        }
        let before = sent_methods(&handle2).len();
        let revision_error = adapter2
            .recover_turn(&session.info.id, &handle_one)
            .await
            .unwrap_err();
        assert!(
            matches!(revision_error, AdapterError::Unsupported(_)),
            "{label}: {revision_error:?}"
        );
        assert_eq!(
            sent_methods(&handle2).len() - before,
            expected_requests,
            "{label}: no retry"
        );
        assert_eq!(
            store.load(&session.info.id).unwrap().unwrap(),
            persisted,
            "{label}: expectation unchanged"
        );
        state2.lock().unwrap().page_responses.clear();
    }

    // Summary turns/list view must hydrate full items via thread/items/list
    // before a turn can succeed (non-full alone is not completion proof).
    {
        let mut st = state2.lock().unwrap();
        st.turns[0].items_view = Some("summary".to_owned());
        st.items_list_responses.clear();
    }
    let before_items = sent_methods(&handle2).len();
    let hydrated = adapter2
        .recover_turn(&session.info.id, &handle_one)
        .await
        .expect("summary turn hydrates full items");
    assert!(matches!(hydrated.status, TurnStatus::Succeeded));
    assert_eq!(hydrated.final_texts.last().unwrap().text, "alpha");
    let hydration_methods = sent_methods(&handle2);
    assert!(
        hydration_methods[before_items..]
            .iter()
            .any(|method| method == "thread/items/list"),
        "adaptive hydration must use thread/items/list"
    );
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        persisted,
        "full verification keeps expectation stable"
    );
    // Empty items/list page fails closed as history_incomplete, not success.
    {
        let mut st = state2.lock().unwrap();
        st.turns[0].items_view = Some("summary".to_owned());
        st.items_list_responses = VecDeque::from([Reply::Result(json!({
            "data": [],
            "nextCursor": null,
            "backwardsCursor": null
        }))]);
    }
    let empty_items = adapter2
        .recover_turn(&session.info.id, &handle_one)
        .await
        .unwrap_err();
    assert!(matches!(empty_items, AdapterError::Unsupported(_)));
    {
        let mut st = state2.lock().unwrap();
        st.turns[0].items_view = Some("full".to_owned());
        st.items_list_responses.clear();
    }
    adapter2.shutdown().await;
    assert!(session_root.exists());

    // Failure paths must not register a binding or mutate persisted expectation.
    let state3 = Arc::new(Mutex::new(AdapterScriptState::new(
        &codex_home,
        thread_id,
        &project,
        MAX_LABEL,
    )));
    {
        let mut st = state3.lock().unwrap();
        st.turn_seq = 2;
        st.turns = vec![
            AdapterTurnSpec::full("turn-public-1", "completed", Some("alpha")),
            AdapterTurnSpec::full("turn-public-2", "completed", Some("beta")),
        ];
    }
    let (transport3, handle3) = adapter_transport(Arc::clone(&state3));
    let config3 =
        persistent_adapter_config("codex-public", &base_root, &session_root, &allowed, &auth);
    let adapter3 = CodexAdapter::with_transport(config3, transport3)
        .await
        .unwrap();
    let store_before_failures = store.load(&session.info.id).unwrap().unwrap();
    let wrong_directory = adapter3
        .adopt_session(SessionAdoptRequest {
            native_session_id: thread_id.to_owned(),
            directory: other_project,
            model: ModelSelection::new("codex", MAX_LABEL, "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        wrong_directory,
        AdapterError::SessionBindingChanged(_)
    ));
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        store_before_failures
    );
    let not_registered = adapter3
        .recover_turn(&session.info.id, &handle_one)
        .await
        .unwrap_err();
    assert!(matches!(not_registered, AdapterError::SessionNotOwned(_)));

    let wrong_model = adapter3
        .adopt_session(SessionAdoptRequest {
            native_session_id: thread_id.to_owned(),
            directory: project.clone(),
            model: ModelSelection::new("codex", "gpt-other-model", "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        wrong_model,
        AdapterError::SessionBindingChanged(_)
    ));
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        store_before_failures
    );
    assert!(matches!(
        adapter3
            .recover_turn(&session.info.id, &handle_one)
            .await
            .unwrap_err(),
        AdapterError::SessionNotOwned(_)
    ));

    let unknown = adapter3
        .adopt_session(SessionAdoptRequest {
            native_session_id: "thread-unknown".to_owned(),
            directory: project.clone(),
            model: ModelSelection::new("codex", MAX_LABEL, "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(unknown, AdapterError::SessionNotOwned(_)));
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        store_before_failures
    );
    assert!(matches!(
        adapter3
            .recover_turn("thread-unknown", &handle_one)
            .await
            .unwrap_err(),
        AdapterError::SessionNotOwned(_)
    ));
    assert!(
        handle3
            .sent_frames()
            .iter()
            .all(|frame| { frame.get("method").and_then(Value::as_str) != Some("turn/start") })
    );
    adapter3.shutdown().await;
    assert!(session_root.exists());

    // Cross-instance reopen is rejected and preserves the existing directory.
    let state_other = Arc::new(Mutex::new(AdapterScriptState::new(
        &codex_home,
        thread_id,
        &project,
        MAX_LABEL,
    )));
    let (transport_other, _) = adapter_transport(state_other);
    let config_other = persistent_adapter_config(
        "codex-other-instance",
        &base_root,
        &session_root,
        &allowed,
        &auth,
    );
    let cross_instance = CodexAdapter::with_transport(config_other, transport_other)
        .await
        .unwrap_err();
    assert!(matches!(cross_instance, AdapterError::StartFailed(_)));
    assert!(session_root.exists());
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        store_before_failures
    );

    // Tampered metadata is rejected and preserves existing history.
    let meta_path = session_root.join(".clowder-session.json");
    let meta_before = std::fs::read(&meta_path).unwrap();
    std::fs::write(
        &meta_path,
        br#"{"version":1,"digest":"0000000000000000000000000000000000000000000000000000000000000000"}"#,
    )
    .unwrap();
    let state_tamper = Arc::new(Mutex::new(AdapterScriptState::new(
        &codex_home,
        thread_id,
        &project,
        MAX_LABEL,
    )));
    let (transport_tamper, _) = adapter_transport(state_tamper);
    let config_tamper =
        persistent_adapter_config("codex-public", &base_root, &session_root, &allowed, &auth);
    let tampered = CodexAdapter::with_transport(config_tamper, transport_tamper)
        .await
        .unwrap_err();
    assert!(matches!(tampered, AdapterError::StartFailed(_)));
    assert!(session_root.exists());
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        store_before_failures
    );
    assert_controlled_chat_environment(&session_root, &auth);
    std::fs::write(&meta_path, meta_before).unwrap();
}

#[tokio::test]
async fn codex_adapter_timeout_fails_closed_and_retains_persistent_chat_directory() {
    let work = TempDir::new().unwrap();
    let auth = dummy_auth_file(&work);
    let project = project_dir(&work, "project");
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let base_root = work.path().join("timeout-root");
    std::fs::create_dir_all(&base_root).unwrap();
    let base_root = std::fs::canonicalize(base_root).unwrap();
    let session_root = base_root.join("sessions").join("session-timeout-recovery");
    let codex_home = session_root.join("codex-home");
    let thread_id = "thread-timeout-recovery";
    let mut config =
        persistent_adapter_config("codex-timeout", &base_root, &session_root, &allowed, &auth);
    config.request_timeout = Duration::from_millis(150);

    // Seed persistent Chat history/expectation with one completed turn.
    let state1 = Arc::new(Mutex::new(AdapterScriptState::new(
        &codex_home,
        thread_id,
        &project,
        MAX_LABEL,
    )));
    let (transport1, _) = adapter_transport(state1);
    let adapter1 = CodexAdapter::with_transport(config.clone(), transport1)
        .await
        .unwrap();
    let session = adapter1
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", MAX_LABEL, "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    let (handle, status, _) = run_adapter_turn(&adapter1, &session.info.id, "alpha").await;
    assert!(matches!(status, TurnStatus::Succeeded));
    let store = FileRecoveryExpectationStore::new(session_root.join("recovery")).unwrap();
    let expectation_before = store.load(&session.info.id).unwrap().expect("expectation");
    adapter1.shutdown().await;
    assert!(adapter1.process_exited());
    assert!(session_root.exists());

    let make_state = || {
        let state = Arc::new(Mutex::new(AdapterScriptState::new(
            &codex_home,
            thread_id,
            &project,
            MAX_LABEL,
        )));
        {
            let mut st = state.lock().unwrap();
            st.turn_seq = 1;
            st.turns = vec![AdapterTurnSpec::full(
                "turn-public-1",
                "completed",
                Some("alpha"),
            )];
        }
        state
    };

    // A: adopt_session resume timeout => Protocol, process retired, persistent
    // directory retained, subsequent calls rejected.
    let state2 = make_state();
    state2.lock().unwrap().silent_resume = true;
    let (transport2, _) = adapter_transport(Arc::clone(&state2));
    let adapter2 = CodexAdapter::with_transport(config.clone(), transport2)
        .await
        .unwrap();
    let adopt_timeout = adapter2
        .adopt_session(SessionAdoptRequest {
            native_session_id: session.info.id.clone(),
            directory: project.clone(),
            model: ModelSelection::new("codex", MAX_LABEL, "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(adopt_timeout, AdapterError::Protocol(_)));
    assert!(adapter2.process_exited(), "timeout must retire the process");
    assert!(
        session_root.exists(),
        "persistent Chat directory must remain"
    );
    assert_controlled_chat_environment(&session_root, &auth);
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        expectation_before
    );
    assert!(matches!(
        adapter2
            .adopt_session(SessionAdoptRequest {
                native_session_id: session.info.id.clone(),
                directory: project.clone(),
                model: ModelSelection::new("codex", MAX_LABEL, "default"),
                config_options: Vec::new(),
                mcp_injection: None,
            })
            .await
            .unwrap_err(),
        AdapterError::Unknown(_)
    ));
    assert!(matches!(
        adapter2
            .recover_turn(&session.info.id, &handle)
            .await
            .unwrap_err(),
        AdapterError::Unknown(_)
    ));

    // B: recover_turn thread/turns/list timeout => Protocol, retired, retained.
    let state3 = make_state();
    let (transport3, _) = adapter_transport(Arc::clone(&state3));
    let adapter3 = CodexAdapter::with_transport(config.clone(), transport3)
        .await
        .unwrap();
    let adopted3 = adapter3
        .adopt_session(SessionAdoptRequest {
            native_session_id: session.info.id.clone(),
            directory: project.clone(),
            model: ModelSelection::new("codex", MAX_LABEL, "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    assert!(adopted3.is_some());
    state3.lock().unwrap().silent_turns_list = true;
    let list_timeout = adapter3
        .recover_turn(&session.info.id, &handle)
        .await
        .unwrap_err();
    assert!(matches!(list_timeout, AdapterError::Protocol(_)));
    assert!(adapter3.process_exited());
    assert!(session_root.exists());
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        expectation_before
    );
    assert!(matches!(
        adapter3
            .recover_turn(&session.info.id, &handle)
            .await
            .unwrap_err(),
        AdapterError::Unknown(_)
    ));

    // C: recover_turn thread/resume timeout => Protocol, retired, retained.
    let state4 = make_state();
    let (transport4, _) = adapter_transport(Arc::clone(&state4));
    let adapter4 = CodexAdapter::with_transport(config.clone(), transport4)
        .await
        .unwrap();
    let adopted4 = adapter4
        .adopt_session(SessionAdoptRequest {
            native_session_id: session.info.id.clone(),
            directory: project.clone(),
            model: ModelSelection::new("codex", MAX_LABEL, "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    assert!(adopted4.is_some());
    state4.lock().unwrap().silent_resume = true;
    let resume_timeout = adapter4
        .recover_turn(&session.info.id, &handle)
        .await
        .unwrap_err();
    assert!(matches!(resume_timeout, AdapterError::Protocol(_)));
    assert!(adapter4.process_exited());
    assert!(session_root.exists());
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        expectation_before
    );

    // D: store protocol failure during recover_turn => Protocol, retired,
    // persistent directory/expectation preserved.
    let state5 = make_state();
    let (transport5, _) = adapter_transport(Arc::clone(&state5));
    let adapter5 = CodexAdapter::with_transport(config.clone(), transport5)
        .await
        .unwrap();
    let adopted5 = adapter5
        .adopt_session(SessionAdoptRequest {
            native_session_id: session.info.id.clone(),
            directory: project.clone(),
            model: ModelSelection::new("codex", MAX_LABEL, "default"),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    assert!(adopted5.is_some());
    let recovery_dir = session_root.join("recovery");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&recovery_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    }
    let store_error = adapter5
        .recover_turn(&session.info.id, &handle)
        .await
        .unwrap_err();
    assert!(matches!(store_error, AdapterError::Protocol(_)));
    assert!(adapter5.process_exited());
    assert!(session_root.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&recovery_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert_eq!(
        store.load(&session.info.id).unwrap().unwrap(),
        expectation_before
    );
    assert_controlled_chat_environment(&session_root, &auth);
}

#[test]
fn codex_persistent_environment_prepare_or_reopen_validation() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let work = TempDir::new().unwrap();
    let auth = dummy_auth_file(&work);
    let other_auth = dummy_auth_file(&work);
    let project = project_dir(&work, "project");
    let base_root = work.path().join("env-root");
    std::fs::create_dir_all(&base_root).unwrap();
    let base_root = std::fs::canonicalize(base_root).unwrap();
    let session_root = base_root.join("sessions").join("session-env-validation");
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let mut config = CodexInstanceConfig::new(
        "codex-env",
        PathBuf::from("/nonexistent/codex"),
        &base_root,
        &session_root,
        vec![allowed.clone()],
        Some(auth.clone()),
    );
    config.persistent_session = true;

    let env = CodexSessionEnvironment::prepare_or_reopen(&config).unwrap();
    assert!(env.persistent && env.created);
    assert_controlled_chat_environment(&session_root, &auth);
    env.cleanup_after_shutdown();
    assert!(
        session_root.exists(),
        "persistent shutdown must retain directory"
    );

    let reopened = CodexSessionEnvironment::prepare_or_reopen(&config).unwrap();
    assert!(reopened.persistent && !reopened.created);
    reopened.cleanup_on_failure();
    assert!(
        session_root.exists(),
        "failed reopen rollback must not delete existing persistent directory"
    );

    // Cross-instance config cannot reopen another instance's directory.
    let mut other_config = config.clone();
    other_config.instance_id = "codex-env-other".into();
    assert!(matches!(
        CodexSessionEnvironment::prepare_or_reopen(&other_config).unwrap_err(),
        AdapterError::StartFailed(_)
    ));
    assert!(session_root.exists());

    // Tampered, missing, or wrong-mode metadata is rejected.
    let meta_path = session_root.join(".clowder-session.json");
    let meta_bytes = std::fs::read(&meta_path).unwrap();
    std::fs::write(&meta_path, b"{\"version\":1,\"digest\":\"bad\"}").unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_err());
    std::fs::write(&meta_path, &meta_bytes).unwrap();
    std::fs::set_permissions(&meta_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_err());
    std::fs::set_permissions(&meta_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_ok());
    std::fs::remove_file(&meta_path).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_err());
    std::fs::write(&meta_path, &meta_bytes).unwrap();
    std::fs::set_permissions(&meta_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_ok());

    // Auth must remain the declared read-only symlink, never a copy or retarget.
    let auth_link = session_root.join("codex-home").join("auth.json");
    std::fs::remove_file(&auth_link).unwrap();
    std::fs::write(&auth_link, b"copied credential placeholder").unwrap();
    std::fs::set_permissions(&auth_link, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_err());
    std::fs::remove_file(&auth_link).unwrap();
    std::os::unix::fs::symlink(&other_auth, &auth_link).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_err());
    std::fs::remove_file(&auth_link).unwrap();
    std::os::unix::fs::symlink(&auth, &auth_link).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_ok());

    // Directory permissions and symlink shape are validated.
    std::fs::set_permissions(&session_root, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_err());
    std::fs::set_permissions(&session_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_ok());
    let moved = base_root.join("sessions").join("moved-session");
    std::fs::rename(&session_root, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &session_root).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_err());
    std::fs::remove_file(&session_root).unwrap();
    std::fs::rename(&moved, &session_root).unwrap();

    // Recovery directory must stay 0700 and non-symlink; non-NotFound
    // inspection failures/symlinks fail closed.
    let recovery_dir = session_root.join("recovery");
    std::fs::create_dir(&recovery_dir).unwrap();
    std::fs::set_permissions(&recovery_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_err());
    std::fs::set_permissions(&recovery_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_ok());
    let external_recovery = work.path().join("external-recovery");
    std::fs::create_dir_all(&external_recovery).unwrap();
    std::fs::set_permissions(&external_recovery, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_dir(&recovery_dir).unwrap();
    std::os::unix::fs::symlink(&external_recovery, &recovery_dir).unwrap();
    assert!(CodexSessionEnvironment::prepare_or_reopen(&config).is_err());
    assert_eq!(std::fs::read_dir(&external_recovery).unwrap().count(), 0);
    std::fs::remove_file(&recovery_dir).unwrap();
    std::fs::create_dir(&recovery_dir).unwrap();
    std::fs::set_permissions(&recovery_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Temporary/direct configuration still cleans on shutdown.
    let temp_root = base_root.join("sessions").join("session-temp-cleanup");
    let temp_config = CodexInstanceConfig::new(
        "codex-temp",
        PathBuf::from("/nonexistent/codex"),
        &base_root,
        &temp_root,
        vec![project],
        Some(auth),
    );
    assert!(!temp_config.persistent_session);
    let temp_env = CodexSessionEnvironment::prepare(&temp_config).unwrap();
    assert!(!temp_env.persistent && temp_env.created);
    assert!(temp_root.exists());
    temp_env.cleanup_after_shutdown();
    assert!(
        !temp_root.exists(),
        "Probe/temporary cleanup must remove directory"
    );

    let reopened = CodexSessionEnvironment::prepare_or_reopen(&config).unwrap();
    reopened.cleanup();
    assert!(!session_root.exists());
}

#[test]
fn codex_persistent_parent_symlink_is_rejected_without_external_artifacts() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let work = TempDir::new().unwrap();
    let auth = dummy_auth_file(&work);
    let project = project_dir(&work, "project");
    let base_root = work.path().join("parent-symlink-root");
    std::fs::create_dir_all(&base_root).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&base_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let base_root = std::fs::canonicalize(base_root).unwrap();
    let external = work.path().join("external-target");
    std::fs::create_dir_all(&external).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o700)).unwrap();
    let external = std::fs::canonicalize(external).unwrap();
    let sessions_link = base_root.join("sessions");
    std::os::unix::fs::symlink(&external, &sessions_link).unwrap();
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let mut config = CodexInstanceConfig::new(
        "codex-parent-symlink",
        PathBuf::from("/nonexistent/codex"),
        &base_root,
        sessions_link.join("session-victim"),
        vec![allowed.clone()],
        Some(auth.clone()),
    );
    config.persistent_session = true;
    let error = CodexSessionEnvironment::prepare_or_reopen(&config).unwrap_err();
    assert!(matches!(error, AdapterError::StartFailed(_)));
    assert!(
        std::fs::symlink_metadata(&sessions_link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "parent symlink must remain observed and be rejected"
    );
    assert!(!external.join("session-victim").exists());
    assert_eq!(
        std::fs::read_dir(&external).unwrap().count(),
        0,
        "rejected launch must not create directories or auth links in the external target"
    );

    // Original persistent directory under a separate controlled root is unaffected.
    let original_base = work.path().join("original-root");
    std::fs::create_dir_all(&original_base).unwrap();
    let original_base = std::fs::canonicalize(original_base).unwrap();
    let original_session = original_base.join("sessions").join("session-original");
    let original_auth = dummy_auth_file(&work);
    let mut original = CodexInstanceConfig::new(
        "codex-parent-symlink",
        PathBuf::from("/nonexistent/codex"),
        &original_base,
        &original_session,
        vec![allowed],
        Some(original_auth),
    );
    original.persistent_session = true;
    let env = CodexSessionEnvironment::prepare_or_reopen(&original).unwrap();
    env.cleanup_after_shutdown();
    assert!(original_session.exists());
    let reopened = CodexSessionEnvironment::prepare_or_reopen(&original).unwrap();
    assert!(reopened.persistent && !reopened.created);
    reopened.cleanup();
    assert!(!original_session.exists());
    let _ = project;
}

fn write_fake_factory_script(dir: &Path, mode: &str) -> PathBuf {
    let path = dir.join(format!("fake-factory-{}.py", unique_suffix()));
    let body = r#"#!/usr/bin/python3
import json
import os
import sys

MODE = __MODE__

if "--version" in sys.argv:
    print("codex-cli 0.179.0")
    sys.exit(0)

codex_home = os.environ.get("CODEX_HOME", "")

def emit(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        frame = json.loads(line)
    except Exception:
        continue
    method = frame.get("method")
    rid = frame.get("id")
    params = frame.get("params") or {}
    if method == "initialize":
        home = "/tmp/not-the-isolated-home" if MODE == "bad-home" else codex_home
        emit({"jsonrpc": "2.0", "id": rid, "result": {"codexHome": home}})
    elif method == "initialized":
        pass
    elif method == "model/list":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"data": [], "nextCursor": None}})
    elif method == "thread/start":
        emit({"jsonrpc": "2.0", "id": rid, "result": {
            "thread": {"id": "thread-factory", "historyMode": "paginated"},
            "cwd": params.get("cwd"), "model": params.get("model")
        }})
    else:
        emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "unsupported"}})
"#;
    let body = body.replace("__MODE__", &format!("{mode:?}"));
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

#[tokio::test]
async fn codex_chat_factory_deterministic_directory_probe_cleanup_and_failure_rollback() {
    let work = TempDir::new().unwrap();
    let auth = dummy_auth_file(&work);
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let instance_root = work.path().join("instance-root");
    let good_script = write_fake_factory_script(work.path(), "ok");
    let def = InstanceDef {
        id: "codex-factory".into(),
        tool: "codex".into(),
        binary: good_script,
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: vec![ConfigSource {
            kind: ConfigSourceKind::CodexAuthReadOnlyMount,
            path: Some(auth.clone()),
            endpoint: None,
        }],
        root: instance_root.clone(),
        allowed_directories: vec![allowed.clone()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: None,
    };
    let factory = CodexStubFactory;
    let options = AdapterLaunchOptions::default();

    let adapter1 = factory
        .launch(AdapterLaunchRequest {
            def: &def,
            purpose: AdapterPurpose::Chat,
            model: None,
            session_id: Some("clw-chat-session-1"),
            launch_options: &options,
        })
        .await
        .unwrap();
    let sessions_dir = std::fs::canonicalize(&instance_root)
        .unwrap()
        .join("sessions");
    let entries: Vec<PathBuf> = std::fs::read_dir(&sessions_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    let root1 = entries[0].clone();
    assert_controlled_chat_environment(&root1, &auth);
    adapter1.shutdown().await;
    assert!(adapter1.process_exited());
    assert!(root1.exists());

    let adapter2 = factory
        .launch(AdapterLaunchRequest {
            def: &def,
            purpose: AdapterPurpose::Chat,
            model: None,
            session_id: Some("clw-chat-session-1"),
            launch_options: &options,
        })
        .await
        .unwrap();
    let entries: Vec<PathBuf> = std::fs::read_dir(&sessions_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries, vec![root1.clone()], "deterministic Chat reopen");
    adapter2.shutdown().await;
    assert!(root1.exists());

    let probe = factory
        .launch(AdapterLaunchRequest {
            def: &def,
            purpose: AdapterPurpose::Probe,
            model: None,
            session_id: Some("clw-chat-session-1"),
            launch_options: &options,
        })
        .await
        .unwrap();
    let during_probe: Vec<PathBuf> = std::fs::read_dir(&sessions_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(during_probe.len(), 2, "Probe uses a separate temporary dir");
    assert!(during_probe.contains(&root1));
    probe.shutdown().await;
    let after_probe: Vec<PathBuf> = std::fs::read_dir(&sessions_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(
        after_probe,
        vec![root1.clone()],
        "Probe dir must be cleaned"
    );

    let bad_def = InstanceDef {
        id: "codex-factory-bad".into(),
        tool: "codex".into(),
        binary: write_fake_factory_script(work.path(), "bad-home"),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: vec![ConfigSource {
            kind: ConfigSourceKind::CodexAuthReadOnlyMount,
            path: Some(auth.clone()),
            endpoint: None,
        }],
        root: instance_root,
        allowed_directories: vec![allowed],
        allowed_git_metadata_roots: Vec::new(),
        system_account: None,
    };
    let error = factory
        .launch(AdapterLaunchRequest {
            def: &bad_def,
            purpose: AdapterPurpose::Chat,
            model: None,
            session_id: Some("clw-chat-bad-session"),
            launch_options: &options,
        })
        .await
        .err()
        .expect("bad Chat launch must fail");
    assert!(matches!(error, AdapterError::LoginUnavailable(_)));
    let after_failure: Vec<PathBuf> = std::fs::read_dir(&sessions_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(
        after_failure,
        vec![root1.clone()],
        "failed new persistent Chat launch must roll back its directory"
    );
    assert!(root1.exists());
}

fn which_codex() -> PathBuf {
    if let Some(binary) = std::env::var_os("CODEX_BIN") {
        return PathBuf::from(binary);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("codex");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("codex")
}

fn host_auth_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".codex").join("auth.json"))
        .expect("HOME must be set")
}

fn metadata_fingerprint(path: &Path) -> (u64, u32, Option<std::time::SystemTime>) {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).expect("auth metadata");
    (
        meta.len(),
        meta.permissions().mode() & 0o777,
        meta.modified().ok(),
    )
}

fn expect_codex_version(binary: &Path) {
    let output = std::process::Command::new(binary)
        .arg("--version")
        .output()
        .expect("codex --version");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains(&format!("codex-cli {EXPECTED_CODEX_VERSION}")),
        "real recovery test requires codex-cli {EXPECTED_CODEX_VERSION}"
    );
}

fn real_environment(
    work: &TempDir,
) -> (
    clowder_daemon::codex::CodexInstanceConfig,
    clowder_daemon::codex::CodexSessionEnvironment,
    PathBuf,
) {
    let binary = which_codex();
    expect_codex_version(&binary);
    let auth = host_auth_path();
    assert!(auth.is_file(), "host auth.json is required");
    let base_root = work.path().join("real-root");
    std::fs::create_dir_all(&base_root).unwrap();
    let base_root = std::fs::canonicalize(base_root).unwrap();
    let session_root = base_root.join(format!("session-recovery-{}", unique_suffix()));
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let mut config = clowder_daemon::codex::CodexInstanceConfig::new(
        "codex-recovery-real",
        binary,
        base_root,
        session_root,
        vec![allowed],
        Some(auth.clone()),
    );
    config.request_timeout = Duration::from_secs(90);
    config.turn_timeout = Duration::from_secs(240);
    let env = clowder_daemon::codex::CodexSessionEnvironment::prepare(&config).unwrap();
    (config, env, auth)
}

async fn spawn_real_client(
    config: &clowder_daemon::codex::CodexInstanceConfig,
    env: &clowder_daemon::codex::CodexSessionEnvironment,
) -> (CodexClient, Arc<StdioTransport>) {
    let cmd = StdioTransport::command_for(&config.binary, &config.launch_args, env);
    let transport = Arc::new(
        StdioTransport::spawn(cmd, clowder_daemon::adapter::StdioShutdownPolicy::default())
            .unwrap(),
    );
    let client = CodexClient::new(
        Arc::clone(&transport) as Arc<dyn clowder_daemon::codex::CodexTransport>,
        config.request_timeout,
        config.server_request_policy,
    );
    let init = client
        .request_result(
            "initialize",
            Some(json!({
                "clientInfo": {"name": "clowder", "version": "0.1"},
                "capabilities": {"experimentalApi": true}
            })),
        )
        .await
        .expect("initialize");
    let codex_home = init
        .get("codexHome")
        .and_then(Value::as_str)
        .expect("codexHome");
    assert_eq!(
        std::fs::canonicalize(codex_home).unwrap(),
        std::fs::canonicalize(&env.codex_home).unwrap()
    );
    client
        .send_notification("initialized", Some(json!({})))
        .await
        .expect("initialized");
    (client, transport)
}

async fn real_model(client: &CodexClient) -> String {
    let mut cursor: Option<String> = None;
    for _ in 0..16 {
        let mut params = json!({"limit": 5});
        if let Some(cursor) = &cursor {
            params["cursor"] = json!(cursor);
        }
        let result = client
            .request_result("model/list", Some(params))
            .await
            .expect("model/list");
        let data = result
            .get("data")
            .and_then(Value::as_array)
            .expect("models");
        for model in data {
            let hidden = model
                .get("hidden")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_low = model
                .get("supportedReasoningEfforts")
                .and_then(Value::as_array)
                .is_some_and(|entries| {
                    entries.iter().any(|entry| {
                        entry.get("reasoningEffort").and_then(Value::as_str) == Some("low")
                    })
                });
            if !hidden
                && let Some(id) = model.get("id").and_then(Value::as_str)
                && has_low
            {
                return id.to_owned();
            }
        }
        cursor = result
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    panic!("no visible codex model with low effort");
}

async fn real_thread_start(client: &CodexClient, cwd: &Path, model: &str) -> String {
    let result = client
        .request_result(
            "thread/start",
            Some(json!({
                "cwd": cwd.to_str().unwrap(),
                "model": model,
                "sandbox": "read-only",
                "approvalPolicy": "on-request"
            })),
        )
        .await
        .expect("thread/start");
    result
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .expect("thread id")
        .to_owned()
}

async fn real_thread_path(client: &CodexClient, thread_id: &str) -> PathBuf {
    let result = client
        .request_result(
            "thread/read",
            Some(json!({"threadId": thread_id, "includeTurns": false})),
        )
        .await
        .expect("thread/read metadata");
    let path = result
        .pointer("/thread/path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .expect("real rollout path");
    assert!(path.is_file(), "real rollout file must exist after turns");
    path
}

async fn real_turn(
    client: &CodexClient,
    thread_id: &str,
    prompt: &str,
    expected_token: &str,
) -> String {
    let mut receiver = client.subscribe_notifications();
    let response = client
        .request(
            "turn/start",
            Some(json!({
                "threadId": thread_id,
                "input": [{"type": "text", "text": prompt}],
                "effort": "low"
            })),
        )
        .await
        .expect("turn/start request");
    let result = response.get("result").expect("turn/start result");
    let turn_id = result
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .expect("turn id")
        .to_owned();
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    let mut final_text = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "real turn timed out");
        match tokio::time::timeout(remaining, receiver.recv()).await {
            Ok(Ok(frame)) => {
                let method = frame.get("method").and_then(Value::as_str);
                let params = frame.get("params");
                if method == Some("item/completed")
                    && params
                        .and_then(|params| params.get("item"))
                        .and_then(|item| item.get("type"))
                        .and_then(Value::as_str)
                        == Some("agentMessage")
                {
                    if let Some(text) = params
                        .and_then(|params| params.get("item"))
                        .and_then(|item| item.get("text"))
                        .and_then(Value::as_str)
                    {
                        final_text = text.to_owned();
                    }
                } else if method == Some("turn/completed") {
                    let turn = params.and_then(|params| params.get("turn"));
                    if turn.and_then(|turn| turn.get("id")).and_then(Value::as_str)
                        == Some(turn_id.as_str())
                    {
                        assert_eq!(
                            turn.and_then(|turn| turn.get("status"))
                                .and_then(Value::as_str),
                            Some("completed")
                        );
                        break;
                    }
                }
            }
            Ok(Err(_)) => panic!("notification stream closed"),
            Err(_) => panic!("real turn timed out"),
        }
    }
    assert!(
        final_text
            .to_lowercase()
            .contains(&expected_token.to_lowercase()),
        "real reply did not match the expected token"
    );
    turn_id
}

fn prompt_for(token: &str) -> String {
    format!("Reply with exactly the word {token} and nothing else. Do not use tools.")
}

async fn real_list_full(client: &CodexClient, thread_id: &str) -> (Vec<String>, Option<String>) {
    let result = client
        .request_result(
            "thread/turns/list",
            Some(json!({
                "threadId": thread_id,
                "limit": 100,
                "sortDirection": "asc",
                "itemsView": "summary"
            })),
        )
        .await
        .expect("turns/list summary");
    let ids = result
        .get("data")
        .and_then(Value::as_array)
        .expect("data")
        .iter()
        .filter_map(|turn| turn.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let revision = result
        .get("itemsRevision")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (ids, revision)
}

fn assert_no_replay_notifications(receiver: &mut tokio::sync::broadcast::Receiver<Value>) {
    while let Ok(frame) = receiver.try_recv() {
        if let Some(method) = frame.get("method").and_then(Value::as_str) {
            assert!(
                method != "turn/started"
                    && method != "thread/started"
                    && !method.starts_with("item/"),
                "real resume must not replay turn/item notifications: {method}"
            );
        }
    }
}

fn pid_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[tokio::test]
#[ignore = "requires local codex-cli 0.179.0 and host ChatGPT login"]
async fn codex_real_0_179_0_resume_paged_history_and_binding_rejections() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let other_project = project_dir(&work, "other-project");
    let (config, env, auth) = real_environment(&work);
    let auth_before = metadata_fingerprint(&auth);
    let store = FileRecoveryExpectationStore::new(work.path().join("recovery-store")).unwrap();

    let (client1, transport1) = spawn_real_client(&config, &env).await;
    let model = real_model(&client1).await;
    let main_thread = real_thread_start(&client1, &project, &model).await;
    let mut main_turns = Vec::new();
    for token in ["ALPHA", "BETA", "GAMMA"] {
        main_turns.push(real_turn(&client1, &main_thread, &prompt_for(token), token).await);
    }
    let main_path = real_thread_path(&client1, &main_thread).await;
    let aux_thread = real_thread_start(&client1, &project, &model).await;
    let aux_turn = real_turn(&client1, &aux_thread, &prompt_for("AUXONE"), "AUXONE").await;
    let empty_thread = real_thread_start(&client1, &project, &model).await;
    let (observed_ids, observed_revision) = real_list_full(&client1, &main_thread).await;
    assert_eq!(observed_ids, main_turns);
    let mut expectation = RecoveryExpectation::new(main_turns.clone());
    if let Some(revision) = observed_revision {
        expectation = expectation.with_items_revision(revision);
    }
    store.save(&main_thread, &expectation).unwrap();
    let stored_before = store.load(&main_thread).unwrap();
    let pid1 = transport1.pid();
    client1.shutdown().await;
    if let Some(pid) = pid1 {
        assert!(!pid_alive(pid));
    }

    // New process, same isolated CODEX_HOME.
    let (client2, _transport2) = spawn_real_client(&config, &env).await;
    let mut notifications = client2.subscribe_notifications();
    let mut machine = RecoveryMachine::new(RecoveryRequest {
        native_session_id: main_thread.clone(),
        binding: binding_for(&project, &model, 11),
        current_generation: 11,
        expectation: store.load(&main_thread).unwrap().unwrap(),
        page_size: 2,
    });
    let mut outcome = machine.run(&client2).await;
    assert_eq!(outcome.state, RecoveryState::Verified);
    assert_eq!(outcome.public_reason(), None);
    assert_eq!(outcome.pages_read, 2);
    assert_eq!(
        outcome.transitions,
        vec![
            RecoveryState::AdoptStarting,
            RecoveryState::HistoryPaging,
            RecoveryState::Verified
        ]
    );
    let history = outcome
        .history
        .as_deref_mut()
        .expect("real verified history");
    assert_eq!(history.turn_count(), 3);
    let ids: Vec<&str> = history.turn_ids().collect();
    assert_eq!(ids, main_turns);
    assert_eq!(
        ids.iter()
            .copied()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        3
    );
    assert_no_replay_notifications(&mut notifications);
    assert_eq!(store.load(&main_thread).unwrap(), stored_before);
    hydrate_full_turn_items(&client2, history, &main_thread, &main_turns[1])
        .await
        .expect("real full items pagination");
    let recovered = recover_turn_from_history(
        history,
        &main_thread,
        &NativeTurnHandle::new(main_turns[1].clone()),
    )
    .expect("real completed turn recovers");
    assert!(matches!(recovered.status, TurnStatus::Succeeded));
    assert_eq!(recovered.final_texts[0].text.trim().to_lowercase(), "beta");

    // Real binding mismatches: wrong persisted cwd/model must reject the real
    // resume response without paging or mutating Clowder expectations.
    let wrong_cwd = RecoveryMachine::new(RecoveryRequest {
        native_session_id: main_thread.clone(),
        binding: binding_for(&other_project, &model, 11),
        current_generation: 11,
        expectation: store.load(&main_thread).unwrap().unwrap(),
        page_size: 2,
    })
    .run(&client2)
    .await;
    assert_eq!(wrong_cwd.state, RecoveryState::NeedsVerification);
    assert_eq!(
        wrong_cwd.diagnostic,
        Some(RecoveryDiagnostic::SessionBindingChanged)
    );
    assert_eq!(wrong_cwd.public_reason(), Some("session_binding_changed"));
    assert_eq!(wrong_cwd.pages_read, 0);
    assert!(wrong_cwd.history.is_none());
    assert_eq!(store.load(&main_thread).unwrap(), stored_before);

    let wrong_model = RecoveryMachine::new(RecoveryRequest {
        native_session_id: main_thread.clone(),
        binding: binding_for(&project, "gpt-other-model", 11),
        current_generation: 11,
        expectation: store.load(&main_thread).unwrap().unwrap(),
        page_size: 2,
    })
    .run(&client2)
    .await;
    assert_eq!(wrong_model.state, RecoveryState::NeedsVerification);
    assert_eq!(
        wrong_model.diagnostic,
        Some(RecoveryDiagnostic::SessionBindingChanged)
    );
    assert_eq!(wrong_model.public_reason(), Some("session_binding_changed"));
    assert!(wrong_model.history.is_none());
    assert_eq!(store.load(&main_thread).unwrap(), stored_before);

    // Real Codex does not enforce response.thread.id == requested with a path
    // override. Production recovery never sends path/cwd/model overrides; the
    // real mismatched response is fed to the binding validator directly.
    let main_path_str = main_path.to_str().unwrap();
    let path_override = client2
        .request(
            "thread/resume",
            Some(json!({"threadId": aux_thread, "path": main_path_str})),
        )
        .await
        .expect("raw path-override probe");
    let override_result = path_override.get("result").expect("path override result");
    let mismatch = validate_resume_binding(
        &aux_thread,
        &binding_for(&project, &model, 11),
        override_result,
    )
    .expect_err("response thread id differs from requested");
    assert_eq!(mismatch, RecoveryDiagnostic::SessionBindingChanged);
    assert_eq!(mismatch.public_reason(), Some("session_binding_changed"));

    // Real cwd override rewrites thread.cwd and is rejected by the validator.
    let cwd_override = client2
        .request(
            "thread/resume",
            Some(json!({
                "threadId": aux_thread,
                "excludeTurns": true,
                "cwd": other_project.to_str().unwrap()
            })),
        )
        .await
        .expect("raw cwd-override probe");
    let cwd_result = cwd_override.get("result").expect("cwd override result");
    assert_eq!(
        cwd_result.get("cwd").and_then(Value::as_str),
        other_project.to_str()
    );
    assert_eq!(
        validate_resume_binding(&aux_thread, &binding_for(&project, &model, 11), cwd_result)
            .unwrap_err(),
        RecoveryDiagnostic::SessionBindingChanged
    );
    let _ = aux_turn;

    // Zero-turn thread has no rollout: maps to session_mapping_missing.
    let zero_turn = RecoveryMachine::new(RecoveryRequest {
        native_session_id: empty_thread.clone(),
        binding: binding_for(&project, &model, 11),
        current_generation: 11,
        expectation: RecoveryExpectation::new(Vec::new()),
        page_size: 2,
    })
    .run(&client2)
    .await;
    assert_eq!(zero_turn.state, RecoveryState::NeedsVerification);
    assert_eq!(
        zero_turn.diagnostic,
        Some(RecoveryDiagnostic::SessionMappingMissing)
    );
    assert_eq!(zero_turn.public_reason(), Some("session_mapping_missing"));
    assert!(zero_turn.history.is_none());

    // turn/start before resume is a real protocol error mapped fail-closed.
    let unresumed = client2
        .request(
            "turn/start",
            Some(json!({
                "threadId": empty_thread,
                "input": [{"type": "text", "text": "must not run"}]
            })),
        )
        .await
        .expect("raw unresumed turn/start");
    assert!(unresumed.get("error").is_some());
    let diagnostic = classify_turn_start_error_frame(&unresumed);
    assert_eq!(diagnostic, RecoveryDiagnostic::ProtocolFailure);
    let error = diagnostic.adapter_error();
    assert!(matches!(error, AdapterError::Protocol(_)));
    assert_no_native_id_leak(&error, &empty_thread);

    client2.shutdown().await;
    env.cleanup();
    assert!(!env.session_root.exists());
    assert_eq!(metadata_fingerprint(&auth), auth_before);
}

async fn run_real_adapter_turn(
    adapter: &CodexAdapter,
    session_id: &str,
    model: &str,
    variant: &str,
    prompt: &str,
) -> (NativeTurnHandle, TurnStatus, Option<String>) {
    let request = TurnRequest {
        bot_prompt: None,
        text: prompt.to_owned(),
        model: ModelSelection::new("codex", model, variant),
        effort: (variant != "default").then(|| variant.to_owned()),
        config_options: Vec::new(),
    };
    let mut turn = adapter.open_turn(session_id, request).await.unwrap();
    let handle = turn.turn_handle().clone();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(240), turn.next_event())
            .await
            .expect("real adapter turn timeout")
            .expect("real adapter turn event error");
        if next.is_none() {
            break;
        }
    }
    let status = turn.terminal().cloned().expect("real adapter terminal");
    let result = turn.finish(None);
    (handle, status, result.final_text().map(str::to_owned))
}

#[tokio::test]
#[ignore = "requires local codex-cli 0.179.0 and host ChatGPT login"]
async fn codex_real_0_179_0_adapter_persistent_cross_process_recovery() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let other_project = project_dir(&work, "other-project");
    let auth = host_auth_path();
    assert!(auth.is_file(), "host auth.json is required");
    let auth_before = metadata_fingerprint(&auth);
    let binary = which_codex();
    expect_codex_version(&binary);
    let base_root = work.path().join("real-adapter-root");
    std::fs::create_dir_all(&base_root).unwrap();
    let base_root = std::fs::canonicalize(base_root).unwrap();
    let session_root = base_root
        .join("sessions")
        .join(format!("session-real-adapter-{}", unique_suffix()));
    let allowed = std::fs::canonicalize(work.path()).unwrap();
    let mut config = CodexInstanceConfig::new(
        "codex-real-adapter",
        binary,
        base_root,
        session_root.clone(),
        vec![allowed],
        Some(auth.clone()),
    );
    config.persistent_session = true;
    config.request_timeout = Duration::from_secs(90);
    config.turn_timeout = Duration::from_secs(240);

    let adapter1 = CodexAdapter::launch(config.clone()).await.unwrap();
    assert!(adapter1.session_environment().persistent);
    assert!(adapter1.session_environment().created);
    let probe = adapter1.probe_directory(&project).await.unwrap();
    assert!(
        probe
            .capabilities
            .as_ref()
            .is_some_and(|caps| caps.supports_history_replay)
    );
    let model = probe
        .models
        .iter()
        .find(|model| model.variants.iter().any(|variant| variant == "low"))
        .or_else(|| probe.models.first())
        .expect("real model catalog");
    let variant = if model.variants.iter().any(|item| item == "low") {
        "low"
    } else {
        "default"
    };
    let session = adapter1
        .create_session(SessionCreateRequest {
            directory: project.clone(),
            model: ModelSelection::new("codex", model.id.clone(), variant),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap();
    assert!(
        session
            .capabilities
            .as_ref()
            .is_some_and(|caps| caps.supports_history_replay)
    );
    let (handle, status, final_text) = run_real_adapter_turn(
        &adapter1,
        &session.info.id,
        &model.id,
        variant,
        "Reply with exactly the word ALPHA and nothing else. Do not use tools.",
    )
    .await;
    assert!(matches!(status, TurnStatus::Succeeded));
    assert!(
        final_text
            .unwrap_or_default()
            .to_lowercase()
            .contains("alpha")
    );
    let session_id = session.info.id.clone();
    adapter1.shutdown().await;
    assert!(adapter1.process_exited());
    assert!(
        session_root.exists(),
        "persistent Chat directory must remain after shutdown"
    );
    assert_controlled_chat_environment(&session_root, &auth);

    // A brand-new CodexAdapter process reopens the same CODEX_HOME and
    // recovers through public adopt_session + recover_turn.
    let adapter2 = CodexAdapter::launch(config.clone()).await.unwrap();
    assert!(adapter2.session_environment().persistent);
    assert!(!adapter2.session_environment().created);
    let caps = adapter2
        .adopt_session(SessionAdoptRequest {
            native_session_id: session_id.clone(),
            directory: project.clone(),
            model: ModelSelection::new("codex", model.id.clone(), variant),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap()
        .expect("real adopt returns capabilities");
    assert!(caps.supports_history_replay);
    assert!(caps.supports_interrupt);
    let recovered = adapter2
        .recover_turn(&session_id, &handle)
        .await
        .expect("real adapter recovers completed turn");
    assert!(matches!(recovered.status, TurnStatus::Succeeded));
    assert_eq!(recovered.session_id, session_id);
    assert_eq!(recovered.inbox_id, handle.as_str());
    assert!(
        recovered
            .final_texts
            .last()
            .unwrap()
            .text
            .to_lowercase()
            .contains("alpha")
    );
    adapter2.shutdown().await;
    assert!(adapter2.process_exited());
    assert!(session_root.exists());

    // Binding mismatch on a fresh process rejects without registering a
    // session mapping or altering the persisted expectation.
    let adapter3 = CodexAdapter::launch(config.clone()).await.unwrap();
    let env3 = adapter3.session_environment().clone();
    let wrong_directory = adapter3
        .adopt_session(SessionAdoptRequest {
            native_session_id: session_id.clone(),
            directory: other_project,
            model: ModelSelection::new("codex", model.id.clone(), variant),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        wrong_directory,
        AdapterError::SessionBindingChanged(_)
    ));
    assert!(matches!(
        adapter3
            .recover_turn(&session_id, &handle)
            .await
            .unwrap_err(),
        AdapterError::SessionNotOwned(_)
    ));
    let wrong_model = adapter3
        .adopt_session(SessionAdoptRequest {
            native_session_id: session_id.clone(),
            directory: project.clone(),
            model: ModelSelection::new("codex", "gpt-other-model", variant),
            config_options: Vec::new(),
            mcp_injection: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        wrong_model,
        AdapterError::SessionBindingChanged(_)
    ));
    assert!(session_root.exists());
    adapter3.shutdown().await;
    assert!(adapter3.process_exited());
    assert!(session_root.exists());

    env3.cleanup();
    assert!(!session_root.exists());
    assert_eq!(metadata_fingerprint(&auth), auth_before);
}

fn fault_inject_gap(
    codex_home: &Path,
    rollout_path: &Path,
    thread_id: &str,
    turn_id: &str,
) -> (usize, usize, usize, usize) {
    use rusqlite::Connection;
    let original = std::fs::read_to_string(rollout_path).expect("rollout readable");
    let lines_before = original.lines().count();
    let kept: Vec<&str> = original
        .lines()
        .filter(|line| !line.contains(turn_id))
        .collect();
    let removed_lines = lines_before - kept.len();
    assert!(
        removed_lines > 0,
        "fault injection must remove rollout lines"
    );
    let mut rewritten = kept.join("\n");
    rewritten.push('\n');
    std::fs::write(rollout_path, rewritten).expect("rewrite isolated rollout");

    let history_path = codex_home.join("thread_history_1.sqlite");
    let history = Connection::open(&history_path).expect("open thread history db");
    let deleted_turns = history
        .execute(
            "DELETE FROM thread_turns WHERE thread_id = ?1 AND turn_id = ?2",
            rusqlite::params![thread_id, turn_id],
        )
        .expect("delete thread_turns");
    let deleted_items = history
        .execute(
            "DELETE FROM thread_items WHERE thread_id = ?1 AND turn_id = ?2",
            rusqlite::params![thread_id, turn_id],
        )
        .expect("delete thread_items");
    drop(history);
    let metadata_path = codex_home.join("turn_metadata_1.sqlite");
    let metadata_rows = if metadata_path.exists() {
        let metadata = Connection::open(&metadata_path).expect("open turn metadata db");
        metadata
            .execute(
                "DELETE FROM turns WHERE turn_id = ?1",
                rusqlite::params![turn_id],
            )
            .expect("delete metadata turn")
    } else {
        0
    };
    (removed_lines, deleted_turns, deleted_items, metadata_rows)
}

#[tokio::test]
#[ignore = "requires local codex-cli 0.179.0 and host ChatGPT login"]
async fn codex_real_0_179_0_gap_overlap_and_interrupted_recovery() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work, "project");
    let (config, env, auth) = real_environment(&work);
    let auth_before = metadata_fingerprint(&auth);

    let (client1, transport1) = spawn_real_client(&config, &env).await;
    let model = real_model(&client1).await;
    let tamper_thread = real_thread_start(&client1, &project, &model).await;
    let tamper_one = real_turn(&client1, &tamper_thread, &prompt_for("TAMONE"), "TAMONE").await;
    let tamper_two = real_turn(&client1, &tamper_thread, &prompt_for("TAMTWO"), "TAMTWO").await;
    let tamper_path = real_thread_path(&client1, &tamper_thread).await;
    let (tamper_ids, tamper_revision) = real_list_full(&client1, &tamper_thread).await;
    assert_eq!(tamper_ids, vec![tamper_one.clone(), tamper_two.clone()]);
    let mut tamper_expectation =
        RecoveryExpectation::new(vec![tamper_one.clone(), tamper_two.clone()]);
    if let Some(revision) = tamper_revision {
        tamper_expectation = tamper_expectation.with_items_revision(revision);
    }

    let crash_thread = real_thread_start(&client1, &project, &model).await;
    let crash_base = real_turn(
        &client1,
        &crash_thread,
        &prompt_for("CRASHBASE"),
        "CRASHBASE",
    )
    .await;
    let delroll_thread = real_thread_start(&client1, &project, &model).await;
    let _delroll_turn = real_turn(&client1, &delroll_thread, &prompt_for("DELONE"), "DELONE").await;
    let delroll_path = real_thread_path(&client1, &delroll_thread).await;

    let pid1 = transport1.pid();
    client1.shutdown().await;
    if let Some(pid) = pid1 {
        assert!(!pid_alive(pid));
    }

    // Fault injection only in the isolated CODEX_HOME (never host data).
    let (removed_lines, deleted_turns, deleted_items, metadata_rows) =
        fault_inject_gap(&env.codex_home, &tamper_path, &tamper_thread, &tamper_two);
    assert!(deleted_turns >= 1, "turn row removed");
    assert!(deleted_items >= 1, "item rows removed");
    assert!(removed_lines >= 1);
    let _ = metadata_rows;
    std::fs::remove_file(&delroll_path).expect("delete isolated rollout");

    // Process 2: gap, missing rollout, real backup-anchor overlap, and crash.
    let (client2, transport2) = spawn_real_client(&config, &env).await;
    let mut gap_notifications = client2.subscribe_notifications();
    let gap = RecoveryMachine::new(RecoveryRequest {
        native_session_id: tamper_thread.clone(),
        binding: binding_for(&project, &model, 21),
        current_generation: 21,
        expectation: tamper_expectation.clone(),
        page_size: 1,
    })
    .run(&client2)
    .await;
    assert_eq!(gap.state, RecoveryState::NeedsVerification);
    assert_eq!(gap.diagnostic, Some(RecoveryDiagnostic::HistoryGap));
    assert_eq!(gap.public_reason(), Some("history_incomplete"));
    assert!(gap.history.is_none());
    assert_no_replay_notifications(&mut gap_notifications);

    let missing_rollout = RecoveryMachine::new(RecoveryRequest {
        native_session_id: delroll_thread.clone(),
        binding: binding_for(&project, &model, 21),
        current_generation: 21,
        expectation: RecoveryExpectation::new(vec![_delroll_turn.clone()]),
        page_size: 2,
    })
    .run(&client2)
    .await;
    assert_eq!(missing_rollout.state, RecoveryState::NeedsVerification);
    assert_eq!(
        missing_rollout.diagnostic,
        Some(RecoveryDiagnostic::SessionMappingMissing)
    );
    assert_eq!(
        missing_rollout.public_reason(),
        Some("session_mapping_missing")
    );

    // Real overlap: same-direction backwardsCursor repeats the anchor turn.
    let first_page = client2
        .request_result(
            "thread/turns/list",
            Some(json!({
                "threadId": crash_thread,
                "limit": 1,
                "sortDirection": "desc",
                "itemsView": "summary"
            })),
        )
        .await
        .expect("raw turns/list first page");
    let backwards = first_page
        .get("backwardsCursor")
        .and_then(Value::as_str)
        .expect("real backwardsCursor");
    let repeated_page = client2
        .request_result(
            "thread/turns/list",
            Some(json!({
                "threadId": crash_thread,
                "limit": 1,
                "sortDirection": "desc",
                "cursor": backwards,
                "itemsView": "summary"
            })),
        )
        .await
        .expect("raw turns/list backwards page");
    let overlap = verify_history_pages(
        &crash_thread,
        &RecoveryExpectation::new(vec![crash_base.clone()]),
        &[first_page, repeated_page],
    )
    .expect_err("same-direction backwardsCursor repeats the anchor");
    assert_eq!(overlap, RecoveryDiagnostic::HistoryOverlap);
    assert_eq!(overlap.public_reason(), Some("history_incomplete"));

    // Resume crash thread, start a command turn, kill the process group.
    let resume_crash = client2
        .request_result(
            "thread/resume",
            Some(json!({"threadId": crash_thread, "excludeTurns": true})),
        )
        .await
        .expect("raw resume crash thread");
    assert!(resume_crash.pointer("/thread/id").is_some());
    let mut crash_notifications = client2.subscribe_notifications();
    let crash_start = client2
        .request(
            "turn/start",
            Some(json!({
                "threadId": crash_thread,
                "input": [{
                    "type": "text",
                    "text": "Run exactly this shell command in the current directory: sleep 20\nThen reply KILLED. Do not use any other tools."
                }],
                "effort": "low",
                "approvalPolicy": "never",
                "sandboxPolicy": {"type": "readOnly", "networkAccess": false}
            })),
        )
        .await
        .expect("crash turn/start");
    let crash_turn = crash_start
        .pointer("/result/turn/id")
        .and_then(Value::as_str)
        .expect("crash turn id")
        .to_owned();
    let command_deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut saw_command_item = false;
    while std::time::Instant::now() < command_deadline {
        if let Ok(Ok(frame)) =
            tokio::time::timeout(Duration::from_millis(500), crash_notifications.recv()).await
            && frame.get("method").and_then(Value::as_str) == Some("item/started")
            && frame.pointer("/params/item/type").and_then(Value::as_str)
                == Some("commandExecution")
        {
            saw_command_item = true;
            break;
        }
    }
    assert!(
        saw_command_item,
        "real command item must start before SIGKILL"
    );
    let pid2 = transport2.pid().expect("process pid");
    unsafe {
        let _ = libc::kill(-(pid2 as libc::pid_t), libc::SIGKILL);
    }
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(10);
    while pid_alive(pid2) && std::time::Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!pid_alive(pid2), "SIGKILL must stop the real app-server");
    client2.shutdown().await;

    // Process 3: crash history is interrupted, resume is not a replay and the
    // in-flight turn never becomes a success; a new turn can continue.
    let (client3, _transport3) = spawn_real_client(&config, &env).await;
    let mut notifications = client3.subscribe_notifications();
    let mut crash_recovery = RecoveryMachine::new(RecoveryRequest {
        native_session_id: crash_thread.clone(),
        binding: binding_for(&project, &model, 22),
        current_generation: 22,
        expectation: RecoveryExpectation::new(vec![crash_base.clone(), crash_turn.clone()]),
        page_size: 1,
    });
    let crash_outcome = crash_recovery.run(&client3).await;
    assert_eq!(crash_outcome.state, RecoveryState::Verified);
    assert_no_replay_notifications(&mut notifications);
    let crash_history = crash_outcome.history.as_ref().expect("crash history");
    assert_eq!(crash_history.turn_count(), 2);
    assert_eq!(crash_history.turn_status(&crash_turn), Some("interrupted"));
    let interrupted = recover_turn_from_history(
        crash_history,
        &crash_thread,
        &NativeTurnHandle::new(crash_turn.clone()),
    )
    .expect_err("interrupted in-flight turn cannot be recovered as success");
    assert_eq!(interrupted.state, RecoveryState::NeedsVerification);
    assert_eq!(interrupted.public_reason(), Some("history_incomplete"));
    assert_eq!(
        interrupted.diagnostic,
        Some(RecoveryDiagnostic::HistoryAmbiguous)
    );
    assert!(matches!(
        interrupted.adapter_error().unwrap(),
        AdapterError::Unsupported(_)
    ));

    let after_crash = real_turn(
        &client3,
        &crash_thread,
        &prompt_for("AFTERCRASH"),
        "AFTERCRASH",
    )
    .await;
    assert_ne!(after_crash, crash_turn, "crash turn must not be re-sent");
    let final_expectation = RecoveryExpectation::new(vec![
        crash_base.clone(),
        crash_turn.clone(),
        after_crash.clone(),
    ]);
    let mut final_machine = RecoveryMachine::new(RecoveryRequest {
        native_session_id: crash_thread.clone(),
        binding: binding_for(&project, &model, 22),
        current_generation: 22,
        expectation: final_expectation,
        page_size: 2,
    });
    let mut final_outcome = final_machine.run(&client3).await;
    assert_eq!(final_outcome.state, RecoveryState::Verified);
    let final_history = final_outcome.history.as_deref_mut().expect("final history");
    hydrate_full_turn_items(&client3, final_history, &crash_thread, &after_crash)
        .await
        .expect("real full items after crash");
    let final_ids: Vec<&str> = final_history.turn_ids().collect();
    assert_eq!(
        final_ids,
        vec![
            crash_base.as_str(),
            crash_turn.as_str(),
            after_crash.as_str()
        ]
    );
    assert_eq!(final_history.turn_status(&crash_turn), Some("interrupted"));
    assert_eq!(final_history.turn_status(&after_crash), Some("completed"));
    let after_result = recover_turn_from_history(
        final_history,
        &crash_thread,
        &NativeTurnHandle::new(after_crash.clone()),
    )
    .expect("new turn after crash recovers");
    assert!(matches!(after_result.status, TurnStatus::Succeeded));
    assert_eq!(
        after_result.final_texts[0].text.trim().to_lowercase(),
        "aftercrash"
    );

    client3.shutdown().await;
    env.cleanup();
    assert!(!env.session_root.exists());
    assert_eq!(metadata_fingerprint(&auth), auth_before);
}
