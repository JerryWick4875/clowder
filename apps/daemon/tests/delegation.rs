//! #104 delegation child execution tests. These tests use the fake adapter
//! seam to prove the state machine, wire mapping, bounds and isolation only;
//! real dual-process R&P/fixtures are scheduled separately (see report).

use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clowder_daemon::adapter::{
    AdapterCapabilities, AdapterDirectoryProbe, AdapterFactory, AdapterFuture,
    AdapterLaunchRequest, AdapterRegistry, AgentAdapter, NativeTurnHandle, ProcessLifecyclePolicy,
    SessionAdoptRequest, SessionCreateOutcome, SessionCreateRequest, TurnRequest,
};
use clowder_daemon::chat::ChatService;
use clowder_daemon::delegation::{
    DelegationInbound, DelegationService, MAX_DELEGATION_CHILD_OUTBOX_BYTES,
    MAX_DELEGATION_CONNECTION_OUTBOX_BYTES, parse_delegation_inbound_text,
};
use clowder_daemon::opencode::{
    AdapterError, AdapterEvent, FormDetail, FormInfo, ModelOption, ModelRef, PermissionDecision,
    PermissionRequest, SessionInfo, TextEnded, TurnResult, TurnStatus,
};
use clowder_daemon::targets::{InstanceDef, TargetRegistry, current_system_account};
use clowder_protocol::{
    ChatSubmit, DAEMON_WS_MAX_MESSAGE_BYTES, DELEGATION_EVENT_ACK_TYPE, DELEGATION_SUBMIT_ACK_TYPE,
    DELEGATION_SYNC_BATCH_TYPE, DELEGATION_SYNC_DONE_TYPE, DELEGATION_SYNC_REQUEST_TYPE,
    DelegationChatReferenceWire, DelegationEventAck, DelegationEventData, DelegationEventFrame,
    DelegationResultSummary, DelegationSubmit, DelegationSyncCursor, DelegationTerminalState,
    MAX_ACTIVE_CHILDREN_PER_PARENT, MAX_DELEGATION_EVENT_PAYLOAD_BYTES,
    MAX_DELEGATION_EVENTS_PER_DELEGATION, MAX_DELEGATION_PROGRESS_SUMMARY_BYTES,
    MAX_DELEGATION_RESULT_SUMMARY_BYTES, MAX_DELEGATION_TASK_TEXT_BYTES, ReferenceKind,
    TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE, TOOL_CODEX,
    TargetRequest, validate_delegation_event_ack, validate_delegation_event_data,
    validate_delegation_result_summary,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const TOOL: &str = "fake-delegation";
const TOOL_LABEL: &str = "Fake Delegation";
const INSTANCE: &str = "fake-delegation-work";
const ENVIRONMENT: &str = "env_delegation_test";
const SERVER_GEN: u64 = 3;
const DLG_A: &str = "dlg_0123456789abcdef01234567";
const DLG_B: &str = "dlg_1123456789abcdef01234567";
const CREQ_A: &str = "creq_0123456789abcdef0123456";
const CREQ_B: &str = "creq_1123456789abcdef0123456";
const CSES_A: &str = "ses_child0123456789abcdef012";
const CSES_B: &str = "ses_child1123456789abcdef012";
const PSESSION: &str = "ses_parent0123456789abcdef01";

fn account() -> String {
    current_system_account().unwrap()
}

fn state_dir(work: &TempDir, name: &str) -> PathBuf {
    let path = work.path().join(name);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn project_dir(work: &TempDir) -> PathBuf {
    let path = work.path().join("project");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::canonicalize(&path).unwrap()
}

#[derive(Clone)]
struct RecordedOpen {
    native_session_id: String,
    handle: String,
    model: String,
}

struct FakeState {
    probe_capabilities: Option<AdapterCapabilities>,
    session_capabilities: Option<AdapterCapabilities>,
    probe_models: Vec<ModelOption>,
    launch_count: usize,
    shutdown_count: usize,
    shutdown_gate: Option<Arc<tokio::sync::Notify>>,
    create_count: usize,
    adopt_count: usize,
    open_count: usize,
    interrupt_count: usize,
    permission_reply_count: usize,
    pending_form: Option<FormDetail>,
    form_reply_count: usize,
    form_cancel_count: usize,
    created_sessions: Vec<SessionCreateRequest>,
    adopted_sessions: Vec<SessionAdoptRequest>,
    opened_turns: Vec<RecordedOpen>,
    interrupts: Vec<(String, String)>,
    native_prefix: String,
    handle_prefix: String,
    session_seq: usize,
    turn_seq: usize,
    turn_senders: Vec<mpsc::UnboundedSender<Result<AdapterEvent, AdapterError>>>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            probe_capabilities: Some(AdapterCapabilities {
                interactions: vec!["permission".into(), "question".into()],
                supports_interrupt: true,
                supports_permission_reject_message: true,
                supports_history_replay: true,
                supports_steer: false,
                supports_tool_injection: false,
                supports_config_options: false,
                config_options: Vec::new(),
                supports_delegation: true,
            }),
            session_capabilities: None,
            probe_models: vec![ModelOption {
                provider_id: "fake-provider".into(),
                id: "fake-model-1".into(),
                model_id: "fake-model-1".into(),
                name: "Fake Model".into(),
                enabled: true,
                status: "active".into(),
                variants: vec!["default".into()],
                tools: true,
            }],
            launch_count: 0,
            shutdown_count: 0,
            shutdown_gate: None,
            create_count: 0,
            adopt_count: 0,
            open_count: 0,
            interrupt_count: 0,
            permission_reply_count: 0,
            pending_form: None,
            form_reply_count: 0,
            form_cancel_count: 0,
            created_sessions: Vec::new(),
            adopted_sessions: Vec::new(),
            opened_turns: Vec::new(),
            interrupts: Vec::new(),
            native_prefix: "native-fake-session-".into(),
            handle_prefix: "opaque-turn-handle-".into(),
            session_seq: 0,
            turn_seq: 0,
            turn_senders: Vec::new(),
        }
    }
}

struct FakeTurn {
    native_session_id: String,
    turn_handle: NativeTurnHandle,
    rx: mpsc::UnboundedReceiver<Result<AdapterEvent, AdapterError>>,
    terminal: Option<TurnStatus>,
    final_texts: Vec<TextEnded>,
}

impl clowder_daemon::adapter::AdapterTurn for FakeTurn {
    fn native_session_id(&self) -> &str {
        &self.native_session_id
    }

    fn turn_handle(&self) -> &NativeTurnHandle {
        &self.turn_handle
    }

    fn next_event(&mut self) -> AdapterFuture<'_, Result<Option<AdapterEvent>, AdapterError>> {
        Box::pin(async move {
            match self.rx.recv().await {
                Some(Ok(event)) => {
                    match &event {
                        AdapterEvent::ExecutionSucceeded { .. } => {
                            self.terminal = Some(TurnStatus::Succeeded);
                        }
                        AdapterEvent::ExecutionFailed { error, .. } => {
                            self.terminal = Some(TurnStatus::Failed {
                                error: error.clone(),
                            });
                        }
                        AdapterEvent::ExecutionInterrupted { reason, .. } => {
                            self.terminal = Some(TurnStatus::Interrupted {
                                reason: reason.clone(),
                            });
                        }
                        AdapterEvent::TextEnded {
                            session_id,
                            assistant_message_id,
                            ordinal,
                            text,
                        } => {
                            self.final_texts.push(TextEnded {
                                session_id: session_id.clone(),
                                assistant_message_id: assistant_message_id.clone(),
                                ordinal: *ordinal,
                                text: text.clone(),
                            });
                        }
                        _ => {}
                    }
                    Ok(Some(event))
                }
                Some(Err(error)) => Err(error),
                None => Ok(None),
            }
        })
    }

    fn terminal(&self) -> Option<&TurnStatus> {
        self.terminal.as_ref()
    }

    fn finish(self: Box<Self>, incomplete_reason: Option<String>) -> TurnResult {
        TurnResult {
            session_id: self.native_session_id,
            inbox_id: self.turn_handle.into_inner(),
            status: self.terminal.unwrap_or_else(|| TurnStatus::Incomplete {
                reason: incomplete_reason.unwrap_or_else(|| "incomplete".into()),
            }),
            final_texts: self.final_texts,
            deltas: Vec::new(),
            tools: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
            unknown_events: Vec::new(),
        }
    }
}

struct FakeAdapter {
    state: Arc<Mutex<FakeState>>,
    exited: AtomicBool,
    turn_seq: AtomicUsize,
}

impl AgentAdapter for FakeAdapter {
    fn process_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    fn probe_directory<'a>(
        &'a self,
        _directory: &'a std::path::Path,
    ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            Ok(AdapterDirectoryProbe {
                models: st.probe_models.clone(),
                capabilities: st.probe_capabilities.clone(),
            })
        })
    }

    fn create_session<'a>(
        &'a self,
        request: SessionCreateRequest,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.session_seq += 1;
            st.create_count += 1;
            st.created_sessions.push(request.clone());
            let native_id = format!("{}{}", st.native_prefix, st.session_seq);
            let capabilities = st.session_capabilities.clone();
            Ok(SessionCreateOutcome {
                info: SessionInfo {
                    id: native_id,
                    model: Some(ModelRef {
                        provider_id: request.model.provider_id,
                        id: request.model.id,
                        variant: Some(request.model.variant),
                    }),
                    location_directory: Some(request.directory.to_string_lossy().into_owned()),
                    title: None,
                    outcome: None,
                },
                capabilities,
            })
        })
    }

    fn adopt_session<'a>(
        &'a self,
        request: SessionAdoptRequest,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.adopt_count += 1;
            st.adopted_sessions.push(request);
            Ok(st.session_capabilities.clone())
        })
    }

    fn open_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        request: TurnRequest,
    ) -> AdapterFuture<'a, Result<Box<dyn clowder_daemon::adapter::AdapterTurn>, AdapterError>>
    {
        let native_session_id = native_session_id.to_owned();
        Box::pin(async move {
            let (tx, rx) = mpsc::unbounded_channel();
            let (handle, model) = {
                let mut st = self.state.lock().unwrap();
                st.open_count += 1;
                st.turn_seq += 1;
                let handle = format!("{}{}", st.handle_prefix, st.turn_seq);
                st.opened_turns.push(RecordedOpen {
                    native_session_id: native_session_id.clone(),
                    handle: handle.clone(),
                    model: request.model.display(),
                });
                st.turn_senders.push(tx);
                (handle, request.model.display())
            };
            let _ = model;
            let _ = self.turn_seq.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeTurn {
                native_session_id,
                turn_handle: NativeTurnHandle::new(handle),
                rx,
                terminal: None,
                final_texts: Vec::new(),
            })
                as Box<dyn clowder_daemon::adapter::AdapterTurn>)
        })
    }

    fn interrupt<'a>(
        &'a self,
        native_session_id: &'a str,
        turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
        let native_session_id = native_session_id.to_owned();
        let handle = turn_handle.as_str().to_owned();
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.interrupt_count += 1;
            st.interrupts.push((native_session_id, handle));
            Ok(true)
        })
    }

    fn apply_delegated_interaction<'a>(
        &'a self,
        action: clowder_daemon::adapter::DelegatedInteraction<'a>,
        still_active: AdapterFuture<'a, bool>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            let clowder_daemon::adapter::DelegatedInteraction::Answer(form, answer) = action else {
                return Err(AdapterError::Unsupported("unexpected test decision".into()));
            };
            if !still_active.await {
                return Err(AdapterError::InteractionNotPending);
            }
            self.reply_form(&form.session_id, &form.id, answer).await
        })
    }

    fn get_permission<'a>(
        &'a self,
        _native_session_id: &'a str,
        _request_id: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
        Box::pin(async move { Err(AdapterError::InteractionNotPending) })
    }

    fn reply_permission<'a>(
        &'a self,
        _native_session_id: &'a str,
        _request_id: &'a str,
        _decision: PermissionDecision,
        _message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.state.lock().unwrap().permission_reply_count += 1;
            Ok(())
        })
    }

    fn get_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .pending_form
                .clone()
                .ok_or(AdapterError::InteractionNotPending)
        })
    }

    fn reply_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _answer: serde_json::Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.state.lock().unwrap().form_reply_count += 1;
            Ok(())
        })
    }

    fn cancel_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.state.lock().unwrap().form_cancel_count += 1;
            Ok(())
        })
    }

    fn recover_turn<'a>(
        &'a self,
        _native_session_id: &'a str,
        _turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
        Box::pin(async move {
            Err(AdapterError::Unsupported(
                "fake history recovery unsupported".into(),
            ))
        })
    }

    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async move {
            let gate = self.state.lock().unwrap().shutdown_gate.clone();
            if let Some(gate) = gate {
                gate.notified().await;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            self.exited.store(true, Ordering::SeqCst);
            self.state.lock().unwrap().shutdown_count += 1;
        })
    }
}

struct FakeFactory {
    policy: ProcessLifecyclePolicy,
    state: Arc<Mutex<FakeState>>,
    tool_id: String,
}

impl FakeFactory {
    fn new(policy: ProcessLifecyclePolicy, state: Arc<Mutex<FakeState>>) -> Self {
        Self {
            policy,
            state,
            tool_id: TOOL.into(),
        }
    }

    fn with_tool_id(
        policy: ProcessLifecyclePolicy,
        state: Arc<Mutex<FakeState>>,
        tool_id: &str,
    ) -> Self {
        Self {
            policy,
            state,
            tool_id: tool_id.to_owned(),
        }
    }
}

impl AdapterFactory for FakeFactory {
    fn tool_id(&self) -> &str {
        &self.tool_id
    }

    fn tool_label(&self) -> &str {
        if self.tool_id == TOOL {
            TOOL_LABEL
        } else {
            clowder_protocol::tool_label(&self.tool_id).unwrap_or(TOOL_LABEL)
        }
    }

    fn process_policy(&self) -> ProcessLifecyclePolicy {
        self.policy
    }

    fn is_available(&self, _def: &InstanceDef) -> bool {
        true
    }

    fn launch<'a>(
        &'a self,
        request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            if self.tool_id == TOOL_CODEX
                && let Some(session_id) = request.session_id
            {
                std::fs::create_dir_all(&request.def.root).unwrap();
                let directory = codex_child_session_dir(request.def, session_id);
                if !directory.exists() {
                    std::fs::create_dir_all(&directory).unwrap();
                    std::fs::write(directory.join("child.tmp"), b"temp").unwrap();
                }
            }
            state.lock().unwrap().launch_count += 1;
            Ok(Arc::new(FakeAdapter {
                state,
                exited: AtomicBool::new(false),
                turn_seq: AtomicUsize::new(0),
            }) as Arc<dyn AgentAdapter>)
        })
    }
}

fn build_registry(factory: Arc<dyn AdapterFactory>) -> Arc<AdapterRegistry> {
    let mut registry = AdapterRegistry::new();
    assert!(registry.register(factory));
    Arc::new(registry)
}

struct Harness {
    work: TempDir,
    state_dir: PathBuf,
    project: PathBuf,
    chat: Arc<ChatService>,
    service: Arc<DelegationService>,
    delegation_tx: mpsc::Sender<Message>,
    fake: Arc<Mutex<FakeState>>,
    delegation_rx: mpsc::Receiver<Message>,
    chat_tx: mpsc::UnboundedSender<Message>,
    chat_rx: mpsc::UnboundedReceiver<Message>,
    account: String,
    server_gen: Option<u64>,
    def: InstanceDef,
}

impl Harness {
    async fn new(policy: ProcessLifecyclePolicy, caps: AdapterCapabilities) -> Self {
        Self::new_with(policy, caps, Some(SERVER_GEN), None).await
    }

    async fn new_with(
        policy: ProcessLifecyclePolicy,
        caps: AdapterCapabilities,
        server_gen: Option<u64>,
        replay_window: Option<usize>,
    ) -> Self {
        Self::new_inner(policy, caps, server_gen, replay_window, 4096).await
    }

    async fn new_inner(
        policy: ProcessLifecyclePolicy,
        caps: AdapterCapabilities,
        server_gen: Option<u64>,
        replay_window: Option<usize>,
        delegation_capacity: usize,
    ) -> Self {
        let work = TempDir::new().unwrap();
        let state_dir = state_dir(&work, "state");
        let project = project_dir(&work);
        let account = account();
        let fake = Arc::new(Mutex::new(FakeState {
            probe_capabilities: Some(caps.clone()),
            ..FakeState::default()
        }));
        let factory = Arc::new(FakeFactory::new(policy, Arc::clone(&fake)));
        let registry = build_registry(factory);
        let def = InstanceDef {
            id: INSTANCE.into(),
            tool: TOOL.into(),
            binary: work.path().join("fake-binary"),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            root: work.path().join("instance-root"),
            allowed_directories: vec![project.clone()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(account.clone()),
        };
        let chat = Arc::new(
            ChatService::new(ENVIRONMENT, account.clone(), vec![def.clone()], &state_dir)
                .unwrap()
                .with_adapter_registry(registry),
        );
        let (chat_tx, chat_rx) = mpsc::unbounded_channel();
        chat.attach_outbound_with_server_generation(chat_tx.clone(), server_gen);
        chat.set_instance_adapter_capabilities(INSTANCE, caps);
        let (delegation_tx, delegation_rx) = mpsc::channel(delegation_capacity);
        let mut service =
            DelegationService::new(Arc::clone(&chat), server_gen, delegation_tx.clone());
        if let Some(limit) = replay_window {
            service = service.with_replay_window(limit);
        }
        let service = Arc::new(service);
        Self {
            work,
            state_dir,
            project,
            chat,
            service,
            delegation_tx,
            fake,
            delegation_rx,
            chat_tx,
            chat_rx,
            account,
            server_gen,
            def,
        }
    }
}

fn capability(policy: ProcessLifecyclePolicy) -> AdapterCapabilities {
    AdapterCapabilities {
        interactions: vec!["permission".into(), "question".into()],
        supports_interrupt: policy != ProcessLifecyclePolicy::PerSession,
        supports_permission_reject_message: true,
        supports_history_replay: true,
        supports_steer: false,
        supports_tool_injection: false,
        supports_config_options: false,
        config_options: Vec::new(),
        supports_delegation: true,
    }
}

fn make_ref(path: &str, digest: &str, h: &Harness) -> DelegationChatReferenceWire {
    DelegationChatReferenceWire {
        kind: ReferenceKind::File,
        path: path.into(),
        digest: digest.into(),
        binding: clowder_protocol::DelegationFileSessionBindingWire {
            account: "owner".into(),
            session_id: PSESSION.into(),
            environment_id: ENVIRONMENT.into(),
            instance_id: INSTANCE.into(),
            system_account: h.account.clone(),
            connection_generation: h.server_gen.unwrap_or(SERVER_GEN),
            root: h.project.to_string_lossy().into_owned(),
        },
        diff_scope: None,
        baseline: None,
    }
}

fn make_submit(
    h: &Harness,
    delegation_id: &str,
    child_request_id: &str,
    child_session_id: &str,
    task_text: &str,
    references: Vec<DelegationChatReferenceWire>,
) -> DelegationSubmit {
    DelegationSubmit {
        manual_interactions: false,
        message_type: "delegation_submit".into(),
        delegation_id: delegation_id.into(),
        child_request_id: child_request_id.into(),
        child_session_id: child_session_id.into(),
        parent_session_id: PSESSION.into(),
        environment_id: ENVIRONMENT.into(),
        instance_id: INSTANCE.into(),
        directory: h.project.to_string_lossy().into_owned(),
        expected_system_account: h.account.clone(),
        connection_generation: h.server_gen.unwrap_or(SERVER_GEN),
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "default".into(),
        task_text: task_text.into(),
        references,
    }
}

async fn recv_value(rx: &mut mpsc::Receiver<Message>) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("delegation frame timeout")
        .expect("delegation channel closed");
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        other => panic!("unexpected message: {other:?}"),
    }
}

async fn recv_type(rx: &mut mpsc::Receiver<Message>, ty: &str) -> Value {
    loop {
        let frame = recv_value(rx).await;
        if frame["type"] == ty {
            return frame;
        }
    }
}

async fn no_more_frames_within(rx: &mut mpsc::Receiver<Message>, wait: Duration) -> bool {
    match tokio::time::timeout(wait, rx.recv()).await {
        Err(_) | Ok(None) => true,
        Ok(Some(_)) => false,
    }
}

async fn wait_open_count(fake: &Arc<Mutex<FakeState>>, expected: usize) {
    for _ in 0..200 {
        if fake.lock().unwrap().open_count >= expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("fake adapter did not open turn {expected}");
}

async fn accept_child(
    h: &mut Harness,
    submit: DelegationSubmit,
) -> mpsc::UnboundedSender<Result<AdapterEvent, AdapterError>> {
    let expected_open = {
        let st = h.fake.lock().unwrap();
        st.open_count + 1
    };
    h.service.spawn_submit(submit);
    let ack = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(ack["ok"], json!(true), "ack={ack}");
    assert_eq!(ack["supports_delegation"], json!(true));
    assert!(ack.get("error").is_none());
    let status = recv_type(&mut h.delegation_rx, "delegation_event").await;
    assert_eq!(status["daemon_seq"], json!(1));
    assert_eq!(status["event"]["kind"], json!("status"));
    assert_eq!(status["event"]["state"], json!("running"));
    wait_open_count(&h.fake, expected_open).await;
    h.fake
        .lock()
        .unwrap()
        .turn_senders
        .last()
        .cloned()
        .expect("fake turn sender")
}

async fn finish_child_success(
    h: &mut Harness,
    sender: &mpsc::UnboundedSender<Result<AdapterEvent, AdapterError>>,
) -> Value {
    sender
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: "native-fake-session-1".into(),
        }))
        .unwrap();
    loop {
        let frame = recv_type(&mut h.delegation_rx, "delegation_event").await;
        if frame["event"]["kind"] == json!("terminal") {
            return frame;
        }
    }
}

fn failure_ack_error(frame: &Value) -> String {
    assert_eq!(frame["ok"], json!(false));
    assert_eq!(frame["interactions"], json!([]));
    assert!(!frame["supports_interrupt"].as_bool().unwrap_or(false));
    assert!(!frame["supports_delegation"].as_bool().unwrap_or(false));
    frame["error"].as_str().expect("error").to_owned()
}

fn event_frame(value: &Value) -> DelegationEventFrame {
    serde_json::from_value(value.clone()).unwrap()
}

#[tokio::test]
async fn delegation_duplicate_child_submit_is_idempotent_and_conflict_is_rejected() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let refs = vec![
        make_ref("src/a.rs", &"a".repeat(64), &h),
        make_ref("src/b.rs", &"b".repeat(64), &h),
    ];
    let submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "inspect tests", refs);
    let sender = accept_child(&mut h, submit.clone()).await;
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.create_count, 1);
        assert_eq!(st.adopt_count, 0);
        assert_eq!(st.open_count, 1);
        assert_eq!(st.launch_count, 1);
    }

    // Same payload with reversed references canonicalizes identically -> replay ACK.
    let mut reordered = submit.clone();
    reordered.references.reverse();
    h.service.handle_submit(reordered).await;
    let replay = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(replay["ok"], json!(true));
    assert_eq!(replay["supports_delegation"], json!(true));
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.create_count, 1);
        assert_eq!(st.adopt_count, 0);
        assert_eq!(st.open_count, 1);
        assert_eq!(st.launch_count, 1);
    }

    // Different task text -> deterministic request_key_conflict, no re-execute.
    let mut changed_task = submit.clone();
    changed_task.task_text = "different task".into();
    h.service.handle_submit(changed_task).await;
    let conflict = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&conflict), "request_key_conflict");

    // Different canonical references -> request_key_conflict.
    let mut changed_refs = submit.clone();
    changed_refs.references[0].digest = "c".repeat(64);
    h.service.handle_submit(changed_refs).await;
    let conflict_refs = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&conflict_refs), "request_key_conflict");
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.create_count, 1);
        assert_eq!(st.adopt_count, 0);
        assert_eq!(st.open_count, 1);
    }

    let terminal = finish_child_success(&mut h, &sender).await;
    assert_eq!(terminal["event"]["kind"], json!("terminal"));
    assert_eq!(terminal["event"]["state"], json!("succeeded"));
    // Terminal-window replay returns the original success ACK with zero execution.
    h.service.handle_submit(submit).await;
    let terminal_replay = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(terminal_replay["ok"], json!(true));
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.create_count, 1);
        assert_eq!(st.adopt_count, 0);
        assert_eq!(st.open_count, 1);
    }
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegated_question_waits_for_one_verified_manual_reply() {
    use clowder_daemon::opencode::{FormField, FormState};
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let mut wire =
        serde_json::to_value(make_submit(&h, DLG_A, CREQ_A, CSES_A, "question", vec![])).unwrap();
    wire["manual_interactions"] = json!(true);
    let DelegationInbound::Submit(submit) = parse_delegation_inbound_text(&wire.to_string()) else {
        panic!("manual interactions were not negotiated")
    };
    let sender = accept_child(&mut h, submit).await;
    let form = FormInfo {
        id: "form_1".into(),
        session_id: "native-fake-session-1".into(),
        title: "Scope".into(),
        metadata: Some(json!({"hidden": "private"})),
        fields: vec![FormField {
            key: "scope".into(),
            kind: "string".into(),
            title: None,
            description: None,
            required: true,
            custom: true,
            options: vec![],
        }],
    };
    h.fake.lock().unwrap().pending_form = Some(FormDetail {
        info: form.clone(),
        state: FormState::Pending,
    });
    sender
        .send(Ok(AdapterEvent::FormCreated(form.clone())))
        .unwrap();
    let frame = recv_value(&mut h.delegation_rx).await;
    assert_eq!(frame["event"]["interaction"]["form_id"], "form_1");
    assert!(!frame.to_string().contains("private"));
    assert!(!frame.to_string().contains("native-fake"));
    assert_eq!(h.fake.lock().unwrap().form_reply_count, 0);
    let reply: clowder_protocol::ChatInteractionReply = serde_json::from_value(json!({
        "type":"chat_interaction_reply", "session_id":CSES_A, "request_id":CREQ_A,
        "environment_id":ENVIRONMENT, "expected_system_account":h.account, "kind":"question",
        "interaction_id":"question:form_1", "decision":"reply", "answer":{"scope":"tests"}
    }))
    .unwrap();
    for expected in ["applied", "not_pending"] {
        h.chat
            .handle_interaction(reply.clone(), h.chat_tx.clone())
            .await;
        let ack: Value =
            serde_json::from_str(h.chat_rx.recv().await.unwrap().to_text().unwrap()).unwrap();
        assert_eq!(ack["outcome"], expected);
    }
    // An upstream form can change before a browser submits its snapshot.
    let mut changed = form;
    changed.id = "form_2".into();
    sender
        .send(Ok(AdapterEvent::FormCreated(changed.clone())))
        .unwrap();
    let frame = recv_value(&mut h.delegation_rx).await;
    assert_eq!(frame["event"]["interaction"]["form_id"], "form_2");
    changed.fields[0].title = Some("different meaning".into());
    h.fake.lock().unwrap().pending_form = Some(FormDetail {
        info: changed,
        state: FormState::Pending,
    });
    h.chat
        .handle_interaction(
            clowder_protocol::ChatInteractionReply {
                interaction_id: "question:form_2".into(),
                ..reply
            },
            h.chat_tx.clone(),
        )
        .await;
    let ack: Value =
        serde_json::from_str(h.chat_rx.recv().await.unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ack["outcome"], "not_pending");
    assert_eq!(h.fake.lock().unwrap().form_reply_count, 1);
    assert_eq!(
        finish_child_success(&mut h, &sender).await["event"]["state"],
        "succeeded"
    );
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_target_permission_aborts_without_auto_answer() {
    // LongLivedShared (OpenCode policy): interrupt only, never shutdown shared.
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "permission please", Vec::new());
    let sender = accept_child(&mut h, submit).await;
    let permission = PermissionRequest {
        id: "perm_secret_canary".into(),
        session_id: "native-fake-session-1".into(),
        action: "command".into(),
        resources: vec!["/home/master/private/secret".into()],
        save: Vec::new(),
        metadata: None,
        source: None,
        message: Some("SECRET_CANARY_PERMISSION".into()),
    };
    sender
        .send(Ok(AdapterEvent::PermissionAsked(permission)))
        .unwrap();
    let terminal = recv_type(&mut h.delegation_rx, "delegation_event").await;
    assert_eq!(terminal["event"]["kind"], json!("terminal"));
    assert_eq!(terminal["event"]["state"], json!("failed"));
    assert_eq!(terminal["event"]["error_code"], json!("query_failed"));
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.interrupt_count, 1);
        assert_eq!(
            st.shutdown_count, 0,
            "shared OpenCode adapter must not shutdown"
        );
        assert_eq!(st.permission_reply_count, 0);
        assert_eq!(st.form_reply_count, 0);
        assert_eq!(st.form_cancel_count, 0);
    }
    assert_eq!(h.service.active_child_count(), 0);
    assert!(!terminal.to_string().contains("SECRET_CANARY_PERMISSION"));
    assert!(!terminal.to_string().contains("/home/master"));
    // Turn/session locks are released: a subsequent child can be accepted.
    let next_submit = make_submit(&h, DLG_B, CREQ_B, CSES_B, "next child", Vec::new());
    let _next_sender = accept_child(&mut h, next_submit).await;
    assert_eq!(h.service.active_child_count(), 1);
    h.service.disconnect().await;

    // PerSession (Codex policy): detach child adapter + shutdown, never auto-answer.
    let policy = ProcessLifecyclePolicy::PerSession;
    let mut h = Harness::new(policy, capability(policy)).await;
    let submit = make_submit(&h, DLG_B, CREQ_B, CSES_B, "question please", Vec::new());
    let sender = accept_child(&mut h, submit).await;
    let form = FormInfo {
        id: "form_secret_canary".into(),
        session_id: "native-fake-session-1".into(),
        title: "SECRET_CANARY_FORM".into(),
        metadata: None,
        fields: Vec::new(),
    };
    sender.send(Ok(AdapterEvent::FormCreated(form))).unwrap();
    let terminal = recv_type(&mut h.delegation_rx, "delegation_event").await;
    assert_eq!(terminal["event"]["kind"], json!("terminal"));
    assert_eq!(terminal["event"]["state"], json!("failed"));
    assert_eq!(terminal["event"]["error_code"], json!("query_failed"));
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.interrupt_count, 0);
        assert_eq!(
            st.shutdown_count, 1,
            "PerSession child adapter must be detached+shutdown"
        );
        assert_eq!(st.permission_reply_count, 0);
        assert_eq!(st.form_reply_count, 0);
        assert_eq!(st.form_cancel_count, 0);
    }
    assert_eq!(h.service.active_child_count(), 0);
    assert!(!terminal.to_string().contains("SECRET_CANARY_FORM"));
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_child_path_emits_no_chat_ack_or_chat_event() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    h.fake.lock().unwrap().native_prefix = "NATIVE_CANARY_SESSION_".into();
    h.fake.lock().unwrap().handle_prefix = "TURN_CANARY_HANDLE_".into();
    let submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "normal child turn", Vec::new());
    let sender = accept_child(&mut h, submit).await;
    sender
        .send(Ok(AdapterEvent::TextDelta {
            session_id: "NATIVE_CANARY_SESSION_1".into(),
            assistant_message_id: "msg_1".into(),
            ordinal: 0,
            delta: "working".into(),
        }))
        .unwrap();
    sender
        .send(Ok(AdapterEvent::TextEnded {
            session_id: "NATIVE_CANARY_SESSION_1".into(),
            assistant_message_id: "msg_1".into(),
            ordinal: 0,
            text: "child done".into(),
        }))
        .unwrap();
    let terminal = finish_child_success(&mut h, &sender).await;
    assert_eq!(terminal["event"]["state"], json!("succeeded"));

    let mut frames = vec![terminal];
    while let Ok(message) = h.delegation_rx.try_recv() {
        if let Message::Text(text) = message {
            frames.push(serde_json::from_str(&text).unwrap());
        }
    }
    // All child wire frames are delegation-only and contain no chat ack/event or native ids.
    for frame in &frames {
        let ty = frame["type"].as_str().unwrap_or("");
        assert!(
            ty == DELEGATION_SUBMIT_ACK_TYPE || ty == "delegation_event",
            "unexpected child frame type {ty}: {frame}"
        );
        let text = frame.to_string();
        assert!(!text.contains("NATIVE_CANARY_SESSION_"));
        assert!(!text.contains("TURN_CANARY_HANDLE_"));
        assert!(!text.contains("chat_ack"));
        assert!(!text.contains("chat_event"));
    }
    assert!(
        h.chat_rx.try_recv().is_err(),
        "child path must emit zero chat frames"
    );
    // Native session id is persisted only in local chat.sqlite.
    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    let native: String = db
        .query_row(
            "SELECT native_session_id FROM chat_sessions WHERE clowder_session_id = ?1",
            [CSES_A],
            |row| row.get(0),
        )
        .unwrap();
    assert!(native.contains("NATIVE_CANARY_SESSION_"));
    let outbox_rows: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM chat_outbound_events WHERE request_id = ?1",
            [CREQ_A],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        outbox_rows, 0,
        "child path must not use ordinary chat outbox"
    );
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_event_ack_cleans_exact_single_row() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let sender_a = {
        let submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "child a", Vec::new());
        accept_child(&mut h, submit).await
    };
    let sender_b = {
        let submit = make_submit(&h, DLG_B, CREQ_B, CSES_B, "child b", Vec::new());
        accept_child(&mut h, submit).await
    };
    // Produce multiple seq rows for child A and child B.
    sender_a
        .send(Ok(AdapterEvent::ToolInputStarted {
            session_id: "native-fake-session-1".into(),
            assistant_message_id: "msg_a1".into(),
            tool_call_id: "call_a1".into(),
            name: "read".into(),
        }))
        .unwrap();
    sender_a
        .send(Ok(AdapterEvent::ToolCalled {
            session_id: "native-fake-session-1".into(),
            assistant_message_id: "msg_a1".into(),
            tool_call_id: "call_a1".into(),
            input: json!({"path": "/home/master/secret"}),
            executed: Some(true),
        }))
        .unwrap();
    sender_b
        .send(Ok(AdapterEvent::ToolSuccess {
            session_id: "native-fake-session-1".into(),
            assistant_message_id: "msg_b1".into(),
            tool_call_id: "call_b1".into(),
            content: json!({"secret": "SECRET_CANARY"}),
        }))
        .unwrap();
    for _ in 0..200 {
        if h.service.pending_outbox_len() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let snapshot = h.service.pending_outbox_rows();
    assert_eq!(snapshot.len(), 5, "rows={snapshot:?}");
    let target_row = snapshot
        .iter()
        .find(|row| row.child_request_id == CREQ_A && row.daemon_seq == 2)
        .expect("child A seq 2 row")
        .clone();
    let ack = DelegationEventAck {
        message_type: DELEGATION_EVENT_ACK_TYPE.into(),
        environment_id: target_row.environment_id.clone(),
        connection_generation: target_row.connection_generation,
        delegation_id: target_row.delegation_id.clone(),
        child_request_id: target_row.child_request_id.clone(),
        child_session_id: target_row.child_session_id.clone(),
        event_id: target_row.event_id.clone(),
        through_daemon_seq: target_row.daemon_seq,
    };
    assert!(validate_delegation_event_ack(&ack));
    h.service.handle_event_ack(ack.clone());
    let after = h.service.pending_outbox_rows();
    assert_eq!(after.len(), 4);
    assert!(!after.iter().any(|row| row.event_id == target_row.event_id));
    assert!(
        after
            .iter()
            .any(|row| row.child_request_id == CREQ_A && row.daemon_seq == 3),
        "same child later seq must remain"
    );
    assert!(
        after
            .iter()
            .any(|row| row.child_request_id == CREQ_A && row.daemon_seq == 1),
        "same child earlier seq must remain"
    );
    assert!(
        after.iter().any(|row| row.child_request_id == CREQ_B),
        "other child rows must remain"
    );

    // Duplicate, late, unknown, wrong generation and cross-child ACKs are no-ops.
    h.service.handle_event_ack(ack.clone());
    assert_eq!(h.service.pending_outbox_len(), 4);
    let mut stale_gen = ack.clone();
    stale_gen.connection_generation = SERVER_GEN - 1;
    h.service.handle_event_ack(stale_gen);
    let mut unknown_seq = ack.clone();
    unknown_seq.event_id = format!("{CREQ_A}:9");
    unknown_seq.through_daemon_seq = 9;
    h.service.handle_event_ack(unknown_seq);
    let mut cross_child = ack.clone();
    cross_child.child_session_id = CSES_B.into();
    h.service.handle_event_ack(cross_child);
    let mut bad_identity = ack.clone();
    bad_identity.through_daemon_seq = 1;
    h.service.handle_event_ack(bad_identity);
    let mut cross_env = ack.clone();
    cross_env.environment_id = "env_other".into();
    h.service.handle_event_ack(cross_env);
    assert_eq!(h.service.pending_outbox_len(), 4);
    assert!(
        !h.service
            .pending_outbox_rows()
            .iter()
            .any(|row| row.event_id == target_row.event_id)
    );
    assert_eq!(
        h.service
            .pending_outbox_rows()
            .iter()
            .filter(|row| row.child_request_id == CREQ_A)
            .count(),
        2
    );
    assert_eq!(
        h.service
            .pending_outbox_rows()
            .iter()
            .filter(|row| row.child_request_id == CREQ_B)
            .count(),
        2
    );

    // Exact ACKs for the remaining rows clean all of them; duplicate is no-op.
    for row in h.service.pending_outbox_rows() {
        let exact = DelegationEventAck {
            message_type: DELEGATION_EVENT_ACK_TYPE.into(),
            environment_id: row.environment_id,
            connection_generation: row.connection_generation,
            delegation_id: row.delegation_id,
            child_request_id: row.child_request_id,
            child_session_id: row.child_session_id,
            event_id: row.event_id,
            through_daemon_seq: row.daemon_seq,
        };
        h.service.handle_event_ack(exact);
    }
    assert_eq!(h.service.pending_outbox_len(), 0);
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_malformed_or_unknown_submit_has_no_ack_no_side_effect() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let valid = make_submit(&h, DLG_A, CREQ_A, CSES_A, "valid", Vec::new());
    let valid_value = serde_json::to_value(&valid).unwrap();

    // Unknown top-level field.
    let mut unknown_field = valid_value.clone();
    unknown_field["extra"] = json!(true);
    // Unknown enum in reference kind.
    let mut unknown_enum = valid_value.clone();
    unknown_enum["references"] = json!([{
        "kind": "mystery",
        "path": "src/a.rs",
        "digest": "a".repeat(64),
        "binding": make_ref("src/a.rs", &"a".repeat(64), &h).binding,
        "diff_scope": null,
        "baseline": null,
    }]);
    // Duplicate logical references -> structural canonical failure (first stage).
    let mut duplicate_refs = valid_value.clone();
    duplicate_refs["references"] = serde_json::to_value(vec![
        make_ref("src/a.rs", &"a".repeat(64), &h),
        make_ref("src/a.rs", &"b".repeat(64), &h),
    ])
    .unwrap();
    // Oversized task_text (<=3 MiB frame, second stage validation failure).
    let mut oversized_task = valid_value.clone();
    oversized_task["task_text"] = json!("x".repeat(MAX_DELEGATION_TASK_TEXT_BYTES + 1));
    // Unknown frame type.
    let unknown_type = json!({"type": "delegation_mystery", "x": 1});
    let malformed = "{not-json";
    let oversized_readen = json!({
        "type": "delegation_submit",
        "delegation_id": DLG_A,
        "child_request_id": CREQ_A,
        "child_session_id": CSES_A,
        "parent_session_id": PSESSION,
        "environment_id": ENVIRONMENT,
        "instance_id": INSTANCE,
        "directory": h.project.to_string_lossy().into_owned(),
        "expected_system_account": h.account.clone(),
        "connection_generation": SERVER_GEN,
        "allow_create_session": true,
        "provider_id": "fake-provider",
        "model_id": "fake-model-1",
        "variant": "default",
        "task_text": "x".repeat(MAX_DELEGATION_TASK_TEXT_BYTES + 1),
    });
    let cases = [
        unknown_field.to_string(),
        unknown_enum.to_string(),
        duplicate_refs.to_string(),
        oversized_task.to_string(),
        unknown_type.to_string(),
        malformed.to_string(),
        oversized_readen.to_string(),
        String::new(),
    ];
    for text in cases {
        assert!(
            matches!(
                parse_delegation_inbound_text(&text),
                DelegationInbound::Ignore
            ),
            "invalid frame must be ignored: {text}"
        );
    }
    // A valid frame still parses, proving the parser is alive and strict.
    assert!(matches!(
        parse_delegation_inbound_text(&valid_value.to_string()),
        DelegationInbound::Submit(_)
    ));
    // Oversized whole frame > 3 MiB is a transport-layer close, not an ACK:
    // the protocol constant/config stay unchanged and the frame body exceeds it.
    let big =
        json!({"type": "delegation_submit", "padding": "x".repeat(DAEMON_WS_MAX_MESSAGE_BYTES)});
    assert!(serde_json::to_vec(&big).unwrap().len() > DAEMON_WS_MAX_MESSAGE_BYTES);

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        h.delegation_rx.try_recv().is_err(),
        "zero ACK/event for invalid frames"
    );
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(50)).await);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.launch_count, 0);
        assert_eq!(st.create_count, 0);
        assert_eq!(st.adopt_count, 0);
        assert_eq!(st.open_count, 0);
    }
    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    let requests: i64 = db
        .query_row("SELECT COUNT(*) FROM chat_requests", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        requests, 0,
        "first-stage failure must have zero SQLite side effects"
    );
    assert_eq!(h.service.pending_outbox_len(), 0);
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_active_children_limit_is_four() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let ids = [
        (
            "dlg_0123456789abcdef01234560",
            "creq_0123456789abcdef0123460",
            "ses_child0123456789abcdef060",
        ),
        (
            "dlg_0123456789abcdef01234561",
            "creq_0123456789abcdef0123461",
            "ses_child0123456789abcdef061",
        ),
        (
            "dlg_0123456789abcdef01234562",
            "creq_0123456789abcdef0123462",
            "ses_child0123456789abcdef062",
        ),
        (
            "dlg_0123456789abcdef01234563",
            "creq_0123456789abcdef0123463",
            "ses_child0123456789abcdef063",
        ),
    ];
    let mut senders = Vec::new();
    for (delegation_id, child_request_id, child_session_id) in ids {
        let submit = make_submit(
            &h,
            delegation_id,
            child_request_id,
            child_session_id,
            "active child",
            Vec::new(),
        );
        senders.push(accept_child(&mut h, submit).await);
    }
    assert_eq!(
        h.service.active_child_count(),
        MAX_ACTIVE_CHILDREN_PER_PARENT
    );
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.create_count, 4);
        assert_eq!(st.open_count, 4);
        assert_eq!(
            st.launch_count, 1,
            "shared adapter serves all four active children"
        );
    }
    let fifth = make_submit(
        &h,
        "dlg_0123456789abcdef01234564",
        "creq_0123456789abcdef0123464",
        "ses_child0123456789abcdef064",
        "fifth child",
        Vec::new(),
    );
    h.service.handle_submit(fifth).await;
    let ack = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "limit_exceeded");
    assert_eq!(h.service.active_child_count(), 4);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.launch_count, 1);
        assert_eq!(st.create_count, 4);
        assert_eq!(st.open_count, 4);
    }
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await);

    // Terminating one child frees exactly one slot.
    let first = senders.remove(0);
    finish_child_success(&mut h, &first).await;
    assert_eq!(h.service.active_child_count(), 3);
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_outbox_limits_emit_compact_terminal_and_cleanup() {
    assert_eq!(
        MAX_DELEGATION_CHILD_OUTBOX_BYTES,
        MAX_DELEGATION_EVENTS_PER_DELEGATION * MAX_DELEGATION_EVENT_PAYLOAD_BYTES
            + MAX_DELEGATION_RESULT_SUMMARY_BYTES
            + MAX_DELEGATION_PROGRESS_SUMMARY_BYTES
    );
    assert_eq!(
        MAX_DELEGATION_CONNECTION_OUTBOX_BYTES,
        MAX_ACTIVE_CHILDREN_PER_PARENT * MAX_DELEGATION_CHILD_OUTBOX_BYTES
    );
    assert_eq!(MAX_DELEGATION_CONNECTION_OUTBOX_BYTES, 34_676_736);

    // Protocol summary/progress/payload bounds are strict reject, never truncate.
    let exact_progress = DelegationEventData::Progress {
        summary: "p".repeat(MAX_DELEGATION_PROGRESS_SUMMARY_BYTES),
    };
    validate_delegation_event_data(&exact_progress).unwrap();
    let over_progress = DelegationEventData::Progress {
        summary: "p".repeat(MAX_DELEGATION_PROGRESS_SUMMARY_BYTES + 1),
    };
    assert_eq!(
        validate_delegation_event_data(&over_progress).unwrap_err(),
        "limit_exceeded"
    );
    let summary_overhead = serde_json::to_vec(&DelegationResultSummary {
        text: String::new(),
        truncated: false,
        error_code: None,
    })
    .unwrap()
    .len();
    let exact_summary = DelegationResultSummary {
        text: "s".repeat(MAX_DELEGATION_RESULT_SUMMARY_BYTES - summary_overhead),
        truncated: false,
        error_code: None,
    };
    validate_delegation_result_summary(&exact_summary).unwrap();
    assert_eq!(
        serde_json::to_vec(&exact_summary).unwrap().len(),
        MAX_DELEGATION_RESULT_SUMMARY_BYTES
    );
    let over_summary = DelegationResultSummary {
        text: "s".repeat(MAX_DELEGATION_RESULT_SUMMARY_BYTES - summary_overhead + 1),
        truncated: false,
        error_code: None,
    };
    assert_eq!(
        validate_delegation_result_summary(&over_summary).unwrap_err(),
        "limit_exceeded"
    );

    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "fill outbox", Vec::new());
    let sender = accept_child(&mut h, submit).await;
    let mut seqs = vec![1u64];
    // Status consumed seq 1; 510 accepted progress events reach the 511-row
    // non-terminal reservation ceiling, leaving one reserved terminal slot.
    for index in 0..520 {
        sender
            .send(Ok(AdapterEvent::ToolInputStarted {
                session_id: "native-fake-session-1".into(),
                assistant_message_id: format!("msg_{index}"),
                tool_call_id: format!("call_{index}"),
                name: "read".into(),
            }))
            .unwrap();
    }
    let terminal = loop {
        let frame = recv_type(&mut h.delegation_rx, "delegation_event").await;
        assert!(!frame.to_string().contains("buffer_truncated"));
        let parsed = event_frame(&frame);
        validate_delegation_event_frame_for_test(&parsed);
        seqs.push(parsed.daemon_seq);
        if matches!(parsed.event, DelegationEventData::Terminal { .. }) {
            break parsed;
        }
    };
    let DelegationEventData::Terminal {
        state,
        error_code,
        summary,
    } = terminal.event
    else {
        panic!("terminal");
    };
    assert_eq!(state, DelegationTerminalState::Incomplete);
    assert_eq!(error_code.as_deref(), Some("limit_exceeded"));
    assert!(summary.is_none());
    assert_eq!(seqs[0], 1);
    assert_eq!(*seqs.last().unwrap(), 512);
    assert_eq!(
        seqs,
        (1..=512).collect::<Vec<_>>(),
        "rejected event must not consume daemon_seq"
    );
    assert_eq!(h.service.pending_outbox_len(), 512);
    let snapshot = h.service.pending_outbox_rows();
    assert_eq!(snapshot.iter().map(|row| row.daemon_seq).max(), Some(512));
    assert_eq!(h.service.last_local_diagnostic(), Some("buffer_truncated"));
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await);
    assert_eq!(h.service.active_child_count(), 0);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.shutdown_count, 0);
        assert!(st.interrupt_count <= 1);
    }
    // No forged `truncated:true` appears on the wire.
    for row in &snapshot {
        assert!(!row.event_id.contains("buffer_truncated"));
    }
    h.service.disconnect().await;

    // Oversized result summary in final text -> compact limit terminal, no
    // forged truncated=true and no ordinary success.
    let mut h = Harness::new(policy, capability(policy)).await;
    let submit = make_submit(&h, DLG_B, CREQ_B, CSES_B, "huge summary", Vec::new());
    let sender = accept_child(&mut h, submit).await;
    sender
        .send(Ok(AdapterEvent::TextEnded {
            session_id: "native-fake-session-1".into(),
            assistant_message_id: "msg_huge".into(),
            ordinal: 0,
            text: "s".repeat(MAX_DELEGATION_RESULT_SUMMARY_BYTES + 100),
        }))
        .unwrap();
    sender
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: "native-fake-session-1".into(),
        }))
        .unwrap();
    let mut saw_result_summary = false;
    let terminal = loop {
        let frame = recv_type(&mut h.delegation_rx, "delegation_event").await;
        let event = &frame["event"];
        if event["kind"] == json!("result_summary") {
            saw_result_summary = true;
        }
        if event["kind"] == json!("terminal") {
            break frame;
        }
    };
    assert!(!saw_result_summary);
    assert_eq!(terminal["event"]["state"], json!("incomplete"));
    assert_eq!(terminal["event"]["error_code"], json!("limit_exceeded"));
    assert!(terminal["event"]["summary"].is_null());
    assert!(!terminal.to_string().contains("\"truncated\":true"));
    assert_eq!(h.service.active_child_count(), 0);
    h.service.disconnect().await;
}

fn validate_delegation_event_frame_for_test(frame: &DelegationEventFrame) {
    assert_eq!(frame.message_type, "delegation_event");
    assert_eq!(
        frame.event_id,
        format!("{}:{}", frame.child_request_id, frame.daemon_seq)
    );
    assert!(clowder_protocol::validate_delegation_event_frame(frame).is_ok());
}

#[tokio::test]
async fn delegation_disconnect_drops_unconfirmed_rows_without_replay() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "disconnect child", Vec::new());
    let sender = accept_child(&mut h, submit.clone()).await;
    sender
        .send(Ok(AdapterEvent::ToolInputStarted {
            session_id: "native-fake-session-1".into(),
            assistant_message_id: "msg_1".into(),
            tool_call_id: "call_1".into(),
            name: "read".into(),
        }))
        .unwrap();
    for _ in 0..100 {
        if h.service.pending_outbox_len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(h.service.pending_outbox_len() >= 2);
    let queue_len_before_disconnect = h.service.pending_outbox_len();
    h.service.disconnect().await;
    assert!(!h.service.is_connected());
    assert_eq!(h.service.pending_outbox_len(), 0);
    assert_eq!(h.service.active_child_count(), 0);
    // Drain frames that were already sent before disconnect; no new frames may
    // appear after disconnect and nothing is persisted for delegation outbox.
    while h.delegation_rx.try_recv().is_ok() {}
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(120)).await);
    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    let chat_outbox: i64 = db
        .query_row("SELECT COUNT(*) FROM chat_outbound_events", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(chat_outbox, 0);
    let request_status: String = db
        .query_row(
            "SELECT status FROM chat_requests WHERE request_id = ?1",
            [CREQ_A],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(request_status, "accepted");
    assert!(queue_len_before_disconnect >= 2);
    // Resubmit through a fresh connection service: no replay of old rows,
    // deterministic request_key_conflict with zero new execution.
    let (tx, mut rx) = mpsc::channel(64);
    let fresh = Arc::new(DelegationService::new(
        Arc::clone(&h.chat),
        Some(SERVER_GEN),
        tx,
    ));
    fresh.handle_submit(submit).await;
    let ack = recv_type(&mut rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "request_key_conflict");
    assert!(no_more_frames_within(&mut rx, Duration::from_millis(80)).await);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.create_count, 1);
        assert_eq!(st.open_count, 1);
    }
    fresh.disconnect().await;
}

#[tokio::test]
async fn delegation_terminal_and_post_cleanup_replay_are_deterministic() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new_with(policy, capability(policy), Some(SERVER_GEN), Some(1)).await;

    let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "child a", Vec::new());
    let sender = accept_child(&mut h, submit_a.clone()).await;
    let terminal = finish_child_success(&mut h, &sender).await;
    assert_eq!(terminal["event"]["state"], json!("succeeded"));
    // In-window terminal replay returns original ACK with zero execution.
    h.service.handle_submit(submit_a.clone()).await;
    let replay = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(replay["ok"], json!(true));
    let counts_after_a = {
        let st = h.fake.lock().unwrap();
        (st.create_count, st.adopt_count, st.open_count)
    };
    assert_eq!(counts_after_a, (1, 0, 1));

    // Submit child B -> terminal; replay window=1 evicts A's terminal record.
    let submit_b = make_submit(&h, DLG_B, CREQ_B, CSES_B, "child b", Vec::new());
    let sender_b = accept_child(&mut h, submit_b.clone()).await;
    let terminal_b = finish_child_success(&mut h, &sender_b).await;
    assert_eq!(terminal_b["event"]["state"], json!("succeeded"));
    {
        let st = h.fake.lock().unwrap();
        assert_eq!((st.create_count, st.adopt_count, st.open_count), (2, 0, 2));
    }
    h.service.handle_submit(submit_a.clone()).await;
    let conflict = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&conflict), "request_key_conflict");
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            (st.create_count, st.adopt_count, st.open_count),
            (2, 0, 2),
            "evicted terminal record must never re-execute"
        );
    }
    h.service.disconnect().await;

    // Simulated restart: open the same state dir/chat.sqlite with a fresh
    // ChatService and DelegationService; same child_request_id never executes.
    let restart_fake = Arc::new(Mutex::new(FakeState {
        probe_capabilities: Some(capability(policy)),
        ..FakeState::default()
    }));
    let registry = build_registry(Arc::new(FakeFactory::new(
        policy,
        Arc::clone(&restart_fake),
    )));
    let restarted = Arc::new(
        ChatService::new(ENVIRONMENT, account(), vec![h.def.clone()], &h.state_dir)
            .unwrap()
            .with_adapter_registry(registry),
    );
    let (chat_tx, _chat_rx) = mpsc::unbounded_channel();
    restarted.attach_outbound_with_server_generation(chat_tx, Some(SERVER_GEN));
    restarted.set_instance_adapter_capabilities(INSTANCE, capability(policy));
    let (tx, mut rx) = mpsc::channel(64);
    let service = Arc::new(DelegationService::new(
        Arc::clone(&restarted),
        Some(SERVER_GEN),
        tx,
    ));
    service.handle_submit(submit_a).await;
    let restart_ack = recv_type(&mut rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&restart_ack), "request_key_conflict");
    assert!(no_more_frames_within(&mut rx, Duration::from_millis(80)).await);
    {
        let st = restart_fake.lock().unwrap();
        assert_eq!(st.launch_count, 0);
        assert_eq!(st.create_count, 0);
        assert_eq!(st.adopt_count, 0);
        assert_eq!(st.open_count, 0);
    }
    service.disconnect().await;
}

#[tokio::test]
async fn reconnect_recovers_only_the_completed_child_without_resubmission() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "child task", Vec::new());
    let sender = accept_child(&mut h, submit).await;
    sender
        .send(Ok(AdapterEvent::TextEnded {
            session_id: "native-fake-session-1".into(),
            assistant_message_id: "msg_1".into(),
            ordinal: 0,
            text: "child done".into(),
        }))
        .unwrap();
    finish_child_success(&mut h, &sender).await;
    h.service.disconnect().await;
    let (tx, mut rx) = mpsc::channel(8);
    let fresh = DelegationService::new(Arc::clone(&h.chat), Some(SERVER_GEN + 1), tx);
    let cursor = |id: &str| {
        json!({
            "delegation_id":id,"child_request_id":CREQ_A,"child_session_id":CSES_A,
            "child_confirmed":false,"last_daemon_seq":0,"state":"uncertain","needs_verification":true
        })
    };
    let request = json!({
        "type":DELEGATION_SYNC_REQUEST_TYPE,"environment_id":ENVIRONMENT,
        "connection_generation":SERVER_GEN+1,"expected_system_account":h.account,
        "sync_round_id":"dsync_1123456789abcdef012345","chunk_index":0,
        "chunk_count":1,"final_chunk":true,"receipts":true,
        "delegations":[cursor(DLG_B),cursor(DLG_A)]
    });
    fresh
        .handle_sync_request(serde_json::from_value(request.clone()).unwrap())
        .await;
    let done = recv_type(&mut rx, DELEGATION_SYNC_DONE_TYPE).await;
    let rows = &done["delegations"];
    assert_eq!(rows[0]["sync_state"], "needs_verification");
    assert!(rows[0].get("receipt").is_none());
    assert_eq!(rows[1]["receipt"]["state"], "succeeded");
    assert_eq!(rows[1]["receipt"]["summary"]["text"], "child done");
    assert!(rx.try_recv().is_err());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(600)).await;
    let (tx, mut rx) = mpsc::channel(8);
    let later = DelegationService::new(Arc::clone(&h.chat), Some(SERVER_GEN + 2), tx);
    let mut expired = request;
    expired["connection_generation"] = json!(SERVER_GEN + 2);
    later
        .handle_sync_request(serde_json::from_value(expired).unwrap())
        .await;
    let done = recv_type(&mut rx, DELEGATION_SYNC_DONE_TYPE).await;
    assert_eq!(done["delegations"][1]["sync_state"], "needs_verification");
    assert!(done["delegations"][1].get("receipt").is_none());
    assert_eq!(h.fake.lock().unwrap().open_count, 1);
}

#[tokio::test]
async fn delegation_sync_request_is_ignored_without_response() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    // A valid sync request structurally parses into the #108 recovery branch.
    let valid_sync = json!({
        "type": DELEGATION_SYNC_REQUEST_TYPE,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": h.account.clone(),
        "sync_round_id": "dsync_0123456789abcdef012345",
        "chunk_index": 0,
        "chunk_count": 1,
        "final_chunk": true,
        "delegations": [DelegationSyncCursor {
            delegation_id: DLG_A.into(),
            child_request_id: CREQ_A.into(),
            child_session_id: CSES_A.into(),
            child_confirmed: true,
            last_daemon_seq: 1,
            state: clowder_protocol::DelegationState::Running,
            needs_verification: false,
        }],
    });
    assert!(matches!(
        parse_delegation_inbound_text(&valid_sync.to_string()),
        DelegationInbound::SyncRequest(_)
    ));
    // Unknown/malformed sync requests still collapse to Ignore with zero response.
    let mut unknown_field_sync = valid_sync.clone();
    unknown_field_sync["extra"] = json!(true);
    assert!(matches!(
        parse_delegation_inbound_text(&unknown_field_sync.to_string()),
        DelegationInbound::Ignore
    ));
    let mut unknown_reason_sync = valid_sync.clone();
    unknown_reason_sync["delegations"][0]["reason"] = json!("server_restarted");
    assert!(matches!(
        parse_delegation_inbound_text(&unknown_reason_sync.to_string()),
        DelegationInbound::Ignore
    ));
    // Structurally valid but protocol-invalid request passed directly is also a
    // zero-output no-op (chunk_index >= chunk_count).
    let mut invalid_typed: clowder_protocol::DelegationSyncRequest =
        serde_json::from_value(valid_sync.clone()).unwrap();
    invalid_typed.chunk_index = 1;
    h.service.handle_sync_request(invalid_typed).await;
    assert!(h.delegation_rx.try_recv().is_err());
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await);
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_sync_request_returns_conservative_done_within_bounded_round() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    // Prove one local mapping through the normal child seam (never fake history).
    let submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "child sync proof", Vec::new());
    let _sender = accept_child(&mut h, submit).await;
    // Drain any pending child wire frames before the sync round.
    while h.delegation_rx.try_recv().is_ok() {}
    let sync_request: clowder_protocol::DelegationSyncRequest = serde_json::from_value(json!({
        "type": DELEGATION_SYNC_REQUEST_TYPE,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": h.account.clone(),
        "sync_round_id": "dsync_1123456789abcdef012345",
        "chunk_index": 0,
        "chunk_count": 1,
        "final_chunk": true,
        "delegations": [
            DelegationSyncCursor {
                delegation_id: DLG_A.into(),
                child_request_id: CREQ_A.into(),
                child_session_id: CSES_A.into(),
                child_confirmed: true,
                last_daemon_seq: 1,
                state: clowder_protocol::DelegationState::Running,
                needs_verification: false,
            },
            DelegationSyncCursor {
                delegation_id: DLG_B.into(),
                child_request_id: CREQ_B.into(),
                child_session_id: CSES_B.into(),
                child_confirmed: true,
                last_daemon_seq: 0,
                state: clowder_protocol::DelegationState::Uncertain,
                needs_verification: true,
            }
        ],
    }))
    .unwrap();
    h.service.handle_sync_request(sync_request).await;
    let done = recv_type(&mut h.delegation_rx, DELEGATION_SYNC_DONE_TYPE).await;
    assert_eq!(done["environment_id"], json!(ENVIRONMENT));
    assert_eq!(done["connection_generation"], json!(SERVER_GEN));
    assert_eq!(done["expected_system_account"], json!(h.account.clone()));
    let delegations = done["delegations"].as_array().unwrap();
    assert_eq!(delegations.len(), 2);
    let proven = delegations
        .iter()
        .find(|item| item["delegation_id"] == json!(DLG_A))
        .unwrap();
    assert_eq!(proven["sync_state"], json!("needs_verification"));
    assert!(proven.get("authoritative_state").is_none());
    assert_eq!(proven["child_confirmed"], json!(true));
    assert_eq!(proven["supports_delegation"], json!(true));
    let wire_reasons = [
        "daemon_restarted",
        "buffer_truncated",
        "history_incomplete",
        "session_mapping_missing",
        "session_binding_changed",
        "snapshot_unavailable",
    ];
    let proven_reason = proven["reason"].as_str().unwrap();
    assert!(wire_reasons.contains(&proven_reason));
    assert_eq!(proven_reason, "history_incomplete");
    let missing = delegations
        .iter()
        .find(|item| item["delegation_id"] == json!(DLG_B))
        .unwrap();
    assert_eq!(missing["sync_state"], json!("needs_verification"));
    assert_eq!(missing["reason"], json!("session_mapping_missing"));
    assert_eq!(missing["child_confirmed"], json!(false));
    assert!(!missing["supports_delegation"].as_bool().unwrap_or(false));
    assert!(missing.get("authoritative_state").is_none());
    // Conservative production profile never emits batch/authoritative/result or
    // internal DB reasons, and never replays child submit or chat frames.
    let wire = done.to_string();
    for forbidden in [
        DELEGATION_SYNC_BATCH_TYPE,
        "authoritative_state\":\"running",
        "target_disconnected",
        "server_restarted",
        "result_delivery_unconfirmed",
        "submit_timeout",
        "sync_wait_timeout",
    ] {
        assert!(
            !wire.contains(forbidden),
            "forbidden wire marker: {forbidden}"
        );
    }
    assert!(h.chat_rx.try_recv().is_err());
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await);
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_sync_mapping_reports_binding_changed_and_unconfirmed_children() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "sync failed child", Vec::new());
    let _sender_a = accept_child(&mut h, submit_a).await;
    let submit_b = make_submit(&h, DLG_B, CREQ_B, CSES_B, "sync pending child", Vec::new());
    let _sender_b = accept_child(&mut h, submit_b).await;
    while h.delegation_rx.try_recv().is_ok() {}
    {
        let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
        db.execute(
            "UPDATE chat_requests SET status = 'failed' WHERE request_id = ?1",
            [CREQ_A],
        )
        .unwrap();
        db.execute(
            "UPDATE chat_requests SET status = 'pending' WHERE request_id = ?1",
            [CREQ_B],
        )
        .unwrap();
    }
    let binding_changed_id = "dlg_2123456789abcdef01234567";
    let sync_request: clowder_protocol::DelegationSyncRequest = serde_json::from_value(json!({
        "type": DELEGATION_SYNC_REQUEST_TYPE,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": h.account.clone(),
        "sync_round_id": "dsync_6123456789abcdef012345",
        "chunk_index": 0,
        "chunk_count": 1,
        "final_chunk": true,
        "delegations": [
            DelegationSyncCursor {
                delegation_id: DLG_A.into(),
                child_request_id: CREQ_A.into(),
                child_session_id: CSES_A.into(),
                child_confirmed: true,
                last_daemon_seq: 1,
                state: clowder_protocol::DelegationState::Running,
                needs_verification: false,
            },
            DelegationSyncCursor {
                delegation_id: DLG_B.into(),
                child_request_id: CREQ_B.into(),
                child_session_id: CSES_B.into(),
                child_confirmed: true,
                last_daemon_seq: 1,
                state: clowder_protocol::DelegationState::Running,
                needs_verification: false,
            },
            DelegationSyncCursor {
                delegation_id: binding_changed_id.into(),
                child_request_id: CREQ_A.into(),
                child_session_id: CSES_B.into(),
                child_confirmed: true,
                last_daemon_seq: 1,
                state: clowder_protocol::DelegationState::Running,
                needs_verification: false,
            },
        ],
    }))
    .unwrap();
    h.service.handle_sync_request(sync_request).await;
    let done = recv_type(&mut h.delegation_rx, DELEGATION_SYNC_DONE_TYPE).await;
    let delegations = done["delegations"].as_array().unwrap();
    let by_id = |id: &str| {
        delegations
            .iter()
            .find(|item| item["delegation_id"] == json!(id))
            .unwrap()
    };
    for id in [DLG_A, DLG_B] {
        let item = by_id(id);
        assert_eq!(item["sync_state"], json!("needs_verification"));
        assert_eq!(item["reason"], json!("history_incomplete"));
        assert_eq!(
            item["child_confirmed"],
            json!(false),
            "failed/pending child request must not be reported confirmed even if cursor says true"
        );
        assert!(!item["supports_delegation"].as_bool().unwrap_or(false));
    }
    let binding_changed = by_id(binding_changed_id);
    assert_eq!(binding_changed["sync_state"], json!("needs_verification"));
    assert_eq!(binding_changed["reason"], json!("session_binding_changed"));
    assert_eq!(binding_changed["child_confirmed"], json!(false));
    assert!(
        !binding_changed["supports_delegation"]
            .as_bool()
            .unwrap_or(false)
    );
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await);
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_sync_done_queue_full_fails_closed_without_blocking_sync_handler() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new_inner(policy, capability(policy), Some(SERVER_GEN), None, 1).await;
    h.delegation_tx
        .try_send(Message::Text(
            json!({"type": "queue_full_probe"}).to_string().into(),
        ))
        .unwrap();
    let sync_request: clowder_protocol::DelegationSyncRequest = serde_json::from_value(json!({
        "type": DELEGATION_SYNC_REQUEST_TYPE,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": h.account.clone(),
        "sync_round_id": "dsync_7123456789abcdef012345",
        "chunk_index": 0,
        "chunk_count": 1,
        "final_chunk": true,
        "delegations": [DelegationSyncCursor {
            delegation_id: DLG_A.into(),
            child_request_id: CREQ_A.into(),
            child_session_id: CSES_A.into(),
            child_confirmed: false,
            last_daemon_seq: 0,
            state: clowder_protocol::DelegationState::Running,
            needs_verification: false,
        }],
    }))
    .unwrap();
    let retry_request = sync_request.clone();
    let handled = tokio::time::timeout(
        Duration::from_millis(200),
        h.service.handle_sync_request(sync_request),
    )
    .await;
    assert!(
        handled.is_ok(),
        "sync done send must not block the read loop when the bounded queue is full"
    );
    let probe = recv_value(&mut h.delegation_rx).await;
    assert_eq!(probe["type"], json!("queue_full_probe"));
    assert!(
        no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await,
        "full queue drops the done fail-closed instead of blocking"
    );
    // The round is still single-use even though sending the done failed closed.
    h.service.handle_sync_request(retry_request).await;
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await);
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_sync_request_bounded_round_rejects_partial_duplicate_and_second_round() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    // Empty expected round must not emit an empty done or create a round.
    let mut empty = Harness::new(policy, capability(policy)).await;
    let empty_request: clowder_protocol::DelegationSyncRequest = serde_json::from_value(json!({
        "type": DELEGATION_SYNC_REQUEST_TYPE,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": empty.account.clone(),
        "sync_round_id": "dsync_2123456789abcdef012345",
        "chunk_index": 0,
        "chunk_count": 1,
        "final_chunk": true,
        "delegations": [],
    }))
    .unwrap();
    empty.service.handle_sync_request(empty_request).await;
    assert!(no_more_frames_within(&mut empty.delegation_rx, Duration::from_millis(80)).await);
    empty.service.disconnect().await;

    // Complete 0..final multi-chunk round emits one exact done only after final.
    let mut h = Harness::new(policy, capability(policy)).await;
    let request = |index: u32, final_chunk: bool| -> clowder_protocol::DelegationSyncRequest {
        serde_json::from_value(json!({
            "type": DELEGATION_SYNC_REQUEST_TYPE,
            "environment_id": ENVIRONMENT,
            "connection_generation": SERVER_GEN,
            "expected_system_account": h.account.clone(),
            "sync_round_id": "dsync_3123456789abcdef012345",
            "chunk_index": index,
            "chunk_count": 2,
            "final_chunk": final_chunk,
            "delegations": [DelegationSyncCursor {
                delegation_id: if index == 0 { DLG_A.to_owned() } else { DLG_B.to_owned() },
                child_request_id: if index == 0 { CREQ_A.to_owned() } else { CREQ_B.to_owned() },
                child_session_id: if index == 0 { CSES_A.to_owned() } else { CSES_B.to_owned() },
                child_confirmed: false,
                last_daemon_seq: 0,
                state: clowder_protocol::DelegationState::Running,
                needs_verification: false,
            }],
        }))
        .unwrap()
    };
    h.service.handle_sync_request(request(0, false)).await;
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(60)).await);
    // Duplicate/out-of-order chunk invalidates the single-use round context.
    h.service.handle_sync_request(request(0, false)).await;
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(60)).await);
    // Same connection cannot start a second round or finish after invalidation.
    h.service.handle_sync_request(request(1, true)).await;
    assert!(no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(60)).await);
    h.service.disconnect().await;

    let mut valid = Harness::new(policy, capability(policy)).await;
    let chunk0: clowder_protocol::DelegationSyncRequest = serde_json::from_value(json!({
        "type": DELEGATION_SYNC_REQUEST_TYPE,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": valid.account.clone(),
        "sync_round_id": "dsync_4123456789abcdef012345",
        "chunk_index": 0,
        "chunk_count": 2,
        "final_chunk": false,
        "delegations": [DelegationSyncCursor {
            delegation_id: DLG_A.into(),
            child_request_id: CREQ_A.into(),
            child_session_id: CSES_A.into(),
            child_confirmed: false,
            last_daemon_seq: 0,
            state: clowder_protocol::DelegationState::Running,
            needs_verification: false,
        }],
    }))
    .unwrap();
    let chunk1: clowder_protocol::DelegationSyncRequest = serde_json::from_value(json!({
        "type": DELEGATION_SYNC_REQUEST_TYPE,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": valid.account.clone(),
        "sync_round_id": "dsync_4123456789abcdef012345",
        "chunk_index": 1,
        "chunk_count": 2,
        "final_chunk": true,
        "delegations": [DelegationSyncCursor {
            delegation_id: DLG_B.into(),
            child_request_id: CREQ_B.into(),
            child_session_id: CSES_B.into(),
            child_confirmed: false,
            last_daemon_seq: 0,
            state: clowder_protocol::DelegationState::Waiting,
            needs_verification: false,
        }],
    }))
    .unwrap();
    valid.service.handle_sync_request(chunk0).await;
    assert!(no_more_frames_within(&mut valid.delegation_rx, Duration::from_millis(60)).await);
    valid.service.handle_sync_request(chunk1).await;
    let done = recv_type(&mut valid.delegation_rx, DELEGATION_SYNC_DONE_TYPE).await;
    assert_eq!(done["delegations"].as_array().unwrap().len(), 2);
    // Duplicate final done and same-connection second round are rejected.
    let duplicate_final: clowder_protocol::DelegationSyncRequest = serde_json::from_value(json!({
        "type": DELEGATION_SYNC_REQUEST_TYPE,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": valid.account.clone(),
        "sync_round_id": "dsync_4123456789abcdef012345",
        "chunk_index": 1,
        "chunk_count": 2,
        "final_chunk": true,
        "delegations": [DelegationSyncCursor {
            delegation_id: DLG_B.into(),
            child_request_id: CREQ_B.into(),
            child_session_id: CSES_B.into(),
            child_confirmed: false,
            last_daemon_seq: 0,
            state: clowder_protocol::DelegationState::Waiting,
            needs_verification: false,
        }],
    }))
    .unwrap();
    valid.service.handle_sync_request(duplicate_final).await;
    let second_round: clowder_protocol::DelegationSyncRequest = serde_json::from_value(json!({
        "type": DELEGATION_SYNC_REQUEST_TYPE,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": valid.account.clone(),
        "sync_round_id": "dsync_5123456789abcdef012345",
        "chunk_index": 0,
        "chunk_count": 1,
        "final_chunk": true,
        "delegations": [DelegationSyncCursor {
            delegation_id: DLG_A.into(),
            child_request_id: CREQ_A.into(),
            child_session_id: CSES_A.into(),
            child_confirmed: false,
            last_daemon_seq: 0,
            state: clowder_protocol::DelegationState::Running,
            needs_verification: false,
        }],
    }))
    .unwrap();
    valid.service.handle_sync_request(second_round).await;
    assert!(no_more_frames_within(&mut valid.delegation_rx, Duration::from_millis(80)).await);
    valid.service.disconnect().await;
}

#[tokio::test]
async fn delegation_native_canaries_never_cross_wire_or_logs() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    h.fake.lock().unwrap().native_prefix = "NATIVE_SESSION_CANARY_".into();
    h.fake.lock().unwrap().handle_prefix = "NATIVE_TURN_CANARY_".into();
    let submit = make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "work with SECRET_TASK_CANARY",
        Vec::new(),
    );
    let sender = accept_child(&mut h, submit).await;
    sender
        .send(Ok(AdapterEvent::TextEnded {
            session_id: "NATIVE_SESSION_CANARY_1".into(),
            assistant_message_id: "NATIVE_ITEM_CANARY".into(),
            ordinal: 0,
            text: "Done /home/master/private/secret.txt TOKEN=SECRET_CANARY_123 sk-deadbeef".into(),
        }))
        .unwrap();
    sender
        .send(Ok(AdapterEvent::ToolInputStarted {
            session_id: "NATIVE_SESSION_CANARY_1".into(),
            assistant_message_id: "NATIVE_ITEM_CANARY".into(),
            tool_call_id: "NATIVE_TOOL_CANARY".into(),
            name: "NATIVE_TOOL_CANARY".into(),
        }))
        .unwrap();
    sender
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: "NATIVE_SESSION_CANARY_1".into(),
        }))
        .unwrap();
    let mut frames = Vec::new();
    loop {
        let frame = recv_type(&mut h.delegation_rx, "delegation_event").await;
        let is_terminal = frame["event"]["kind"] == json!("terminal");
        frames.push(frame);
        if is_terminal {
            break;
        }
    }
    while let Ok(message) = h.delegation_rx.try_recv() {
        if let Message::Text(text) = message {
            frames.push(serde_json::from_str(&text).unwrap());
        }
    }
    let canaries = [
        "NATIVE_SESSION_CANARY_",
        "NATIVE_TURN_CANARY_",
        "NATIVE_ITEM_CANARY",
        "NATIVE_TOOL_CANARY",
        "SECRET_TASK_CANARY",
        "SECRET_CANARY_123",
        "sk-deadbeef",
        "/home/master",
        "private/secret.txt",
    ];
    for frame in &frames {
        let serialized = frame.to_string();
        for canary in canaries {
            assert!(
                !serialized.contains(canary),
                "canary {canary} leaked on wire: {serialized}"
            );
        }
    }
    let summary_frame = frames
        .iter()
        .find(|frame| frame["event"]["kind"] == json!("result_summary"))
        .expect("sanitized result summary");
    let summary_text = summary_frame["event"]["summary"]["text"].as_str().unwrap();
    assert!(summary_text.contains("[redacted-path]"));
    assert!(summary_text.contains("[redacted-credential]"));
    // Still no chat ack/event frame crossed the deployment channel.
    assert!(h.chat_rx.try_recv().is_err());
    // Native ids exist only in local adapter state/SQLite, never in public frames.
    {
        let st = h.fake.lock().unwrap();
        let opened = st.opened_turns.first().expect("opened turn");
        assert!(opened.native_session_id.contains("NATIVE_SESSION_CANARY_"));
        assert!(opened.handle.contains("NATIVE_TURN_CANARY_"));
        assert!(!opened.model.is_empty());
    }
    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    let native: String = db
        .query_row(
            "SELECT native_session_id FROM chat_sessions WHERE clowder_session_id = ?1",
            [CSES_A],
            |row| row.get(0),
        )
        .unwrap();
    assert!(native.contains("NATIVE_SESSION_CANARY_"));
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_second_stage_error_mapping_and_generation_outbox_invariant() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;

    // environment_mismatch
    let mut env_bad = make_submit(&h, DLG_A, CREQ_A, CSES_A, "bad env", Vec::new());
    env_bad.environment_id = "env_wrong".into();
    h.service.handle_submit(env_bad).await;
    let ack = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "environment_mismatch");

    // execution_account_mismatch
    let mut account_bad = make_submit(&h, DLG_A, CREQ_A, CSES_A, "bad acct", Vec::new());
    account_bad.expected_system_account = "other_account".into();
    h.service.handle_submit(account_bad).await;
    let ack = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "execution_account_mismatch");

    // server_generation None -> generation_mismatch fail-closed, no outbox clear.
    let mut h_none = Harness::new_with(policy, capability(policy), None, None).await;
    let submit_none = make_submit(&h_none, DLG_A, CREQ_A, CSES_A, "gen none", Vec::new());
    h_none.service.handle_submit(submit_none).await;
    let ack = recv_type(&mut h_none.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "generation_mismatch");
    assert_eq!(h_none.service.pending_outbox_len(), 0);
    h_none.service.disconnect().await;

    // Existing outbox rows on valid server generation remain when a stale
    // submit gets generation_mismatch.
    let submit_ok = make_submit(&h, DLG_A, CREQ_A, CSES_A, "good child", Vec::new());
    let _sender = accept_child(&mut h, submit_ok).await;
    let rows_before = h.service.pending_outbox_len();
    assert!(rows_before >= 1);
    let mut stale = make_submit(&h, DLG_B, CREQ_B, CSES_B, "stale gen", Vec::new());
    stale.connection_generation = SERVER_GEN - 1;
    h.service.handle_submit(stale).await;
    let ack = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "generation_mismatch");
    assert_eq!(
        h.service.pending_outbox_len(),
        rows_before,
        "outbox must not be cleared by generation mismatch"
    );

    // local instance missing -> target_unavailable; no adapter launch.
    let mut missing_instance = make_submit(&h, DLG_B, CREQ_B, CSES_B, "missing inst", Vec::new());
    missing_instance.instance_id = "missing-instance".into();
    h.service.handle_submit(missing_instance).await;
    let ack = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "target_unavailable");

    // Non-canonical directory -> invalid_request.
    let mut bad_dir = make_submit(&h, DLG_B, CREQ_B, CSES_B, "bad dir", Vec::new());
    bad_dir.directory = h
        .work
        .path()
        .join("missing-dir")
        .to_string_lossy()
        .into_owned();
    h.service.handle_submit(bad_dir).await;
    let ack = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "invalid_request");

    // allow_create_session=false with no local mapping -> request_key_conflict.
    let mut no_mapping = make_submit(&h, DLG_B, CREQ_B, CSES_B, "no mapping", Vec::new());
    no_mapping.allow_create_session = false;
    h.service.handle_submit(no_mapping).await;
    let ack = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "request_key_conflict");

    // Capability false -> capability_unsupported.
    let mut h_nocap = Harness::new_with(
        policy,
        AdapterCapabilities {
            supports_delegation: false,
            ..capability(policy)
        },
        Some(SERVER_GEN),
        None,
    )
    .await;
    h_nocap
        .service
        .handle_submit(make_submit(
            &h_nocap,
            DLG_A,
            CREQ_A,
            CSES_A,
            "no cap",
            Vec::new(),
        ))
        .await;
    let ack = recv_type(&mut h_nocap.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "capability_unsupported");
    {
        let st = h_nocap.fake.lock().unwrap();
        assert_eq!(st.launch_count, 0);
        assert_eq!(st.create_count, 0);
        assert_eq!(st.open_count, 0);
    }
    h_nocap.service.disconnect().await;
    h.service.disconnect().await;
}

#[tokio::test]
async fn delegation_target_capability_wire_never_contains_delegation_in_projection() {
    let work = TempDir::new().unwrap();
    let project = project_dir(&work);
    let fake = Arc::new(Mutex::new(FakeState::default()));
    let factory = Arc::new(FakeFactory::new(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&fake),
    ));
    let registry = build_registry(factory);
    let account = account();
    let def = InstanceDef {
        id: INSTANCE.into(),
        tool: TOOL.into(),
        binary: work.path().join("fake-binary"),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        root: work.path().join("instance-root"),
        allowed_directories: vec![project.clone()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account.clone()),
    };
    let state = state_dir(&work, "state");
    let chat = Arc::new(
        ChatService::new(ENVIRONMENT, account.clone(), vec![def.clone()], &state)
            .unwrap()
            .with_adapter_registry(Arc::clone(&registry)),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx, Some(SERVER_GEN));
    let mut target = TargetRegistry::new(ENVIRONMENT, account.clone(), vec![def])
        .with_adapter_registry(Arc::clone(&registry))
        .with_capabilities_cache(chat.capabilities_cache())
        .with_connection_generation(1);

    // Before probe list_instances reports supports_delegation=false.
    let listed = target
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_list_before_0001".into(),
            environment_id: ENVIRONMENT.into(),
            action: TARGET_ACTION_LIST_INSTANCES.into(),
            instance_id: None,
            directory: None,
            expected_system_account: Some(account.clone()),
        })
        .await;
    assert!(listed.ok);
    assert!(!listed.supports_delegation);
    assert!(!listed.instances[0].supports_delegation);

    let probe = target
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_probe_del_0001".into(),
            environment_id: ENVIRONMENT.into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some(INSTANCE.into()),
            directory: Some(project.to_string_lossy().into_owned()),
            expected_system_account: Some(account.clone()),
        })
        .await;
    assert!(probe.ok);
    assert!(probe.supports_delegation);
    let projection = probe.capabilities.expect("capability projection");
    assert!(
        !serde_json::to_value(&projection)
            .unwrap()
            .to_string()
            .contains("supports_delegation"),
        "delegation bit must not enter TargetCapabilityProjection"
    );
    let listed = target
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_list_after_0002".into(),
            environment_id: ENVIRONMENT.into(),
            action: TARGET_ACTION_LIST_INSTANCES.into(),
            instance_id: None,
            directory: None,
            expected_system_account: Some(account),
        })
        .await;
    assert!(listed.instances[0].supports_delegation);
    // AdapterCapabilities capability semantics: fail_closed/default/sanitized/restrict_with.
    let closed = AdapterCapabilities::fail_closed();
    assert!(!closed.supports_delegation);
    assert!(!AdapterCapabilities::default().supports_delegation);
    let mut sanitized = AdapterCapabilities {
        interactions: vec!["permission".into(), "bogus".into(), "permission".into()],
        supports_delegation: true,
        ..AdapterCapabilities::default()
    }
    .sanitized();
    assert!(sanitized.supports_delegation);
    sanitized.supports_delegation = true;
    assert!(
        !AdapterCapabilities {
            supports_delegation: true,
            ..AdapterCapabilities::default()
        }
        .restrict_with(&AdapterCapabilities::default())
        .supports_delegation
    );
    assert!(
        AdapterCapabilities {
            supports_delegation: true,
            ..AdapterCapabilities::default()
        }
        .restrict_with(&AdapterCapabilities {
            supports_delegation: true,
            ..AdapterCapabilities::default()
        })
        .supports_delegation
    );
    target.shutdown().await;
    chat.shutdown().await;
}

#[tokio::test]
async fn delegation_child_creation_capability_failure_marks_row_failed_and_cleans_per_session() {
    let policy = ProcessLifecyclePolicy::PerSession;
    let caps = capability(policy);
    let work = TempDir::new().unwrap();
    let state_dir = state_dir(&work, "state-cleanup");
    let project = project_dir(&work);
    let account = account();
    let session_caps_false = AdapterCapabilities {
        supports_delegation: false,
        ..capability(policy)
    };
    let fake = Arc::new(Mutex::new(FakeState {
        probe_capabilities: Some(caps.clone()),
        session_capabilities: Some(session_caps_false),
        ..FakeState::default()
    }));
    let registry = build_registry(Arc::new(FakeFactory::new(policy, Arc::clone(&fake))));
    let def = InstanceDef {
        id: INSTANCE.into(),
        tool: TOOL.into(),
        binary: work.path().join("fake-binary"),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        root: work.path().join("instance-root"),
        allowed_directories: vec![project.clone()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account.clone()),
    };
    let chat = Arc::new(
        ChatService::new(ENVIRONMENT, account.clone(), vec![def], &state_dir)
            .unwrap()
            .with_adapter_registry(registry),
    );
    let (chat_tx, _chat_rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(chat_tx, Some(SERVER_GEN));
    chat.set_instance_adapter_capabilities(INSTANCE, caps);
    let (tx, mut rx) = mpsc::channel(64);
    let service = Arc::new(DelegationService::new(
        Arc::clone(&chat),
        Some(SERVER_GEN),
        tx,
    ));
    let submit = DelegationSubmit {
        manual_interactions: false,
        message_type: "delegation_submit".into(),
        delegation_id: DLG_A.into(),
        child_request_id: CREQ_A.into(),
        child_session_id: CSES_A.into(),
        parent_session_id: PSESSION.into(),
        environment_id: ENVIRONMENT.into(),
        instance_id: INSTANCE.into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: account,
        connection_generation: SERVER_GEN,
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "default".into(),
        task_text: "capability failure".into(),
        references: Vec::new(),
    };
    service.handle_submit(submit.clone()).await;
    let ack = recv_type(&mut rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&ack), "capability_unsupported");
    assert!(no_more_frames_within(&mut rx, Duration::from_millis(80)).await);
    {
        let st = fake.lock().unwrap();
        assert_eq!(st.create_count, 1);
        assert_eq!(st.open_count, 0);
        assert_eq!(
            st.shutdown_count, 1,
            "PerSession child cleanup after pre-ACK failure"
        );
    }
    let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
    let (status, error): (String, Option<String>) = db
        .query_row(
            "SELECT status, error FROM chat_requests WHERE request_id = ?1",
            [CREQ_A],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(error.as_deref(), Some("capability_unsupported"));
    let session_rows: i64 = db
        .query_row("SELECT COUNT(*) FROM chat_sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        session_rows, 0,
        "pre-ACK failure must not leave a session row"
    );
    // Same ID after cleanup fails deterministically without re-executing.
    let counts_before = {
        let st = fake.lock().unwrap();
        (st.create_count, st.open_count, st.launch_count)
    };
    service.handle_submit(submit).await;
    let conflict = recv_type(&mut rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&conflict), "request_key_conflict");
    {
        let st = fake.lock().unwrap();
        assert_eq!(
            (st.create_count, st.open_count, st.launch_count),
            counts_before
        );
    }
    service.disconnect().await;
    chat.shutdown().await;
}

// ---------------------------------------------------------------------------
// Post-accept delivery failure cleanup (#104 review round 2, BLOCKER 1)
// ---------------------------------------------------------------------------

struct CleanupHarness {
    _work: TempDir,
    state_dir: PathBuf,
    project: PathBuf,
    account: String,
    def: InstanceDef,
    chat: Arc<ChatService>,
    service: Arc<DelegationService>,
    fake: Arc<Mutex<FakeState>>,
    delegation_tx: mpsc::Sender<Message>,
    delegation_rx: Option<mpsc::Receiver<Message>>,
    chat_tx: mpsc::UnboundedSender<Message>,
    chat_rx: mpsc::UnboundedReceiver<Message>,
}

impl CleanupHarness {
    async fn new(
        policy: ProcessLifecyclePolicy,
        tool_id: &str,
        channel_capacity: usize,
        drop_rx: bool,
    ) -> Self {
        let work = TempDir::new().unwrap();
        let state_dir = state_dir(&work, "state-cleanup");
        let project = project_dir(&work);
        let account = account();
        let caps = capability(policy);
        let fake = Arc::new(Mutex::new(FakeState {
            probe_capabilities: Some(caps.clone()),
            ..FakeState::default()
        }));
        let factory = Arc::new(FakeFactory::with_tool_id(
            policy,
            Arc::clone(&fake),
            tool_id,
        ));
        let registry = build_registry(factory);
        let root = work.path().join("instance-root");
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        let def = InstanceDef {
            id: INSTANCE.into(),
            tool: tool_id.into(),
            binary: work.path().join("fake-binary"),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            root,
            allowed_directories: vec![project.clone()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(account.clone()),
        };
        let chat = Arc::new(
            ChatService::new(ENVIRONMENT, account.clone(), vec![def.clone()], &state_dir)
                .unwrap()
                .with_adapter_registry(registry),
        );
        let (chat_tx, chat_rx) = mpsc::unbounded_channel();
        chat.attach_outbound_with_server_generation(chat_tx.clone(), Some(SERVER_GEN));
        chat.set_instance_adapter_capabilities(INSTANCE, caps);
        let (delegation_tx, delegation_rx) = mpsc::channel(channel_capacity);
        let delegation_rx = if drop_rx {
            drop(delegation_rx);
            None
        } else {
            Some(delegation_rx)
        };
        let service = Arc::new(DelegationService::new(
            Arc::clone(&chat),
            Some(SERVER_GEN),
            delegation_tx.clone(),
        ));
        Self {
            _work: work,
            state_dir,
            project,
            account,
            def,
            chat,
            service,
            fake,
            delegation_tx,
            delegation_rx,
            chat_tx,
            chat_rx,
        }
    }

    fn submit(
        &self,
        delegation_id: &str,
        child_request_id: &str,
        child_session_id: &str,
        task_text: &str,
    ) -> DelegationSubmit {
        DelegationSubmit {
            manual_interactions: false,
            message_type: "delegation_submit".into(),
            delegation_id: delegation_id.into(),
            child_request_id: child_request_id.into(),
            child_session_id: child_session_id.into(),
            parent_session_id: PSESSION.into(),
            environment_id: ENVIRONMENT.into(),
            instance_id: INSTANCE.into(),
            directory: self.project.to_string_lossy().into_owned(),
            expected_system_account: self.account.clone(),
            connection_generation: SERVER_GEN,
            allow_create_session: true,
            provider_id: "fake-provider".into(),
            model_id: "fake-model-1".into(),
            variant: "default".into(),
            task_text: task_text.into(),
            references: Vec::new(),
        }
    }
}

fn codex_child_session_dir(def: &InstanceDef, child_session_id: &str) -> PathBuf {
    let base = std::fs::canonicalize(&def.root).unwrap();
    let mut hasher = Sha256::new();
    hasher.update(b"clowder-codex-chat-session-v1\0");
    hasher.update(def.id.as_bytes());
    hasher.update(b"\0");
    hasher.update(child_session_id.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    base.join("sessions")
        .join(format!("session-{}", &hex[..32]))
}

async fn wait_for(timeout: Duration, mut condition: impl FnMut() -> bool, what: &str) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn recv_chat_frame(
    rx: &mut mpsc::UnboundedReceiver<Message>,
    mut matches: impl FnMut(&Value) -> bool,
) -> Value {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("chat frame timeout")
            .expect("chat channel closed");
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(text.as_str()).unwrap();
        if matches(&value) {
            return value;
        }
    }
}

async fn ordinary_chat_completes(h: &mut CleanupHarness, request_id: &str, session_id: &str) {
    let expected_open = h.fake.lock().unwrap().open_count + 1;
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: request_id.into(),
        session_id: session_id.into(),
        environment_id: ENVIRONMENT.into(),
        instance_id: INSTANCE.into(),
        directory: h.project.to_string_lossy().into_owned(),
        expected_system_account: Some(h.account.clone()),
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "default".into(),
        text: "ordinary chat unaffected".into(),
        references: Vec::new(),
    };
    h.chat.spawn_submit(submit, h.chat_tx.clone());
    let ack = recv_chat_frame(&mut h.chat_rx, |frame| {
        frame["type"] == json!("chat_ack") && frame["request_id"] == json!(request_id)
    })
    .await;
    assert_eq!(ack["ok"], json!(true), "ordinary chat ack: {ack}");
    wait_for(
        Duration::from_secs(5),
        || h.fake.lock().unwrap().open_count >= expected_open,
        "ordinary chat open_turn",
    )
    .await;
    let (sender, native_session_id) = {
        let state = h.fake.lock().unwrap();
        (
            state.turn_senders.last().cloned().expect("ordinary turn"),
            state
                .opened_turns
                .last()
                .expect("ordinary open")
                .native_session_id
                .clone(),
        )
    };
    sender
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: native_session_id,
        }))
        .unwrap();
    let terminal = recv_chat_frame(&mut h.chat_rx, |frame| {
        frame["type"] == json!("chat_event")
            && frame["request_id"] == json!(request_id)
            && frame["event"]["kind"] == json!("terminal")
    })
    .await;
    assert_eq!(terminal["event"]["status"], json!("succeeded"));
}

#[tokio::test]
async fn rollback_ownership_pending_insert_failure_preserves_active_session() {
    assert_pending_insert_failure_preserves_session(false).await;
}

#[tokio::test]
async fn rollback_ownership_pending_insert_failure_preserves_completed_session() {
    assert_pending_insert_failure_preserves_session(true).await;
}

async fn assert_pending_insert_failure_preserves_session(completed: bool) {
    let mut h = CleanupHarness::new(ProcessLifecyclePolicy::PerSession, TOOL_CODEX, 8, false).await;
    let mut rx = h.delegation_rx.take().unwrap();
    h.service
        .spawn_submit(h.submit(DLG_A, CREQ_A, CSES_A, "first child"));
    assert_eq!(
        recv_type(&mut rx, DELEGATION_SUBMIT_ACK_TYPE).await["ok"],
        true
    );
    assert_eq!(
        recv_type(&mut rx, "delegation_event").await["event"]["kind"],
        "status"
    );
    wait_for(
        Duration::from_secs(5),
        || h.fake.lock().unwrap().open_count == 1,
        "first turn",
    )
    .await;

    let (sender, native_id) = {
        let st = h.fake.lock().unwrap();
        (
            st.turn_senders[0].clone(),
            st.opened_turns[0].native_session_id.clone(),
        )
    };
    if completed {
        sender
            .send(Ok(AdapterEvent::ExecutionSucceeded {
                session_id: native_id.clone(),
            }))
            .unwrap();
        assert_eq!(
            recv_type(&mut rx, "delegation_event").await["event"]["state"],
            "succeeded"
        );
    }
    let marker = codex_child_session_dir(&h.def, CSES_A).join("history");
    std::fs::write(&marker, b"existing history").unwrap();
    let shutdowns_before = h.fake.lock().unwrap().shutdown_count;
    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER fail_pending_insert BEFORE INSERT ON chat_requests
         WHEN NEW.request_id = '{CREQ_B}'
         BEGIN SELECT RAISE(ABORT, 'injected_pending_insert_error'); END;"
    ))
    .unwrap();

    h.service
        .handle_submit(h.submit(DLG_B, CREQ_B, CSES_A, "second child"))
        .await;

    assert_eq!(
        failure_ack_error(&recv_type(&mut rx, DELEGATION_SUBMIT_ACK_TYPE).await),
        "query_failed"
    );
    let rows: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM chat_requests WHERE request_id = ?1",
            [CREQ_B],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(h.service.active_child_count(), usize::from(!completed));
    let (launches, adopts, shutdowns) = {
        let st = h.fake.lock().unwrap();
        (st.launch_count, st.adopt_count, st.shutdown_count)
    };
    assert_eq!((launches, adopts), (1, 0));
    assert_eq!((shutdowns - shutdowns_before, marker.exists()), (0, true));
    assert_eq!(std::fs::read(&marker).unwrap(), b"existing history");
    if !completed {
        sender
            .send(Ok(AdapterEvent::ExecutionSucceeded {
                session_id: native_id,
            }))
            .unwrap();
        assert_eq!(
            recv_type(&mut rx, "delegation_event").await["event"]["state"],
            "succeeded"
        );
    }
    h.service.disconnect().await;
    h.chat.shutdown().await;
}

#[tokio::test]
async fn rollback_ownership_failed_accept_keeps_preexisting_codex_directory_without_mapping() {
    let h = CleanupHarness::new(ProcessLifecyclePolicy::PerSession, TOOL_CODEX, 1, true).await;
    let directory = codex_child_session_dir(&h.def, CSES_A);
    std::fs::create_dir_all(&directory).unwrap();
    let history = directory.join("history");
    std::fs::write(&history, b"existing history").unwrap();

    h.service
        .handle_submit(h.submit(DLG_A, CREQ_A, CSES_A, "reopen existing directory"))
        .await;

    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    let (status, mappings): (String, i64) = db.query_row(
        "SELECT status, (SELECT COUNT(*) FROM chat_sessions) FROM chat_requests WHERE request_id = ?1",
        [CREQ_A],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!((status.as_str(), mappings), ("failed", 0));
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            (
                st.launch_count,
                st.create_count,
                st.open_count,
                st.shutdown_count
            ),
            (1, 1, 0, 1)
        );
    }
    assert_eq!(std::fs::read(&history).unwrap(), b"existing history");
    h.chat.shutdown().await;
    assert_eq!(h.fake.lock().unwrap().shutdown_count, 1);
}

#[tokio::test]
async fn rollback_ownership_failed_accept_preserves_adapter_adopted_from_active_session() {
    let mut h = CleanupHarness::new(ProcessLifecyclePolicy::PerSession, TOOL_CODEX, 8, false).await;
    let mut rx = h.delegation_rx.take().unwrap();
    h.service
        .spawn_submit(h.submit(DLG_A, CREQ_A, CSES_A, "first child"));
    assert_eq!(
        recv_type(&mut rx, DELEGATION_SUBMIT_ACK_TYPE).await["ok"],
        true
    );
    assert_eq!(
        recv_type(&mut rx, "delegation_event").await["event"]["kind"],
        "status"
    );
    wait_for(
        Duration::from_secs(5),
        || h.fake.lock().unwrap().open_count == 1,
        "first turn",
    )
    .await;

    let (tx, closed_rx) = mpsc::channel(1);
    drop(closed_rx);
    let second = Arc::new(DelegationService::new(
        Arc::clone(&h.chat),
        Some(SERVER_GEN),
        tx,
    ));
    let mut submit = h.submit(DLG_B, CREQ_B, CSES_A, "adopt first session");
    submit.allow_create_session = false;
    second.handle_submit(submit).await;

    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    let (status, mappings): (String, i64) = db.query_row(
        "SELECT status, (SELECT COUNT(*) FROM chat_sessions) FROM chat_requests WHERE request_id = ?1",
        [CREQ_B],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!((status.as_str(), mappings), ("failed", 1));
    assert_eq!(h.service.active_child_count(), 1);
    let (sender, native_id) = {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            (
                st.launch_count,
                st.adopt_count,
                st.open_count,
                st.shutdown_count
            ),
            (1, 1, 1, 0)
        );
        (
            st.turn_senders[0].clone(),
            st.opened_turns[0].native_session_id.clone(),
        )
    };
    assert!(
        codex_child_session_dir(&h.def, CSES_A)
            .join("child.tmp")
            .is_file()
    );
    sender
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: native_id,
        }))
        .unwrap();
    assert_eq!(
        recv_type(&mut rx, "delegation_event").await["event"]["state"],
        "succeeded"
    );
    h.service.disconnect().await;
    h.chat.shutdown().await;
}

#[tokio::test]
async fn rollback_ownership_failed_accept_reaps_new_adapter_for_completed_session() {
    let mut h = CleanupHarness::new(ProcessLifecyclePolicy::PerSession, TOOL_CODEX, 8, false).await;
    let mut rx = h.delegation_rx.take().unwrap();
    h.service
        .spawn_submit(h.submit(DLG_A, CREQ_A, CSES_A, "first child"));
    assert_eq!(
        recv_type(&mut rx, DELEGATION_SUBMIT_ACK_TYPE).await["ok"],
        true
    );
    assert_eq!(
        recv_type(&mut rx, "delegation_event").await["event"]["kind"],
        "status"
    );
    wait_for(
        Duration::from_secs(5),
        || h.fake.lock().unwrap().open_count == 1,
        "first turn",
    )
    .await;
    let (sender, native_id) = {
        let st = h.fake.lock().unwrap();
        (
            st.turn_senders[0].clone(),
            st.opened_turns[0].native_session_id.clone(),
        )
    };
    sender
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: native_id,
        }))
        .unwrap();
    assert_eq!(
        recv_type(&mut rx, "delegation_event").await["event"]["state"],
        "succeeded"
    );
    h.service.disconnect().await;
    assert_eq!(h.fake.lock().unwrap().shutdown_count, 1);
    let marker = codex_child_session_dir(&h.def, CSES_A).join("child.tmp");

    let (tx, closed_rx) = mpsc::channel(1);
    drop(closed_rx);
    let second = Arc::new(DelegationService::new(
        Arc::clone(&h.chat),
        Some(SERVER_GEN),
        tx,
    ));
    let mut submit = h.submit(DLG_B, CREQ_B, CSES_A, "resume completed child");
    submit.allow_create_session = false;
    second.handle_submit(submit).await;

    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            (
                st.launch_count,
                st.adopt_count,
                st.open_count,
                st.shutdown_count
            ),
            (2, 1, 1, 2)
        );
    }
    assert_eq!(std::fs::read(&marker).unwrap(), b"temp");
    h.chat.shutdown().await;
    assert_eq!(h.fake.lock().unwrap().shutdown_count, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_write_lock_ack_failure_survives_disconnect() {
    assert_write_lock_rollback_survives_disconnect(false).await;
}

#[tokio::test]
async fn rollback_write_lock_status_failure_survives_disconnect() {
    assert_write_lock_rollback_survives_disconnect(true).await;
}

async fn assert_write_lock_rollback_survives_disconnect(status_blocked: bool) {
    let mut h = CleanupHarness::new(ProcessLifecyclePolicy::PerSession, TOOL_CODEX, 1, false).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    h.fake.lock().unwrap().shutdown_gate = Some(Arc::clone(&gate));
    if !status_blocked {
        h.delegation_tx
            .try_send(Message::Text("backpressure-filler".into()))
            .unwrap();
    }
    h.service
        .spawn_submit(h.submit(DLG_A, CREQ_A, CSES_A, "write-locked rollback"));
    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    let request_status = || {
        db.query_row(
            "SELECT status FROM chat_requests WHERE request_id = ?1",
            [CREQ_A],
            |row| row.get::<_, String>(0),
        )
        .ok()
    };
    wait_for(
        Duration::from_secs(5),
        || {
            request_status().as_deref() == Some("accepted")
                && h.service.active_child_count() == 1
                && (h.service.pending_outbox_len() == 1) == status_blocked
        },
        "accepted child blocked on the bounded channel",
    )
    .await;
    assert_eq!(h.delegation_tx.capacity(), 0);
    let directory = codex_child_session_dir(&h.def, CSES_A);
    assert!(directory.join("child.tmp").is_file());

    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    drop(h.delegation_rx.take());
    let disconnected_at = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(7), h.service.disconnect())
        .await
        .expect("disconnect remains bounded while SQLite and shutdown are blocked");
    eprintln!(
        "write-lock disconnect returned in {:?}",
        disconnected_at.elapsed()
    );
    assert_eq!(request_status().as_deref(), Some("accepted"));
    assert_eq!(h.fake.lock().unwrap().shutdown_count, 0);
    wait_for(
        Duration::from_secs(2),
        || h.service.last_local_diagnostic() == Some("accept_rollback_failed"),
        "persistence diagnostic before releasing async shutdown",
    )
    .await;
    db.execute_batch("ROLLBACK").unwrap();

    let stop = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(stop.outcome, clowder_protocol::StopOutcome::NotActive);
    assert!(!h.service.is_connected());
    assert_eq!(h.service.active_child_count(), 0);
    assert_eq!(h.service.pending_outbox_len(), 0);
    let chat = Arc::clone(&h.chat);
    let mut shutdown = tokio::spawn(async move { chat.shutdown().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut shutdown)
            .await
            .is_err(),
        "terminal shutdown must wait for the handed-off rollback"
    );
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(2), shutdown)
        .await
        .expect("owned adapter shutdown after disconnect")
        .unwrap();
    assert!(
        !directory.exists(),
        "rollback must remove its Codex directory"
    );
    let st = h.fake.lock().unwrap();
    assert_eq!(
        (
            st.launch_count,
            st.open_count,
            st.interrupt_count,
            st.shutdown_count
        ),
        (1, 0, 0, 1)
    );
}

const FAIL_ACCEPT_ROLLBACK_TRIGGER: &str = "CREATE TRIGGER fail_accept_rollback
    BEFORE UPDATE ON chat_requests WHEN NEW.status = 'failed'
    BEGIN SELECT RAISE(ABORT, 'injected_sqlite_error'); END;";

#[tokio::test]
async fn fail_accepted_child_still_tears_down_persession_adapter_and_records_diagnostic_on_sqlite_failure()
 {
    assert_ack_rollback_sqlite_failure(
        ProcessLifecyclePolicy::PerSession,
        FAIL_ACCEPT_ROLLBACK_TRIGGER,
    )
    .await;
}

#[tokio::test]
async fn fail_accepted_child_reports_ignored_sqlite_update() {
    assert_ack_rollback_sqlite_failure(
        ProcessLifecyclePolicy::PerSession,
        "CREATE TRIGGER ignore_accept_rollback BEFORE UPDATE ON chat_requests
         WHEN NEW.status = 'failed' BEGIN SELECT RAISE(IGNORE); END;",
    )
    .await;
}

#[tokio::test]
async fn fail_accepted_child_keeps_shared_adapter_on_sqlite_failure() {
    assert_ack_rollback_sqlite_failure(
        ProcessLifecyclePolicy::LongLivedShared,
        FAIL_ACCEPT_ROLLBACK_TRIGGER,
    )
    .await;
}

#[tokio::test]
async fn fail_accepted_child_uses_acquired_resources_when_request_row_cannot_be_read() {
    // SQLite accepts the BLOB in this TEXT column, so acceptance commits but
    // rusqlite cannot decode the request row for rollback.
    assert_ack_rollback_sqlite_failure(
        ProcessLifecyclePolicy::PerSession,
        "CREATE TRIGGER fail_accept_rollback_read AFTER UPDATE OF status ON chat_requests
         WHEN NEW.status = 'accepted'
         BEGIN UPDATE chat_requests SET text = X'FF' WHERE request_id = NEW.request_id; END;",
    )
    .await;
}

async fn assert_ack_rollback_sqlite_failure(policy: ProcessLifecyclePolicy, trigger: &str) {
    let h = CleanupHarness::new(policy, TOOL_CODEX, 64, true).await;
    let codex_dir = codex_child_session_dir(&h.def, CSES_A);
    if policy == ProcessLifecyclePolicy::LongLivedShared {
        std::fs::create_dir_all(&codex_dir).unwrap();
    }
    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    db.execute_batch(trigger).unwrap();

    // The receiver is already dropped. Acceptance commits before the ACK fails.
    h.service
        .handle_submit(h.submit(DLG_A, CREQ_A, CSES_A, "ack rollback SQLite failure"))
        .await;

    let status: String = db
        .query_row(
            "SELECT status FROM chat_requests WHERE request_id = ?1",
            [CREQ_A],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "accepted", "the injection must prevent rollback");
    assert!(!h.service.is_connected());
    let stop = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(stop.outcome, clowder_protocol::StopOutcome::NotActive);
    assert_eq!(h.service.active_child_count(), 0);
    assert_eq!(h.service.pending_outbox_len(), 0);

    let per_session = policy == ProcessLifecyclePolicy::PerSession;
    {
        let st = h.fake.lock().unwrap();
        assert_eq!((st.create_count, st.launch_count, st.open_count), (1, 1, 0));
        assert_eq!(st.shutdown_count, usize::from(per_session));
    }
    assert_eq!(codex_dir.exists(), !per_session);
    assert_eq!(
        h.service.last_local_diagnostic(),
        Some("accept_rollback_failed")
    );

    // Full shutdown calls shutdown on every cached adapter. A total of one
    // proves the PerSession adapter was evicted and the shared one was kept.
    h.chat.shutdown().await;
    assert_eq!(h.fake.lock().unwrap().shutdown_count, 1);
}

#[tokio::test]
async fn delegation_ack_outbound_failure_after_accept_cleans_per_session_resources() {
    let policy = ProcessLifecyclePolicy::PerSession;
    let mut h = CleanupHarness::new(policy, TOOL_CODEX, 64, true).await;
    let codex_dir = codex_child_session_dir(&h.def, CSES_A);
    // A first Codex launch can create the instance root itself.
    std::fs::remove_dir(h.def.root.join("sessions")).unwrap();
    std::fs::remove_dir(&h.def.root).unwrap();
    let submit = h.submit(DLG_A, CREQ_A, CSES_A, "ack channel closed");
    // Receiver is already dropped: the success ACK outbound fails after the
    // request row has been committed as accepted.
    h.service.handle_submit(submit.clone()).await;
    assert!(!h.service.is_connected());
    assert_eq!(h.service.active_child_count(), 0);
    assert_eq!(h.service.pending_outbox_len(), 0);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.create_count, 1);
        assert_eq!(st.launch_count, 1);
        assert_eq!(
            st.open_count, 0,
            "must not enter open_turn after ACK failure"
        );
        assert_eq!(
            st.shutdown_count, 1,
            "PerSession child adapter must be detached and shut down"
        );
    }
    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    let (status, error): (String, Option<String>) = db
        .query_row(
            "SELECT status, error FROM chat_requests WHERE request_id = ?1",
            [CREQ_A],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(error.as_deref(), Some("query_failed"));
    let session_rows: i64 = db
        .query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(session_rows, 0, "newly created mapping rolled back");
    assert!(
        !codex_dir.exists(),
        "isolated Codex child directory must be cleaned"
    );
    drop(db);

    // No second success ACK/replay: a fresh service returns conflict and never
    // re-executes the failed child.
    let (tx2, mut rx2) = mpsc::channel(64);
    let fresh = Arc::new(DelegationService::new(
        Arc::clone(&h.chat),
        Some(SERVER_GEN),
        tx2,
    ));
    fresh.handle_submit(submit).await;
    let conflict = recv_type(&mut rx2, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&conflict), "request_key_conflict");
    assert!(no_more_frames_within(&mut rx2, Duration::from_millis(80)).await);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!((st.create_count, st.launch_count, st.open_count), (1, 1, 0));
    }

    // Locks/session mapping are released: a subsequent child reusing the same
    // child_session_id is accepted and completes.
    let expected_open = h.fake.lock().unwrap().open_count + 1;
    fresh.spawn_submit(h.submit(DLG_B, CREQ_B, CSES_A, "next child after cleanup"));
    let ack = recv_type(&mut rx2, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(ack["ok"], json!(true), "ack={ack}");
    let status_frame = recv_type(&mut rx2, "delegation_event").await;
    assert_eq!(status_frame["daemon_seq"], json!(1));
    assert_eq!(status_frame["event"]["kind"], json!("status"));
    wait_for(
        Duration::from_secs(5),
        || h.fake.lock().unwrap().open_count >= expected_open,
        "subsequent child open_turn",
    )
    .await;
    let (sender, native_session_id) = {
        let st = h.fake.lock().unwrap();
        (
            st.turn_senders.last().cloned().expect("subsequent turn"),
            st.opened_turns.last().unwrap().native_session_id.clone(),
        )
    };
    sender
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: native_session_id,
        }))
        .unwrap();
    let terminal = recv_type(&mut rx2, "delegation_event").await;
    assert_eq!(terminal["event"]["kind"], json!("terminal"));
    assert_eq!(terminal["event"]["state"], json!("succeeded"));
    assert_eq!(fresh.active_child_count(), 0);

    // Ordinary chat still works on the same ChatService.
    ordinary_chat_completes(&mut h, "req_ordinary_ack1", "ses_chat_ordinary1").await;
    fresh.disconnect().await;
    h.chat.shutdown().await;
}

#[tokio::test]
async fn delegation_status_outbound_failure_after_accept_cleans_shared_and_preserves_chat() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = CleanupHarness::new(policy, TOOL, 1, false).await;
    let submit = h.submit(DLG_A, CREQ_A, CSES_A, "status send failure");
    let tx = h.delegation_tx.clone();
    h.service.spawn_submit(submit.clone());
    // Capacity 1 with a held-in-place receiver: the ACK fills the buffer and
    // the following Status send blocks; dropping the receiver makes it fail
    // deterministically without any timing race.
    wait_for(
        Duration::from_secs(5),
        || tx.capacity() == 0,
        "success ACK buffered",
    )
    .await;
    let buffered = h
        .delegation_rx
        .as_mut()
        .unwrap()
        .try_recv()
        .expect("buffered ACK");
    let ack: Value = match buffered {
        Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        other => panic!("unexpected buffered frame: {other:?}"),
    };
    assert_eq!(ack["type"], json!(DELEGATION_SUBMIT_ACK_TYPE));
    assert_eq!(ack["ok"], json!(true));
    assert_eq!(ack["supports_delegation"], json!(true));
    drop(h.delegation_rx.take());
    wait_for(
        Duration::from_secs(5),
        || {
            !h.service.is_connected()
                && h.service.active_child_count() == 0
                && h.service.pending_outbox_len() == 0
        },
        "status send failure cleanup",
    )
    .await;
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.create_count, 1);
        assert_eq!(st.launch_count, 1);
        assert_eq!(st.open_count, 0);
        assert_eq!(
            st.shutdown_count, 0,
            "LongLivedShared adapter must never be shut down by a child failure"
        );
        assert_eq!(st.interrupt_count, 0);
    }
    let db = rusqlite::Connection::open(h.state_dir.join("chat.sqlite")).unwrap();
    let (status, error): (String, Option<String>) = db
        .query_row(
            "SELECT status, error FROM chat_requests WHERE request_id = ?1",
            [CREQ_A],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(error.as_deref(), Some("query_failed"));
    let session_rows: i64 = db
        .query_row("SELECT COUNT(*) FROM chat_sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(session_rows, 0, "newly created mapping rolled back");
    drop(db);

    // No second ACK: only the single pre-failure success ACK was observed, and
    // a fresh service replay is a deterministic conflict with zero execution.
    let (tx2, mut rx2) = mpsc::channel(64);
    let fresh = Arc::new(DelegationService::new(
        Arc::clone(&h.chat),
        Some(SERVER_GEN),
        tx2,
    ));
    fresh.handle_submit(submit).await;
    let conflict = recv_type(&mut rx2, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(failure_ack_error(&conflict), "request_key_conflict");
    assert!(no_more_frames_within(&mut rx2, Duration::from_millis(80)).await);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!((st.create_count, st.launch_count, st.open_count), (1, 1, 0));
        assert_eq!(st.shutdown_count, 0);
    }

    // A subsequent child reusing the same child_session_id is accepted on the
    // same shared adapter (no lock leak, shared process survives).
    let expected_open = h.fake.lock().unwrap().open_count + 1;
    fresh.spawn_submit(h.submit(DLG_B, CREQ_B, CSES_A, "next shared child"));
    let ack = recv_type(&mut rx2, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(ack["ok"], json!(true), "ack={ack}");
    let status_frame = recv_type(&mut rx2, "delegation_event").await;
    assert_eq!(status_frame["daemon_seq"], json!(1));
    assert_eq!(status_frame["event"]["kind"], json!("status"));
    wait_for(
        Duration::from_secs(5),
        || h.fake.lock().unwrap().open_count >= expected_open,
        "subsequent shared child open_turn",
    )
    .await;
    let (sender, native_session_id) = {
        let st = h.fake.lock().unwrap();
        (
            st.turn_senders.last().cloned().expect("subsequent turn"),
            st.opened_turns.last().unwrap().native_session_id.clone(),
        )
    };
    sender
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: native_session_id,
        }))
        .unwrap();
    let terminal = recv_type(&mut rx2, "delegation_event").await;
    assert_eq!(terminal["event"]["kind"], json!("terminal"));
    assert_eq!(terminal["event"]["state"], json!("succeeded"));
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.launch_count, 1, "shared adapter reused without relaunch");
        assert_eq!(st.shutdown_count, 0, "shared adapter never shut down");
    }

    // Ordinary chat still works and reuses the same shared adapter.
    ordinary_chat_completes(&mut h, "req_ordinary_st1", "ses_chat_ordinary_st1").await;
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.launch_count, 1);
        assert_eq!(st.shutdown_count, 0);
    }
    fresh.disconnect().await;
    h.chat.shutdown().await;
}

#[tokio::test]
async fn delegation_submit_fingerprint_conflicts_on_any_canonical_field_difference() {
    let policy = ProcessLifecyclePolicy::LongLivedShared;
    let mut h = Harness::new(policy, capability(policy)).await;
    let original = make_submit(&h, DLG_A, CREQ_A, CSES_A, "fingerprint base", Vec::new());
    let sender = accept_child(&mut h, original.clone()).await;
    let counts_before = {
        let st = h.fake.lock().unwrap();
        (st.create_count, st.adopt_count, st.open_count)
    };
    let mut variants: Vec<(&str, DelegationSubmit)> = Vec::new();
    let mut changed = original.clone();
    changed.delegation_id = DLG_B.into();
    variants.push(("delegation_id", changed));
    let mut changed = original.clone();
    changed.child_session_id = CSES_B.into();
    variants.push(("child_session_id", changed));
    let mut changed = original.clone();
    changed.parent_session_id = "ses_parent1123456789abcdef01".into();
    variants.push(("parent_session_id", changed));
    let mut changed = original.clone();
    changed.instance_id = "missing-instance".into();
    variants.push(("instance_id", changed));
    let mut changed = original.clone();
    changed.directory = h
        .work
        .path()
        .join("other-dir")
        .to_string_lossy()
        .into_owned();
    variants.push(("directory", changed));
    let mut changed = original.clone();
    changed.provider_id = "other-provider".into();
    variants.push(("provider_id", changed));
    let mut changed = original.clone();
    changed.model_id = "other-model".into();
    variants.push(("model_id", changed));
    let mut changed = original.clone();
    changed.variant = "high".into();
    variants.push(("variant", changed));
    let mut changed = original.clone();
    changed.allow_create_session = false;
    variants.push(("allow_create_session", changed));
    let mut changed = original.clone();
    changed.task_text = "different task text".into();
    variants.push(("task_text", changed));
    let mut changed = original.clone();
    changed.references = vec![make_ref("src/a.rs", &"a".repeat(64), &h)];
    variants.push(("references", changed));
    for (field, submit) in variants {
        h.service.handle_submit(submit).await;
        let ack = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
        assert_eq!(
            failure_ack_error(&ack),
            "request_key_conflict",
            "fingerprint must detect changed {field}"
        );
        let counts = {
            let st = h.fake.lock().unwrap();
            (st.create_count, st.adopt_count, st.open_count)
        };
        assert_eq!(counts, counts_before, "changed {field} must not re-execute");
    }
    // Same payload still replays the original success ACK with zero execution.
    h.service.handle_submit(original).await;
    let replay = recv_type(&mut h.delegation_rx, DELEGATION_SUBMIT_ACK_TYPE).await;
    assert_eq!(replay["ok"], json!(true));
    finish_child_success(&mut h, &sender).await;
    h.service.disconnect().await;
}

// ---------------------------------------------------------------------------
// Connection-level strict framing / liveness tests (#104 review round 2, BLOCKER 2)
// Uses a real isolated clowder-daemon connect process + local TLS WSS stub to
// exercise the production connection loop without adding production backdoors.
// ---------------------------------------------------------------------------

mod wss_connection_tests {
    use super::*;
    use axum::Router;
    use axum::extract::State;
    use axum::extract::ws::{Message as AxumMessage, WebSocket, WebSocketUpgrade};
    use axum::response::Response;
    use axum::routing::get;
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa,
        KeyPair, KeyUsagePurpose,
    };
    use std::net::SocketAddr;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use tokio::sync::broadcast;

    const GENERATION: u64 = 7;
    const ENVIRONMENT: &str = "env_delegation_wss";
    const CREDENTIAL: &str = "daemon-credential-0123456789abcdef0123456789abcdef";

    #[derive(Clone)]
    enum Control {
        Text(String),
        Binary(Vec<u8>),
    }

    struct StubState {
        environment_id: String,
        connection_generation: u64,
        ws_connections: AtomicUsize,
        ws_subscribed: AtomicUsize,
        outbound: Mutex<Vec<Value>>,
        control: broadcast::Sender<Control>,
    }

    struct TestServer {
        addr: SocketAddr,
        ca_path: PathBuf,
        state: Arc<StubState>,
        task: tokio::task::JoinHandle<()>,
    }

    impl TestServer {
        async fn start(dir: &Path) -> Self {
            let (ca_pem, cert_pem, key_pem) = generate_server_cert(&["127.0.0.1"]);
            let cert_path = dir.join("wss-test-cert.pem");
            let key_path = dir.join("wss-test-key.pem");
            let ca_path = dir.join("wss-test-ca.pem");
            std::fs::write(&cert_path, cert_pem).unwrap();
            std::fs::write(&key_path, key_pem).unwrap();
            std::fs::write(&ca_path, &ca_pem).unwrap();
            let (control, _) = broadcast::channel(64);
            let state = Arc::new(StubState {
                environment_id: ENVIRONMENT.into(),
                connection_generation: GENERATION,
                ws_connections: AtomicUsize::new(0),
                ws_subscribed: AtomicUsize::new(0),
                outbound: Mutex::new(Vec::new()),
                control,
            });
            let app = Router::new()
                .route("/api/daemon/ws", get(ws_upgrade))
                .with_state(Arc::clone(&state));
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert_path, &key_path)
                .await
                .unwrap();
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
                ca_path,
                state,
                task,
            }
        }

        fn url(&self) -> String {
            format!("https://{}", self.addr)
        }
    }

    impl Drop for TestServer {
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

    async fn ws_upgrade(
        State(state): State<Arc<StubState>>,
        upgrade: WebSocketUpgrade,
    ) -> Response {
        upgrade.on_upgrade(move |socket| handle_socket(socket, state))
    }

    async fn handle_socket(mut socket: WebSocket, state: Arc<StubState>) {
        state.ws_connections.fetch_add(1, Ordering::SeqCst);
        let ready = json!({
            "type": "daemon_ready",
            "protocol": 1,
            "environment_id": state.environment_id,
            "connection_generation": state.connection_generation,
            "sync_required": false,
        });
        if socket
            .send(AxumMessage::Text(ready.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
        state.ws_subscribed.fetch_add(1, Ordering::SeqCst);
        let mut control = state.control.subscribe();
        loop {
            tokio::select! {
                event = control.recv() => match event {
                    Ok(Control::Text(text)) => {
                        if socket.send(AxumMessage::Text(text.into())).await.is_err() {
                            return;
                        }
                    }
                    Ok(Control::Binary(bytes)) => {
                        if socket.send(AxumMessage::Binary(bytes.into())).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                },
                incoming = socket.recv() => match incoming {
                    Some(Ok(AxumMessage::Text(text))) => {
                        if text.trim() == "ping" {
                            let pong = json!({ "type": "pong" }).to_string();
                            if socket
                                .send(AxumMessage::Text(pong.into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        } else if let Ok(value) = serde_json::from_str::<Value>(&text) {
                            state.outbound.lock().unwrap().push(value);
                        }
                    }
                    Some(Ok(AxumMessage::Close(_))) | None | Some(Err(_)) => return,
                    Some(Ok(_)) => {}
                }
            }
        }
    }

    fn write_identity(state_dir: &Path, server_url: &str, system_account: &str) -> PathBuf {
        std::fs::create_dir_all(state_dir).unwrap();
        std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = state_dir.join("identity.json");
        let body = json!({
            "server": server_url,
            "environment_id": ENVIRONMENT,
            "device_name": "delegation-wss-test",
            "system_account": system_account,
            "credential": CREDENTIAL,
        });
        std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    struct ChildProcessGuard(Option<Child>);

    impl ChildProcessGuard {
        fn stop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for ChildProcessGuard {
        fn drop(&mut self) {
            self.stop();
        }
    }

    #[test]
    fn wss_child_process_guard_kills_and_reaps_child_on_panic_unwind() {
        let child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let result = std::panic::catch_unwind(move || {
            let _guard = ChildProcessGuard(Some(child));
            panic!("exercise WSS child cleanup during unwind");
        });
        assert!(result.is_err());
        // SAFETY: Signal 0 only checks whether this child PID still exists.
        let exists = unsafe { libc::kill(pid, 0) };
        let errno = std::io::Error::last_os_error().raw_os_error();
        assert_eq!(exists, -1);
        assert_eq!(errno, Some(libc::ESRCH));
    }

    fn spawn_connect(server_url: &str, ca_path: &Path, state_dir: &Path) -> ChildProcessGuard {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_clowder-daemon"));
        for key in [
            "CLOWDER_DAEMON_STATE_DIR",
            "CLOWDER_DAEMON_CA_CERT",
            "CLOWDER_DAEMON_PROBE_TIMEOUT_SECS",
            "XDG_STATE_HOME",
            "CLOWDER_DAEMON_INSTANCES",
        ] {
            cmd.env_remove(key);
        }
        cmd.arg("connect")
            .arg("--server")
            .arg(server_url)
            .arg("--ca-cert")
            .arg(ca_path)
            .arg("--state-dir")
            .arg(state_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        ChildProcessGuard(Some(cmd.spawn().unwrap()))
    }

    fn valid_reference(account: &str, project: &str) -> Value {
        json!({
            "kind": "file",
            "path": "src/a.rs",
            "digest": "a".repeat(64),
            "binding": {
                "account": "owner",
                "session_id": PSESSION,
                "environment_id": ENVIRONMENT,
                "instance_id": INSTANCE,
                "system_account": account,
                "connection_generation": GENERATION,
                "root": project,
            },
            "diff_scope": null,
            "baseline": null,
        })
    }

    fn legal_submit(account: &str, project: &str) -> Value {
        json!({
            "type": "delegation_submit",
            "delegation_id": DLG_A,
            "child_request_id": CREQ_A,
            "child_session_id": CSES_A,
            "parent_session_id": PSESSION,
            "environment_id": ENVIRONMENT,
            "instance_id": "missing-instance",
            "directory": project,
            "expected_system_account": account,
            "connection_generation": GENERATION,
            "allow_create_session": true,
            "provider_id": "fake-provider",
            "model_id": "fake-model-1",
            "variant": "default",
            "task_text": "legal frame after malformed",
            "references": [],
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delegation_connection_malformed_or_unknown_submit_has_no_ack_no_side_effect() {
        let dir = TempDir::new().unwrap();
        let server = TestServer::start(dir.path()).await;
        let account = account();
        let state_dir = dir.path().join("wss-state");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(&project).unwrap();
        let project_str = project.to_string_lossy().into_owned();
        write_identity(&state_dir, &server.url(), &account);
        let mut child = spawn_connect(&server.url(), &server.ca_path, &state_dir);

        wait_for(
            Duration::from_secs(10),
            || server.state.ws_subscribed.load(Ordering::SeqCst) >= 1,
            "daemon WSS connection",
        )
        .await;

        let valid = legal_submit(&account, &project_str);
        let mut unknown_field = valid.clone();
        unknown_field["extra"] = json!(true);
        let mut invalid_enum = valid.clone();
        invalid_enum["references"] = json!([{
            "kind": "mystery",
            "path": "src/a.rs",
            "digest": "a".repeat(64),
            "binding": valid_reference(&account, &project_str)["binding"].clone(),
            "diff_scope": null,
            "baseline": null,
        }]);
        let mut nested_unknown = valid.clone();
        let mut nested_ref = valid_reference(&account, &project_str);
        nested_ref["binding"]["extra"] = json!(true);
        nested_unknown["references"] = json!([nested_ref]);
        let mut malformed_text_references = valid.clone();
        let mut bad_ref = valid_reference(&account, &project_str);
        bad_ref["extra_nested"] = json!(1);
        malformed_text_references["references"] = json!([bad_ref]);

        // Send every malformed/unknown/binary case on the same live connection.
        let _ = server
            .state
            .control
            .send(Control::Binary(vec![0xde, 0xad, 0xbe, 0xef]));
        for text in [
            "{not-json".to_owned(),
            String::new(),
            json!({"type": "delegation_mystery", "x": 1}).to_string(),
            unknown_field.to_string(),
            invalid_enum.to_string(),
            nested_unknown.to_string(),
            malformed_text_references.to_string(),
        ] {
            let _ = server.state.control.send(Control::Text(text));
        }

        // A legal ping frame after the malformed batch must get the normal pong
        // on the same connection; any malformed ACK would have arrived first.
        let _ = server.state.control.send(Control::Text("ping".into()));
        let expect =
            |outbound: &[Value]| outbound.len() == 1 && outbound[0]["type"] == json!("pong");
        wait_for(
            Duration::from_secs(10),
            || expect(&server.state.outbound.lock().unwrap()),
            "pong on same connection",
        )
        .await;
        assert_eq!(
            server.state.ws_connections.load(Ordering::SeqCst),
            1,
            "malformed frames within <=3 MiB must keep the same connection alive"
        );

        // A legal second-stage submit on the same connection proves dispatch
        // still works; it fails deterministically with zero adapter/SQLite work.
        let _ = server.state.control.send(Control::Text(valid.to_string()));
        wait_for(
            Duration::from_secs(10),
            || server.state.outbound.lock().unwrap().len() >= 2,
            "legal submit ACK on same connection",
        )
        .await;
        let outbound = server.state.outbound.lock().unwrap().clone();
        assert_eq!(outbound.len(), 2, "outbound frames: {outbound:?}");
        assert_eq!(outbound[0]["type"], json!("pong"));
        let ack = &outbound[1];
        assert_eq!(ack["type"], json!(DELEGATION_SUBMIT_ACK_TYPE));
        assert_eq!(ack["ok"], json!(false));
        assert_eq!(ack["error"], json!("target_unavailable"));
        assert_eq!(ack["interactions"], json!([]));
        assert_eq!(ack["supports_interrupt"], json!(false));
        assert!(
            !ack["supports_delegation"].as_bool().unwrap_or(false),
            "failure ACK must not advertise delegation support"
        );
        assert_eq!(ack["child_request_id"], json!(CREQ_A));
        assert!(
            !outbound
                .iter()
                .any(|frame| frame["type"] == json!("delegation_event")),
            "no child event/ACK side effects for malformed frames: {outbound:?}"
        );
        assert_eq!(server.state.ws_connections.load(Ordering::SeqCst), 1);

        // Zero SQLite side effects from malformed frames or the rejected submit.
        let db_path = state_dir.join("chat.sqlite");
        {
            let db = rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            for table in ["chat_requests", "chat_sessions", "chat_outbound_events"] {
                let count: i64 = db
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(count, 0, "{table} must have zero rows");
            }
        }

        // Whole frame > 3,149,824 B is closed at the transport layer and the
        // daemon reconnects; it is never treated as an alive wide-open frame.
        assert_eq!(DAEMON_WS_MAX_MESSAGE_BYTES, 3_149_824);
        let oversized =
            json!({"type": "delegation_submit", "padding": "x".repeat(DAEMON_WS_MAX_MESSAGE_BYTES)})
                .to_string();
        assert!(oversized.len() > DAEMON_WS_MAX_MESSAGE_BYTES);
        let _ = server.state.control.send(Control::Text(oversized));
        wait_for(
            Duration::from_secs(10),
            || server.state.ws_connections.load(Ordering::SeqCst) >= 2,
            "transport close and reconnect after >3 MiB frame",
        )
        .await;
        assert_eq!(
            server.state.outbound.lock().unwrap().len(),
            2,
            "oversized frame must not produce any ACK/event"
        );

        child.stop();
        // Re-check after process exit that no SQLite rows appeared later.
        let db = rusqlite::Connection::open(&db_path).unwrap();
        for table in ["chat_requests", "chat_sessions", "chat_outbound_events"] {
            let count: i64 = db
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table} must stay empty after shutdown");
        }
    }
}

// ============================================================================
// #114 (S5-3B) Daemon cancel lifecycle, concurrency, and RAII cleanup tests
// (#13, #14, #15, #26, #27)
// ============================================================================

fn make_cancel_frame(
    h: &Harness,
    cancel_id: &str,
    delegation_id: &str,
    child_request_id: &str,
    child_session_id: &str,
    scope: clowder_protocol::DelegationCancelScope,
) -> clowder_protocol::DelegationCancel {
    clowder_protocol::DelegationCancel {
        message_type: clowder_protocol::DELEGATION_CANCEL_TYPE.to_owned(),
        cancel_id: cancel_id.to_owned(),
        delegation_id: delegation_id.to_owned(),
        child_request_id: child_request_id.to_owned(),
        child_session_id: child_session_id.to_owned(),
        environment_id: ENVIRONMENT.to_owned(),
        connection_generation: h.server_gen.unwrap_or(SERVER_GEN),
        expected_system_account: h.account.clone(),
        scope,
    }
}

async fn recv_json_frame(rx: &mut mpsc::Receiver<Message>, label: &str) -> Value {
    let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
        .unwrap_or_else(|| panic!("channel closed waiting for {label}"));
    let Message::Text(text) = msg else {
        panic!("expected text frame for {label}, got {msg:?}");
    };
    serde_json::from_str(&text).unwrap()
}

async fn recv_cancel_ack(rx: &mut mpsc::Receiver<Message>, label: &str) -> CancelAckCapture {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut frames = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = tokio::time::timeout(remaining, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for cancel ack ({label})"))
            .unwrap_or_else(|| panic!("channel closed waiting for cancel ack ({label})"));
        let Message::Text(text) = msg else { continue };
        let val: Value = serde_json::from_str(&text).unwrap();
        frames.push(val.clone());
        if val["type"] == clowder_protocol::DELEGATION_CANCEL_ACK_TYPE {
            let ack: clowder_protocol::DelegationCancelAck = serde_json::from_value(val).unwrap();
            assert!(
                clowder_protocol::validate_delegation_cancel_ack(&ack),
                "emitted ack must satisfy protocol validator: {ack:?}"
            );
            return CancelAckCapture { ack, frames };
        }
    }
}

struct CancelAckCapture {
    ack: clowder_protocol::DelegationCancelAck,
    frames: Vec<Value>,
}

impl std::ops::Deref for CancelAckCapture {
    type Target = clowder_protocol::DelegationCancelAck;

    fn deref(&self) -> &Self::Target {
        &self.ack
    }
}

async fn collect_frames_for(rx: &mut mpsc::Receiver<Message>, duration: Duration) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + duration;
    let mut frames = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return frames;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(Message::Text(text))) => frames.push(serde_json::from_str(&text).unwrap()),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return frames,
        }
    }
}

fn terminal_frames(frames: &[Value], delegation_id: &str) -> Vec<DelegationEventFrame> {
    frames
        .iter()
        .filter(|frame| {
            frame["type"] == clowder_protocol::DELEGATION_EVENT_TYPE
                && frame["delegation_id"] == delegation_id
                && frame["event"]["kind"] == "terminal"
        })
        .map(event_frame)
        .collect()
}

fn assert_no_failed_terminals(frames: &[Value], delegation_id: &str, phase: &str) {
    for terminal in terminal_frames(frames, delegation_id) {
        if let DelegationEventData::Terminal {
            state: DelegationTerminalState::Failed,
            error_code,
            ..
        } = terminal.event
        {
            panic!(
                "{phase} emitted failed terminal for {delegation_id}, error_code={error_code:?}"
            );
        }
    }
}

async fn recv_terminal_event(
    rx: &mut mpsc::Receiver<Message>,
    delegation_id: &str,
) -> DelegationEventFrame {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for terminal delegation_event")
            .expect("channel closed waiting for terminal delegation_event");
        let Message::Text(text) = msg else { continue };
        let val: Value = serde_json::from_str(&text).unwrap();
        if val["type"] == clowder_protocol::DELEGATION_EVENT_TYPE {
            let frame: DelegationEventFrame = serde_json::from_value(val).unwrap();
            if frame.delegation_id == delegation_id
                && matches!(frame.event, DelegationEventData::Terminal { .. })
            {
                return frame;
            }
        }
    }
}

async fn wait_for_turn_sender(
    fake: &Arc<Mutex<FakeState>>,
    index: usize,
) -> mpsc::UnboundedSender<Result<AdapterEvent, AdapterError>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(tx) = fake.lock().unwrap().turn_senders.get(index).cloned() {
            return tx;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for fake turn sender #{index}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn daemon_delegation_cancel_child_and_tree_lifecycle_and_idempotency() {
    let mut h = Harness::new(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
    )
    .await;

    // 1. Submit child A and wait for active turn.
    let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "child A task", vec![]);
    h.service.spawn_submit(submit_a);
    let submit_ack = recv_json_frame(&mut h.delegation_rx, "submit_ack A").await;
    assert_eq!(submit_ack["type"], DELEGATION_SUBMIT_ACK_TYPE);
    assert_eq!(submit_ack["ok"], true);
    let turn_tx_a = wait_for_turn_sender(&h.fake, 0).await;

    // 2. Cancel(Child) -> Cancelling (never forged Cancelled) and exactly 1 adapter.interrupt.
    let cancel_a1 = make_cancel_frame(
        &h,
        "can_d13_a1_0123456789abcdef0",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Child,
    );
    h.service.spawn_cancel(cancel_a1);
    let ack_a1 = recv_cancel_ack(&mut h.delegation_rx, "cancel A1").await;
    assert!(ack_a1.ok);
    assert_eq!(ack_a1.cancel_id, "can_d13_a1_0123456789abcdef0");
    assert_eq!(
        ack_a1.outcome,
        clowder_protocol::DelegationCancelAckOutcome::Cancelling
    );
    assert_eq!(ack_a1.error, None);
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    // 3. Emit ExecutionInterrupted -> single authoritative Terminal(Cancelled).
    let native_sid_a = h.fake.lock().unwrap().opened_turns[0]
        .native_session_id
        .clone();
    turn_tx_a
        .send(Ok(AdapterEvent::ExecutionInterrupted {
            session_id: native_sid_a,
            reason: "user_cancelled".into(),
        }))
        .unwrap();
    let term_a = recv_terminal_event(&mut h.delegation_rx, DLG_A).await;
    match term_a.event {
        DelegationEventData::Terminal {
            state,
            error_code,
            summary,
        } => {
            assert_eq!(state, DelegationTerminalState::Cancelled);
            assert_eq!(error_code, None);
            assert_eq!(summary, None);
        }
        other => panic!("expected Terminal(Cancelled), got {other:?}"),
    }

    // 4. Subsequent Cancel(Tree) on already-cancelled child A -> Cancelled with 0 extra interrupts.
    let cancel_a2 = make_cancel_frame(
        &h,
        "can_d13_a2_0123456789abcdef0",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Tree,
    );
    h.service.spawn_cancel(cancel_a2);
    let ack_a2 = recv_cancel_ack(&mut h.delegation_rx, "cancel A2 post-terminal").await;
    assert!(ack_a2.ok);
    assert_eq!(
        ack_a2.outcome,
        clowder_protocol::DelegationCancelAckOutcome::Cancelled
    );
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    // 5. Submit child B, finish naturally with ExecutionSucceeded -> Cancel returns AlreadyTerminal.
    let submit_b = make_submit(&h, DLG_B, CREQ_B, CSES_B, "child B task", vec![]);
    h.service.spawn_submit(submit_b);
    let turn_tx_b = wait_for_turn_sender(&h.fake, 1).await;
    let native_sid_b = h.fake.lock().unwrap().opened_turns[1]
        .native_session_id
        .clone();
    turn_tx_b
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: native_sid_b,
        }))
        .unwrap();
    let term_b = recv_terminal_event(&mut h.delegation_rx, DLG_B).await;
    assert!(matches!(
        term_b.event,
        DelegationEventData::Terminal {
            state: DelegationTerminalState::Succeeded,
            ..
        }
    ));

    let cancel_b = make_cancel_frame(
        &h,
        "can_d13_b1_0123456789abcdef0",
        DLG_B,
        CREQ_B,
        CSES_B,
        clowder_protocol::DelegationCancelScope::Child,
    );
    h.service.spawn_cancel(cancel_b);
    let ack_b = recv_cancel_ack(&mut h.delegation_rx, "cancel B already terminal").await;
    assert!(ack_b.ok);
    assert_eq!(
        ack_b.outcome,
        clowder_protocol::DelegationCancelAckOutcome::AlreadyTerminal
    );
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    // 6. Unknown child_request_id -> NotFound.
    let cancel_unknown = make_cancel_frame(
        &h,
        "can_d13_unk_0123456789abcdef",
        "dlg_unknown0123456789abcdef0",
        "creq_unknown0123456789abcdef",
        "ses_unknown0123456789abcdef0",
        clowder_protocol::DelegationCancelScope::Child,
    );
    h.service.spawn_cancel(cancel_unknown);
    let ack_unk = recv_cancel_ack(&mut h.delegation_rx, "cancel unknown").await;
    assert!(ack_unk.ok);
    assert_eq!(
        ack_unk.outcome,
        clowder_protocol::DelegationCancelAckOutcome::NotFound
    );

    // 7. Disconnect -> zero replay, cancels after disconnect produce zero frames.
    h.service.disconnect().await;
    assert!(!h.service.is_connected());
    assert_eq!(h.service.pending_outbox_len(), 0);
    let cancel_after = make_cancel_frame(
        &h,
        "can_d13_disc_0123456789abcde",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Child,
    );
    h.service.spawn_cancel(cancel_after);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(h.delegation_rx.try_recv().is_err());
}

#[tokio::test]
async fn daemon_delegation_cancel_rejects_current_turn_and_stage2_mismatches() {
    // Stage 1 strict parse checks: current_turn, tree_node, unknown fields, zero gen -> Ignore.
    let base = json!({
        "type": clowder_protocol::DELEGATION_CANCEL_TYPE,
        "cancel_id": "can_d14_0123456789abcdef0123",
        "delegation_id": DLG_A,
        "child_request_id": CREQ_A,
        "child_session_id": CSES_A,
        "environment_id": ENVIRONMENT,
        "connection_generation": SERVER_GEN,
        "expected_system_account": account(),
        "scope": "child"
    });
    assert!(matches!(
        parse_delegation_inbound_text(&base.to_string()),
        DelegationInbound::Cancel(_)
    ));

    let mut current_turn_frame = base.clone();
    current_turn_frame["scope"] = json!("current_turn");
    assert!(matches!(
        parse_delegation_inbound_text(&current_turn_frame.to_string()),
        DelegationInbound::Ignore
    ));

    let mut tree_node_frame = base.clone();
    tree_node_frame["scope"] = json!("tree_node");
    assert!(matches!(
        parse_delegation_inbound_text(&tree_node_frame.to_string()),
        DelegationInbound::Ignore
    ));

    let mut unknown_field_frame = base.clone();
    unknown_field_frame["extra"] = json!(true);
    assert!(matches!(
        parse_delegation_inbound_text(&unknown_field_frame.to_string()),
        DelegationInbound::Ignore
    ));

    let mut zero_gen_frame = base.clone();
    zero_gen_frame["connection_generation"] = json!(0);
    assert!(matches!(
        parse_delegation_inbound_text(&zero_gen_frame.to_string()),
        DelegationInbound::Ignore
    ));

    // Stage 2 mismatch checks on a live service with an active child turn.
    let mut h = Harness::new(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
    )
    .await;
    let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "stage2 test", vec![]);
    h.service.spawn_submit(submit_a);
    let _turn_tx = wait_for_turn_sender(&h.fake, 0).await;

    // 1. environment_mismatch
    let mut c_env = make_cancel_frame(
        &h,
        "can_d14_env_0123456789abcdef",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Child,
    );
    c_env.environment_id = "env_other_mismatch".to_owned();
    h.service.spawn_cancel(c_env);
    let ack_env = recv_cancel_ack(&mut h.delegation_rx, "environment_mismatch").await;
    assert!(!ack_env.ok);
    assert_eq!(
        ack_env.outcome,
        clowder_protocol::DelegationCancelAckOutcome::Rejected
    );
    assert_eq!(ack_env.error.as_deref(), Some("environment_mismatch"));

    // 2. execution_account_mismatch
    let mut c_acc = make_cancel_frame(
        &h,
        "can_d14_acc_0123456789abcdef",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Child,
    );
    c_acc.expected_system_account = "wrong_system_account".to_owned();
    h.service.spawn_cancel(c_acc);
    let ack_acc = recv_cancel_ack(&mut h.delegation_rx, "execution_account_mismatch").await;
    assert!(!ack_acc.ok);
    assert_eq!(
        ack_acc.outcome,
        clowder_protocol::DelegationCancelAckOutcome::Rejected
    );
    assert_eq!(ack_acc.error.as_deref(), Some("execution_account_mismatch"));

    // 3. generation_mismatch
    let mut c_gen = make_cancel_frame(
        &h,
        "can_d14_gen_0123456789abcdef",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Child,
    );
    c_gen.connection_generation = SERVER_GEN + 9;
    h.service.spawn_cancel(c_gen);
    let ack_gen = recv_cancel_ack(&mut h.delegation_rx, "generation_mismatch").await;
    assert!(!ack_gen.ok);
    assert_eq!(
        ack_gen.outcome,
        clowder_protocol::DelegationCancelAckOutcome::Rejected
    );
    assert_eq!(ack_gen.error.as_deref(), Some("generation_mismatch"));

    // 4. binding_mismatch (wrong delegation_id and wrong child_session_id)
    let c_bind_dlg = make_cancel_frame(
        &h,
        "can_d14_bd1_0123456789abcdef",
        DLG_B,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Child,
    );
    h.service.spawn_cancel(c_bind_dlg);
    let ack_bd1 = recv_cancel_ack(&mut h.delegation_rx, "binding_mismatch dlg").await;
    assert!(!ack_bd1.ok);
    assert_eq!(ack_bd1.error.as_deref(), Some("binding_mismatch"));

    let c_bind_ses = make_cancel_frame(
        &h,
        "can_d14_bd2_0123456789abcdef",
        DLG_A,
        CREQ_A,
        CSES_B,
        clowder_protocol::DelegationCancelScope::Child,
    );
    h.service.spawn_cancel(c_bind_ses);
    let ack_bd2 = recv_cancel_ack(&mut h.delegation_rx, "binding_mismatch ses").await;
    assert!(!ack_bd2.ok);
    assert_eq!(ack_bd2.error.as_deref(), Some("binding_mismatch"));

    // 5. capability_unsupported when supports_interrupt = false
    let mut no_int_caps = capability(ProcessLifecyclePolicy::LongLivedShared);
    no_int_caps.supports_interrupt = false;
    h.chat
        .set_instance_adapter_capabilities(INSTANCE, no_int_caps);
    let c_cap = make_cancel_frame(
        &h,
        "can_d14_cap_0123456789abcdef",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Child,
    );
    h.service.spawn_cancel(c_cap);
    let ack_cap = recv_cancel_ack(&mut h.delegation_rx, "capability_unsupported").await;
    assert!(!ack_cap.ok);
    assert_eq!(
        ack_cap.outcome,
        clowder_protocol::DelegationCancelAckOutcome::Rejected
    );
    assert_eq!(ack_cap.error.as_deref(), Some("capability_unsupported"));
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 0);

    h.service.disconnect().await;
}

#[derive(Clone)]
enum ControlledInterruptResult {
    Forwarded,
    NotActive,
    UnknownError(String),
    ProtocolError(String),
}

impl ControlledInterruptResult {
    fn into_result(self) -> Result<bool, AdapterError> {
        match self {
            Self::Forwarded => Ok(true),
            Self::NotActive => Ok(false),
            Self::UnknownError(message) => Err(AdapterError::Unknown(message)),
            Self::ProtocolError(message) => Err(AdapterError::Protocol(message)),
        }
    }
}

/// Controllable adapter seam for cold-start readiness, gated interrupt, failure,
/// panic unwinding, and runtime shutdown tests (#15, #26, #27).
struct ControlledBehavior {
    launch_gate: Option<Arc<tokio::sync::Notify>>,
    launch_gate_after: usize,
    launch_calls: AtomicUsize,
    launch_entered: Arc<tokio::sync::Notify>,
    launch_fail: AtomicBool,
    open_gate: Option<Arc<tokio::sync::Notify>>,
    open_entered: Arc<tokio::sync::Notify>,
    open_entered_seen: AtomicBool,
    open_fail: AtomicBool,
    open_panic: AtomicBool,
    interrupt_gate: Option<Arc<tokio::sync::Notify>>,
    interrupt_entered: Arc<tokio::sync::Notify>,
    interrupt_entered_seen: AtomicBool,
    interrupt_completed_seen: AtomicBool,
    interrupt_results: Mutex<VecDeque<ControlledInterruptResult>>,
}

impl ControlledBehavior {
    fn new() -> Self {
        Self {
            launch_gate: None,
            launch_gate_after: 0,
            launch_calls: AtomicUsize::new(0),
            launch_entered: Arc::new(tokio::sync::Notify::new()),
            launch_fail: AtomicBool::new(false),
            open_gate: None,
            open_entered: Arc::new(tokio::sync::Notify::new()),
            open_entered_seen: AtomicBool::new(false),
            open_fail: AtomicBool::new(false),
            open_panic: AtomicBool::new(false),
            interrupt_gate: None,
            interrupt_entered: Arc::new(tokio::sync::Notify::new()),
            interrupt_entered_seen: AtomicBool::new(false),
            interrupt_completed_seen: AtomicBool::new(false),
            interrupt_results: Mutex::new(VecDeque::new()),
        }
    }

    fn with_interrupt_results(
        results: impl IntoIterator<Item = ControlledInterruptResult>,
    ) -> Self {
        let behavior = Self::new();
        *behavior.interrupt_results.lock().unwrap() = results.into_iter().collect();
        behavior
    }
}

struct ControlledAdapter {
    fake: Arc<Mutex<FakeState>>,
    behavior: Arc<ControlledBehavior>,
}

impl AgentAdapter for ControlledAdapter {
    fn process_exited(&self) -> bool {
        false
    }

    fn probe_directory<'a>(
        &'a self,
        _directory: &'a std::path::Path,
    ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
        Box::pin(async move {
            let st = self.fake.lock().unwrap();
            Ok(AdapterDirectoryProbe {
                models: st.probe_models.clone(),
                capabilities: st.probe_capabilities.clone(),
            })
        })
    }

    fn create_session<'a>(
        &'a self,
        request: SessionCreateRequest,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
        Box::pin(async move {
            let mut st = self.fake.lock().unwrap();
            st.session_seq += 1;
            st.create_count += 1;
            let native_id = format!("{}{}", st.native_prefix, st.session_seq);
            Ok(SessionCreateOutcome {
                info: SessionInfo {
                    id: native_id,
                    model: Some(ModelRef {
                        provider_id: request.model.provider_id,
                        id: request.model.id,
                        variant: Some(request.model.variant),
                    }),
                    location_directory: Some(request.directory.to_string_lossy().into_owned()),
                    title: None,
                    outcome: None,
                },
                capabilities: st.session_capabilities.clone(),
            })
        })
    }

    fn adopt_session<'a>(
        &'a self,
        _request: SessionAdoptRequest,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        Box::pin(async move { Ok(self.fake.lock().unwrap().session_capabilities.clone()) })
    }

    fn open_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        request: TurnRequest,
    ) -> AdapterFuture<'a, Result<Box<dyn clowder_daemon::adapter::AdapterTurn>, AdapterError>>
    {
        let native_session_id = native_session_id.to_owned();
        let fake = Arc::clone(&self.fake);
        let behavior = Arc::clone(&self.behavior);
        Box::pin(async move {
            behavior.open_entered_seen.store(true, Ordering::SeqCst);
            behavior.open_entered.notify_waiters();
            if let Some(gate) = behavior.open_gate.as_ref() {
                gate.notified().await;
            }
            if behavior.open_panic.load(Ordering::SeqCst) {
                panic!("injected_open_turn_panic");
            }
            if behavior.open_fail.load(Ordering::SeqCst) {
                return Err(AdapterError::Unsupported(
                    "injected open_turn failure".into(),
                ));
            }
            let (tx, rx) = mpsc::unbounded_channel();
            let handle = {
                let mut st = fake.lock().unwrap();
                st.open_count += 1;
                st.turn_seq += 1;
                let handle = format!("{}{}", st.handle_prefix, st.turn_seq);
                st.opened_turns.push(RecordedOpen {
                    native_session_id: native_session_id.clone(),
                    handle: handle.clone(),
                    model: request.model.display(),
                });
                st.turn_senders.push(tx);
                handle
            };
            Ok(Box::new(FakeTurn {
                native_session_id,
                turn_handle: NativeTurnHandle::new(handle),
                rx,
                terminal: None,
                final_texts: Vec::new(),
            })
                as Box<dyn clowder_daemon::adapter::AdapterTurn>)
        })
    }

    fn interrupt<'a>(
        &'a self,
        native_session_id: &'a str,
        turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
        let native_session_id = native_session_id.to_owned();
        let handle = turn_handle.as_str().to_owned();
        let fake = Arc::clone(&self.fake);
        let behavior = Arc::clone(&self.behavior);
        Box::pin(async move {
            // Record the real call and exact handle BEFORE awaiting the
            // response barrier so dropped/aborted in-flight interrupts are
            // still accurately counted (matching upstream HTTP POST semantics).
            {
                let mut st = fake.lock().unwrap();
                st.interrupt_count += 1;
                st.interrupts.push((native_session_id, handle));
            }
            behavior
                .interrupt_entered_seen
                .store(true, Ordering::SeqCst);
            behavior.interrupt_entered.notify_waiters();
            if let Some(gate) = behavior.interrupt_gate.as_ref() {
                gate.notified().await;
            }
            behavior
                .interrupt_completed_seen
                .store(true, Ordering::SeqCst);
            let scripted = behavior
                .interrupt_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ControlledInterruptResult::Forwarded);
            scripted.into_result()
        })
    }

    fn get_permission<'a>(
        &'a self,
        _native_session_id: &'a str,
        _request_id: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
        Box::pin(async move { Err(AdapterError::InteractionNotPending) })
    }

    fn reply_permission<'a>(
        &'a self,
        _native_session_id: &'a str,
        _request_id: &'a str,
        _decision: PermissionDecision,
        _message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move { Ok(()) })
    }

    fn get_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
        Box::pin(async move { Err(AdapterError::InteractionNotPending) })
    }

    fn reply_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _answer: serde_json::Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move { Ok(()) })
    }

    fn cancel_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move { Ok(()) })
    }

    fn recover_turn<'a>(
        &'a self,
        _native_session_id: &'a str,
        _turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
        Box::pin(async move { Err(AdapterError::Unsupported("unsupported".into())) })
    }

    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async move {})
    }
}

struct ControlledFactory {
    policy: ProcessLifecyclePolicy,
    fake: Arc<Mutex<FakeState>>,
    behavior: Arc<ControlledBehavior>,
}

impl AdapterFactory for ControlledFactory {
    fn tool_id(&self) -> &str {
        TOOL
    }

    fn tool_label(&self) -> &str {
        TOOL_LABEL
    }

    fn process_policy(&self) -> ProcessLifecyclePolicy {
        self.policy
    }

    fn is_available(&self, _def: &InstanceDef) -> bool {
        true
    }

    fn launch<'a>(
        &'a self,
        _request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
        let fake = Arc::clone(&self.fake);
        let behavior = Arc::clone(&self.behavior);
        Box::pin(async move {
            let call_idx = behavior.launch_calls.fetch_add(1, Ordering::SeqCst);
            if call_idx >= behavior.launch_gate_after {
                behavior.launch_entered.notify_waiters();
                if let Some(gate) = behavior.launch_gate.as_ref() {
                    gate.notified().await;
                }
                if behavior.launch_fail.load(Ordering::SeqCst) {
                    return Err(AdapterError::Unsupported("injected launch failure".into()));
                }
            }
            fake.lock().unwrap().launch_count += 1;
            Ok(Arc::new(ControlledAdapter { fake, behavior }) as Arc<dyn AgentAdapter>)
        })
    }
}

async fn make_controlled_harness(
    policy: ProcessLifecyclePolicy,
    behavior: Arc<ControlledBehavior>,
) -> Harness {
    let work = TempDir::new().unwrap();
    let state_dir = state_dir(&work, "state");
    let project = project_dir(&work);
    let account = account();
    let caps = capability(ProcessLifecyclePolicy::LongLivedShared);
    let fake = Arc::new(Mutex::new(FakeState {
        probe_capabilities: Some(caps.clone()),
        ..FakeState::default()
    }));
    let factory = Arc::new(ControlledFactory {
        policy,
        fake: Arc::clone(&fake),
        behavior,
    });
    let registry = build_registry(factory);
    let def = InstanceDef {
        id: INSTANCE.into(),
        tool: TOOL.into(),
        binary: work.path().join("fake-binary"),
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
        root: work.path().join("instance-root"),
        allowed_directories: vec![project.clone()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account.clone()),
    };
    let chat = Arc::new(
        ChatService::new(ENVIRONMENT, account.clone(), vec![def.clone()], &state_dir)
            .unwrap()
            .with_adapter_registry(registry),
    );
    let (chat_tx, chat_rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(chat_tx.clone(), Some(SERVER_GEN));
    chat.set_instance_adapter_capabilities(INSTANCE, caps);
    let (delegation_tx, delegation_rx) = mpsc::channel(4096);
    let service = Arc::new(DelegationService::new(
        Arc::clone(&chat),
        Some(SERVER_GEN),
        delegation_tx.clone(),
    ));
    Harness {
        work,
        state_dir,
        project,
        chat,
        service,
        delegation_tx,
        fake,
        delegation_rx,
        chat_tx,
        chat_rx,
        account,
        server_gen: Some(SERVER_GEN),
        def,
    }
}

async fn wait_for_controlled_open_entered(behavior: &Arc<ControlledBehavior>) {
    loop {
        if behavior.open_entered_seen.load(Ordering::SeqCst) {
            return;
        }
        let notified = behavior.open_entered.notified();
        if behavior.open_entered_seen.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("timed out waiting for open_turn entry");
    }
}

async fn wait_for_controlled_interrupt_entered(behavior: &Arc<ControlledBehavior>) {
    loop {
        if behavior.interrupt_entered_seen.load(Ordering::SeqCst) {
            return;
        }
        let notified = behavior.interrupt_entered.notified();
        if behavior.interrupt_entered_seen.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("timed out waiting for interrupt entry");
    }
}

fn make_ordinary_submit(h: &Harness, request_id: &str, session_id: &str) -> ChatSubmit {
    ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: "chat_submit".into(),
        request_id: request_id.into(),
        session_id: session_id.into(),
        environment_id: ENVIRONMENT.into(),
        instance_id: INSTANCE.into(),
        directory: h.project.to_string_lossy().into_owned(),
        expected_system_account: Some(h.account.clone()),
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "default".into(),
        text: "lock holder".into(),
        references: Vec::new(),
    }
}

async fn send_chat_stop_and_recv(
    chat: &Arc<ChatService>,
    session_id: &str,
    request_id: &str,
    acc: &str,
) -> clowder_protocol::ChatStopAck {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let stop = clowder_protocol::ChatStop {
        message_type: clowder_protocol::CHAT_STOP_TYPE.to_owned(),
        request_id: request_id.to_owned(),
        session_id: session_id.to_owned(),
        environment_id: ENVIRONMENT.to_owned(),
        connection_generation: SERVER_GEN,
        expected_system_account: acc.to_owned(),
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        chat.handle_stop(stop, tx).await;
        let msg = rx.recv().await.expect("chat_stop_ack frame");
        let Message::Text(text) = msg else {
            panic!("expected text chat_stop_ack");
        };
        serde_json::from_str(&text).unwrap()
    })
    .await
    .expect("chat_stop_ack timeout")
}

#[tokio::test]
async fn daemon_chat_stop_stops_initial_delegation_child_turn_including_cold_start() {
    let open_gate = Arc::new(tokio::sync::Notify::new());
    let mut behavior = ControlledBehavior::new();
    behavior.open_gate = Some(Arc::clone(&open_gate));
    let behavior = Arc::new(behavior);
    let mut h = make_controlled_harness(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&behavior),
    )
    .await;

    let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "cold start child", vec![]);
    h.service.spawn_submit(submit_a);
    wait_for_controlled_open_entered(&behavior).await;

    // Fire ADR-0018 chat_stop DURING cold-start open_turn window!
    let chat_clone = Arc::clone(&h.chat);
    let acc_clone = h.account.clone();
    let stop_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
    });

    // Give handle_stop a moment to register on the shared readiness watch channel, then release open_turn.
    tokio::time::sleep(Duration::from_millis(30)).await;
    open_gate.notify_one();

    let stop_ack = tokio::time::timeout(Duration::from_secs(5), stop_task)
        .await
        .expect("cold-start chat_stop must resolve")
        .unwrap();
    assert!(stop_ack.ok);
    assert_eq!(stop_ack.outcome, clowder_protocol::StopOutcome::Accepted);
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    // Emit ExecutionInterrupted -> single authoritative Terminal(Cancelled).
    let turn_tx_a = wait_for_turn_sender(&h.fake, 0).await;
    let native_sid_a = h.fake.lock().unwrap().opened_turns[0]
        .native_session_id
        .clone();
    turn_tx_a
        .send(Ok(AdapterEvent::ExecutionInterrupted {
            session_id: native_sid_a,
            reason: "stopped".into(),
        }))
        .unwrap();
    let term_a = recv_terminal_event(&mut h.delegation_rx, DLG_A).await;
    assert!(matches!(
        term_a.event,
        DelegationEventData::Terminal {
            state: DelegationTerminalState::Cancelled,
            ..
        }
    ));

    // Ordinary non-delegation chat stop on non-active request remains zero-regression (NotActive).
    let ordinary_ack = send_chat_stop_and_recv(
        &h.chat,
        "ses_ordinary_0123456789abcde",
        "req_ordinary_0123456789abcde",
        &h.account,
    )
    .await;
    assert!(!ordinary_ack.ok);
    assert_eq!(
        ordinary_ack.outcome,
        clowder_protocol::StopOutcome::NotActive
    );

    h.service.disconnect().await;
}

#[tokio::test]
async fn daemon_cancel_after_ack_and_status_before_child_turn_registration_for_child_and_tree() {
    for scope in [
        clowder_protocol::DelegationCancelScope::Child,
        clowder_protocol::DelegationCancelScope::Tree,
    ] {
        daemon_cancel_before_child_turn_registration(scope).await;
    }
}

async fn daemon_cancel_before_child_turn_registration(
    scope: clowder_protocol::DelegationCancelScope,
) {
    let open_gate = Arc::new(tokio::sync::Notify::new());
    let mut behavior = ControlledBehavior::new();
    behavior.open_gate = Some(Arc::clone(&open_gate));
    let behavior = Arc::new(behavior);
    let mut h = make_controlled_harness(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&behavior),
    )
    .await;

    // A real ordinary turn owns the same native-session turn lock. Its
    // open_turn is held behind the gate, so the delegation child cannot reach
    // run_delegation_child_turn's active registration yet.
    h.chat.spawn_submit(
        make_ordinary_submit(&h, "req_lock_holder_0123456789abcdef", CSES_A),
        h.chat_tx.clone(),
    );
    wait_for_controlled_open_entered(&behavior).await;

    h.service.spawn_submit(make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "cancel before child turn is ready",
        vec![],
    ));
    let submit_ack = recv_json_frame(&mut h.delegation_rx, "submit ack").await;
    assert_eq!(submit_ack["ok"], true);
    assert_eq!(submit_ack["type"], DELEGATION_SUBMIT_ACK_TYPE);
    let running = recv_type(&mut h.delegation_rx, "delegation_event").await;
    assert_eq!(running["event"]["kind"], json!("status"));
    assert_eq!(running["event"]["state"], json!("running"));

    // The ACK and Status(running) are both observable while the child is still
    // waiting for the native turn lock. A cancel must remain pending here. The
    // old implementation had no placeholder until after this lock and emitted
    // NotFound immediately.
    h.service.spawn_cancel(make_cancel_frame(
        &h,
        "can_pending_0123456789abcdef0",
        DLG_A,
        CREQ_A,
        CSES_A,
        scope,
    ));
    let pending_frames = collect_frames_for(&mut h.delegation_rx, Duration::from_millis(100)).await;
    assert_no_failed_terminals(&pending_frames, DLG_A, "pending lock window");
    assert_eq!(
        terminal_frames(&pending_frames, DLG_A).len(),
        0,
        "pending lock window must not emit any terminal event, frames={pending_frames:?}"
    );
    assert!(
        pending_frames
            .iter()
            .all(|frame| { frame["type"] != clowder_protocol::DELEGATION_CANCEL_ACK_TYPE }),
        "cancel must not return NotFound/NotActive before child lock acquisition, frames={pending_frames:?}"
    );

    // Release the lock holder, then let it finish so the cancelled child can
    // adopt the placeholder, observe the cancellation gate, and clean up.
    open_gate.notify_one();
    let holder_tx = wait_for_turn_sender(&h.fake, 0).await;
    let holder_native_sid = h.fake.lock().unwrap().opened_turns[0]
        .native_session_id
        .clone();
    holder_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: holder_native_sid,
        }))
        .unwrap();
    let mut release_frames = Vec::new();
    let mut cancel_ack: Option<clowder_protocol::DelegationCancelAck> = None;
    let mut terminal = None;
    while cancel_ack.is_none() || terminal.is_none() {
        let frame = recv_value(&mut h.delegation_rx).await;
        release_frames.push(frame.clone());
        if frame["type"] == json!(clowder_protocol::DELEGATION_CANCEL_ACK_TYPE) {
            cancel_ack = Some(serde_json::from_value(frame).unwrap());
        } else if frame["type"] == json!(clowder_protocol::DELEGATION_EVENT_TYPE)
            && frame["event"]["kind"] == json!("terminal")
        {
            terminal = Some(event_frame(&frame));
        }
    }
    assert_no_failed_terminals(&release_frames, DLG_A, "lock release window");
    assert_eq!(
        terminal_frames(&release_frames, DLG_A).len(),
        1,
        "lock release must emit exactly one terminal event, frames={release_frames:?}"
    );
    let cancel_ack = cancel_ack.expect("cancel ack");
    assert!(cancel_ack.ok);
    assert_eq!(
        cancel_ack.outcome,
        clowder_protocol::DelegationCancelAckOutcome::Cancelling
    );
    let terminal = terminal.expect("terminal event");
    assert!(matches!(
        terminal.event,
        DelegationEventData::Terminal {
            state: DelegationTerminalState::Cancelled,
            error_code: None,
            ..
        }
    ));
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 0);
    assert_eq!(h.fake.lock().unwrap().open_count, 1);

    // A late duplicate is a no-op and cannot issue a second interrupt or a
    // second terminal event. The same assertion covers child and tree scope.
    h.service.spawn_cancel(make_cancel_frame(
        &h,
        "can_pending_duplicate_0123456789ab",
        DLG_A,
        CREQ_A,
        CSES_A,
        scope,
    ));
    let duplicate = recv_cancel_ack(&mut h.delegation_rx, "duplicate cancelled child").await;
    assert_no_failed_terminals(&duplicate.frames, DLG_A, "duplicate cancel ACK wait");
    assert_eq!(
        terminal_frames(&duplicate.frames, DLG_A).len(),
        0,
        "duplicate cancel ACK wait must not consume a second terminal event"
    );
    assert_eq!(
        duplicate.outcome,
        clowder_protocol::DelegationCancelAckOutcome::Cancelled
    );
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 0);
    let late_frames = collect_frames_for(&mut h.delegation_rx, Duration::from_millis(100)).await;
    assert_no_failed_terminals(&late_frames, DLG_A, "late duplicate window");
    assert_eq!(terminal_frames(&late_frames, DLG_A).len(), 0);
    assert_eq!(
        terminal_frames(&pending_frames, DLG_A).len()
            + terminal_frames(&release_frames, DLG_A).len()
            + terminal_frames(&duplicate.frames, DLG_A).len()
            + terminal_frames(&late_frames, DLG_A).len(),
        1,
        "full cancellation flow must emit exactly one Terminal(Cancelled)"
    );

    tokio::time::sleep(Duration::from_millis(20)).await;
    let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after.outcome, clowder_protocol::StopOutcome::NotActive);
    h.service.disconnect().await;
}

#[tokio::test]
async fn daemon_delegation_cancel_same_id_replay_and_different_id_concurrency() {
    let interrupt_gate = Arc::new(tokio::sync::Notify::new());
    let mut behavior = ControlledBehavior::new();
    behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
    let behavior = Arc::new(behavior);
    let mut h = make_controlled_harness(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&behavior),
    )
    .await;

    let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "concurrent cancel child", vec![]);
    h.service.spawn_submit(submit_a);
    let _turn_tx = wait_for_turn_sender(&h.fake, 0).await;

    // 1. Same cancel_id replay + different cancel_id concurrent cancel share TurnInterruptGate:
    //    adapter.interrupt is called at most ONCE, and each caller receives its own cancel_id ACK.
    let entered = behavior.interrupt_entered.notified();
    let c1 = make_cancel_frame(
        &h,
        "can_d26_same_0123456789abcde",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Child,
    );
    let c2 = make_cancel_frame(
        &h,
        "can_d26_diff_0123456789abcde",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Tree,
    );
    h.service.spawn_cancel(c1.clone());
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("first cancel must enter interrupt");
    // Fire same cancel_id replay AND different cancel_id while first interrupt is in-flight!
    h.service.spawn_cancel(c1);
    h.service.spawn_cancel(c2);
    tokio::time::sleep(Duration::from_millis(30)).await;
    interrupt_gate.notify_waiters();

    let mut acks = Vec::new();
    for i in 0..3 {
        acks.push(recv_cancel_ack(&mut h.delegation_rx, &format!("concurrent ack {i}")).await);
    }
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);
    assert!(
        acks.iter()
            .all(|a| a.ok && a.outcome == clowder_protocol::DelegationCancelAckOutcome::Cancelling)
    );
    assert_eq!(
        acks.iter()
            .filter(|a| a.cancel_id == "can_d26_same_0123456789abcde")
            .count(),
        2
    );
    assert_eq!(
        acks.iter()
            .filter(|a| a.cancel_id == "can_d26_diff_0123456789abcde")
            .count(),
        1
    );

    // 2. Exceeding MAX_IN_FLIGHT_CANCEL_TASKS (32) returns Rejected("limit_exceeded"),
    //    and disconnect cancels/aborts in-flight cancel tasks cleanly.
    let open_gate2 = Arc::new(tokio::sync::Notify::new());
    let mut b2 = ControlledBehavior::new();
    b2.open_gate = Some(Arc::clone(&open_gate2));
    let b2 = Arc::new(b2);
    let mut h2 =
        make_controlled_harness(ProcessLifecyclePolicy::LongLivedShared, Arc::clone(&b2)).await;

    let submit_b = make_submit(&h2, DLG_B, CREQ_B, CSES_B, "cap test child", vec![]);
    h2.service.spawn_submit(submit_b);
    wait_for_controlled_open_entered(&b2).await;

    // Fill all 32 in-flight cancel permits (each blocks on child B's cold-start readiness watch).
    for i in 0..32usize {
        let frame = make_cancel_frame(
            &h2,
            &format!("can_d26_cap_{i:02}_0123456789abc"),
            DLG_B,
            CREQ_B,
            CSES_B,
            clowder_protocol::DelegationCancelScope::Child,
        );
        h2.service.spawn_cancel(frame);
    }
    // 33rd cancel immediately receives Rejected("limit_exceeded").
    let overflow = make_cancel_frame(
        &h2,
        "can_d26_ovf_0123456789abcdef",
        DLG_B,
        CREQ_B,
        CSES_B,
        clowder_protocol::DelegationCancelScope::Child,
    );
    h2.service.spawn_cancel(overflow);
    let ovf_ack = recv_cancel_ack(&mut h2.delegation_rx, "overflow limit_exceeded").await;
    assert!(!ovf_ack.ok);
    assert_eq!(
        ovf_ack.outcome,
        clowder_protocol::DelegationCancelAckOutcome::Rejected
    );
    assert_eq!(ovf_ack.error.as_deref(), Some("limit_exceeded"));

    // Disconnect cancels all 32 blocked cancel tasks cleanly without emitting ACKs.
    h2.service.disconnect().await;
    assert!(!h2.service.is_connected());
    open_gate2.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(Message::Text(text)) = h2.delegation_rx.try_recv() {
        let val: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(
            val["type"],
            clowder_protocol::DELEGATION_CANCEL_ACK_TYPE,
            "no cancel ack may be emitted after disconnect"
        );
    }

    h.service.disconnect().await;
}

#[tokio::test]
async fn daemon_delegation_active_request_cleanup_on_adapter_failure_and_panic() {
    // 1. adapter_for (launch) failure wakes waiting chat_stop with Failed and clears active_requests.
    {
        let launch_gate = Arc::new(tokio::sync::Notify::new());
        let mut b = ControlledBehavior::new();
        b.launch_gate = Some(Arc::clone(&launch_gate));
        // Skip gating launch #0 (prepare_delegation_child); gate launch #1 (run_delegation_child_turn).
        b.launch_gate_after = 1;
        b.launch_fail.store(true, Ordering::SeqCst);
        let b = Arc::new(b);
        let h = make_controlled_harness(ProcessLifecyclePolicy::PerTurn, Arc::clone(&b)).await;

        let entered_turn = b.launch_entered.notified();
        let submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "launch fail", vec![]);
        h.service.spawn_submit(submit);
        tokio::time::timeout(Duration::from_secs(5), entered_turn)
            .await
            .expect("turn launch entered");
        // Verify cross-session key isolation while active: wrong session_id -> Unauthorized.
        let cross_ack =
            send_chat_stop_and_recv(&h.chat, "ses_wrong_0123456789abcdef01", CREQ_A, &h.account)
                .await;
        assert_eq!(
            cross_ack.outcome,
            clowder_protocol::StopOutcome::Unauthorized
        );

        // Start a chat_stop that waits on the readiness channel, then fail launch.
        let chat_c = Arc::clone(&h.chat);
        let acc_c = h.account.clone();
        let stop_waiter =
            tokio::spawn(
                async move { send_chat_stop_and_recv(&chat_c, CSES_A, CREQ_A, &acc_c).await },
            );
        tokio::time::sleep(Duration::from_millis(30)).await;
        launch_gate.notify_waiters();

        let waiter_ack = tokio::time::timeout(Duration::from_secs(5), stop_waiter)
            .await
            .expect("waiting chat_stop must wake on launch failure")
            .unwrap();
        assert_eq!(waiter_ack.outcome, clowder_protocol::StopOutcome::Failed);

        // Subsequent stop immediately sees NotActive (zero residual key in active_requests).
        let after_ack = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
        assert_eq!(after_ack.outcome, clowder_protocol::StopOutcome::NotActive);
        h.service.disconnect().await;
    }

    // 2. open_turn failure wakes waiting chat_stop with Failed and clears active_requests.
    {
        let open_gate = Arc::new(tokio::sync::Notify::new());
        let mut b = ControlledBehavior::new();
        b.open_gate = Some(Arc::clone(&open_gate));
        b.open_fail.store(true, Ordering::SeqCst);
        let b = Arc::new(b);
        let h =
            make_controlled_harness(ProcessLifecyclePolicy::LongLivedShared, Arc::clone(&b)).await;

        h.service
            .spawn_submit(make_submit(&h, DLG_A, CREQ_A, CSES_A, "open fail", vec![]));
        wait_for_controlled_open_entered(&b).await;

        let chat_c = Arc::clone(&h.chat);
        let acc_c = h.account.clone();
        let stop_waiter =
            tokio::spawn(
                async move { send_chat_stop_and_recv(&chat_c, CSES_A, CREQ_A, &acc_c).await },
            );
        tokio::time::sleep(Duration::from_millis(30)).await;
        open_gate.notify_one();

        let waiter_ack = tokio::time::timeout(Duration::from_secs(5), stop_waiter)
            .await
            .expect("waiting chat_stop must wake on open_turn failure")
            .unwrap();
        assert_eq!(waiter_ack.outcome, clowder_protocol::StopOutcome::Failed);
        let after_ack = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
        assert_eq!(after_ack.outcome, clowder_protocol::StopOutcome::NotActive);
        h.service.disconnect().await;
    }

    // 3. Panic unwinding inside open_turn: ActiveRequestCleanupGuard::Drop synchronously wakes
    //    waiters with Some(None) -> Failed and removes key from std::sync::Mutex active_requests!
    {
        let open_gate = Arc::new(tokio::sync::Notify::new());
        let mut b = ControlledBehavior::new();
        b.open_gate = Some(Arc::clone(&open_gate));
        b.open_panic.store(true, Ordering::SeqCst);
        let b = Arc::new(b);
        let h =
            make_controlled_harness(ProcessLifecyclePolicy::LongLivedShared, Arc::clone(&b)).await;

        h.service
            .spawn_submit(make_submit(&h, DLG_A, CREQ_A, CSES_A, "open panic", vec![]));
        wait_for_controlled_open_entered(&b).await;

        let chat_c = Arc::clone(&h.chat);
        let acc_c = h.account.clone();
        let stop_waiter =
            tokio::spawn(
                async move { send_chat_stop_and_recv(&chat_c, CSES_A, CREQ_A, &acc_c).await },
            );
        tokio::time::sleep(Duration::from_millis(30)).await;
        open_gate.notify_one();

        let waiter_ack = tokio::time::timeout(Duration::from_secs(5), stop_waiter)
            .await
            .expect("waiting chat_stop must wake on panic unwind")
            .unwrap();
        assert_eq!(waiter_ack.outcome, clowder_protocol::StopOutcome::Failed);

        let after_ack = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
        assert_eq!(after_ack.outcome, clowder_protocol::StopOutcome::NotActive);
        h.service.disconnect().await;
    }

    // 4. Real Tokio runtime shutdown: dropping an entire runtime while run_delegation_child_turn
    //    is suspended inside open_turn synchronously triggers ActiveRequestCleanupGuard::Drop,
    //    leaving ZERO residual keys in ChatService.active_requests!
    {
        let open_gate = Arc::new(tokio::sync::Notify::new());
        let mut b = ControlledBehavior::new();
        b.open_gate = Some(Arc::clone(&open_gate));
        let b = Arc::new(b);

        // Build ChatService and run the delegation submit inside a dedicated child Tokio runtime.
        let (chat_out, acc_out, _work_guard) = tokio::task::spawn_blocking(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (chat, acc, work) = rt.block_on(async {
                let h = make_controlled_harness(
                    ProcessLifecyclePolicy::LongLivedShared,
                    Arc::clone(&b),
                )
                .await;
                h.service.spawn_submit(make_submit(
                    &h,
                    DLG_A,
                    CREQ_A,
                    CSES_A,
                    "runtime shutdown test",
                    vec![],
                ));
                wait_for_controlled_open_entered(&b).await;

                // Confirm key IS registered right before runtime shutdown (wrong session -> Unauthorized).
                let cross = send_chat_stop_and_recv(
                    &h.chat,
                    "ses_other_0123456789abcdef01",
                    CREQ_A,
                    &h.account,
                )
                .await;
                assert_eq!(cross.outcome, clowder_protocol::StopOutcome::Unauthorized);

                (Arc::clone(&h.chat), h.account.clone(), h.work)
            });
            // Abruptly shut down the Tokio runtime WITHOUT releasing open_gate or calling disconnect()!
            rt.shutdown_background();
            (chat, acc, work)
        })
        .await
        .unwrap();

        // Give shutdown_background a brief moment to drop the suspended task future on the OS thread,
        // then verify ChatService.active_requests has ZERO residual entry!
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let after = send_chat_stop_and_recv(&chat_out, CSES_A, CREQ_A, &acc_out).await;
            if after.outcome == clowder_protocol::StopOutcome::NotActive {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "active_requests must be synchronously cleaned on runtime shutdown, got {:?}",
                after.outcome
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// #116 Group #17: Daemon consumes Server-materialized `chat_submit` on a
/// delegation child session (`allow_create_session = false`) with zero Daemon
/// source changes, reuses the exact `native_session_id`, deduplicates repeated
/// `request_id` via `ChatStore`, and exposes `supports_steer = false` /
/// `CapabilityState::Unsupported` on both `effective_capabilities` and
/// `ChatAck.capabilities` / `project_capabilities` seams (D3).
#[tokio::test]
async fn delegation_child_consumes_materialized_chat_submit_with_dedup_and_no_steer() {
    use clowder_daemon::adapter::project_capabilities;
    use clowder_protocol::{
        CHAT_ACK_TYPE, CHAT_EVENT_TYPE, CHAT_SUBMIT_TYPE, CapabilityEntry, CapabilitySource,
        CapabilityState, ChatAck, ChatEventData, ChatEventFrame,
    };

    let mut h = Harness::new(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
    )
    .await;

    // 1. Complete initial delegation turn -> creates local SessionRow(CSES_A) bound to native_session_id.
    let init_submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "initial delegation turn", vec![]);
    let turn1_tx = accept_child(&mut h, init_submit).await;
    let terminal1 = finish_child_success(&mut h, &turn1_tx).await;
    assert_eq!(terminal1["event"]["state"], json!("succeeded"));

    let initial_native_sid = {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.create_count, 1);
        assert_eq!(st.open_count, 1);
        st.opened_turns[0].native_session_id.clone()
    };

    // 2. Dispatch materialized supplement `ChatSubmit` with `allow_create_session = false`.
    let materialized_req_id = "req_qsup_0123456789abcdef0123456".to_owned();
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.to_owned(),
        request_id: materialized_req_id.clone(),
        session_id: CSES_A.to_owned(),
        environment_id: ENVIRONMENT.to_owned(),
        instance_id: INSTANCE.to_owned(),
        directory: h.project.to_string_lossy().into_owned(),
        expected_system_account: Some(h.account.clone()),
        allow_create_session: false,
        provider_id: "fake-provider".to_owned(),
        model_id: "fake-model-1".to_owned(),
        variant: "default".to_owned(),
        text: "next-round supplement turn".to_owned(),
        references: Vec::new(),
    };

    let chat_submit_handle = {
        let chat = Arc::clone(&h.chat);
        let tx = h.chat_tx.clone();
        let sub = submit.clone();
        tokio::spawn(async move { chat.handle_submit(sub, tx).await })
    };

    // Receive ChatAck(ok = true) on chat outbound channel.
    let ack: ChatAck = loop {
        let raw = tokio::time::timeout(Duration::from_secs(5), h.chat_rx.recv())
            .await
            .expect("chat_ack timeout")
            .expect("chat_ack frame");
        let text = raw.into_text().expect("chat_ack text");
        let val: Value = serde_json::from_str(&text).unwrap();
        if val.get("type").and_then(Value::as_str) == Some(CHAT_ACK_TYPE) {
            break serde_json::from_value(val).unwrap();
        }
    };
    assert!(ack.ok, "materialized chat_submit must be accepted: {ack:?}");
    assert_eq!(ack.request_id, materialized_req_id);
    assert_eq!(ack.session_id, CSES_A);

    // D3 Seam 1 & 2: `effective_capabilities`, `ChatAck.capabilities`, and `project_capabilities`
    // all strictly report `supports_steer = false` / `CapabilityState::Unsupported`.
    let eff_caps = h.chat.effective_capabilities(INSTANCE, Some(CSES_A));
    assert!(
        !eff_caps.supports_steer,
        "Daemon effective_capabilities must never claim supports_steer"
    );
    let projected = project_capabilities(
        TOOL,
        INSTANCE,
        SERVER_GEN,
        &eff_caps,
        CapabilitySource::AdapterProjection,
    );
    assert_eq!(
        projected.supports_steer,
        CapabilityEntry::confirmed(false, CapabilitySource::AdapterProjection)
    );
    assert_eq!(projected.supports_steer.state, CapabilityState::Unsupported);
    let ack_caps = ack.capabilities.as_ref().expect(
        "ChatAck.capabilities must be present for confirmed instance and server generation",
    );
    assert_eq!(
        ack_caps.supports_steer,
        CapabilityEntry::confirmed(false, CapabilitySource::AdapterProjection)
    );
    assert_eq!(ack_caps.supports_steer.state, CapabilityState::Unsupported);

    // Complete Turn 2 on the adopted native session (no new session created).
    wait_open_count(&h.fake, 2).await;
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            st.create_count, 1,
            "must reuse native session without creating new one"
        );
        assert!(st.adopt_count >= 1);
        assert_eq!(st.opened_turns[1].native_session_id, initial_native_sid);
        st.turn_senders
            .last()
            .unwrap()
            .send(Ok(AdapterEvent::ExecutionSucceeded {
                session_id: initial_native_sid.clone(),
            }))
            .unwrap();
    }

    // Receive ChatEventFrame(Terminal(succeeded)) for materialized_req_id.
    let terminal2: ChatEventFrame = loop {
        let raw = tokio::time::timeout(Duration::from_secs(5), h.chat_rx.recv())
            .await
            .expect("chat_event timeout")
            .expect("chat_event frame");
        let text = raw.into_text().expect("chat_event text");
        let val: Value = serde_json::from_str(&text).unwrap();
        if val.get("type").and_then(Value::as_str) == Some(CHAT_EVENT_TYPE) {
            let frame: ChatEventFrame = serde_json::from_value(val).unwrap();
            if frame.request_id == materialized_req_id
                && matches!(frame.event, ChatEventData::Terminal { .. })
            {
                break frame;
            }
        }
    };
    assert!(matches!(
        terminal2.event,
        ChatEventData::Terminal { ref status, .. } if status == "succeeded"
    ));
    chat_submit_handle.await.unwrap();

    // 3. Retransmit the exact same `request_id`: ChatStore deduplicates without opening a 3rd turn!
    let (dedup_tx, mut dedup_rx) = mpsc::unbounded_channel();
    Arc::clone(&h.chat).handle_submit(submit, dedup_tx).await;
    let dedup_ack: ChatAck = loop {
        let raw = tokio::time::timeout(Duration::from_secs(5), dedup_rx.recv())
            .await
            .expect("dedup chat_ack timeout")
            .expect("dedup chat_ack frame");
        let text = raw.into_text().expect("dedup chat_ack text");
        let val: Value = serde_json::from_str(&text).unwrap();
        if val.get("type").and_then(Value::as_str) == Some(CHAT_ACK_TYPE) {
            break serde_json::from_value(val).unwrap();
        }
    };
    assert!(dedup_ack.ok);
    assert_eq!(dedup_ack.request_id, materialized_req_id);
    assert_eq!(
        h.fake.lock().unwrap().open_count,
        2,
        "retransmitted materialized request_id must not open a duplicate turn"
    );

    h.service.disconnect().await;
}

#[tokio::test]
async fn daemon_delegation_disconnect_is_bounded_and_unblocks_under_full_outbox_backpressure() {
    let mut h = Harness::new_inner(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
        Some(SERVER_GEN),
        None,
        1,
    )
    .await;

    // Start one running child so active_child_count > 0 and both cancel/event
    // paths can pile up behind the full bounded outbox.
    let init_submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "running child", vec![]);
    let turn_tx_a = accept_child(&mut h, init_submit).await;
    assert_eq!(h.service.active_child_count(), 1);
    let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

    // Keep h.delegation_rx alive without consuming it, and completely fill the
    // 1-slot bounded outbox so every subsequent send_out blocks on backpressure.
    h.delegation_tx
        .try_send(Message::Text("backpressure-filler".into()))
        .expect("channel(1) must accept filler frame");
    assert!(
        h.delegation_tx
            .try_send(Message::Text("overflow-check".into()))
            .is_err(),
        "outbox must be completely full"
    );

    // Pile up a submit, a cancel, and a child progress event behind the full
    // outbox so tasks hold/await send_out while rx stays alive and unconsumed.
    h.service.spawn_submit(make_submit(
        &h,
        DLG_B,
        CREQ_B,
        CSES_B,
        "blocked submit",
        vec![],
    ));
    h.service.spawn_cancel(make_cancel_frame(
        &h,
        "can_bp_0123456789abcdef012345",
        DLG_A,
        CREQ_A,
        CSES_A,
        clowder_protocol::DelegationCancelScope::Child,
    ));
    turn_tx_a
        .send(Ok(AdapterEvent::ToolInputStarted {
            session_id: opened_a.native_session_id.clone(),
            assistant_message_id: "msg_bp_1".into(),
            tool_call_id: "call_bp_1".into(),
            name: "bash".into(),
        }))
        .unwrap();

    // Deterministically wait until all three concurrent paths have entered
    // backpressure: child B admitted and parked on send_ack, child A's progress
    // event recorded in outbox and parked on send_out, and cancel forwarded to
    // the adapter and parked on send_cancel_ack.
    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let child_b_admitted =
            h.service.active_child_count() == 2 && h.fake.lock().unwrap().create_count == 2;
        let progress_in_outbox = h
            .service
            .pending_outbox_rows()
            .iter()
            .any(|row| row.child_request_id == CREQ_A && row.daemon_seq >= 2);
        let cancel_reached_adapter = h.fake.lock().unwrap().interrupt_count == 1;
        if child_b_admitted && progress_in_outbox && cancel_reached_adapter {
            break;
        }
        assert!(
            tokio::time::Instant::now() < ready_deadline,
            "timed out establishing backpressure: child_b_admitted={child_b_admitted}, \
             progress_in_outbox={progress_in_outbox}, cancel_reached_adapter={cancel_reached_adapter}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        Arc::strong_count(&h.service) >= 4,
        "expected spawned submit/turn/cancel tasks to retain DelegationService references before disconnect"
    );

    // disconnect() must unblock and finish in well under 500ms even though
    // h.delegation_rx is still alive and never drained.
    let start = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_millis(500), h.service.disconnect())
        .await
        .expect("disconnect must complete within 500ms under full outbox backpressure");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "disconnect took too long under backpressure: {elapsed:?}"
    );

    // Prove tasks actually exited before touching the receiver or draining filler.
    assert!(
        turn_tx_a.is_closed(),
        "child A turn receiver must be dropped when disconnect finishes"
    );
    assert!(!h.service.is_connected());
    assert_eq!(h.service.active_child_count(), 0);
    assert_eq!(h.service.pending_outbox_len(), 0);
    assert_eq!(
        Arc::strong_count(&h.service),
        1,
        "all DelegationService background tasks must have exited and dropped their Arc"
    );
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            st.interrupt_count, 1,
            "disconnect cleanup must not repeat adapter.interrupt after delegation_cancel already forwarded it"
        );
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    // Both A and B must have converged to NotActive in ChatService.active_requests.
    let stop_a = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(stop_a.outcome, clowder_protocol::StopOutcome::NotActive);
    let stop_b = send_chat_stop_and_recv(&h.chat, CSES_B, CREQ_B, &h.account).await;
    assert_eq!(stop_b.outcome, clowder_protocol::StopOutcome::NotActive);

    // Confirm receiver was genuinely kept alive across disconnect().
    let filler = h
        .delegation_rx
        .try_recv()
        .expect("filler must still be sitting in rx");
    assert_eq!(filler.into_text().unwrap().as_str(), "backpressure-filler");
    drop(turn_tx_a);

    // Dropping the test's sole strong handle must leave zero Weak upgrades.
    let service_weak = Arc::downgrade(&h.service);
    drop(h);
    assert!(
        service_weak.upgrade().is_none(),
        "no background task may retain DelegationService after disconnect"
    );
}

#[tokio::test]
async fn daemon_current_turn_chat_stop_waits_across_native_turn_lock_for_initial_delegation_turn() {
    let mut h = Harness::new(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
    )
    .await;

    // Hold CSES_A's native_turn_lock with a real active turn so the initial
    // delegation child turn blocks before open_turn.
    h.chat.spawn_submit(
        make_ordinary_submit(&h, "req_init_holder_0123456789abcdef", CSES_A),
        h.chat_tx.clone(),
    );
    let holder_tx = wait_for_turn_sender(&h.fake, 0).await;
    let holder_native_sid = h.fake.lock().unwrap().opened_turns[0]
        .native_session_id
        .clone();

    h.service.spawn_submit(make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "initial turn under native lock",
        vec![],
    ));
    let submit_ack = recv_json_frame(&mut h.delegation_rx, "initial submit ack").await;
    assert_eq!(submit_ack["ok"], true);
    assert_eq!(submit_ack["type"], DELEGATION_SUBMIT_ACK_TYPE);
    let running = recv_type(&mut h.delegation_rx, "delegation_event").await;
    assert_eq!(running["event"]["kind"], json!("status"));
    assert_eq!(running["event"]["state"], json!("running"));

    // Fire ADR-0018 chat_stop (current_turn) while the child is still blocked
    // on native_turn_lock: it must wait and must NOT return NotActive.
    let chat_clone = Arc::clone(&h.chat);
    let acc_clone = h.account.clone();
    let mut stop_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut stop_task)
            .await
            .is_err(),
        "chat_stop must wait across native_turn_lock instead of returning NotActive"
    );
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 0);
    assert_eq!(h.fake.lock().unwrap().open_count, 1);

    // Release the lock holder so the initial delegation child acquires the
    // native turn lock, opens its turn, and publishes ActiveTurnHandle.
    holder_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: holder_native_sid,
        }))
        .unwrap();

    let stop_ack = tokio::time::timeout(Duration::from_secs(5), stop_task)
        .await
        .expect("chat_stop must resolve after lock release")
        .unwrap();
    assert!(stop_ack.ok);
    assert_eq!(stop_ack.outcome, clowder_protocol::StopOutcome::Accepted);
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);
    assert_eq!(h.fake.lock().unwrap().open_count, 2);

    // Emit ExecutionInterrupted on the child turn -> exactly one Terminal(Cancelled).
    let child_tx = wait_for_turn_sender(&h.fake, 1).await;
    let child_native_sid = h.fake.lock().unwrap().opened_turns[1]
        .native_session_id
        .clone();
    child_tx
        .send(Ok(AdapterEvent::ExecutionInterrupted {
            session_id: child_native_sid,
            reason: "stopped".into(),
        }))
        .unwrap();
    let term = recv_terminal_event(&mut h.delegation_rx, DLG_A).await;
    assert!(matches!(
        term.event,
        DelegationEventData::Terminal {
            state: DelegationTerminalState::Cancelled,
            error_code: None,
            ..
        }
    ));
    let late_frames = collect_frames_for(&mut h.delegation_rx, Duration::from_millis(80)).await;
    assert_no_failed_terminals(&late_frames, DLG_A, "after initial current_turn stop");
    assert_eq!(terminal_frames(&late_frames, DLG_A).len(), 0);

    // active_requests must be cleaned to zero after terminal.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
        if after.outcome == clowder_protocol::StopOutcome::NotActive {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "active_requests must clear after terminal, got {:?}",
            after.outcome
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    h.service.disconnect().await;
}

#[tokio::test]
async fn daemon_current_turn_chat_stop_waits_across_native_turn_lock_for_continuation_chat_submit()
{
    use clowder_protocol::{
        CHAT_ACK_TYPE, CHAT_EVENT_TYPE, CHAT_SUBMIT_TYPE, ChatAck, ChatEventData, ChatEventFrame,
    };

    let mut h = Harness::new(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
    )
    .await;

    // 1. Start the initial delegation turn so it creates CSES_A's native
    //    session and holds native_turn_lock.
    let init_submit = make_submit(&h, DLG_A, CREQ_A, CSES_A, "initial lock holder", vec![]);
    let turn0_tx = accept_child(&mut h, init_submit).await;
    assert_eq!(h.fake.lock().unwrap().open_count, 1);

    // 2. Submit a continuation chat_submit on CSES_A while turn 0 still holds
    //    native_turn_lock; handle_submit must register the placeholder before
    //    ChatAck(ok=true).
    let cont_req_id = "req_cont_lock_0123456789abcdef01".to_owned();
    let cont_submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.to_owned(),
        request_id: cont_req_id.clone(),
        session_id: CSES_A.to_owned(),
        environment_id: ENVIRONMENT.to_owned(),
        instance_id: INSTANCE.to_owned(),
        directory: h.project.to_string_lossy().into_owned(),
        expected_system_account: Some(h.account.clone()),
        allow_create_session: false,
        provider_id: "fake-provider".to_owned(),
        model_id: "fake-model-1".to_owned(),
        variant: "default".to_owned(),
        text: "continuation turn under native lock".to_owned(),
        references: Vec::new(),
    };
    let cont_handle = {
        let chat = Arc::clone(&h.chat);
        let tx = h.chat_tx.clone();
        tokio::spawn(async move { chat.handle_submit(cont_submit, tx).await })
    };

    let ack: ChatAck = loop {
        let raw = tokio::time::timeout(Duration::from_secs(5), h.chat_rx.recv())
            .await
            .expect("continuation chat_ack timeout")
            .expect("continuation chat_ack frame");
        let text = raw.into_text().expect("chat_ack text");
        let val: Value = serde_json::from_str(&text).unwrap();
        if val.get("type").and_then(Value::as_str) == Some(CHAT_ACK_TYPE) {
            break serde_json::from_value(val).unwrap();
        }
    };
    assert!(ack.ok, "continuation submit must be accepted: {ack:?}");
    assert_eq!(ack.request_id, cont_req_id);

    // 3. Fire chat_stop immediately after ChatAck(ok=true) while turn 0 STILL
    //    holds native_turn_lock: must NOT return NotActive.
    let chat_clone = Arc::clone(&h.chat);
    let acc_clone = h.account.clone();
    let req_clone = cont_req_id.clone();
    let mut stop_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_clone, CSES_A, &req_clone, &acc_clone).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut stop_task)
            .await
            .is_err(),
        "continuation chat_stop must wait across native_turn_lock instead of returning NotActive"
    );
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 0);
    assert_eq!(h.fake.lock().unwrap().open_count, 1);

    // 4. Finish turn 0 to release native_turn_lock -> continuation run_turn
    //    adopts the placeholder, opens turn 1, and chat_stop receives Accepted.
    let term0 = finish_child_success(&mut h, &turn0_tx).await;
    assert_eq!(term0["event"]["state"], json!("succeeded"));

    let stop_ack = tokio::time::timeout(Duration::from_secs(5), stop_task)
        .await
        .expect("continuation chat_stop must resolve after lock release")
        .unwrap();
    assert!(stop_ack.ok);
    assert_eq!(stop_ack.outcome, clowder_protocol::StopOutcome::Accepted);
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);
    assert_eq!(h.fake.lock().unwrap().open_count, 2);

    // 5. Emit ExecutionInterrupted on turn 1 -> continuation reaches terminal
    //    interrupted/cancelled state and clears active_requests to zero.
    let turn1_tx = wait_for_turn_sender(&h.fake, 1).await;
    let native_sid = h.fake.lock().unwrap().opened_turns[1]
        .native_session_id
        .clone();
    turn1_tx
        .send(Ok(AdapterEvent::ExecutionInterrupted {
            session_id: native_sid,
            reason: "stopped".into(),
        }))
        .unwrap();

    let terminal: ChatEventFrame = loop {
        let raw = tokio::time::timeout(Duration::from_secs(5), h.chat_rx.recv())
            .await
            .expect("continuation terminal timeout")
            .expect("continuation terminal frame");
        let text = raw.into_text().expect("chat_event text");
        let val: Value = serde_json::from_str(&text).unwrap();
        if val.get("type").and_then(Value::as_str) == Some(CHAT_EVENT_TYPE) {
            let frame: ChatEventFrame = serde_json::from_value(val).unwrap();
            if frame.request_id == cont_req_id
                && matches!(frame.event, ChatEventData::Terminal { .. })
            {
                break frame;
            }
        }
    };
    assert!(matches!(
        terminal.event,
        ChatEventData::Terminal { ref status, .. } if status == "interrupted"
    ));
    cont_handle.await.unwrap();

    let after = send_chat_stop_and_recv(&h.chat, CSES_A, &cont_req_id, &h.account).await;
    assert_eq!(after.outcome, clowder_protocol::StopOutcome::NotActive);

    h.service.disconnect().await;
}

#[tokio::test]
async fn daemon_initial_delegation_disconnect_while_waiting_native_turn_lock_cleans_placeholder_and_wakes_stop()
 {
    use clowder_protocol::{CHAT_EVENT_TYPE, ChatEventData, ChatEventFrame, StopOutcome};

    let mut h = Harness::new(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
    )
    .await;

    // Keep CSES_A's native_turn_lock held by an ordinary turn without releasing it.
    let holder_req_id = "req_lock_disc_0123456789abcdef01";
    h.chat.spawn_submit(
        make_ordinary_submit(&h, holder_req_id, CSES_A),
        h.chat_tx.clone(),
    );
    let holder_tx = wait_for_turn_sender(&h.fake, 0).await;
    let holder_native_sid = h.fake.lock().unwrap().opened_turns[0]
        .native_session_id
        .clone();

    // Start initial delegation child on CSES_A: ACK and Status(running) succeed,
    // then the runner blocks waiting on native_turn_lock.
    h.service.spawn_submit(make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "initial turn disconnected while waiting for native lock",
        vec![],
    ));
    let submit_ack = recv_json_frame(&mut h.delegation_rx, "initial submit ack").await;
    assert_eq!(submit_ack["ok"], true);
    assert_eq!(submit_ack["type"], DELEGATION_SUBMIT_ACK_TYPE);
    let running = recv_type(&mut h.delegation_rx, "delegation_event").await;
    assert_eq!(running["event"]["kind"], json!("status"));
    assert_eq!(running["event"]["state"], json!("running"));

    // Fire chat_stop while the child is blocked on native_turn_lock: it must park
    // waiting on the placeholder's readiness channel.
    let chat_clone = Arc::clone(&h.chat);
    let acc_clone = h.account.clone();
    let mut stop_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut stop_task)
            .await
            .is_err(),
        "chat_stop must wait on placeholder while initial delegation waits for native_turn_lock"
    );
    assert_eq!(h.fake.lock().unwrap().open_count, 1);
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 0);

    // Disconnect while the ordinary turn STILL holds native_turn_lock.
    let old_service_weak = Arc::downgrade(&h.service);
    tokio::time::timeout(Duration::from_millis(500), h.service.disconnect())
        .await
        .expect("disconnect while waiting on native_turn_lock must be bounded");

    // The waiting chat_stop must wake in bounded time with Failed (not hang forever).
    let stop_ack = tokio::time::timeout(Duration::from_secs(2), stop_task)
        .await
        .expect("waiting chat_stop must wake on disconnect")
        .unwrap();
    assert!(!stop_ack.ok);
    assert_eq!(stop_ack.outcome, StopOutcome::Failed);

    // Subsequent stop for the same key must see NotActive (placeholder removed).
    let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after.outcome, StopOutcome::NotActive);

    // Child turn must never have opened and the lock-holding ordinary turn must
    // not have been interrupted.
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            st.open_count, 1,
            "child turn must not open after disconnect"
        );
        assert_eq!(
            st.interrupt_count, 0,
            "lock-holding ordinary turn must not be interrupted"
        );
    }

    // Reconnect with a fresh DelegationService sharing the same ChatService:
    // the old DelegationService must have zero surviving tasks and no stale
    // request entry may remain in ChatService.active_requests.
    let (new_tx, _new_rx) = mpsc::channel(64);
    let new_service = Arc::new(DelegationService::new(
        Arc::clone(&h.chat),
        Some(SERVER_GEN + 1),
        new_tx,
    ));
    let old_service = std::mem::replace(&mut h.service, new_service);
    drop(old_service);
    assert!(
        old_service_weak.upgrade().is_none(),
        "disconnected DelegationService must have no lingering tasks"
    );
    let after_reconnect = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after_reconnect.outcome, StopOutcome::NotActive);

    // Release the ordinary lock-holding turn and confirm it completes cleanly.
    holder_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: holder_native_sid,
        }))
        .unwrap();
    let holder_terminal: ChatEventFrame = loop {
        let raw = tokio::time::timeout(Duration::from_secs(5), h.chat_rx.recv())
            .await
            .expect("holder terminal timeout")
            .expect("holder terminal frame");
        let text = raw.into_text().expect("chat_event text");
        let val: Value = serde_json::from_str(&text).unwrap();
        if val.get("type").and_then(Value::as_str) == Some(CHAT_EVENT_TYPE) {
            let frame: ChatEventFrame = serde_json::from_value(val).unwrap();
            if frame.request_id == holder_req_id
                && matches!(frame.event, ChatEventData::Terminal { .. })
            {
                break frame;
            }
        }
    };
    assert!(matches!(
        holder_terminal.event,
        ChatEventData::Terminal { ref status, .. } if status == "succeeded"
    ));

    h.service.disconnect().await;
}

#[tokio::test]
async fn daemon_initial_delegation_status_backpressure_failure_cleans_placeholder_and_wakes_stop() {
    use clowder_protocol::StopOutcome;

    // 1-slot bounded outbox: submit ACK fills the single slot, causing the
    // immediate Status(running) send_out to block on backpressure while rx is
    // unconsumed.
    let mut h = Harness::new_inner(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
        Some(SERVER_GEN),
        None,
        1,
    )
    .await;

    h.service.spawn_submit(make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "status backpressure failure child",
        vec![],
    ));

    // Wait deterministically until submit ACK succeeded into the 1-slot channel
    // and Status(running) recorded its outbox row and parked on send_out.
    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status_queued = h
            .service
            .pending_outbox_rows()
            .iter()
            .any(|row| row.child_request_id == CREQ_A && row.daemon_seq == 1);
        if status_queued {
            break;
        }
        assert!(
            tokio::time::Instant::now() < ready_deadline,
            "timed out waiting for Status(running) to enter outbox under backpressure"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(h.fake.lock().unwrap().open_count, 0);

    // Fire chat_stop while Status(running) is blocked on outbox backpressure:
    // placeholder is already registered, so chat_stop parks waiting for readiness.
    let chat_clone = Arc::clone(&h.chat);
    let acc_clone = h.account.clone();
    let mut stop_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut stop_task)
            .await
            .is_err(),
        "chat_stop must wait on placeholder while Status(running) is blocked on backpressure"
    );

    // Close the receiver so Status(running) send_out fails -> enqueue_event
    // fails -> fail_accepted_child clears active_requests and publishes Some(None).
    let (_dummy_tx, dummy_rx) = mpsc::channel(1);
    let closed_rx = std::mem::replace(&mut h.delegation_rx, dummy_rx);
    drop(closed_rx);

    let stop_ack = tokio::time::timeout(Duration::from_secs(2), stop_task)
        .await
        .expect("waiting chat_stop must wake when Status(running) send fails")
        .unwrap();
    assert!(!stop_ack.ok);
    assert_eq!(stop_ack.outcome, StopOutcome::Failed);

    let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after.outcome, StopOutcome::NotActive);

    let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if h.service.active_child_count() == 0 && h.service.pending_outbox_len() == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < cleanup_deadline,
            "fail_accepted_child must clear delegation state after Status failure"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.open_count, 0);
        assert_eq!(st.interrupt_count, 0);
    }

    h.service.disconnect().await;
}

#[tokio::test]
async fn daemon_delegation_disconnect_after_chat_stop_forwarded_does_not_repeat_interrupt() {
    use clowder_protocol::StopOutcome;

    let mut h = Harness::new(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
    )
    .await;

    let init_submit = make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "running child for chat_stop then disconnect",
        vec![],
    );
    let turn_tx_a = accept_child(&mut h, init_submit).await;
    let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

    let stop_ack = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert!(stop_ack.ok);
    assert_eq!(stop_ack.outcome, StopOutcome::Accepted);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.interrupt_count, 1);
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    // Disconnect before upstream emits ExecutionInterrupted: cleanup must
    // respect TurnInterruptGate and skip a second adapter.interrupt call.
    tokio::time::timeout(Duration::from_millis(500), h.service.disconnect())
        .await
        .expect("disconnect after chat_stop must be bounded");
    assert!(turn_tx_a.is_closed());
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            st.interrupt_count, 1,
            "disconnect cleanup must not call adapter.interrupt twice after chat_stop"
        );
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after.outcome, StopOutcome::NotActive);
}

#[tokio::test]
async fn daemon_delegation_disconnect_after_delegation_cancel_forwarded_does_not_repeat_interrupt()
{
    use clowder_protocol::{DelegationCancelAckOutcome, DelegationCancelScope, StopOutcome};

    let mut h = Harness::new(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
    )
    .await;

    let init_submit = make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "running child for delegation_cancel then disconnect",
        vec![],
    );
    let turn_tx_a = accept_child(&mut h, init_submit).await;
    let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

    h.service.spawn_cancel(make_cancel_frame(
        &h,
        "can_disc_0123456789abcdef0123",
        DLG_A,
        CREQ_A,
        CSES_A,
        DelegationCancelScope::Child,
    ));
    let cancel_ack = recv_cancel_ack(&mut h.delegation_rx, "cancel before disconnect").await;
    assert!(cancel_ack.ok);
    assert_eq!(cancel_ack.outcome, DelegationCancelAckOutcome::Cancelling);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.interrupt_count, 1);
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    // Disconnect before upstream emits ExecutionInterrupted: cleanup must
    // respect TurnInterruptGate and skip a second adapter.interrupt call.
    tokio::time::timeout(Duration::from_millis(500), h.service.disconnect())
        .await
        .expect("disconnect after delegation_cancel must be bounded");
    assert!(turn_tx_a.is_closed());
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            st.interrupt_count, 1,
            "disconnect cleanup must not call adapter.interrupt twice after delegation_cancel"
        );
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after.outcome, StopOutcome::NotActive);
}

#[tokio::test]
async fn daemon_delegation_disconnect_while_cancel_interrupt_in_flight_does_not_repeat_interrupt() {
    use clowder_protocol::{DelegationCancelScope, StopOutcome};

    let interrupt_gate = Arc::new(tokio::sync::Notify::new());
    let mut behavior = ControlledBehavior::new();
    behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
    let behavior = Arc::new(behavior);
    let mut h = make_controlled_harness(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&behavior),
    )
    .await;

    let init_submit = make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "running child with wedged in-flight cancel interrupt",
        vec![],
    );
    let turn_tx_a = accept_child(&mut h, init_submit).await;
    let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

    // Issue delegation_cancel and wait deterministically until adapter.interrupt
    // has truly entered and recorded its call BEFORE the response barrier.
    h.service.spawn_cancel(make_cancel_frame(
        &h,
        "can_inflight_0123456789abcde",
        DLG_A,
        CREQ_A,
        CSES_A,
        DelegationCancelScope::Child,
    ));
    wait_for_controlled_interrupt_entered(&behavior).await;
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.interrupt_count, 1);
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }
    assert!(
        no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await,
        "delegation_cancel_ack must not be fabricated before adapter.interrupt responds"
    );

    // A concurrent chat_stop arriving while the interrupt is in flight must wait
    // on the shared gate rather than invoking adapter.interrupt a second time or
    // fabricating Accepted.
    let chat_clone = Arc::clone(&h.chat);
    let acc_clone = h.account.clone();
    let mut stop_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut stop_task)
            .await
            .is_err(),
        "concurrent chat_stop must wait on in-flight interrupt gate"
    );
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    // Keep the response barrier CLOSED (adapter never responds) and disconnect
    // before any cancel ACK returns. Disconnect must settle within the bounded
    // cleanup deadline (strictly before the 5s task abort timeout) without
    // invoking adapter.interrupt a second time.
    let service_weak = Arc::downgrade(&h.service);
    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(4), h.service.disconnect())
        .await
        .expect("disconnect while interrupt is wedged in flight must be bounded");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "disconnect must settle via bounded grace window before 5s abort"
    );

    assert!(turn_tx_a.is_closed(), "child turn receiver must be dropped");
    assert!(!h.service.is_connected());
    assert_eq!(h.service.active_child_count(), 0);
    assert_eq!(h.service.pending_outbox_len(), 0);
    assert_eq!(
        Arc::strong_count(&h.service),
        1,
        "all submit/cancel tasks must have exited with zero lingering Arc clones"
    );

    // The waiting chat_stop must observe OutcomeUnknown -> Failed (never Accepted).
    let stop_ack = tokio::time::timeout(Duration::from_secs(2), stop_task)
        .await
        .expect("waiting chat_stop must wake once in-flight interrupt settles")
        .unwrap();
    assert!(!stop_ack.ok);
    assert_eq!(
        stop_ack.outcome,
        StopOutcome::Failed,
        "unknown in-flight interrupt outcome must never fabricate Accepted"
    );
    assert!(
        no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await,
        "disconnect must not emit a fabricated Cancelling ACK"
    );

    // Exact once-only adapter.interrupt invariant and handle match.
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            st.interrupt_count, 1,
            "disconnect cleanup must not call adapter.interrupt a second time while first is in flight"
        );
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after.outcome, StopOutcome::NotActive);
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    drop(h);
    assert!(
        service_weak.upgrade().is_none(),
        "no lingering DelegationService tasks may survive disconnect"
    );
}

#[tokio::test]
async fn daemon_delegation_disconnect_in_flight_grace_and_unstarted_cleanup_interrupt_once() {
    use clowder_protocol::{DelegationCancelScope, StopOutcome};

    // Part A: An in-flight cancel interrupt that responds during the bounded
    // disconnect grace window settles promptly (without waiting the full 2s)
    // and never triggers a duplicate adapter.interrupt.
    let interrupt_gate = Arc::new(tokio::sync::Notify::new());
    let mut behavior = ControlledBehavior::new();
    behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
    let behavior = Arc::new(behavior);
    let mut h = make_controlled_harness(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&behavior),
    )
    .await;

    let submit_a = make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "running child whose in-flight interrupt responds during grace window",
        vec![],
    );
    let turn_tx_a = accept_child(&mut h, submit_a).await;
    let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

    h.service.spawn_cancel(make_cancel_frame(
        &h,
        "can_grace_0123456789abcdefgh",
        DLG_A,
        CREQ_A,
        CSES_A,
        DelegationCancelScope::Child,
    ));
    wait_for_controlled_interrupt_entered(&behavior).await;
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    let gate_release = Arc::clone(&interrupt_gate);
    let release_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        gate_release.notify_waiters();
    });

    let service_weak = Arc::downgrade(&h.service);
    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(1), h.service.disconnect())
        .await
        .expect("disconnect must wake promptly once in-flight interrupt responds");
    release_task.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "disconnect must not stall for full grace timeout after in-flight interrupt responds"
    );
    assert!(
        behavior.interrupt_completed_seen.load(Ordering::SeqCst),
        "late response during disconnect grace window must actually be consumed"
    );
    assert!(turn_tx_a.is_closed());
    assert_eq!(Arc::strong_count(&h.service), 1);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.interrupt_count, 1);
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }
    assert!(
        no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await,
        "no cancel ACK may be emitted after disconnect"
    );
    let after_a = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after_a.outcome, StopOutcome::NotActive);
    drop(h);
    assert!(service_weak.upgrade().is_none());

    // Part B: When NO interrupt was ever initiated before disconnect, bounded
    // cleanup still issues the unique adapter.interrupt call with exact handle.
    let mut h2 = Harness::new(
        ProcessLifecyclePolicy::LongLivedShared,
        capability(ProcessLifecyclePolicy::LongLivedShared),
    )
    .await;
    let submit_b = make_submit(
        &h2,
        DLG_B,
        CREQ_B,
        CSES_B,
        "running child disconnected with no prior cancel/stop",
        vec![],
    );
    let turn_tx_b = accept_child(&mut h2, submit_b).await;
    let opened_b = h2.fake.lock().unwrap().opened_turns[0].clone();
    let service_weak_b = Arc::downgrade(&h2.service);

    tokio::time::timeout(Duration::from_millis(500), h2.service.disconnect())
        .await
        .expect("unstarted disconnect cleanup must be bounded");
    assert!(turn_tx_b.is_closed());
    assert_eq!(Arc::strong_count(&h2.service), 1);
    {
        let st = h2.fake.lock().unwrap();
        assert_eq!(
            st.interrupt_count, 1,
            "disconnect cleanup must still invoke adapter.interrupt once when never initiated"
        );
        assert_eq!(
            st.interrupts,
            vec![(opened_b.native_session_id.clone(), opened_b.handle.clone())]
        );
    }
    let after_b = send_chat_stop_and_recv(&h2.chat, CSES_B, CREQ_B, &h2.account).await;
    assert_eq!(after_b.outcome, StopOutcome::NotActive);
    drop(h2);
    assert!(service_weak_b.upgrade().is_none());
}

#[tokio::test]
async fn daemon_delegation_disconnect_grace_ok_false_does_not_retry_waiting_chat_stop() {
    use clowder_protocol::{DelegationCancelScope, StopOutcome};

    let interrupt_gate = Arc::new(tokio::sync::Notify::new());
    let mut behavior =
        ControlledBehavior::with_interrupt_results([ControlledInterruptResult::NotActive]);
    behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
    let behavior = Arc::new(behavior);
    let mut h = make_controlled_harness(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&behavior),
    )
    .await;

    let init_submit = make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "running child whose in-flight interrupt returns Ok(false) during disconnect grace",
        vec![],
    );
    let turn_tx_a = accept_child(&mut h, init_submit).await;
    let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

    h.service.spawn_cancel(make_cancel_frame(
        &h,
        "can_grace_false_0123456789ab",
        DLG_A,
        CREQ_A,
        CSES_A,
        DelegationCancelScope::Child,
    ));
    wait_for_controlled_interrupt_entered(&behavior).await;
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.interrupt_count, 1);
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    // Queue a concurrent chat_stop while delegation_cancel is in flight.
    let chat_clone = Arc::clone(&h.chat);
    let acc_clone = h.account.clone();
    let mut stop_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut stop_task)
            .await
            .is_err(),
        "concurrent chat_stop must wait on in-flight interrupt gate"
    );
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    // Release Ok(false) during the 2s disconnect grace window.
    let gate_release = Arc::clone(&interrupt_gate);
    let release_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        gate_release.notify_waiters();
    });

    let service_weak = Arc::downgrade(&h.service);
    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(1), h.service.disconnect())
        .await
        .expect("disconnect must settle promptly when in-flight interrupt returns Ok(false)");
    release_task.await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(
        behavior.interrupt_completed_seen.load(Ordering::SeqCst),
        "in-flight Ok(false) response must be consumed during grace window"
    );
    assert!(turn_tx_a.is_closed(), "child turn receiver must be dropped");
    assert!(!h.service.is_connected());
    assert_eq!(h.service.active_child_count(), 0);
    assert_eq!(h.service.pending_outbox_len(), 0);
    assert_eq!(
        Arc::strong_count(&h.service),
        1,
        "all delegation tasks must exit without lingering Arc clones"
    );

    // Queued chat_stop must consume Ok(false) -> NotActive (never Accepted, never retry).
    let stop_ack = tokio::time::timeout(Duration::from_secs(2), stop_task)
        .await
        .expect("waiting chat_stop must wake on Ok(false)")
        .unwrap();
    assert!(!stop_ack.ok);
    assert_eq!(
        stop_ack.outcome,
        StopOutcome::NotActive,
        "waiting chat_stop must map Ok(false) to NotActive without retrying"
    );
    assert!(
        no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await,
        "no cancel ACK or terminal frame may be emitted after disconnect"
    );

    // Exact once-only adapter.interrupt count and handle match.
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            st.interrupt_count, 1,
            "waiting chat_stop must not issue a second adapter.interrupt after Ok(false) in grace"
        );
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after.outcome, StopOutcome::NotActive);
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    drop(h);
    assert!(service_weak.upgrade().is_none());
}

#[tokio::test]
async fn daemon_delegation_disconnect_grace_err_does_not_retry_waiting_chat_stop() {
    use clowder_protocol::{DelegationCancelScope, StopOutcome};

    let interrupt_gate = Arc::new(tokio::sync::Notify::new());
    let mut behavior =
        ControlledBehavior::with_interrupt_results([ControlledInterruptResult::UnknownError(
            "injected upstream interrupt error".into(),
        )]);
    behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
    let behavior = Arc::new(behavior);
    let mut h = make_controlled_harness(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&behavior),
    )
    .await;

    let init_submit = make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "running child whose in-flight interrupt returns Err during disconnect grace",
        vec![],
    );
    let turn_tx_a = accept_child(&mut h, init_submit).await;
    let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

    h.service.spawn_cancel(make_cancel_frame(
        &h,
        "can_grace_err_0123456789abcd",
        DLG_A,
        CREQ_A,
        CSES_A,
        DelegationCancelScope::Child,
    ));
    wait_for_controlled_interrupt_entered(&behavior).await;
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    let chat_clone = Arc::clone(&h.chat);
    let acc_clone = h.account.clone();
    let mut stop_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut stop_task)
            .await
            .is_err(),
        "concurrent chat_stop must wait on in-flight interrupt gate"
    );
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    // Release Err(AdapterError::Unknown) during the 2s disconnect grace window.
    let gate_release = Arc::clone(&interrupt_gate);
    let release_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        gate_release.notify_waiters();
    });

    let service_weak = Arc::downgrade(&h.service);
    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(1), h.service.disconnect())
        .await
        .expect("disconnect must settle promptly when in-flight interrupt returns Err");
    release_task.await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(behavior.interrupt_completed_seen.load(Ordering::SeqCst));
    assert!(turn_tx_a.is_closed(), "child turn receiver must be dropped");
    assert!(!h.service.is_connected());
    assert_eq!(h.service.active_child_count(), 0);
    assert_eq!(h.service.pending_outbox_len(), 0);
    assert_eq!(Arc::strong_count(&h.service), 1);

    // Queued chat_stop must consume Err -> Failed (never Accepted, never retry).
    let stop_ack = tokio::time::timeout(Duration::from_secs(2), stop_task)
        .await
        .expect("waiting chat_stop must wake on Err")
        .unwrap();
    assert!(!stop_ack.ok);
    assert_eq!(
        stop_ack.outcome,
        StopOutcome::Failed,
        "waiting chat_stop must map Unknown error to Failed without retrying"
    );
    assert!(
        no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await,
        "no fabricated cancel ACK or terminal frame may be emitted after disconnect"
    );

    {
        let st = h.fake.lock().unwrap();
        assert_eq!(
            st.interrupt_count, 1,
            "waiting chat_stop must not issue a second adapter.interrupt after Err in grace"
        );
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after.outcome, StopOutcome::NotActive);
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    drop(h);
    assert!(service_weak.upgrade().is_none());
}

#[tokio::test]
async fn daemon_delegation_online_mixed_concurrent_interrupt_failure_does_not_retry() {
    use clowder_protocol::{DelegationCancelAckOutcome, DelegationCancelScope, StopOutcome};

    // Case 1: Online mixed concurrency where first call returns Ok(false).
    {
        let interrupt_gate = Arc::new(tokio::sync::Notify::new());
        let mut behavior =
            ControlledBehavior::with_interrupt_results([ControlledInterruptResult::NotActive]);
        behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
        let behavior = Arc::new(behavior);
        let mut h = make_controlled_harness(
            ProcessLifecyclePolicy::LongLivedShared,
            Arc::clone(&behavior),
        )
        .await;

        let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "online mixed false", vec![]);
        let turn_tx_a = accept_child(&mut h, submit_a).await;
        let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

        h.service.spawn_cancel(make_cancel_frame(
            &h,
            "can_online_false_0123456789a",
            DLG_A,
            CREQ_A,
            CSES_A,
            DelegationCancelScope::Child,
        ));
        wait_for_controlled_interrupt_entered(&behavior).await;

        let chat_clone = Arc::clone(&h.chat);
        let acc_clone = h.account.clone();
        let mut stop_task = tokio::spawn(async move {
            send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut stop_task)
                .await
                .is_err()
        );
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

        interrupt_gate.notify_waiters();

        let cancel_ack = recv_cancel_ack(&mut h.delegation_rx, "online false cancel ack").await;
        assert!(cancel_ack.ok);
        assert_eq!(cancel_ack.outcome, DelegationCancelAckOutcome::NotFound);

        let stop_ack = tokio::time::timeout(Duration::from_secs(2), stop_task)
            .await
            .expect("waiting chat_stop must finish after Ok(false)")
            .unwrap();
        assert!(!stop_ack.ok);
        assert_eq!(stop_ack.outcome, StopOutcome::NotActive);

        // Even an additional chat_stop while the delegation turn is still
        // registered must not re-invoke adapter.interrupt on this turn.
        let follow_up = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
        assert!(!follow_up.ok);
        assert_eq!(follow_up.outcome, StopOutcome::NotActive);
        {
            let st = h.fake.lock().unwrap();
            assert_eq!(st.interrupt_count, 1);
            assert_eq!(
                st.interrupts,
                vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
            );
        }

        let service_weak = Arc::downgrade(&h.service);
        tokio::time::timeout(Duration::from_millis(500), h.service.disconnect())
            .await
            .expect("bounded disconnect");
        assert!(turn_tx_a.is_closed());
        assert_eq!(Arc::strong_count(&h.service), 1);
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);
        drop(h);
        assert!(service_weak.upgrade().is_none());
    }

    // Case 2: Online mixed concurrency where first call returns Err(AdapterError::Unknown).
    {
        let interrupt_gate = Arc::new(tokio::sync::Notify::new());
        let mut behavior =
            ControlledBehavior::with_interrupt_results([ControlledInterruptResult::UnknownError(
                "injected upstream 500".into(),
            )]);
        behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
        let behavior = Arc::new(behavior);
        let mut h = make_controlled_harness(
            ProcessLifecyclePolicy::LongLivedShared,
            Arc::clone(&behavior),
        )
        .await;

        let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "online mixed err", vec![]);
        let turn_tx_a = accept_child(&mut h, submit_a).await;
        let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

        h.service.spawn_cancel(make_cancel_frame(
            &h,
            "can_online_err_0123456789abc",
            DLG_A,
            CREQ_A,
            CSES_A,
            DelegationCancelScope::Child,
        ));
        wait_for_controlled_interrupt_entered(&behavior).await;

        let chat_clone = Arc::clone(&h.chat);
        let acc_clone = h.account.clone();
        let mut stop_task = tokio::spawn(async move {
            send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut stop_task)
                .await
                .is_err()
        );
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

        interrupt_gate.notify_waiters();

        let cancel_ack = recv_cancel_ack(&mut h.delegation_rx, "online err cancel ack").await;
        assert!(!cancel_ack.ok);
        assert_eq!(cancel_ack.outcome, DelegationCancelAckOutcome::Rejected);
        assert_eq!(cancel_ack.error.as_deref(), Some("query_failed"));

        let stop_ack = tokio::time::timeout(Duration::from_secs(2), stop_task)
            .await
            .expect("waiting chat_stop must finish after Err")
            .unwrap();
        assert!(!stop_ack.ok);
        assert_eq!(stop_ack.outcome, StopOutcome::Failed);
        assert!(
            no_more_frames_within(&mut h.delegation_rx, Duration::from_millis(80)).await,
            "no fabricated terminal frame after failed interrupt"
        );
        {
            let st = h.fake.lock().unwrap();
            assert_eq!(st.interrupt_count, 1);
            assert_eq!(
                st.interrupts,
                vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
            );
        }

        let service_weak = Arc::downgrade(&h.service);
        tokio::time::timeout(Duration::from_millis(500), h.service.disconnect())
            .await
            .expect("bounded disconnect");
        assert!(turn_tx_a.is_closed());
        assert_eq!(Arc::strong_count(&h.service), 1);
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);
        drop(h);
        assert!(service_weak.upgrade().is_none());
    }

    // Case 3: Online mixed concurrency preserves StopOutcome::Conflict for Protocol error.
    {
        let interrupt_gate = Arc::new(tokio::sync::Notify::new());
        let mut behavior =
            ControlledBehavior::with_interrupt_results([ControlledInterruptResult::ProtocolError(
                "malformed interrupt json".into(),
            )]);
        behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
        let behavior = Arc::new(behavior);
        let mut h = make_controlled_harness(
            ProcessLifecyclePolicy::LongLivedShared,
            Arc::clone(&behavior),
        )
        .await;

        let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "online mixed conflict", vec![]);
        let turn_tx_a = accept_child(&mut h, submit_a).await;

        h.service.spawn_cancel(make_cancel_frame(
            &h,
            "can_online_proto_0123456789a",
            DLG_A,
            CREQ_A,
            CSES_A,
            DelegationCancelScope::Child,
        ));
        wait_for_controlled_interrupt_entered(&behavior).await;

        let chat_clone = Arc::clone(&h.chat);
        let acc_clone = h.account.clone();
        let mut stop_task = tokio::spawn(async move {
            send_chat_stop_and_recv(&chat_clone, CSES_A, CREQ_A, &acc_clone).await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut stop_task)
                .await
                .is_err()
        );

        interrupt_gate.notify_waiters();

        let cancel_ack = recv_cancel_ack(&mut h.delegation_rx, "online proto cancel ack").await;
        assert!(!cancel_ack.ok);
        assert_eq!(cancel_ack.outcome, DelegationCancelAckOutcome::Rejected);
        assert_eq!(cancel_ack.error.as_deref(), Some("query_failed"));

        let stop_ack = tokio::time::timeout(Duration::from_secs(2), stop_task)
            .await
            .expect("waiting chat_stop must receive Conflict")
            .unwrap();
        assert!(!stop_ack.ok);
        assert_eq!(stop_ack.outcome, StopOutcome::Conflict);
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

        let service_weak = Arc::downgrade(&h.service);
        tokio::time::timeout(Duration::from_millis(500), h.service.disconnect())
            .await
            .expect("bounded disconnect");
        assert!(turn_tx_a.is_closed());
        assert_eq!(Arc::strong_count(&h.service), 1);
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);
        drop(h);
        assert!(service_weak.upgrade().is_none());
    }
}

#[tokio::test]
async fn daemon_delegation_concurrent_same_and_different_cancel_id_failure_calls_interrupt_once() {
    use clowder_protocol::{DelegationCancelAckOutcome, DelegationCancelScope, StopOutcome};

    // Case 1: Concurrent same + different cancel_id when first call returns Err(Unknown).
    {
        let interrupt_gate = Arc::new(tokio::sync::Notify::new());
        let mut behavior =
            ControlledBehavior::with_interrupt_results([ControlledInterruptResult::UnknownError(
                "injected upstream failure".into(),
            )]);
        behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
        let behavior = Arc::new(behavior);
        let mut h = make_controlled_harness(
            ProcessLifecyclePolicy::LongLivedShared,
            Arc::clone(&behavior),
        )
        .await;

        let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "concurrent cancel err", vec![]);
        let turn_tx_a = accept_child(&mut h, submit_a).await;
        let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

        let c_same = make_cancel_frame(
            &h,
            "can_fail_same_0123456789abcd",
            DLG_A,
            CREQ_A,
            CSES_A,
            DelegationCancelScope::Child,
        );
        let c_diff = make_cancel_frame(
            &h,
            "can_fail_diff_0123456789abcd",
            DLG_A,
            CREQ_A,
            CSES_A,
            DelegationCancelScope::Tree,
        );
        h.service.spawn_cancel(c_same.clone());
        wait_for_controlled_interrupt_entered(&behavior).await;
        h.service.spawn_cancel(c_same);
        h.service.spawn_cancel(c_diff);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

        interrupt_gate.notify_waiters();

        let mut acks = Vec::new();
        for i in 0..3 {
            acks.push(recv_cancel_ack(&mut h.delegation_rx, &format!("err ack {i}")).await);
        }
        assert!(acks.iter().all(|a| {
            !a.ok
                && a.outcome == DelegationCancelAckOutcome::Rejected
                && a.error.as_deref() == Some("query_failed")
        }));
        assert_eq!(
            acks.iter()
                .filter(|a| a.cancel_id == "can_fail_same_0123456789abcd")
                .count(),
            2
        );
        assert_eq!(
            acks.iter()
                .filter(|a| a.cancel_id == "can_fail_diff_0123456789abcd")
                .count(),
            1
        );
        {
            let st = h.fake.lock().unwrap();
            assert_eq!(
                st.interrupt_count, 1,
                "same/different cancel_id concurrent failure must invoke adapter.interrupt once"
            );
            assert_eq!(
                st.interrupts,
                vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
            );
        }

        let service_weak = Arc::downgrade(&h.service);
        tokio::time::timeout(Duration::from_millis(500), h.service.disconnect())
            .await
            .expect("bounded disconnect");
        assert!(turn_tx_a.is_closed());
        assert_eq!(Arc::strong_count(&h.service), 1);
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);
        let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
        assert_eq!(after.outcome, StopOutcome::NotActive);
        drop(h);
        assert!(service_weak.upgrade().is_none());
    }

    // Case 2: Concurrent same + different cancel_id when first call returns Ok(false).
    {
        let interrupt_gate = Arc::new(tokio::sync::Notify::new());
        let mut behavior =
            ControlledBehavior::with_interrupt_results([ControlledInterruptResult::NotActive]);
        behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
        let behavior = Arc::new(behavior);
        let mut h = make_controlled_harness(
            ProcessLifecyclePolicy::LongLivedShared,
            Arc::clone(&behavior),
        )
        .await;

        let submit_a = make_submit(&h, DLG_A, CREQ_A, CSES_A, "concurrent cancel false", vec![]);
        let turn_tx_a = accept_child(&mut h, submit_a).await;
        let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

        let c_same = make_cancel_frame(
            &h,
            "can_nact_same_0123456789abcd",
            DLG_A,
            CREQ_A,
            CSES_A,
            DelegationCancelScope::Child,
        );
        let c_diff = make_cancel_frame(
            &h,
            "can_nact_diff_0123456789abcd",
            DLG_A,
            CREQ_A,
            CSES_A,
            DelegationCancelScope::Tree,
        );
        h.service.spawn_cancel(c_same.clone());
        wait_for_controlled_interrupt_entered(&behavior).await;
        h.service.spawn_cancel(c_same);
        h.service.spawn_cancel(c_diff);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

        interrupt_gate.notify_waiters();

        let mut acks = Vec::new();
        for i in 0..3 {
            acks.push(recv_cancel_ack(&mut h.delegation_rx, &format!("false ack {i}")).await);
        }
        assert!(
            acks.iter()
                .all(|a| a.ok && a.outcome == DelegationCancelAckOutcome::NotFound)
        );
        assert_eq!(
            acks.iter()
                .filter(|a| a.cancel_id == "can_nact_same_0123456789abcd")
                .count(),
            2
        );
        assert_eq!(
            acks.iter()
                .filter(|a| a.cancel_id == "can_nact_diff_0123456789abcd")
                .count(),
            1
        );
        {
            let st = h.fake.lock().unwrap();
            assert_eq!(st.interrupt_count, 1);
            assert_eq!(
                st.interrupts,
                vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
            );
        }

        let service_weak = Arc::downgrade(&h.service);
        tokio::time::timeout(Duration::from_millis(500), h.service.disconnect())
            .await
            .expect("bounded disconnect");
        assert!(turn_tx_a.is_closed());
        assert_eq!(Arc::strong_count(&h.service), 1);
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);
        let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
        assert_eq!(after.outcome, StopOutcome::NotActive);
        drop(h);
        assert!(service_weak.upgrade().is_none());
    }
}

#[tokio::test]
async fn daemon_ordinary_chat_stop_queued_waiter_does_not_retry_while_new_explicit_retry_allowed() {
    use clowder_protocol::StopOutcome;

    let interrupt_gate = Arc::new(tokio::sync::Notify::new());
    let mut behavior = ControlledBehavior::with_interrupt_results([
        ControlledInterruptResult::UnknownError("injected http 500".into()),
        ControlledInterruptResult::NotActive,
    ]);
    behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
    let behavior = Arc::new(behavior);
    let mut h = make_controlled_harness(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&behavior),
    )
    .await;

    let ord_req = "req_ord_retry_0123456789abcd";
    let ord_ses = "ses_ord_retry_0123456789abcd";
    h.chat.spawn_submit(
        make_ordinary_submit(&h, ord_req, ord_ses),
        h.chat_tx.clone(),
    );
    let turn_tx = wait_for_turn_sender(&h.fake, 0).await;
    let opened = h.fake.lock().unwrap().opened_turns[0].clone();

    // First ordinary chat_stop enters adapter.interrupt and waits on barrier.
    let chat_1 = Arc::clone(&h.chat);
    let acc_1 = h.account.clone();
    let stop_1 =
        tokio::spawn(
            async move { send_chat_stop_and_recv(&chat_1, ord_ses, ord_req, &acc_1).await },
        );
    wait_for_controlled_interrupt_entered(&behavior).await;
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    // Concurrent queued chat_stop waits on the same in-flight attempt.
    let chat_waiter = Arc::clone(&h.chat);
    let acc_waiter = h.account.clone();
    let mut stop_waiter = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_waiter, ord_ses, ord_req, &acc_waiter).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut stop_waiter)
            .await
            .is_err()
    );

    // Release attempt #1 -> Err(Unknown). Both caller and queued waiter must
    // receive Failed with total interrupt_count == 1 (no automatic retry).
    interrupt_gate.notify_waiters();
    let ack_1 = tokio::time::timeout(Duration::from_secs(2), stop_1)
        .await
        .expect("stop_1 must finish")
        .unwrap();
    let ack_waiter = tokio::time::timeout(Duration::from_secs(2), stop_waiter)
        .await
        .expect("queued waiter must finish without retrying")
        .unwrap();
    assert!(!ack_1.ok);
    assert_eq!(ack_1.outcome, StopOutcome::Failed);
    assert!(!ack_waiter.ok);
    assert_eq!(ack_waiter.outcome, StopOutcome::Failed);
    assert_eq!(
        h.fake.lock().unwrap().interrupt_count,
        1,
        "queued ordinary chat_stop waiter must not auto-retry failed attempt"
    );

    // After attempt #1 has completed, a NEW explicit ordinary chat_stop retry
    // is still permitted (preserving stop_and_status.rs:562-596).
    let chat_2 = Arc::clone(&h.chat);
    let acc_2 = h.account.clone();
    let stop_2 =
        tokio::spawn(
            async move { send_chat_stop_and_recv(&chat_2, ord_ses, ord_req, &acc_2).await },
        );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if h.fake.lock().unwrap().interrupt_count >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "new explicit ordinary chat_stop retry must enter adapter.interrupt"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    interrupt_gate.notify_waiters();
    let ack_2 = tokio::time::timeout(Duration::from_secs(2), stop_2)
        .await
        .expect("explicit retry stop_2 must finish")
        .unwrap();
    assert!(!ack_2.ok);
    assert_eq!(ack_2.outcome, StopOutcome::NotActive);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.interrupt_count, 2);
        assert_eq!(
            st.interrupts,
            vec![
                (opened.native_session_id.clone(), opened.handle.clone()),
                (opened.native_session_id.clone(), opened.handle.clone()),
            ]
        );
    }

    // No fabricated interrupted terminal: natural completion still succeeds.
    turn_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: opened.native_session_id.clone(),
        }))
        .unwrap();
    let mut saw_succeeded = false;
    let term_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < term_deadline {
        if let Ok(Some(Message::Text(text))) =
            tokio::time::timeout(Duration::from_millis(200), h.chat_rx.recv()).await
        {
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "chat_event" && value["event"]["kind"] == "terminal" {
                assert_eq!(value["event"]["status"], "succeeded");
                saw_succeeded = true;
                break;
            }
        }
    }
    assert!(
        saw_succeeded,
        "ordinary turn must complete naturally as succeeded"
    );
    let after = send_chat_stop_and_recv(&h.chat, ord_ses, ord_req, &h.account).await;
    assert_eq!(after.outcome, StopOutcome::NotActive);
    h.service.disconnect().await;
}

#[tokio::test]
async fn daemon_delegation_disconnect_while_chat_stop_holds_interrupt_in_flight_does_not_repeat_interrupt()
 {
    use clowder_protocol::StopOutcome;

    let interrupt_gate = Arc::new(tokio::sync::Notify::new());
    let mut behavior =
        ControlledBehavior::with_interrupt_results([ControlledInterruptResult::UnknownError(
            "injected upstream error".into(),
        )]);
    behavior.interrupt_gate = Some(Arc::clone(&interrupt_gate));
    let behavior = Arc::new(behavior);
    let mut h = make_controlled_harness(
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&behavior),
    )
    .await;

    let init_submit = make_submit(
        &h,
        DLG_A,
        CREQ_A,
        CSES_A,
        "running child where chat_stop holds in-flight interrupt on disconnect",
        vec![],
    );
    let turn_tx_a = accept_child(&mut h, init_submit).await;
    let opened_a = h.fake.lock().unwrap().opened_turns[0].clone();

    // Reverse ownership: chat_stop claims the gate first and blocks in adapter.interrupt.
    let chat_holder = Arc::clone(&h.chat);
    let acc_holder = h.account.clone();
    let holder_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_holder, CSES_A, CREQ_A, &acc_holder).await
    });
    wait_for_controlled_interrupt_entered(&behavior).await;
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);

    // Second concurrent chat_stop waits on the in-flight gate.
    let chat_waiter = Arc::clone(&h.chat);
    let acc_waiter = h.account.clone();
    let mut waiter_task = tokio::spawn(async move {
        send_chat_stop_and_recv(&chat_waiter, CSES_A, CREQ_A, &acc_waiter).await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut waiter_task)
            .await
            .is_err()
    );

    // Release Err during disconnect grace window; runner must wait boundedly
    // and never call adapter.interrupt a second time.
    let gate_release = Arc::clone(&interrupt_gate);
    let release_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        gate_release.notify_waiters();
    });

    let service_weak = Arc::downgrade(&h.service);
    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(1), h.service.disconnect())
        .await
        .expect("disconnect while chat_stop holds in-flight interrupt must be bounded");
    release_task.await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(turn_tx_a.is_closed());
    assert_eq!(Arc::strong_count(&h.service), 1);

    let holder_ack = tokio::time::timeout(Duration::from_secs(2), holder_task)
        .await
        .expect("holder chat_stop must finish")
        .unwrap();
    let waiter_ack = tokio::time::timeout(Duration::from_secs(2), waiter_task)
        .await
        .expect("waiter chat_stop must finish without retrying")
        .unwrap();
    assert!(!holder_ack.ok);
    assert_eq!(holder_ack.outcome, StopOutcome::Failed);
    assert!(!waiter_ack.ok);
    assert_eq!(waiter_ack.outcome, StopOutcome::Failed);
    {
        let st = h.fake.lock().unwrap();
        assert_eq!(st.interrupt_count, 1);
        assert_eq!(
            st.interrupts,
            vec![(opened_a.native_session_id.clone(), opened_a.handle.clone())]
        );
    }

    let after = send_chat_stop_and_recv(&h.chat, CSES_A, CREQ_A, &h.account).await;
    assert_eq!(after.outcome, StopOutcome::NotActive);
    assert_eq!(h.fake.lock().unwrap().interrupt_count, 1);
    drop(h);
    assert!(service_weak.upgrade().is_none());
}

#[tokio::test]
async fn daemon_ordinary_chat_stop_readiness_waiters_share_immediate_result_without_retry() {
    use clowder_protocol::StopOutcome;

    let cases = [
        (
            "unknown_err",
            "req_ord_rdy_unk_0123456789ab",
            "ses_ord_rdy_unk_0123456789ab",
            ControlledInterruptResult::UnknownError("injected immediate http 500".into()),
            StopOutcome::Failed,
            ControlledInterruptResult::NotActive,
            StopOutcome::NotActive,
        ),
        (
            "ok_false",
            "req_ord_rdy_off_0123456789ab",
            "ses_ord_rdy_off_0123456789ab",
            ControlledInterruptResult::NotActive,
            StopOutcome::NotActive,
            ControlledInterruptResult::ProtocolError("injected retry protocol err".into()),
            StopOutcome::Conflict,
        ),
        (
            "protocol_err",
            "req_ord_rdy_pro_0123456789ab",
            "ses_ord_rdy_pro_0123456789ab",
            ControlledInterruptResult::ProtocolError("injected immediate protocol err".into()),
            StopOutcome::Conflict,
            ControlledInterruptResult::UnknownError("injected retry http 502".into()),
            StopOutcome::Failed,
        ),
    ];

    for (label, ord_req, ord_ses, first_result, expected_first, second_result, expected_second) in
        cases
    {
        assert_ne!(
            expected_first, expected_second,
            "{label}: second FIFO outcome must differ from first to catch unintended retry"
        );
        let open_gate = Arc::new(tokio::sync::Notify::new());
        // Deliberately leave `interrupt_gate: None` so the first
        // `adapter.interrupt` resolves on its very first poll right after
        // `open_gate` is released.
        let mut behavior =
            ControlledBehavior::with_interrupt_results([first_result, second_result]);
        behavior.open_gate = Some(Arc::clone(&open_gate));
        let behavior = Arc::new(behavior);
        let mut h = make_controlled_harness(
            ProcessLifecyclePolicy::LongLivedShared,
            Arc::clone(&behavior),
        )
        .await;

        h.chat.spawn_submit(
            make_ordinary_submit(&h, ord_req, ord_ses),
            h.chat_tx.clone(),
        );
        wait_for_controlled_open_entered(&behavior).await;
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 0);

        // Queue two ordinary chat_stop requests BEFORE open_turn completes so
        // both bind to the initial attempt epoch and wait on adapter readiness.
        let chat_a = Arc::clone(&h.chat);
        let acc_a = h.account.clone();
        let req_a = ord_req.to_owned();
        let ses_a = ord_ses.to_owned();
        let mut stop_a =
            tokio::spawn(
                async move { send_chat_stop_and_recv(&chat_a, &ses_a, &req_a, &acc_a).await },
            );

        let chat_b = Arc::clone(&h.chat);
        let acc_b = h.account.clone();
        let req_b = ord_req.to_owned();
        let ses_b = ord_ses.to_owned();
        let mut stop_b =
            tokio::spawn(
                async move { send_chat_stop_and_recv(&chat_b, &ses_b, &req_b, &acc_b).await },
            );

        // Confirm both stops are actively parked on readiness before opening.
        assert!(
            tokio::time::timeout(Duration::from_millis(40), &mut stop_a)
                .await
                .is_err(),
            "{label}: stop_a must still wait on open_gate"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(40), &mut stop_b)
                .await
                .is_err(),
            "{label}: stop_b must still wait on open_gate"
        );
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 0);

        // Release open_gate. The first waiter claims NotStarted and finishes
        // adapter.interrupt immediately on its first poll; the second waiter
        // must consume that exact first outcome without issuing a second call.
        open_gate.notify_one();

        let ack_a = tokio::time::timeout(Duration::from_secs(2), stop_a)
            .await
            .expect("stop_a must complete after open_gate release")
            .unwrap();
        let ack_b = tokio::time::timeout(Duration::from_secs(2), stop_b)
            .await
            .expect("stop_b must complete after open_gate release")
            .unwrap();
        assert!(!ack_a.ok, "{label}: stop_a must not fabricate ok=true");
        assert!(!ack_b.ok, "{label}: stop_b must not fabricate ok=true");
        assert_eq!(ack_a.outcome, expected_first, "{label}: stop_a outcome");
        assert_eq!(ack_b.outcome, expected_first, "{label}: stop_b outcome");

        let turn_tx = wait_for_turn_sender(&h.fake, 0).await;
        let opened = h.fake.lock().unwrap().opened_turns[0].clone();
        {
            let st = h.fake.lock().unwrap();
            assert_eq!(
                st.interrupt_count, 1,
                "{label}: readiness waiters must share the single initial interrupt attempt"
            );
            assert_eq!(
                st.interrupts,
                vec![(opened.native_session_id.clone(), opened.handle.clone())],
                "{label}: exact native handle must match"
            );
        }

        // After attempt #1 has completed, a NEW explicit ordinary chat_stop
        // arriving now is eligible to initiate attempt #2 and consume the
        // second scripted FIFO outcome.
        let retry_ack = send_chat_stop_and_recv(&h.chat, ord_ses, ord_req, &h.account).await;
        assert!(!retry_ack.ok, "{label}: retry must not fabricate ok=true");
        assert_eq!(
            retry_ack.outcome, expected_second,
            "{label}: new explicit stop must consume second FIFO result"
        );
        {
            let st = h.fake.lock().unwrap();
            assert_eq!(
                st.interrupt_count, 2,
                "{label}: new explicit stop after completion must invoke adapter.interrupt"
            );
            assert_eq!(
                st.interrupts,
                vec![
                    (opened.native_session_id.clone(), opened.handle.clone()),
                    (opened.native_session_id.clone(), opened.handle.clone()),
                ],
                "{label}: both attempts must target the exact native handle"
            );
        }

        // Natural turn completion still succeeds with no fabricated interrupted
        // terminal, and final stops return NotActive (including cross-session
        // check proving the active_requests entry was removed).
        turn_tx
            .send(Ok(AdapterEvent::ExecutionSucceeded {
                session_id: opened.native_session_id.clone(),
            }))
            .unwrap();
        let mut saw_succeeded = false;
        let term_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < term_deadline {
            if let Ok(Some(Message::Text(text))) =
                tokio::time::timeout(Duration::from_millis(200), h.chat_rx.recv()).await
            {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["type"] == "chat_event" && value["event"]["kind"] == "terminal" {
                    assert_eq!(
                        value["event"]["status"], "succeeded",
                        "{label}: natural turn completion must remain succeeded"
                    );
                    saw_succeeded = true;
                    break;
                }
            }
        }
        assert!(
            saw_succeeded,
            "{label}: ordinary turn must emit succeeded terminal"
        );

        let after_same = send_chat_stop_and_recv(&h.chat, ord_ses, ord_req, &h.account).await;
        assert_eq!(after_same.outcome, StopOutcome::NotActive);
        let after_other_session =
            send_chat_stop_and_recv(&h.chat, "ses_other_0123456789abcdef01", ord_req, &h.account)
                .await;
        assert_eq!(
            after_other_session.outcome,
            StopOutcome::NotActive,
            "{label}: active_requests key must be deleted after turn completion"
        );
        assert_eq!(h.fake.lock().unwrap().interrupt_count, 2);

        h.service.disconnect().await;
    }
}
