//! Integration tests for S6-1a: Daemon Adapter seam/factory, opaque native turn
//! handles, per-turn model/effort/config_options survival, interaction
//! round-trips through ChatService, bounded stdio process lifecycle, shutdown
//! leak freedom, generation-scoped capability clearing, and recovery
//! NeedsVerification guardrails.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clowder_daemon::adapter::{
    AdapterCapabilities, AdapterDirectoryProbe, AdapterFactory, AdapterFuture,
    AdapterLaunchOptions, AdapterLaunchRequest, AdapterRegistry, AdapterTurn, AgentAdapter,
    BoundedStdioProcess, ConfigOptionChoice, ConfigOptionOverride, ConfigOptionSpec, McpInjection,
    NativeTurnHandle, ProcessLifecyclePolicy, SessionAdoptRequest, SessionCreateOutcome,
    SessionCreateRequest, StdioShutdownPolicy, TurnRequest,
};
use clowder_daemon::chat::{ChatService, ChatTurnOptions};
use clowder_daemon::opencode::{
    AdapterError, AdapterEvent, FormDetail, FormField, FormInfo, FormOption, FormState,
    ModelOption, ModelRef, PermissionDecision, PermissionRequest, PermissionSource, SessionInfo,
    TurnResult, TurnStatus,
};
use clowder_daemon::targets::{InstanceDef, TargetRegistry, current_system_account};
use clowder_protocol::{
    CHAT_STOP_TYPE, CHAT_SUBMIT_TYPE, CHAT_SYNC_REQUEST_TYPE, ChatInteractionReply, ChatStop,
    ChatSubmit, ChatSyncRequest, ChatSyncSessionCursor, InteractionAnswerValue,
    InteractionDecision, InteractionKind, InteractionOutcome, StopOutcome,
    TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE,
    TargetRequest,
};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

fn account() -> String {
    current_system_account().unwrap()
}

fn make_state_dir(work: &TempDir, name: &str) -> PathBuf {
    let dir = work.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn make_project_dir(work: &TempDir, name: &str) -> PathBuf {
    let dir = work.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn make_instance_def(work: &TempDir, id: &str, tool: &str, binary: PathBuf) -> InstanceDef {
    InstanceDef {
        id: id.into(),
        tool: tool.into(),
        binary,
        root: work.path().join(format!("root-{id}")),
        allowed_directories: vec![work.path().to_path_buf()],
        allowed_git_metadata_roots: Vec::new(),
        system_account: Some(account()),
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

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error();
    err.raw_os_error() != Some(libc::ESRCH)
}

#[derive(Clone)]
struct RecordedTurnOpen {
    native_session_id: String,
    request: TurnRequest,
    handle: String,
}

#[derive(Clone)]
struct RecordedPermissionReply {
    native_session_id: String,
    request_id: String,
    decision: PermissionDecision,
    message: Option<String>,
}

#[derive(Clone)]
struct RecordedFormReply {
    native_session_id: String,
    form_id: String,
    answer: Map<String, Value>,
}

#[derive(Clone)]
struct RecordedFormCancel {
    native_session_id: String,
    form_id: String,
    message: Option<String>,
}

#[derive(Clone)]
enum RecoveryBehavior {
    Unsupported,
    Result(Box<TurnResult>),
}

struct FakeToolState {
    probe_capabilities: Option<AdapterCapabilities>,
    probe_models: Vec<ModelOption>,
    probe_error: Option<AdapterError>,
    session_capabilities: Option<AdapterCapabilities>,
    next_turn_handles: Vec<String>,
    session_seq: usize,
    launch_count: usize,
    shutdown_count: usize,
    launched_options: Vec<AdapterLaunchOptions>,
    created_sessions: Vec<SessionCreateRequest>,
    adopted_sessions: Vec<SessionAdoptRequest>,
    opened_turns: Vec<RecordedTurnOpen>,
    interrupts: Vec<(String, String)>,
    pending_permissions: HashMap<String, PermissionRequest>,
    pending_forms: HashMap<String, FormDetail>,
    permission_replies: Vec<RecordedPermissionReply>,
    form_replies: Vec<RecordedFormReply>,
    form_cancels: Vec<RecordedFormCancel>,
    turn_senders: Vec<mpsc::UnboundedSender<Result<AdapterEvent, AdapterError>>>,
    recovery_behavior: RecoveryBehavior,
    recover_calls: usize,
    spawned_pids: Vec<u32>,
}

impl Default for FakeToolState {
    fn default() -> Self {
        Self {
            probe_capabilities: Some(AdapterCapabilities {
                interactions: vec!["permission".into(), "question".into()],
                supports_interrupt: true,
                supports_permission_reject_message: true,
                supports_history_replay: true,
                supports_steer: false,
                supports_tool_injection: true,
                supports_config_options: true,
                config_options: vec![ConfigOptionSpec {
                    id: "reasoning_effort".into(),
                    label: "Reasoning Effort".into(),
                    kind: "select".into(),
                    current_value: Some("medium".into()),
                    choices: vec![
                        ConfigOptionChoice {
                            value: "medium".into(),
                            label: "Medium".into(),
                            description: None,
                        },
                        ConfigOptionChoice {
                            value: "high".into(),
                            label: "High".into(),
                            description: Some("Deeper analysis".into()),
                        },
                    ],
                }],
            }),
            probe_models: vec![ModelOption {
                provider_id: "fake-provider".into(),
                id: "fake-model-1".into(),
                model_id: "fake-model-1".into(),
                name: "Fake Model 1".into(),
                enabled: true,
                status: "active".into(),
                variants: vec!["medium".into(), "high".into()],
                tools: true,
            }],
            probe_error: None,
            session_capabilities: None,
            next_turn_handles: Vec::new(),
            session_seq: 0,
            launch_count: 0,
            shutdown_count: 0,
            launched_options: Vec::new(),
            created_sessions: Vec::new(),
            adopted_sessions: Vec::new(),
            opened_turns: Vec::new(),
            interrupts: Vec::new(),
            pending_permissions: HashMap::new(),
            pending_forms: HashMap::new(),
            permission_replies: Vec::new(),
            form_replies: Vec::new(),
            form_cancels: Vec::new(),
            turn_senders: Vec::new(),
            recovery_behavior: RecoveryBehavior::Unsupported,
            recover_calls: 0,
            spawned_pids: Vec::new(),
        }
    }
}

struct FakeTurn {
    native_session_id: String,
    turn_handle: NativeTurnHandle,
    rx: UnboundedReceiver<Result<AdapterEvent, AdapterError>>,
    terminal: Option<TurnStatus>,
}

impl AdapterTurn for FakeTurn {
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
                        _ => {}
                    }
                    Ok(Some(event))
                }
                Some(Err(err)) => Err(err),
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
            final_texts: Vec::new(),
            deltas: Vec::new(),
            tools: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
            unknown_events: Vec::new(),
        }
    }
}

struct FakeAdapter {
    state: Arc<Mutex<FakeToolState>>,
    exited: AtomicBool,
    turn_seq: AtomicUsize,
    process: Option<BoundedStdioProcess>,
}

impl AgentAdapter for FakeAdapter {
    fn process_exited(&self) -> bool {
        if self.exited.load(Ordering::SeqCst) {
            return true;
        }
        self.process
            .as_ref()
            .is_some_and(BoundedStdioProcess::has_exited)
    }

    fn probe_directory<'a>(
        &'a self,
        _directory: &'a Path,
    ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
        Box::pin(async move {
            let st = self.state.lock().unwrap();
            if let Some(error) = st.probe_error.clone() {
                return Err(error);
            }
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
            let native_id = format!("native-fake-session-{}", st.session_seq);
            st.created_sessions.push(request.clone());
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
            st.adopted_sessions.push(request);
            Ok(st.session_capabilities.clone())
        })
    }

    fn open_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        request: TurnRequest,
    ) -> AdapterFuture<'a, Result<Box<dyn AdapterTurn>, AdapterError>> {
        let native_session_id = native_session_id.to_owned();
        Box::pin(async move {
            let (tx, rx) = mpsc::unbounded_channel();
            let handle = {
                let mut st = self.state.lock().unwrap();
                let handle = if !st.next_turn_handles.is_empty() {
                    st.next_turn_handles.remove(0)
                } else {
                    let seq = self.turn_seq.fetch_add(1, Ordering::SeqCst) + 1;
                    format!("opaque-turn-handle-{seq}")
                };
                st.opened_turns.push(RecordedTurnOpen {
                    native_session_id: native_session_id.clone(),
                    request,
                    handle: handle.clone(),
                });
                st.turn_senders.push(tx);
                handle
            };
            Ok(Box::new(FakeTurn {
                native_session_id,
                turn_handle: NativeTurnHandle::new(handle),
                rx,
                terminal: None,
            }) as Box<dyn AdapterTurn>)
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
            self.state
                .lock()
                .unwrap()
                .interrupts
                .push((native_session_id, handle));
            Ok(true)
        })
    }

    fn get_permission<'a>(
        &'a self,
        _native_session_id: &'a str,
        request_id: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
        let request_id = request_id.to_owned();
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .pending_permissions
                .get(&request_id)
                .cloned()
                .ok_or(AdapterError::InteractionNotPending)
        })
    }

    fn reply_permission<'a>(
        &'a self,
        native_session_id: &'a str,
        request_id: &'a str,
        decision: PermissionDecision,
        message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        let native_session_id = native_session_id.to_owned();
        let request_id = request_id.to_owned();
        let message = message.map(str::to_owned);
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.pending_permissions.remove(&request_id);
            st.permission_replies.push(RecordedPermissionReply {
                native_session_id,
                request_id,
                decision,
                message,
            });
            Ok(())
        })
    }

    fn get_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        form_id: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
        let form_id = form_id.to_owned();
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .pending_forms
                .get(&form_id)
                .cloned()
                .ok_or(AdapterError::InteractionNotPending)
        })
    }

    fn reply_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
        answer: Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        let native_session_id = native_session_id.to_owned();
        let form_id = form_id.to_owned();
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.pending_forms.remove(&form_id);
            st.form_replies.push(RecordedFormReply {
                native_session_id,
                form_id,
                answer,
            });
            Ok(())
        })
    }

    fn cancel_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
        message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        let native_session_id = native_session_id.to_owned();
        let form_id = form_id.to_owned();
        let message = message.map(str::to_owned);
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.pending_forms.remove(&form_id);
            st.form_cancels.push(RecordedFormCancel {
                native_session_id,
                form_id,
                message,
            });
            Ok(())
        })
    }

    fn recover_turn<'a>(
        &'a self,
        _native_session_id: &'a str,
        _turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
        Box::pin(async move {
            self.state.lock().unwrap().recover_calls += 1;
            match self.state.lock().unwrap().recovery_behavior.clone() {
                RecoveryBehavior::Unsupported => Err(AdapterError::Unsupported(
                    "history replay unsupported".into(),
                )),
                RecoveryBehavior::Result(result) => Ok(*result),
            }
        })
    }

    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async move {
            self.exited.store(true, Ordering::SeqCst);
            if let Some(process) = &self.process {
                let _ = process.shutdown().await;
            }
            self.state.lock().unwrap().shutdown_count += 1;
        })
    }
}

struct FakeAdapterFactory {
    tool_id: String,
    tool_label: String,
    policy: ProcessLifecyclePolicy,
    state: Arc<Mutex<FakeToolState>>,
    spawn_stdio_script: Option<PathBuf>,
}

impl FakeAdapterFactory {
    fn new(
        tool_id: impl Into<String>,
        policy: ProcessLifecyclePolicy,
        state: Arc<Mutex<FakeToolState>>,
    ) -> Self {
        Self {
            tool_id: tool_id.into(),
            tool_label: "Fake Tool".into(),
            policy,
            state,
            spawn_stdio_script: None,
        }
    }

    fn with_stdio_script(mut self, script: PathBuf) -> Self {
        self.spawn_stdio_script = Some(script);
        self
    }
}

impl AdapterFactory for FakeAdapterFactory {
    fn tool_id(&self) -> &str {
        &self.tool_id
    }

    fn tool_label(&self) -> &str {
        &self.tool_label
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
        let launch_options = request.launch_options.clone();
        let state = Arc::clone(&self.state);
        let script = self.spawn_stdio_script.clone();
        Box::pin(async move {
            let process = if let Some(script) = script {
                let cmd = Command::new(script);
                let proc = BoundedStdioProcess::spawn(
                    cmd,
                    StdioShutdownPolicy {
                        eof_grace: Duration::from_millis(40),
                        term_grace: Duration::from_millis(100),
                        poll_interval: Duration::from_millis(10),
                    },
                )?;
                if let Some(pid) = proc.pid() {
                    state.lock().unwrap().spawned_pids.push(pid);
                }
                Some(proc)
            } else {
                None
            };
            {
                let mut st = state.lock().unwrap();
                st.launch_count += 1;
                st.launched_options.push(launch_options);
            }
            Ok(Arc::new(FakeAdapter {
                state,
                exited: AtomicBool::new(false),
                turn_seq: AtomicUsize::new(0),
                process,
            }) as Arc<dyn AgentAdapter>)
        })
    }
}

fn build_registry(factory: Arc<dyn AdapterFactory>) -> Arc<AdapterRegistry> {
    let mut registry = AdapterRegistry::with_default_opencode();
    registry.register(factory);
    Arc::new(registry)
}

#[tokio::test]
async fn fake_adapter_seam_drives_target_registry_and_chat_service_without_opencode() {
    let work = TempDir::new().unwrap();
    let state_dir = make_state_dir(&work, "state");
    let project = make_project_dir(&work, "project");
    let fake_state = Arc::new(Mutex::new(FakeToolState::default()));
    let factory = Arc::new(FakeAdapterFactory::new(
        "fake-codex",
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&fake_state),
    ));
    let adapter_registry = build_registry(factory);
    let def = make_instance_def(
        &work,
        "codex-work",
        "fake-codex",
        work.path().join("nonexistent-binary-not-needed"),
    );

    let chat = Arc::new(
        ChatService::new("env_fake", account(), vec![def.clone()], &state_dir)
            .unwrap()
            .with_adapter_registry(Arc::clone(&adapter_registry)),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let gen1 = chat.attach_outbound_with_server_generation(tx.clone(), Some(1));

    let mut target_registry = TargetRegistry::new("env_fake", account(), vec![def])
        .with_adapter_registry(adapter_registry)
        .with_capabilities_cache(chat.capabilities_cache())
        .with_connection_generation(gen1);

    // 1. TargetRegistry lists the fake tool with its factory label and available status.
    let listed = target_registry
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_list_fake_0001".into(),
            environment_id: "env_fake".into(),
            action: TARGET_ACTION_LIST_INSTANCES.into(),
            instance_id: None,
            directory: None,
            expected_system_account: Some(account()),
        })
        .await;
    assert!(listed.ok);
    assert_eq!(listed.instances.len(), 1);
    assert_eq!(listed.instances[0].tool, "fake-codex");
    assert_eq!(listed.instances[0].tool_label, "Fake Tool");
    assert_eq!(listed.instances[0].status, "available");

    // 2. TargetRegistry probes the fake adapter and populates all capability bits.
    let checked = target_registry
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_check_fake_0001".into(),
            environment_id: "env_fake".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("codex-work".into()),
            directory: Some(project.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(checked.ok, "{checked:?}");
    assert_eq!(checked.models.len(), 1);
    assert_eq!(checked.interactions, vec!["permission", "question"]);
    assert!(checked.supports_interrupt);
    let cached = target_registry.probed_capabilities("codex-work").unwrap();
    assert!(cached.supports_config_options);
    assert_eq!(cached.config_options.len(), 1);
    assert!(cached.supports_history_replay);
    assert!(cached.supports_permission_reject_message);
    assert!(cached.supports_interrupt);
    assert!(!cached.supports_steer);
    assert!(cached.supports_tool_injection);

    // 3. ChatService executes a turn through the fake adapter without OpenCode.
    let submit = ChatSubmit {
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_fake_chat_00001".into(),
        session_id: "clw_fake_session_1".into(),
        environment_id: "env_fake".into(),
        instance_id: "codex-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "high".into(),
        text: "hello fake adapter".into(),
    };
    let task = tokio::spawn(Arc::clone(&chat).handle_submit(submit, tx.clone()));
    let ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ack["ok"], json!(true));
    assert_eq!(ack["interactions"], json!(["permission", "question"]));
    assert_eq!(ack["supports_interrupt"], json!(true));
    assert!(!ack.to_string().contains("native-fake-session"));

    let turn_tx = loop {
        if let Some(sender) = fake_state.lock().unwrap().turn_senders.first().cloned() {
            break sender;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    turn_tx
        .send(Ok(AdapterEvent::TextEnded {
            session_id: "native-fake-session-1".into(),
            assistant_message_id: "msg_1".into(),
            ordinal: 0,
            text: "fake adapter reply".into(),
        }))
        .unwrap();
    turn_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: "native-fake-session-1".into(),
        }))
        .unwrap();

    let text_evt = recv_chat_kind(&mut rx, "text").await;
    assert_eq!(text_evt["event"]["text"], json!("fake adapter reply"));
    assert!(!text_evt.to_string().contains("native-fake-session"));
    assert!(!text_evt.to_string().contains("opaque-turn-handle"));
    let terminal = recv_chat_kind(&mut rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], json!("succeeded"));
    task.await.unwrap();

    target_registry.shutdown().await;
    chat.shutdown().await;
    assert_eq!(fake_state.lock().unwrap().shutdown_count, 2);
}

#[tokio::test]
async fn opaque_handle_reaches_interrupt() {
    let work = TempDir::new().unwrap();
    let state_dir = make_state_dir(&work, "state");
    let project = make_project_dir(&work, "project");
    let fake_state = Arc::new(Mutex::new(FakeToolState::default()));
    let opaque_handle = "codex-opaque-turn:thr_77:turn_9191";
    fake_state
        .lock()
        .unwrap()
        .next_turn_handles
        .push(opaque_handle.to_owned());

    // NativeTurnHandle Debug must always redact its inner handle.
    assert!(
        !format!("{:?}", NativeTurnHandle::new(opaque_handle)).contains(opaque_handle),
        "NativeTurnHandle Debug must never leak native turn handles"
    );

    let factory = Arc::new(FakeAdapterFactory::new(
        "fake-codex",
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&fake_state),
    ));
    let def = make_instance_def(&work, "codex-work", "fake-codex", work.path().join("bin"));
    let chat = Arc::new(
        ChatService::new("env_fake", account(), vec![def], &state_dir)
            .unwrap()
            .with_adapter_registry(build_registry(factory)),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(3));

    let submit = ChatSubmit {
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_opaque_stop_001".into(),
        session_id: "clw_ses_opaque_stop".into(),
        environment_id: "env_fake".into(),
        instance_id: "codex-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "high".into(),
        text: "long running task".into(),
    };
    let turn_task = tokio::spawn(Arc::clone(&chat).handle_submit(submit, tx.clone()));
    let ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ack["ok"], json!(true));
    assert!(!ack.to_string().contains(opaque_handle));

    // Wait until open_turn has run and persisted the opaque handle locally.
    let turn_tx = loop {
        if let Some(sender) = fake_state.lock().unwrap().turn_senders.first().cloned() {
            break sender;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    // Verify the opaque handle is stored in Daemon-local chat.sqlite (`inbox_id`).
    let stored_handle: Option<String> = loop {
        let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
        let value: Option<String> = db
            .query_row(
                "SELECT inbox_id FROM chat_requests WHERE request_id = 'req_opaque_stop_001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        if value.is_some() {
            break value;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(stored_handle.as_deref(), Some(opaque_handle));

    // An unprobed stop must fail closed and must not reach the adapter.
    chat.handle_stop(
        ChatStop {
            message_type: CHAT_STOP_TYPE.into(),
            request_id: "req_opaque_stop_001".into(),
            session_id: "clw_ses_opaque_stop".into(),
            environment_id: "env_fake".into(),
            connection_generation: 3,
            expected_system_account: account(),
        },
        tx.clone(),
    )
    .await;
    let stop_ack = recv_type(&mut rx, "chat_stop_ack").await;
    assert_eq!(stop_ack["ok"], json!(false));
    assert_eq!(stop_ack["outcome"], json!(StopOutcome::Failed));
    assert!(!stop_ack.to_string().contains(opaque_handle));
    assert!(!stop_ack.to_string().contains("native-fake-session"));
    assert!(fake_state.lock().unwrap().interrupts.is_empty());

    // Once the current instance capability is explicitly confirmed, the exact
    // opaque handle is forwarded to the adapter.
    chat.set_instance_adapter_capabilities(
        "codex-work",
        AdapterCapabilities {
            supports_interrupt: true,
            ..AdapterCapabilities::default()
        },
    );
    chat.handle_stop(
        ChatStop {
            message_type: CHAT_STOP_TYPE.into(),
            request_id: "req_opaque_stop_001".into(),
            session_id: "clw_ses_opaque_stop".into(),
            environment_id: "env_fake".into(),
            connection_generation: 3,
            expected_system_account: account(),
        },
        tx.clone(),
    )
    .await;
    let stop_ack = recv_type(&mut rx, "chat_stop_ack").await;
    assert_eq!(stop_ack["ok"], json!(true));
    assert_eq!(stop_ack["outcome"], json!(StopOutcome::Accepted));
    assert!(!stop_ack.to_string().contains(opaque_handle));
    assert!(!stop_ack.to_string().contains("native-fake-session"));

    let interrupts = fake_state.lock().unwrap().interrupts.clone();
    assert_eq!(
        interrupts,
        vec![("native-fake-session-1".into(), opaque_handle.into())]
    );

    // ACK alone must never fabricate terminal(interrupted); wait for upstream confirmation.
    assert!(
        rx.try_recv().is_err(),
        "chat_stop_ack must not synthesize terminal(interrupted)"
    );
    turn_tx
        .send(Ok(AdapterEvent::ExecutionInterrupted {
            session_id: "native-fake-session-1".into(),
            reason: "user".into(),
        }))
        .unwrap();
    let terminal = recv_chat_kind(&mut rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], json!("interrupted"));
    assert_eq!(terminal["event"]["error"], json!("user"));
    assert!(!terminal.to_string().contains(opaque_handle));

    turn_task.await.unwrap();
    chat.shutdown().await;
}

#[tokio::test]
async fn per_turn_model_effort_config_options_survive_chat_service() {
    let work = TempDir::new().unwrap();
    let state_dir = make_state_dir(&work, "state");
    let project = make_project_dir(&work, "project");
    let fake_state = Arc::new(Mutex::new(FakeToolState::default()));
    let factory = Arc::new(FakeAdapterFactory::new(
        "fake-codex",
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&fake_state),
    ));
    let def = make_instance_def(&work, "codex-work", "fake-codex", work.path().join("bin"));
    let chat = Arc::new(
        ChatService::new("env_fake", account(), vec![def], &state_dir)
            .unwrap()
            .with_adapter_registry(build_registry(factory)),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(1));

    let mcp_slot = McpInjection {
        server_id: "clowder-delegate".into(),
        transport_kind: "stdio".into(),
        opaque_payload: json!({"secret_token": "DO_NOT_LOG_MCP_SECRET"}),
    };
    assert!(
        !format!("{mcp_slot:?}").contains("DO_NOT_LOG_MCP_SECRET"),
        "McpInjection Debug must redact opaque payload"
    );

    // Turn 1: explicit effort + config_options + McpInjection survive to launch,
    // create_session, and open_turn.
    let turn1_options = ChatTurnOptions {
        effort: Some("high".into()),
        config_options: vec![
            ConfigOptionOverride {
                id: "reasoning_effort".into(),
                value: "high".into(),
            },
            ConfigOptionOverride {
                id: "approval_policy".into(),
                value: "on-request".into(),
            },
        ],
        mcp_injection: Some(mcp_slot.clone()),
    };
    let submit1 = ChatSubmit {
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_opts_turn_00001".into(),
        session_id: "clw_ses_opts".into(),
        environment_id: "env_fake".into(),
        instance_id: "codex-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "medium".into(),
        text: "first turn".into(),
    };
    let t1 = tokio::spawn(Arc::clone(&chat).handle_submit_with_options(
        submit1,
        turn1_options.clone(),
        tx.clone(),
    ));
    let ack1 = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ack1["ok"], json!(true));
    let turn1_tx = loop {
        if let Some(sender) = fake_state.lock().unwrap().turn_senders.first().cloned() {
            break sender;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    turn1_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: "native-fake-session-1".into(),
        }))
        .unwrap();
    recv_chat_kind(&mut rx, "terminal").await;
    t1.await.unwrap();

    // Turn 2: continuation with updated per-turn config_options and fallback
    // effort derived from non-"default" variant.
    let turn2_options = ChatTurnOptions {
        effort: None,
        config_options: vec![ConfigOptionOverride {
            id: "reasoning_effort".into(),
            value: "medium".into(),
        }],
        mcp_injection: None,
    };
    let submit2 = ChatSubmit {
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_opts_turn_00002".into(),
        session_id: "clw_ses_opts".into(),
        environment_id: "env_fake".into(),
        instance_id: "codex-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: false,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "medium".into(),
        text: "second turn".into(),
    };
    let t2 = tokio::spawn(Arc::clone(&chat).handle_submit_with_options(
        submit2,
        turn2_options.clone(),
        tx.clone(),
    ));
    let ack2 = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ack2["ok"], json!(true));
    let turn2_tx = loop {
        if let Some(sender) = fake_state.lock().unwrap().turn_senders.get(1).cloned() {
            break sender;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    turn2_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: "native-fake-session-1".into(),
        }))
        .unwrap();
    recv_chat_kind(&mut rx, "terminal").await;
    t2.await.unwrap();

    {
        let st = fake_state.lock().unwrap();
        assert_eq!(st.launched_options.len(), 1);
        assert_eq!(st.launched_options[0].mcp_injection, Some(mcp_slot.clone()));
        assert_eq!(
            st.launched_options[0].config_options,
            turn1_options.config_options
        );
        assert_eq!(st.created_sessions.len(), 1);
        assert_eq!(st.created_sessions[0].mcp_injection, Some(mcp_slot));
        assert_eq!(
            st.created_sessions[0].config_options,
            turn1_options.config_options
        );

        assert_eq!(st.opened_turns.len(), 2);
        assert_eq!(
            st.opened_turns[0].native_session_id,
            "native-fake-session-1"
        );
        assert_eq!(st.opened_turns[0].handle, "opaque-turn-handle-1");
        assert_eq!(
            st.opened_turns[0].request.model.provider_id,
            "fake-provider"
        );
        assert_eq!(st.opened_turns[0].request.model.id, "fake-model-1");
        assert_eq!(st.opened_turns[0].request.model.variant, "medium");
        assert_eq!(st.opened_turns[0].request.effort.as_deref(), Some("high"));
        assert_eq!(
            st.opened_turns[0].request.config_options,
            turn1_options.config_options
        );

        assert_eq!(
            st.opened_turns[1].native_session_id,
            "native-fake-session-1"
        );
        assert_eq!(st.opened_turns[1].handle, "opaque-turn-handle-2");
        assert_eq!(
            st.opened_turns[1].request.model.provider_id,
            "fake-provider"
        );
        assert_eq!(st.opened_turns[1].request.model.id, "fake-model-1");
        assert_eq!(
            st.opened_turns[1].request.effort.as_deref(),
            Some("medium"),
            "non-default variant must derive effort when explicit effort is omitted"
        );
        assert_eq!(
            st.opened_turns[1].request.config_options,
            turn2_options.config_options
        );
    }

    chat.shutdown().await;
}

#[tokio::test]
async fn approval_question_round_trip_through_chat_service() {
    let work = TempDir::new().unwrap();
    let state_dir = make_state_dir(&work, "state");
    let project = make_project_dir(&work, "project");
    let fake_state = Arc::new(Mutex::new(FakeToolState::default()));
    let factory = Arc::new(FakeAdapterFactory::new(
        "fake-acp",
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&fake_state),
    ));
    let def = make_instance_def(&work, "acp-work", "fake-acp", work.path().join("bin"));
    let chat = Arc::new(
        ChatService::new("env_fake", account(), vec![def], &state_dir)
            .unwrap()
            .with_adapter_registry(build_registry(factory)),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    chat.attach_outbound_with_server_generation(tx.clone(), Some(4));

    // Seed explicit capabilities with permission reject message initially disabled.
    chat.set_instance_adapter_capabilities(
        "acp-work",
        AdapterCapabilities {
            interactions: vec!["permission".into(), "question".into()],
            supports_interrupt: true,
            supports_permission_reject_message: false,
            supports_history_replay: false,
            supports_steer: false,
            supports_tool_injection: false,
            supports_config_options: false,
            config_options: Vec::new(),
        },
    );

    let submit = ChatSubmit {
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_roundtrip_int_01".into(),
        session_id: "clw_ses_roundtrip".into(),
        environment_id: "env_fake".into(),
        instance_id: "acp-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "default".into(),
        text: "exercise approval and question".into(),
    };
    let turn_task = tokio::spawn(Arc::clone(&chat).handle_submit(submit, tx.clone()));
    let ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ack["ok"], json!(true));
    let turn_tx = loop {
        if let Some(sender) = fake_state.lock().unwrap().turn_senders.first().cloned() {
            break sender;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    // 1. Permission approval (`once`) round trip.
    let perm_approve = PermissionRequest {
        id: "perm_1".into(),
        session_id: "native-fake-session-1".into(),
        action: "write".into(),
        resources: vec!["notes.md".into()],
        save: Vec::new(),
        metadata: None,
        source: Some(PermissionSource {
            message_id: "msg_1".into(),
            tool_call_id: "call_1".into(),
        }),
        message: Some("Write notes.md".into()),
    };
    fake_state
        .lock()
        .unwrap()
        .pending_permissions
        .insert("perm_1".into(), perm_approve.clone());
    turn_tx
        .send(Ok(AdapterEvent::PermissionAsked(perm_approve)))
        .unwrap();
    let perm_evt = recv_chat_kind(&mut rx, "permission").await;
    assert_eq!(perm_evt["event"]["permission_id"], json!("perm_1"));
    assert_eq!(
        perm_evt["event"]["resources"][0]["outside_workspace"],
        json!(false)
    );

    chat.handle_interaction(
        ChatInteractionReply {
            message_type: "chat_interaction_reply".into(),
            interaction_id: "permission:perm_1".into(),
            request_id: "req_roundtrip_int_01".into(),
            session_id: "clw_ses_roundtrip".into(),
            environment_id: "env_fake".into(),
            expected_system_account: account(),
            kind: InteractionKind::Permission,
            decision: InteractionDecision::Once,
            message: None,
            answer: None,
        },
        tx.clone(),
    )
    .await;
    let perm_ack = recv_type(&mut rx, "chat_interaction_ack").await;
    assert_eq!(perm_ack["ok"], json!(true));
    assert_eq!(perm_ack["outcome"], json!(InteractionOutcome::Applied));

    // 2. Permission reject with message is blocked fail-closed when
    // `supports_permission_reject_message == false`, and succeeds once enabled.
    let perm_reject = PermissionRequest {
        id: "perm_2".into(),
        session_id: "native-fake-session-1".into(),
        action: "command".into(),
        resources: vec!["rm -rf /tmp/demo".into()],
        save: Vec::new(),
        metadata: None,
        source: None,
        message: Some("Run command".into()),
    };
    fake_state
        .lock()
        .unwrap()
        .pending_permissions
        .insert("perm_2".into(), perm_reject.clone());
    turn_tx
        .send(Ok(AdapterEvent::PermissionAsked(perm_reject)))
        .unwrap();
    recv_chat_kind(&mut rx, "permission").await;

    chat.handle_interaction(
        ChatInteractionReply {
            message_type: "chat_interaction_reply".into(),
            interaction_id: "permission:perm_2".into(),
            request_id: "req_roundtrip_int_01".into(),
            session_id: "clw_ses_roundtrip".into(),
            environment_id: "env_fake".into(),
            expected_system_account: account(),
            kind: InteractionKind::Permission,
            decision: InteractionDecision::Reject,
            message: Some("not allowed".into()),
            answer: None,
        },
        tx.clone(),
    )
    .await;
    let unsupported_ack = recv_type(&mut rx, "chat_interaction_ack").await;
    assert_eq!(unsupported_ack["ok"], json!(false));
    assert_eq!(
        unsupported_ack["outcome"],
        json!(InteractionOutcome::Unsupported)
    );
    assert_eq!(
        fake_state.lock().unwrap().permission_replies.len(),
        1,
        "unsupported reject message must not call upstream reply_permission"
    );

    // Unknown capability is also fail-closed, and the local claim is released
    // so the caller can retry the same interaction without a permanent conflict.
    chat.clear_instance_capabilities("acp-work");
    chat.handle_interaction(
        ChatInteractionReply {
            message_type: "chat_interaction_reply".into(),
            interaction_id: "permission:perm_2".into(),
            request_id: "req_roundtrip_int_01".into(),
            session_id: "clw_ses_roundtrip".into(),
            environment_id: "env_fake".into(),
            expected_system_account: account(),
            kind: InteractionKind::Permission,
            decision: InteractionDecision::Reject,
            message: Some("unknown capability".into()),
            answer: None,
        },
        tx.clone(),
    )
    .await;
    let unknown_ack = recv_type(&mut rx, "chat_interaction_ack").await;
    assert_eq!(
        unknown_ack["outcome"],
        json!(InteractionOutcome::Unsupported)
    );
    assert_eq!(fake_state.lock().unwrap().permission_replies.len(), 1);

    chat.handle_interaction(
        ChatInteractionReply {
            message_type: "chat_interaction_reply".into(),
            interaction_id: "permission:perm_2".into(),
            request_id: "req_roundtrip_int_01".into(),
            session_id: "clw_ses_roundtrip".into(),
            environment_id: "env_fake".into(),
            expected_system_account: account(),
            kind: InteractionKind::Permission,
            decision: InteractionDecision::Reject,
            message: None,
            answer: None,
        },
        tx.clone(),
    )
    .await;
    let retry_ack = recv_type(&mut rx, "chat_interaction_ack").await;
    assert_eq!(retry_ack["outcome"], json!(InteractionOutcome::Applied));
    assert_eq!(fake_state.lock().unwrap().permission_replies.len(), 2);

    // Now enable `supports_permission_reject_message` on a new permission and verify reject with message works.
    chat.set_instance_adapter_capabilities(
        "acp-work",
        AdapterCapabilities {
            interactions: vec!["permission".into(), "question".into()],
            supports_interrupt: true,
            supports_permission_reject_message: true,
            supports_history_replay: false,
            supports_steer: false,
            supports_tool_injection: false,
            supports_config_options: false,
            config_options: Vec::new(),
        },
    );
    let perm_reject_ok = PermissionRequest {
        id: "perm_3".into(),
        session_id: "native-fake-session-1".into(),
        action: "command".into(),
        resources: vec!["echo hi".into()],
        save: Vec::new(),
        metadata: None,
        source: None,
        message: None,
    };
    fake_state
        .lock()
        .unwrap()
        .pending_permissions
        .insert("perm_3".into(), perm_reject_ok.clone());
    turn_tx
        .send(Ok(AdapterEvent::PermissionAsked(perm_reject_ok)))
        .unwrap();
    recv_chat_kind(&mut rx, "permission").await;
    chat.handle_interaction(
        ChatInteractionReply {
            message_type: "chat_interaction_reply".into(),
            interaction_id: "permission:perm_3".into(),
            request_id: "req_roundtrip_int_01".into(),
            session_id: "clw_ses_roundtrip".into(),
            environment_id: "env_fake".into(),
            expected_system_account: account(),
            kind: InteractionKind::Permission,
            decision: InteractionDecision::Reject,
            message: Some("use safe alternative".into()),
            answer: None,
        },
        tx.clone(),
    )
    .await;
    let reject_ack = recv_type(&mut rx, "chat_interaction_ack").await;
    assert_eq!(reject_ack["ok"], json!(true));
    assert_eq!(reject_ack["outcome"], json!(InteractionOutcome::Applied));

    // 3. Question reply round trip.
    let form_reply = FormInfo {
        id: "form_1".into(),
        session_id: "native-fake-session-1".into(),
        title: "Choose target".into(),
        metadata: None,
        fields: vec![
            FormField {
                key: "env".into(),
                kind: "string".into(),
                title: Some("Environment".into()),
                description: None,
                required: true,
                custom: false,
                options: vec![
                    FormOption {
                        value: "staging".into(),
                        label: "Staging".into(),
                        description: None,
                    },
                    FormOption {
                        value: "prod".into(),
                        label: "Production".into(),
                        description: None,
                    },
                ],
            },
            FormField {
                key: "tags".into(),
                kind: "multiselect".into(),
                title: Some("Tags".into()),
                description: None,
                required: false,
                custom: false,
                options: vec![FormOption {
                    value: "smoke".into(),
                    label: "Smoke".into(),
                    description: None,
                }],
            },
        ],
    };
    fake_state.lock().unwrap().pending_forms.insert(
        "form_1".into(),
        FormDetail {
            info: form_reply.clone(),
            state: FormState::Pending,
        },
    );
    turn_tx
        .send(Ok(AdapterEvent::FormCreated(form_reply)))
        .unwrap();
    let q_evt = recv_chat_kind(&mut rx, "question").await;
    assert_eq!(q_evt["event"]["form_id"], json!("form_1"));

    let mut answer = BTreeMap::new();
    answer.insert("env".into(), InteractionAnswerValue::Text("staging".into()));
    answer.insert(
        "tags".into(),
        InteractionAnswerValue::Options(vec!["smoke".into()]),
    );
    chat.handle_interaction(
        ChatInteractionReply {
            message_type: "chat_interaction_reply".into(),
            interaction_id: "question:form_1".into(),
            request_id: "req_roundtrip_int_01".into(),
            session_id: "clw_ses_roundtrip".into(),
            environment_id: "env_fake".into(),
            expected_system_account: account(),
            kind: InteractionKind::Question,
            decision: InteractionDecision::Reply,
            message: None,
            answer: Some(answer),
        },
        tx.clone(),
    )
    .await;
    let q_ack = recv_type(&mut rx, "chat_interaction_ack").await;
    assert_eq!(q_ack["ok"], json!(true));
    assert_eq!(q_ack["outcome"], json!(InteractionOutcome::Applied));

    // 4. Question cancel round trip.
    let form_cancel = FormInfo {
        id: "form_2".into(),
        session_id: "native-fake-session-1".into(),
        title: "Optional note".into(),
        metadata: None,
        fields: vec![FormField {
            key: "note".into(),
            kind: "string".into(),
            title: None,
            description: None,
            required: false,
            custom: true,
            options: Vec::new(),
        }],
    };
    fake_state.lock().unwrap().pending_forms.insert(
        "form_2".into(),
        FormDetail {
            info: form_cancel.clone(),
            state: FormState::Pending,
        },
    );
    turn_tx
        .send(Ok(AdapterEvent::FormCreated(form_cancel)))
        .unwrap();
    recv_chat_kind(&mut rx, "question").await;
    chat.handle_interaction(
        ChatInteractionReply {
            message_type: "chat_interaction_reply".into(),
            interaction_id: "question:form_2".into(),
            request_id: "req_roundtrip_int_01".into(),
            session_id: "clw_ses_roundtrip".into(),
            environment_id: "env_fake".into(),
            expected_system_account: account(),
            kind: InteractionKind::Question,
            decision: InteractionDecision::Cancel,
            message: Some("skip for now".into()),
            answer: None,
        },
        tx.clone(),
    )
    .await;
    let cancel_ack = recv_type(&mut rx, "chat_interaction_ack").await;
    assert_eq!(cancel_ack["ok"], json!(true));
    assert_eq!(cancel_ack["outcome"], json!(InteractionOutcome::Applied));

    turn_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: "native-fake-session-1".into(),
        }))
        .unwrap();
    recv_chat_kind(&mut rx, "terminal").await;
    turn_task.await.unwrap();

    {
        let st = fake_state.lock().unwrap();
        assert_eq!(st.permission_replies.len(), 3);
        assert_eq!(
            st.permission_replies[0].native_session_id,
            "native-fake-session-1"
        );
        assert_eq!(st.permission_replies[0].request_id, "perm_1");
        assert_eq!(st.permission_replies[0].decision, PermissionDecision::Once);
        assert_eq!(st.permission_replies[1].request_id, "perm_2");
        assert_eq!(
            st.permission_replies[1].decision,
            PermissionDecision::Reject
        );
        assert_eq!(st.permission_replies[2].request_id, "perm_3");
        assert_eq!(
            st.permission_replies[2].decision,
            PermissionDecision::Reject
        );
        assert_eq!(
            st.permission_replies[2].message.as_deref(),
            Some("use safe alternative")
        );
        assert_eq!(st.form_replies.len(), 1);
        assert_eq!(
            st.form_replies[0].native_session_id,
            "native-fake-session-1"
        );
        assert_eq!(st.form_replies[0].form_id, "form_1");
        assert_eq!(st.form_replies[0].answer["env"], json!("staging"));
        assert_eq!(st.form_replies[0].answer["tags"], json!(["smoke"]));
        assert_eq!(st.form_cancels.len(), 1);
        assert_eq!(
            st.form_cancels[0].native_session_id,
            "native-fake-session-1"
        );
        assert_eq!(st.form_cancels[0].form_id, "form_2");
        assert_eq!(st.form_cancels[0].message.as_deref(), Some("skip for now"));
    }

    chat.shutdown().await;
}

#[tokio::test]
async fn stdio_process_shutdown_is_bounded() {
    let work = TempDir::new().unwrap();

    // Case 1: Child traps SIGTERM, spawns a grandchild in its process group,
    // and spams a secret marker on stderr. Shutdown must escalate to SIGKILL
    // within bounded time, kill both child and grandchild, and never leak stderr.
    let grandchild_pid_file = work.path().join("grandchild.pid");
    let stubborn_script = work.path().join("stubborn-stdio.sh");
    std::fs::write(
        &stubborn_script,
        format!(
            "#!/bin/sh\ntrap '' TERM\nprintf 'STDIO_STDERR_SECRET_TOKEN_999\\n' >&2\nsleep 60 &\necho $! > '{}'\nwhile :; do sleep 1; done\n",
            grandchild_pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stubborn_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(40),
        term_grace: Duration::from_millis(120),
        poll_interval: Duration::from_millis(15),
    };
    let process = BoundedStdioProcess::spawn(Command::new(&stubborn_script), policy).unwrap();
    let child_pid = process.pid().expect("spawned pid");
    let grandchild_pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&grandchild_pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(pid_alive(child_pid));
    assert!(pid_alive(grandchild_pid));

    let started = Instant::now();
    let report = process.shutdown().await;
    let wall = started.elapsed();
    assert!(
        wall < Duration::from_secs(3),
        "bounded shutdown must not wait for 60s child; elapsed={wall:?}"
    );
    assert!(!report.exited_cleanly_after_eof);
    assert!(report.escalated_to_sigterm);
    assert!(report.escalated_to_sigkill);
    assert!(
        !format!("{report:?}").contains("STDIO_STDERR_SECRET_TOKEN_999"),
        "shutdown report must never contain stderr data"
    );
    assert!(
        !format!("{process:?}").contains("STDIO_STDERR_SECRET_TOKEN_999"),
        "process Debug must never contain stderr data"
    );
    assert!(process.has_exited());
    assert!(!pid_alive(child_pid), "child pid must be reaped");
    // Give the OS a tiny moment to finish tearing down the killed process group member.
    for _ in 0..40 {
        if !pid_alive(grandchild_pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !pid_alive(grandchild_pid),
        "grandchild in isolated process group must not outlive shutdown"
    );

    // Case 2: A caller writes through the controlled stdin API, reads stdout,
    // and the child exits cleanly after shutdown closes stdin with EOF.
    let eof_script = work.path().join("clean-eof-stdio.sh");
    std::fs::write(
        &eof_script,
        "#!/bin/sh\nIFS= read -r line\nprintf 'echo:%s\\n' \"$line\"\ncat >/dev/null\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&eof_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let eof_proc = BoundedStdioProcess::spawn(
        Command::new(&eof_script),
        StdioShutdownPolicy {
            eof_grace: Duration::from_millis(500),
            term_grace: Duration::from_millis(200),
            poll_interval: Duration::from_millis(10),
        },
    )
    .unwrap();
    let eof_pid = eof_proc.pid().unwrap();
    let stdout = eof_proc.take_stdout().unwrap();
    eof_proc.write_stdin(b"hello-stdio\n").unwrap();
    let echoed = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        line
    })
    .await
    .unwrap();
    assert_eq!(echoed, "echo:hello-stdio\n");
    let eof_report = eof_proc.shutdown().await;
    assert!(eof_report.exited_cleanly_after_eof);
    assert!(!eof_report.escalated_to_sigterm);
    assert!(!eof_report.escalated_to_sigkill);
    assert!(!pid_alive(eof_pid));

    // Case 3: Cancellation / Drop immediately kills and reaps without leaking.
    let drop_script = work.path().join("drop-stdio.sh");
    std::fs::write(&drop_script, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&drop_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let drop_proc = BoundedStdioProcess::spawn(Command::new(&drop_script), policy).unwrap();
    let drop_pid = drop_proc.pid().unwrap();
    assert!(pid_alive(drop_pid));
    drop(drop_proc);
    assert!(!pid_alive(drop_pid), "Drop must kill and reap stdio child");
}

#[tokio::test]
async fn non_opencode_process_lifecycle_policies_shutdown_and_reconnect_isolation() {
    let work = TempDir::new().unwrap();
    let project = make_project_dir(&work, "project");
    let sleeper = work.path().join("fake-stdio-worker.sh");
    std::fs::write(&sleeper, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 1. PerTurn policy launches a stdio child for a turn and reaps it as soon
    // as the turn completes.
    {
        let state_dir = make_state_dir(&work, "state-per-turn");
        let fake_state = Arc::new(Mutex::new(FakeToolState::default()));
        let factory = Arc::new(
            FakeAdapterFactory::new(
                "fake-per-turn",
                ProcessLifecyclePolicy::PerTurn,
                Arc::clone(&fake_state),
            )
            .with_stdio_script(sleeper.clone()),
        );
        let def = make_instance_def(&work, "pt-inst", "fake-per-turn", sleeper.clone());
        let chat = Arc::new(
            ChatService::new("env_pt", account(), vec![def], &state_dir)
                .unwrap()
                .with_adapter_registry(build_registry(factory)),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
        let submit = ChatSubmit {
            message_type: CHAT_SUBMIT_TYPE.into(),
            request_id: "req_per_turn_000001".into(),
            session_id: "clw_ses_pt_1".into(),
            environment_id: "env_pt".into(),
            instance_id: "pt-inst".into(),
            directory: project.to_string_lossy().into_owned(),
            expected_system_account: Some(account()),
            allow_create_session: true,
            provider_id: "fake-provider".into(),
            model_id: "fake-model-1".into(),
            variant: "default".into(),
            text: "one shot".into(),
        };
        let task = tokio::spawn(Arc::clone(&chat).handle_submit(submit, tx.clone()));
        assert_eq!(recv_type(&mut rx, "chat_ack").await["ok"], json!(true));
        let turn_tx = loop {
            if let Some(sender) = fake_state.lock().unwrap().turn_senders.first().cloned() {
                break sender;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let pid = fake_state.lock().unwrap().spawned_pids[0];
        assert!(pid_alive(pid));
        turn_tx
            .send(Ok(AdapterEvent::ExecutionSucceeded {
                session_id: "native-fake-session-1".into(),
            }))
            .unwrap();
        recv_chat_kind(&mut rx, "terminal").await;
        task.await.unwrap();
        assert!(
            !pid_alive(pid),
            "PerTurn adapter process must be stopped when the turn completes"
        );
        assert_eq!(fake_state.lock().unwrap().launch_count, 1);
        assert_eq!(fake_state.lock().unwrap().shutdown_count, 1);
        chat.shutdown().await;
    }

    // 2. PerSession policy isolates distinct sessions into separate adapter
    // processes; TargetRegistry reconnect teardown kills ONLY probe processes
    // and never kills active ChatService turns; ChatService::shutdown stops
    // all remaining session processes with zero leaks.
    {
        let state_dir = make_state_dir(&work, "state-per-session");
        let fake_state = Arc::new(Mutex::new(FakeToolState::default()));
        let factory = Arc::new(
            FakeAdapterFactory::new(
                "fake-per-session",
                ProcessLifecyclePolicy::PerSession,
                Arc::clone(&fake_state),
            )
            .with_stdio_script(sleeper.clone()),
        );
        let adapter_registry = build_registry(factory);
        let def = make_instance_def(&work, "ps-inst", "fake-per-session", sleeper.clone());
        let chat = Arc::new(
            ChatService::new("env_ps", account(), vec![def.clone()], &state_dir)
                .unwrap()
                .with_adapter_registry(Arc::clone(&adapter_registry)),
        );
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let local_gen1 = chat.attach_outbound_with_server_generation(tx1.clone(), Some(1));
        let mut target_registry = TargetRegistry::new("env_ps", account(), vec![def])
            .with_adapter_registry(adapter_registry)
            .with_capabilities_cache(chat.capabilities_cache())
            .with_connection_generation(local_gen1);

        // Probe launches a TargetRegistry-owned process.
        let probe = target_registry
            .handle(TargetRequest {
                message_type: TARGET_REQUEST_TYPE.into(),
                request_id: "req_ps_probe_0001".into(),
                environment_id: "env_ps".into(),
                action: TARGET_ACTION_CHECK_DIRECTORY.into(),
                instance_id: Some("ps-inst".into()),
                directory: Some(project.to_string_lossy().into_owned()),
                expected_system_account: Some(account()),
            })
            .await;
        assert!(probe.ok);
        let probe_pid = fake_state.lock().unwrap().spawned_pids[0];
        assert!(pid_alive(probe_pid));

        // Start two distinct sessions on ChatService (each gets its own process).
        let make_submit = |req_id: &str, ses_id: &str| ChatSubmit {
            message_type: CHAT_SUBMIT_TYPE.into(),
            request_id: req_id.into(),
            session_id: ses_id.into(),
            environment_id: "env_ps".into(),
            instance_id: "ps-inst".into(),
            directory: project.to_string_lossy().into_owned(),
            expected_system_account: Some(account()),
            allow_create_session: true,
            provider_id: "fake-provider".into(),
            model_id: "fake-model-1".into(),
            variant: "default".into(),
            text: format!("run {ses_id}"),
        };
        chat.spawn_submit(make_submit("req_ps_session_0001", "clw_ps_1"), tx1.clone());
        chat.spawn_submit(make_submit("req_ps_session_0002", "clw_ps_2"), tx1.clone());
        assert_eq!(recv_type(&mut rx1, "chat_ack").await["ok"], json!(true));
        assert_eq!(recv_type(&mut rx1, "chat_ack").await["ok"], json!(true));
        loop {
            if fake_state.lock().unwrap().spawned_pids.len() >= 3
                && fake_state.lock().unwrap().turn_senders.len() >= 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pids = fake_state.lock().unwrap().spawned_pids.clone();
        let (chat_pid_1, chat_pid_2) = (pids[1], pids[2]);
        assert_ne!(chat_pid_1, chat_pid_2);
        assert!(pid_alive(chat_pid_1));
        assert!(pid_alive(chat_pid_2));

        // Simulate WSS disconnect + TargetRegistry teardown: probe process stops,
        // ChatService session processes stay alive!
        chat.detach_outbound(local_gen1);
        target_registry.shutdown().await;
        assert!(
            !pid_alive(probe_pid),
            "TargetRegistry shutdown stops probe child"
        );
        assert!(
            pid_alive(chat_pid_1) && pid_alive(chat_pid_2),
            "reconnect teardown must never kill active ChatService execution processes"
        );

        // Terminal ChatService::shutdown stops every remaining child cleanly.
        chat.shutdown().await;
        assert!(
            !pid_alive(chat_pid_1),
            "chat shutdown must reap session 1 child"
        );
        assert!(
            !pid_alive(chat_pid_2),
            "chat shutdown must reap session 2 child"
        );
    }
}

#[tokio::test]
async fn capability_cache_scopes_by_instance_session_and_clears_on_generation_change() {
    let work = TempDir::new().unwrap();
    let state_dir = make_state_dir(&work, "state");
    let project = make_project_dir(&work, "project");
    let fake_state = Arc::new(Mutex::new(FakeToolState::default()));
    let factory = Arc::new(FakeAdapterFactory::new(
        "fake-codex",
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&fake_state),
    ));
    let adapter_registry = build_registry(factory);
    let def = make_instance_def(&work, "codex-work", "fake-codex", work.path().join("bin"));
    let chat = Arc::new(
        ChatService::new("env_cap", account(), vec![def.clone()], &state_dir)
            .unwrap()
            .with_adapter_registry(Arc::clone(&adapter_registry)),
    );

    // 1. Unprobed instance & session fail closed on every capability bit.
    let unprobed = chat.effective_capabilities("codex-work", Some("clw_s1"));
    assert_eq!(unprobed, AdapterCapabilities::fail_closed());
    assert!(unprobed.interactions.is_empty());
    assert!(!unprobed.supports_interrupt);
    assert!(!unprobed.supports_permission_reject_message);
    assert!(!unprobed.supports_history_replay);
    assert!(!unprobed.supports_steer);
    assert!(!unprobed.supports_tool_injection);
    assert!(!unprobed.supports_config_options);
    assert!(unprobed.config_options.is_empty());

    // A session-only entry cannot widen an unprobed instance.
    chat.set_session_adapter_capabilities(
        "codex-work",
        "clw_session_only",
        AdapterCapabilities {
            supports_interrupt: true,
            supports_config_options: true,
            config_options: vec![ConfigOptionSpec {
                id: "stale".into(),
                label: "Stale".into(),
                kind: "select".into(),
                current_value: None,
                choices: Vec::new(),
            }],
            ..AdapterCapabilities::default()
        },
    );
    assert_eq!(
        chat.effective_capabilities("codex-work", Some("clw_session_only")),
        AdapterCapabilities::fail_closed()
    );

    // 2. Attach generation 1 and probe via TargetRegistry.
    let (tx1, _rx1) = mpsc::unbounded_channel();
    let gen1 = chat.attach_outbound_with_server_generation(tx1, Some(10));
    let mut reg1 = TargetRegistry::new("env_cap", account(), vec![def.clone()])
        .with_adapter_registry(Arc::clone(&adapter_registry))
        .with_capabilities_cache(chat.capabilities_cache())
        .with_connection_generation(gen1);
    let probe1 = reg1
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_cap_gen1_0001".into(),
            environment_id: "env_cap".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("codex-work".into()),
            directory: Some(project.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(probe1.ok);
    let inst_caps = chat.effective_capabilities("codex-work", None);
    assert!(inst_caps.supports_interrupt);
    assert!(inst_caps.supports_config_options);
    assert!(!inst_caps.supports_steer);

    // 3. Session-level capabilities conservatively restrict instance capabilities
    // without widening disabled bits (e.g. steer stays false).
    chat.set_session_adapter_capabilities(
        "codex-work",
        "clw_s1",
        AdapterCapabilities {
            interactions: vec!["permission".into()],
            supports_interrupt: false,
            supports_permission_reject_message: false,
            supports_history_replay: true,
            supports_steer: true, // Instance has false -> intersection must stay false!
            supports_tool_injection: true,
            supports_config_options: true,
            config_options: Vec::new(),
        },
    );
    let restricted = chat.effective_capabilities("codex-work", Some("clw_s1"));
    assert_eq!(restricted.interactions, vec!["permission"]);
    assert!(!restricted.supports_interrupt);
    assert!(!restricted.supports_permission_reject_message);
    assert!(restricted.supports_history_replay);
    assert!(!restricted.supports_steer, "session must never widen steer");
    // Unrelated session still sees instance capabilities.
    assert!(
        chat.effective_capabilities("codex-work", Some("clw_s2"))
            .supports_interrupt
    );

    // A confirmed empty session option list is not an instruction to inherit
    // the instance's stale options.
    assert!(restricted.config_options.is_empty());

    // 4. Switching to generation 2 clears ALL instance & session capabilities.
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let gen2 = chat.attach_outbound_with_server_generation(tx2, Some(11));
    assert_ne!(gen1, gen2);
    assert_eq!(
        chat.effective_capabilities("codex-work", None),
        AdapterCapabilities::fail_closed()
    );
    assert_eq!(
        chat.effective_capabilities("codex-work", Some("clw_s1")),
        AdapterCapabilities::fail_closed()
    );

    // 5. A stale-generation TargetRegistry (pinned to gen1) cannot pollute gen2!
    let stale_probe = reg1
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_cap_stale_001".into(),
            environment_id: "env_cap".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("codex-work".into()),
            directory: Some(project.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(stale_probe.ok);
    assert_eq!(
        chat.effective_capabilities("codex-work", None),
        AdapterCapabilities::fail_closed(),
        "stale-generation probe must not write into active generation cache"
    );

    // 6. Probing on gen2 succeeds, and a late detach of gen1 does NOT clear gen2.
    let mut reg2 = TargetRegistry::new("env_cap", account(), vec![def])
        .with_adapter_registry(adapter_registry)
        .with_capabilities_cache(chat.capabilities_cache())
        .with_connection_generation(gen2);
    assert!(
        reg2.handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_cap_gen2_0001".into(),
            environment_id: "env_cap".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("codex-work".into()),
            directory: Some(project.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await
        .ok
    );
    assert!(
        chat.effective_capabilities("codex-work", None)
            .supports_interrupt
    );
    chat.detach_outbound(gen1);
    assert!(
        chat.effective_capabilities("codex-work", None)
            .supports_interrupt,
        "late detach from old generation must not clear active generation cache"
    );

    // 7. Detaching active gen2 clears capabilities fail-closed.
    chat.detach_outbound(gen2);
    assert_eq!(
        chat.effective_capabilities("codex-work", None),
        AdapterCapabilities::fail_closed()
    );

    reg1.shutdown().await;
    reg2.shutdown().await;
    chat.shutdown().await;
}

async fn run_recovery_sync(
    chat: &Arc<ChatService>,
    tx: mpsc::UnboundedSender<Message>,
    rx: &mut UnboundedReceiver<Message>,
    generation: u64,
) -> Value {
    chat.handle_sync_request(
        ChatSyncRequest {
            message_type: CHAT_SYNC_REQUEST_TYPE.into(),
            environment_id: "env_rec".into(),
            connection_generation: generation,
            expected_system_account: account(),
            sync_round_id: None,
            chunk_index: None,
            chunk_count: None,
            final_chunk: None,
            sessions: vec![ChatSyncSessionCursor {
                session_id: "clw_ses_rec_fake".into(),
                last_daemon_seq: 0,
                active_request_id: Some("req_recovery_fake_01".into()),
                unverified_request_id: None,
                has_accepted_request: true,
            }],
        },
        tx,
    )
    .await;
    recv_type(rx, "chat_sync_done").await
}

#[tokio::test]
async fn recovery_id_mismatch_and_unsupported_history_replay_enter_needs_verification() {
    let work = TempDir::new().unwrap();
    let state_dir = make_state_dir(&work, "state");
    let project = make_project_dir(&work, "project");
    let fake_state = Arc::new(Mutex::new(FakeToolState::default()));
    fake_state
        .lock()
        .unwrap()
        .next_turn_handles
        .push("opaque-handle-rec-1".into());

    let factory = Arc::new(FakeAdapterFactory::new(
        "fake-acp",
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&fake_state),
    ));
    let def = make_instance_def(&work, "acp-work", "fake-acp", work.path().join("bin"));

    // Start a turn, let open_turn persist the opaque handle, then shut down
    // before any terminal to simulate a Daemon crash/restart.
    {
        let chat = Arc::new(
            ChatService::new("env_rec", account(), vec![def.clone()], &state_dir)
                .unwrap()
                .with_adapter_registry(build_registry(
                    Arc::clone(&factory) as Arc<dyn AdapterFactory>
                )),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        chat.attach_outbound_with_server_generation(tx.clone(), Some(1));
        chat.spawn_submit(
            ChatSubmit {
                message_type: CHAT_SUBMIT_TYPE.into(),
                request_id: "req_recovery_fake_01".into(),
                session_id: "clw_ses_rec_fake".into(),
                environment_id: "env_rec".into(),
                instance_id: "acp-work".into(),
                directory: project.to_string_lossy().into_owned(),
                expected_system_account: Some(account()),
                allow_create_session: true,
                provider_id: "fake-provider".into(),
                model_id: "fake-model-1".into(),
                variant: "default".into(),
                text: "interrupted by restart".into(),
            },
            tx.clone(),
        );
        assert_eq!(recv_type(&mut rx, "chat_ack").await["ok"], json!(true));
        loop {
            let db = rusqlite::Connection::open(state_dir.join("chat.sqlite")).unwrap();
            let handle: Option<String> = db
                .query_row(
                    "SELECT inbox_id FROM chat_requests WHERE request_id = 'req_recovery_fake_01'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            if handle.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        chat.shutdown().await;
    }

    // Restart Daemon and run reconnect sync under two failure cases:
    // (a) Adapter reports unsupported history replay -> NeedsVerification(history_incomplete).
    let restarted = Arc::new(
        ChatService::new("env_rec", account(), vec![def], &state_dir)
            .unwrap()
            .with_adapter_registry(build_registry(factory)),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    restarted.attach_outbound_with_server_generation(tx.clone(), Some(2));

    // Unknown instance capability must skip recover_turn entirely.
    let done_unknown = run_recovery_sync(&restarted, tx.clone(), &mut rx, 2).await;
    assert_eq!(
        done_unknown["sessions"][0]["state"],
        json!("needs_verification")
    );
    assert_eq!(
        done_unknown["sessions"][0]["reason"],
        json!("history_incomplete")
    );
    assert_eq!(fake_state.lock().unwrap().recover_calls, 0);

    // Explicitly unsupported history replay also skips the adapter call.
    restarted.set_instance_adapter_capabilities("acp-work", AdapterCapabilities::default());
    let done_false = run_recovery_sync(&restarted, tx.clone(), &mut rx, 2).await;
    assert_eq!(
        done_false["sessions"][0]["reason"],
        json!("history_incomplete")
    );
    assert_eq!(fake_state.lock().unwrap().recover_calls, 0);

    // A supported instance with adopt_session == None must still skip replay.
    restarted.set_instance_adapter_capabilities(
        "acp-work",
        AdapterCapabilities {
            supports_history_replay: true,
            ..AdapterCapabilities::default()
        },
    );
    let done_unadopted = run_recovery_sync(&restarted, tx.clone(), &mut rx, 2).await;
    assert_eq!(
        done_unadopted["sessions"][0]["reason"],
        json!("history_incomplete")
    );
    assert_eq!(fake_state.lock().unwrap().recover_calls, 0);

    fake_state.lock().unwrap().session_capabilities = Some(AdapterCapabilities {
        supports_history_replay: true,
        ..AdapterCapabilities::default()
    });
    fake_state.lock().unwrap().recovery_behavior = RecoveryBehavior::Unsupported;
    restarted
        .handle_sync_request(
            ChatSyncRequest {
                message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                environment_id: "env_rec".into(),
                connection_generation: 2,
                expected_system_account: account(),
                sync_round_id: None,
                chunk_index: None,
                chunk_count: None,
                final_chunk: None,
                sessions: vec![ChatSyncSessionCursor {
                    session_id: "clw_ses_rec_fake".into(),
                    last_daemon_seq: 0,
                    active_request_id: Some("req_recovery_fake_01".into()),
                    unverified_request_id: None,
                    has_accepted_request: true,
                }],
            },
            tx.clone(),
        )
        .await;
    let done_unsupported = recv_type(&mut rx, "chat_sync_done").await;
    assert_eq!(
        done_unsupported["sessions"][0]["state"],
        json!("needs_verification")
    );
    assert_eq!(
        done_unsupported["sessions"][0]["reason"],
        json!("history_incomplete")
    );
    assert_eq!(fake_state.lock().unwrap().recover_calls, 1);

    // (b) Adapter returns a TurnResult with a mismatched native session ID ->
    // MUST fail closed as NeedsVerification(session_binding_changed), never replay!
    fake_state.lock().unwrap().recovery_behavior = RecoveryBehavior::Result(Box::new(TurnResult {
        session_id: "native-DIFFERENT-session".into(),
        inbox_id: "opaque-handle-rec-1".into(),
        status: TurnStatus::Succeeded,
        final_texts: Vec::new(),
        deltas: Vec::new(),
        tools: Vec::new(),
        permissions: Vec::new(),
        forms: Vec::new(),
        unknown_events: Vec::new(),
    }));
    restarted
        .handle_sync_request(
            ChatSyncRequest {
                message_type: CHAT_SYNC_REQUEST_TYPE.into(),
                environment_id: "env_rec".into(),
                connection_generation: 2,
                expected_system_account: account(),
                sync_round_id: None,
                chunk_index: None,
                chunk_count: None,
                final_chunk: None,
                sessions: vec![ChatSyncSessionCursor {
                    session_id: "clw_ses_rec_fake".into(),
                    last_daemon_seq: 0,
                    active_request_id: Some("req_recovery_fake_01".into()),
                    unverified_request_id: None,
                    has_accepted_request: true,
                }],
            },
            tx,
        )
        .await;
    let done_mismatch = recv_type(&mut rx, "chat_sync_done").await;
    assert_eq!(
        done_mismatch["sessions"][0]["state"],
        json!("needs_verification")
    );
    assert_eq!(
        done_mismatch["sessions"][0]["reason"],
        json!("session_binding_changed")
    );
    assert_eq!(fake_state.lock().unwrap().recover_calls, 2);

    restarted.shutdown().await;
}
