//! Integration tests for S6-1a: Daemon Adapter seam/factory, opaque native turn
//! handles, per-turn model/effort/config_options survival, interaction
//! round-trips through ChatService, bounded stdio process lifecycle, shutdown
//! leak freedom, generation-scoped capability clearing, and recovery
//! NeedsVerification guardrails.

#[allow(dead_code)]
mod support;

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
    McpInjectionStatus, NativeTurnHandle, ProcessLifecyclePolicy, SessionAdoptRequest,
    SessionCreateOutcome, SessionCreateRequest, StdioShutdownPolicy, TurnRequest,
};
use clowder_daemon::chat::{ChatService, ChatTurnOptions};
use clowder_daemon::opencode::{
    AdapterError, AdapterEvent, FormDetail, FormField, FormInfo, FormOption, FormState,
    InstanceConfig, ModelOption, ModelRef, ModelSelection, OpenCodeAdapter, PermissionDecision,
    PermissionRequest, PermissionSource, SessionInfo, TrustedEndpoint, TurnResult, TurnStatus,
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
        args: Vec::new(),
        env_allowlist: Vec::new(),
        config_sources: Vec::new(),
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

#[cfg(unix)]
fn child_waitpid_reaped(pid: u32) -> bool {
    let mut status = 0;
    let rc = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
}

struct KillPidOnDrop {
    pid: u32,
}

impl Drop for KillPidOnDrop {
    fn drop(&mut self) {
        if pid_alive(self.pid) {
            unsafe {
                let _ = libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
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
                supports_delegation: false,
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

    fn with_label(mut self, label: &str) -> Self {
        self.tool_label = label.to_owned();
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

    fn supports_bot_prompt(&self, def: &InstanceDef) -> bool {
        def.tool == "fake-codex"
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
async fn bot_turn_receives_prompt_once() {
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
    assert!(listed.instances[0].supports_bot_prompt);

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
    assert!(checked.instances.is_empty() && checked.supports_bot_prompt);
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
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: Some("职责\n test".into()),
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
        text: "  你好 \"hello\"\n🌱 ".into(),

        references: Vec::new(),
    };
    let task = tokio::spawn(Arc::clone(&chat).handle_submit(submit.clone(), tx.clone()));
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

    Arc::clone(&chat).handle_submit(submit, tx).await;
    assert_eq!(recv_type(&mut rx, "chat_ack").await["ok"], true);
    {
        let st = fake_state.lock().unwrap();
        assert_eq!(st.created_sessions.len(), 1);
        assert_eq!(st.opened_turns.len(), 1);
        let turn = &st.opened_turns[0].request;
        assert_eq!(
            turn.text,
            r#"{"bot_prompt":"职责\n test","user_message":"  你好 \"hello\"\n🌱 "}"#
        );
        for event in [ack, text_evt, terminal] {
            assert!(!event.to_string().contains("职责"));
        }
        assert_eq!(turn.bot_prompt.as_deref(), Some("职责\n test"));
        assert!(!format!("{turn:?}").contains("职责"));
    }
    target_registry.shutdown().await;
    chat.shutdown().await;
    assert_eq!(fake_state.lock().unwrap().shutdown_count, 2);
}

#[tokio::test]
async fn unsupported_bot_prompt_rejected_before_native_session() {
    let work = TempDir::new().unwrap();
    let state_dir = make_state_dir(&work, "state");
    let project = make_project_dir(&work, "project");
    let state = Arc::new(Mutex::new(FakeToolState::default()));
    let factory = FakeAdapterFactory::new(
        "legacy",
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&state),
    );
    let def = make_instance_def(&work, "legacy", "legacy", work.path().join("bin"));
    let chat = Arc::new(
        ChatService::new("env_fake", account(), vec![def], &state_dir)
            .unwrap()
            .with_adapter_registry(build_registry(Arc::new(factory))),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let request = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: Some("x".repeat(4096)),
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_bot_prompt_legacy".into(),
        session_id: "clw_ses_bot".into(),
        environment_id: "env_fake".into(),
        instance_id: "legacy".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "high".into(),
        text: "user".into(),
        references: Vec::new(),
    };
    Arc::clone(&chat).handle_submit(request, tx).await;
    let ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ack["ok"], false);
    assert_eq!(ack["error"], "capability_unsupported");
    assert_eq!(state.lock().unwrap().launch_count, 0);
    assert!(state.lock().unwrap().created_sessions.is_empty());
    assert!(state.lock().unwrap().opened_turns.is_empty());
    chat.shutdown().await;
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
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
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

        references: Vec::new(),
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
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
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

        references: Vec::new(),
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
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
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

        references: Vec::new(),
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
            supports_delegation: false,
        },
    );

    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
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

        references: Vec::new(),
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
            supports_delegation: false,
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

fn wait_for_marker(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "synchronization marker {} was not published",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn write_controlled_stdio_script(dir: &Path) -> PathBuf {
    let path = dir.join(format!("controlled-stdio-{}.py", std::process::id()));
    std::fs::write(
        &path,
        r#"#!/usr/bin/python3
import array
import fcntl
import os
import sys
import time

mode = sys.argv[1]
if mode == "read-one-then-stop":
    os.read(0, 1)
    with open(sys.argv[2], "w") as handle:
        handle.write("locked")
        handle.flush()
    time.sleep(30)
elif mode == "full-pipe-then-stop":
    try:
        pipe_size = fcntl.fcntl(0, 1032)
    except Exception:
        pipe_size = 65536
    if pipe_size <= 0:
        pipe_size = 65536
    last = -1
    stable = 0
    while True:
        pending = 0
        try:
            probe = array.array("i", [0])
            fcntl.ioctl(0, 0x541B, probe)
            pending = probe[0]
        except Exception:
            pending = 0
        if pending >= pipe_size:
            if pending == last:
                stable += 1
            else:
                stable = 0
            last = pending
            if stable >= 2:
                with open(sys.argv[2], "w") as handle:
                    handle.write(str(pending))
                    handle.flush()
                break
        else:
            last = -1
            stable = 0
        time.sleep(0.005)
    time.sleep(30)
elif mode == "slow-reader":
    if len(sys.argv) > 3:
        with open(sys.argv[3], "w") as handle:
            handle.write("ready")
            handle.flush()
    with open(sys.argv[2], "wb") as handle:
        while True:
            chunk = os.read(0, 4096)
            if not chunk:
                break
            handle.write(chunk)
            handle.flush()
            time.sleep(0.01)
elif mode == "cancel-full-pipe":
    with open(sys.argv[4], "wb") as handle:
        first = os.read(0, 1)
        handle.write(first)
        handle.flush()
        try:
            pipe_size = fcntl.fcntl(0, 1032)
        except Exception:
            pipe_size = 65536
        if pipe_size <= 0:
            pipe_size = 65536
        last = -1
        stable = 0
        while True:
            pending = 0
            try:
                probe = array.array("i", [0])
                fcntl.ioctl(0, 0x541B, probe)
                pending = probe[0]
            except Exception:
                pending = 0
            if pending >= pipe_size - 1:
                if pending == last:
                    stable += 1
                else:
                    stable = 0
                last = pending
                if stable >= 2:
                    with open(sys.argv[2], "w") as marker:
                        marker.write(str(pending))
                        marker.flush()
                    break
            else:
                last = -1
                stable = 0
            time.sleep(0.005)
        while not os.path.exists(sys.argv[3]):
            time.sleep(0.005)
        while True:
            chunk = os.read(0, 4096)
            if not chunk:
                break
            handle.write(chunk)
            handle.flush()
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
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
async fn bounded_stdio_process_write_stdin_timeout_on_non_reading_child_and_poisons_pipe() {
    let work = TempDir::new().unwrap();
    let script = work.path().join("non-reading-stdio.sh");
    std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(40),
        term_grace: Duration::from_millis(120),
        poll_interval: Duration::from_millis(10),
    };
    let process = BoundedStdioProcess::spawn(Command::new(&script), policy).unwrap();
    let child_pid = process.pid().expect("spawned pid");

    // 512 KiB exceeds the Linux pipe buffer; a child that never reads stdin
    // must not block the caller past the explicit write timeout.
    let payload = vec![b'a'; 512 * 1024];
    let started = Instant::now();
    let error = process
        .write_stdin_timeout(&payload, Duration::from_millis(150))
        .expect_err("writing to a non-reading child must time out");
    let elapsed = started.elapsed();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(
        elapsed < Duration::from_millis(500),
        "write_stdin_timeout must obey its timeout; elapsed={elapsed:?}"
    );

    // A timed-out partial frame poisons the pipe: later writes fail closed
    // instead of appending to a half-written JSON-RPC frame.
    let poisoned = process
        .write_stdin(b"partial")
        .expect_err("timed-out stdin pipe must fail closed");
    assert_eq!(poisoned.kind(), std::io::ErrorKind::BrokenPipe);

    let started = Instant::now();
    let report = process.shutdown().await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "shutdown after timed-out write must stay bounded"
    );
    assert!(!report.exited_cleanly_after_eof);
    assert!(report.escalated_to_sigterm);
    assert_eq!(
        process.pid(),
        None,
        "pid becomes unavailable after shutdown"
    );
    assert!(process.has_exited());
    assert!(
        !pid_alive(child_pid),
        "shutdown must SIGTERM/SIGKILL and reap the non-reading child"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn bounded_stdio_process_cancellation_predicate_preempts_full_pipe_writer() {
    let work = TempDir::new().unwrap();
    let started = work.path().join("cancel-full-pipe.started");
    let release = work.path().join("cancel-full-pipe.release");
    let received = work.path().join("cancel-full-pipe.bin");
    let script = write_controlled_stdio_script(work.path());
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(40),
        term_grace: Duration::from_millis(120),
        poll_interval: Duration::from_millis(10),
    };
    let mut cmd = Command::new(&script);
    cmd.arg("cancel-full-pipe")
        .arg(&started)
        .arg(&release)
        .arg(&received);
    let process = Arc::new(BoundedStdioProcess::spawn(cmd, policy).unwrap());
    let payload = vec![b'a'; 512 * 1024];
    let cancelled = Arc::new(AtomicBool::new(false));
    let writer_process = Arc::clone(&process);
    let writer_payload = payload.clone();
    let writer_cancelled = Arc::clone(&cancelled);
    let writer = std::thread::spawn(move || {
        writer_process.write_stdin_until(
            &writer_payload,
            Instant::now() + Duration::from_secs(10),
            || writer_cancelled.load(Ordering::Acquire),
        )
    });
    wait_for_marker(&started, Duration::from_secs(2));
    // Let the writer fill the pipe completely while the child stops reading.
    std::thread::sleep(Duration::from_millis(100));
    let cancel_started = Instant::now();
    cancelled.store(true, Ordering::Release);
    let writer_result = writer.join().expect("cancelled writer thread must finish");
    assert_eq!(
        writer_result
            .expect_err("cancellation predicate must preempt the full-pipe writer")
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert!(
        cancel_started.elapsed() < Duration::from_millis(500),
        "cancellation predicate must preempt a full-pipe writer promptly; elapsed={:?}",
        cancel_started.elapsed()
    );
    let poisoned = process
        .write_stdin(b"later")
        .expect_err("cancelled full-pipe write must stay poison-closed");
    assert_eq!(poisoned.kind(), std::io::ErrorKind::BrokenPipe);

    std::fs::write(&release, "go").unwrap();
    process.shutdown().await;
    let bytes = std::fs::read(&received).expect("child-recorded stdin must be readable");
    assert!(
        !bytes.is_empty(),
        "full-pipe writer must have written bytes"
    );
    assert!(
        payload.starts_with(&bytes),
        "cancelled writer must not have written extra bytes beyond the payload prefix"
    );
    assert!(
        bytes.len() < payload.len(),
        "cancellation must preempt before the entire payload (including the first recorded byte) is written; got {} bytes",
        bytes.len()
    );
}

#[tokio::test]
async fn bounded_stdio_process_abnormal_shutdown_task_falls_back_and_confirms_reap() {
    let work = TempDir::new().unwrap();
    let script = work.path().join("abnormal-reap-stdio.sh");
    std::fs::write(&script, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::MAX,
        term_grace: Duration::from_millis(100),
        poll_interval: Duration::from_millis(10),
    };
    let process = BoundedStdioProcess::spawn(Command::new(&script), policy).unwrap();
    let child_pid = process.pid().expect("spawned pid");
    let _kill_guard = KillPidOnDrop { pid: child_pid };
    assert!(pid_alive(child_pid));

    let report = process.shutdown().await;

    assert_eq!(
        report.pid,
        Some(child_pid),
        "abnormal reclamation must not return an empty success report"
    );
    assert!(!report.exited_cleanly_after_eof);
    assert!(
        report.escalated_to_sigkill,
        "join-error fallback must clearly report the force-kill path"
    );
    assert!(
        !pid_alive(child_pid),
        "abnormal graceful task must fall back and reap the real child pid"
    );
    assert!(
        child_waitpid_reaped(child_pid),
        "waitpid must confirm ECHILD after fallback reclamation, not leave a live child"
    );
    assert!(
        process.has_exited(),
        "confirmed fallback reclamation must publish exited state"
    );
    assert_eq!(
        process.pid(),
        None,
        "reclaimed process must no longer advertise a pid"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn bounded_stdio_process_shutdown_and_force_kill_preempt_blocked_write_stdin() {
    let work = TempDir::new().unwrap();
    let started = work.path().join("blocked-writer.marker");
    let script = write_controlled_stdio_script(work.path());
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(40),
        term_grace: Duration::from_millis(120),
        poll_interval: Duration::from_millis(10),
    };
    let payload = vec![b'a'; 512 * 1024];

    // Scenario A: async bounded shutdown preempts a writer blocked on a full pipe.
    let mut cmd = Command::new(&script);
    cmd.arg("full-pipe-then-stop").arg(&started);
    let process = Arc::new(BoundedStdioProcess::spawn(cmd, policy).unwrap());
    let child_pid = process.pid().expect("spawned pid");
    let writer_process = Arc::clone(&process);
    let writer_payload = payload.clone();
    let writer = std::thread::spawn(move || {
        writer_process.write_stdin_timeout(&writer_payload, Duration::from_secs(10))
    });
    wait_for_marker(&started, Duration::from_secs(2));
    let probe_started = Instant::now();
    assert_eq!(process.pid(), Some(child_pid));
    assert!(!process.has_exited());
    assert!(
        probe_started.elapsed() < Duration::from_millis(200),
        "pid()/has_exited() must not block behind a blocked stdin write"
    );
    let shutdown_started = Instant::now();
    process.shutdown().await;
    let writer_result = writer.join().expect("writer thread must finish");
    assert_eq!(
        writer_result
            .expect_err("shutdown must preempt blocked write")
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert!(
        shutdown_started.elapsed() < Duration::from_millis(300),
        "shutdown must preempt the blocked write promptly; elapsed={:?}",
        shutdown_started.elapsed()
    );
    assert!(!pid_alive(child_pid), "shutdown must reap the child");

    // Scenario B: synchronous force_kill_blocking preempts a blocked writer and reaps.
    let started_b = work.path().join("force-kill-writer.marker");
    let mut cmd = Command::new(&script);
    cmd.arg("full-pipe-then-stop").arg(&started_b);
    let process = Arc::new(BoundedStdioProcess::spawn(cmd, policy).unwrap());
    let child_pid = process.pid().expect("spawned pid");
    let writer_process = Arc::clone(&process);
    let writer_payload = payload.clone();
    let writer = std::thread::spawn(move || {
        writer_process.write_stdin_timeout(&writer_payload, Duration::from_secs(10))
    });
    wait_for_marker(&started_b, Duration::from_secs(2));
    let probe_started = Instant::now();
    assert_eq!(process.pid(), Some(child_pid));
    assert!(!process.has_exited());
    assert!(
        probe_started.elapsed() < Duration::from_millis(200),
        "pid()/has_exited() must not block behind a blocked stdin write"
    );
    let force_started = Instant::now();
    process.force_kill_blocking();
    let writer_result = writer.join().expect("writer thread must finish");
    assert_eq!(
        writer_result
            .expect_err("force_kill_blocking must preempt blocked write")
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert!(
        force_started.elapsed() < Duration::from_millis(300),
        "force_kill_blocking must preempt the blocked write promptly; elapsed={:?}",
        force_started.elapsed()
    );
    assert!(
        !pid_alive(child_pid),
        "force_kill_blocking must reap the child"
    );
    assert_eq!(process.pid(), None);
    assert!(process.has_exited());
}

#[tokio::test]
async fn bounded_stdio_process_expired_write_timeout_poisons_with_zero_bytes_written() {
    let work = TempDir::new().unwrap();
    let received = work.path().join("received-expired.bin");
    let script = work.path().join("record-stdin.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nexec cat > '{}'\n", received.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(40),
        term_grace: Duration::from_millis(120),
        poll_interval: Duration::from_millis(10),
    };
    let process = BoundedStdioProcess::spawn(Command::new(&script), policy).unwrap();

    let error = process
        .write_stdin_timeout(b"expired-frame-must-not-be-written\n", Duration::ZERO)
        .expect_err("an already-expired deadline must not write any bytes");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    let poisoned = process
        .write_stdin(b"later")
        .expect_err("expired write must poison stdin");
    assert_eq!(poisoned.kind(), std::io::ErrorKind::BrokenPipe);

    process.shutdown().await;
    let content = std::fs::read(&received).expect("recorded stdin file must be readable");
    assert!(
        content.is_empty(),
        "expired writer must write zero bytes, got {} bytes",
        content.len()
    );
}

#[tokio::test]
async fn bounded_stdio_process_concurrent_writers_share_absolute_deadlines() {
    let work = TempDir::new().unwrap();
    let ready = work.path().join("first-writer-locked.marker");
    let script = write_controlled_stdio_script(work.path());
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(40),
        term_grace: Duration::from_millis(120),
        poll_interval: Duration::from_millis(10),
    };
    let mut cmd = Command::new(&script);
    cmd.arg("read-one-then-stop").arg(&ready);
    let process = Arc::new(BoundedStdioProcess::spawn(cmd, policy).unwrap());
    let child_pid = process.pid().expect("spawned pid");

    let first_process = Arc::clone(&process);
    let first_payload = vec![b'a'; 512 * 1024];
    let first_started = Instant::now();
    let first = std::thread::spawn(move || {
        first_process.write_stdin_timeout(&first_payload, Duration::from_secs(2))
    });
    wait_for_marker(&ready, Duration::from_secs(2));

    let second_started = Instant::now();
    let second_error = process
        .write_stdin_timeout(b"second-frame\n", Duration::from_millis(150))
        .expect_err("queued writer must observe its own short deadline");
    let second_elapsed = second_started.elapsed();
    assert_eq!(second_error.kind(), std::io::ErrorKind::TimedOut);
    assert!(
        second_elapsed < Duration::from_millis(600),
        "queued writer must not inherit the first writer's deadline; elapsed={second_elapsed:?}"
    );

    let first_error = first.join().expect("first writer thread must finish");
    assert_eq!(
        first_error
            .expect_err("queued timeout must wake and close the active writer")
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert!(
        first_started.elapsed() < Duration::from_secs(1),
        "active writer must be preempted with the queued writer's timeout; elapsed={:?}",
        first_started.elapsed()
    );
    let poisoned = process
        .write_stdin(b"later")
        .expect_err("timed-out shared stdin must stay poison-closed");
    assert_eq!(poisoned.kind(), std::io::ErrorKind::BrokenPipe);
    process.shutdown().await;
    assert!(!pid_alive(child_pid));
}

#[tokio::test]
async fn bounded_stdio_process_short_writer_deadline_holds_across_partial_writes() {
    let work = TempDir::new().unwrap();
    let received = work.path().join("slow-reader.bin");
    let reader_ready = work.path().join("slow-reader.ready");
    let script = write_controlled_stdio_script(work.path());
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(40),
        term_grace: Duration::from_millis(120),
        poll_interval: Duration::from_millis(10),
    };
    let mut cmd = Command::new(&script);
    cmd.arg("slow-reader").arg(&received).arg(&reader_ready);
    let process = BoundedStdioProcess::spawn(cmd, policy).unwrap();
    wait_for_marker(&reader_ready, Duration::from_secs(2));
    let payload = vec![b'a'; 1024 * 1024];
    let started = Instant::now();
    let error = process
        .write_stdin_timeout(&payload, Duration::from_millis(150))
        .expect_err("partial writes must still stop at the absolute deadline");
    let elapsed = started.elapsed();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(
        elapsed < Duration::from_millis(500),
        "partial-write loop must not continue past its deadline; elapsed={elapsed:?}"
    );
    let poisoned = process
        .write_stdin(b"later")
        .expect_err("partial timed-out frame must poison stdin");
    assert_eq!(poisoned.kind(), std::io::ErrorKind::BrokenPipe);
    let report = process.shutdown().await;
    assert!(report.elapsed < Duration::from_secs(2));
    let received = std::fs::read(&received).expect("slow-reader record file must be readable");
    assert!(
        !received.is_empty(),
        "partial write test must observe progress before the deadline"
    );
    assert!(
        received.len() < payload.len(),
        "timed-out writer must stop before sending the full payload: {} bytes",
        received.len()
    );
}

#[tokio::test]
async fn bounded_stdio_process_close_stdin_preempts_active_and_queued_writers() {
    let work = TempDir::new().unwrap();
    let ready = work.path().join("close-preempt-locked.marker");
    let script = write_controlled_stdio_script(work.path());
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(40),
        term_grace: Duration::from_millis(120),
        poll_interval: Duration::from_millis(10),
    };
    let mut cmd = Command::new(&script);
    cmd.arg("read-one-then-stop").arg(&ready);
    let process = Arc::new(BoundedStdioProcess::spawn(cmd, policy).unwrap());
    let child_pid = process.pid().expect("spawned pid");

    let active_process = Arc::clone(&process);
    let active_payload = vec![b'a'; 512 * 1024];
    let active = std::thread::spawn(move || {
        active_process.write_stdin_timeout(&active_payload, Duration::from_secs(10))
    });
    wait_for_marker(&ready, Duration::from_secs(2));

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let queued_process = Arc::clone(&process);
    let queued = std::thread::spawn(move || {
        let _ = started_tx.send(());
        queued_process.write_stdin_timeout(b"queued-frame\n", Duration::from_secs(10))
    });
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("queued writer must start");

    let close_started = Instant::now();
    process.close_stdin();
    let active_error = active.join().expect("active writer thread must finish");
    let queued_error = queued.join().expect("queued writer thread must finish");
    assert_eq!(
        active_error
            .expect_err("close_stdin must preempt active writer")
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert_eq!(
        queued_error
            .expect_err("close_stdin must preempt queued writer")
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert!(
        close_started.elapsed() < Duration::from_millis(500),
        "close_stdin must wake all stdin writers promptly; elapsed={:?}",
        close_started.elapsed()
    );
    let after_close = process
        .write_stdin(b"later")
        .expect_err("closed stdin must reject later writes");
    assert_eq!(after_close.kind(), std::io::ErrorKind::BrokenPipe);
    process.shutdown().await;
    assert!(!pid_alive(child_pid));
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
            bot_memory: None,
            delegation_generation: None,
            bot_prompt: None,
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

            references: Vec::new(),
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
            bot_memory: None,
            delegation_generation: None,
            bot_prompt: None,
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

            references: Vec::new(),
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
            supports_delegation: false,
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
                bot_memory: None,
                delegation_generation: None,
                bot_prompt: None,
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

                references: Vec::new(),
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

    // Each failure branch gets a fresh restarted Daemon/connection so cached
    // instance/session capabilities never leak from one subcase to the next.
    type Restarted = (
        Arc<ChatService>,
        mpsc::UnboundedSender<Message>,
        mpsc::UnboundedReceiver<Message>,
    );
    let fresh_restarted = || -> Restarted {
        let service = Arc::new(
            ChatService::new("env_rec", account(), vec![def.clone()], &state_dir)
                .unwrap()
                .with_adapter_registry(build_registry(
                    Arc::clone(&factory) as Arc<dyn AdapterFactory>
                )),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        service.attach_outbound_with_server_generation(tx.clone(), Some(2));
        (service, tx, rx)
    };

    // (a1) Probe returns no confirmed capabilities: adopt_session and
    // recover_turn must both be skipped.
    {
        let (before_adopted, before_recover) = {
            let mut st = fake_state.lock().unwrap();
            st.probe_capabilities = None;
            st.probe_error = None;
            st.session_capabilities = Some(AdapterCapabilities {
                supports_history_replay: true,
                ..AdapterCapabilities::default()
            });
            st.recovery_behavior = RecoveryBehavior::Unsupported;
            (st.adopted_sessions.len(), st.recover_calls)
        };

        let (restarted, tx, mut rx) = fresh_restarted();
        let done_probe_none = run_recovery_sync(&restarted, tx, &mut rx, 2).await;
        assert_eq!(
            done_probe_none["sessions"][0]["state"],
            json!("needs_verification")
        );
        assert_eq!(
            done_probe_none["sessions"][0]["reason"],
            json!("history_incomplete")
        );
        let (adopted, recover) = {
            let st = fake_state.lock().unwrap();
            (st.adopted_sessions.len(), st.recover_calls)
        };
        assert_eq!(
            adopted, before_adopted,
            "unconfirmed probe must not call adopt_session"
        );
        assert_eq!(recover, before_recover);
        restarted.shutdown().await;
    }

    // (a2) Probe fails: fail closed without adopt_session or recover_turn.
    {
        let (before_adopted, before_recover) = {
            let mut st = fake_state.lock().unwrap();
            st.probe_capabilities = None;
            st.probe_error = Some(AdapterError::Unsupported("probe unavailable".into()));
            st.session_capabilities = Some(AdapterCapabilities {
                supports_history_replay: true,
                ..AdapterCapabilities::default()
            });
            st.recovery_behavior = RecoveryBehavior::Unsupported;
            (st.adopted_sessions.len(), st.recover_calls)
        };

        let (restarted, tx, mut rx) = fresh_restarted();
        let done_probe_error = run_recovery_sync(&restarted, tx, &mut rx, 2).await;
        assert_eq!(
            done_probe_error["sessions"][0]["state"],
            json!("needs_verification")
        );
        assert_eq!(
            done_probe_error["sessions"][0]["reason"],
            json!("history_incomplete")
        );
        let (adopted, recover) = {
            let st = fake_state.lock().unwrap();
            (st.adopted_sessions.len(), st.recover_calls)
        };
        assert_eq!(
            adopted, before_adopted,
            "failed probe must not call adopt_session"
        );
        assert_eq!(recover, before_recover);
        restarted.shutdown().await;
    }

    // (a3) Session allows replay, but the instance capability says
    // supports_history_replay=false. Session capabilities can only narrow,
    // never widen, so adopt_session runs once and recover_turn is skipped.
    {
        let (before_adopted, before_recover) = {
            let mut st = fake_state.lock().unwrap();
            st.probe_capabilities = Some(AdapterCapabilities {
                supports_history_replay: false,
                ..AdapterCapabilities::default()
            });
            st.probe_error = None;
            st.session_capabilities = Some(AdapterCapabilities {
                supports_history_replay: true,
                ..AdapterCapabilities::default()
            });
            st.recovery_behavior = RecoveryBehavior::Unsupported;
            (st.adopted_sessions.len(), st.recover_calls)
        };

        let (restarted, tx, mut rx) = fresh_restarted();
        let done_false = run_recovery_sync(&restarted, tx, &mut rx, 2).await;
        assert_eq!(
            done_false["sessions"][0]["state"],
            json!("needs_verification")
        );
        assert_eq!(
            done_false["sessions"][0]["reason"],
            json!("history_incomplete")
        );
        assert!(
            !restarted
                .effective_capabilities("acp-work", Some("clw_ses_rec_fake"))
                .supports_history_replay,
            "session capability must not widen instance supports_history_replay=false"
        );
        let (adopted, recover) = {
            let st = fake_state.lock().unwrap();
            (st.adopted_sessions.len(), st.recover_calls)
        };
        assert_eq!(
            adopted,
            before_adopted + 1,
            "instance replay=false branch must reach adopt before failing closed"
        );
        assert_eq!(recover, before_recover);
        restarted.shutdown().await;
    }

    // (a4) Instance supports replay, but adopt_session returns None: the
    // unconfirmed adoption gate must skip recover_turn.
    {
        let (before_adopted, before_recover) = {
            let mut st = fake_state.lock().unwrap();
            st.probe_capabilities = Some(AdapterCapabilities {
                supports_history_replay: true,
                ..AdapterCapabilities::default()
            });
            st.probe_error = None;
            st.session_capabilities = None;
            st.recovery_behavior = RecoveryBehavior::Unsupported;
            (st.adopted_sessions.len(), st.recover_calls)
        };

        let (restarted, tx, mut rx) = fresh_restarted();
        let done_unadopted = run_recovery_sync(&restarted, tx, &mut rx, 2).await;
        assert_eq!(
            done_unadopted["sessions"][0]["state"],
            json!("needs_verification")
        );
        assert_eq!(
            done_unadopted["sessions"][0]["reason"],
            json!("history_incomplete")
        );
        assert!(
            restarted
                .effective_capabilities("acp-work", Some("clw_ses_rec_fake"))
                .supports_history_replay,
            "instance replay support must be confirmed in the unadopted branch"
        );
        let (adopted, recover) = {
            let st = fake_state.lock().unwrap();
            (st.adopted_sessions.len(), st.recover_calls)
        };
        assert_eq!(
            adopted,
            before_adopted + 1,
            "unadopted branch must have attempted adopt_session"
        );
        assert_eq!(recover, before_recover);
        restarted.shutdown().await;
    }

    // (a5) Adapter reports unsupported history replay -> NeedsVerification(history_incomplete).
    {
        let (before_adopted, before_recover) = {
            let mut st = fake_state.lock().unwrap();
            st.probe_capabilities = Some(AdapterCapabilities {
                supports_history_replay: true,
                ..AdapterCapabilities::default()
            });
            st.probe_error = None;
            st.session_capabilities = Some(AdapterCapabilities {
                supports_history_replay: true,
                ..AdapterCapabilities::default()
            });
            st.recovery_behavior = RecoveryBehavior::Unsupported;
            (st.adopted_sessions.len(), st.recover_calls)
        };

        let (restarted, tx, mut rx) = fresh_restarted();
        let done_unsupported = run_recovery_sync(&restarted, tx, &mut rx, 2).await;
        assert_eq!(
            done_unsupported["sessions"][0]["state"],
            json!("needs_verification")
        );
        assert_eq!(
            done_unsupported["sessions"][0]["reason"],
            json!("history_incomplete")
        );
        let (adopted, recover) = {
            let st = fake_state.lock().unwrap();
            (st.adopted_sessions.len(), st.recover_calls)
        };
        assert_eq!(adopted, before_adopted + 1);
        assert_eq!(recover, before_recover + 1);
        restarted.shutdown().await;
    }

    // (b) Adapter returns a TurnResult with a mismatched native session ID ->
    // MUST fail closed as NeedsVerification(session_binding_changed), never replay!
    {
        let (before_adopted, before_recover) = {
            let mut st = fake_state.lock().unwrap();
            st.probe_capabilities = Some(AdapterCapabilities {
                supports_history_replay: true,
                ..AdapterCapabilities::default()
            });
            st.probe_error = None;
            st.session_capabilities = Some(AdapterCapabilities {
                supports_history_replay: true,
                ..AdapterCapabilities::default()
            });
            st.recovery_behavior = RecoveryBehavior::Result(Box::new(TurnResult {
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
            (st.adopted_sessions.len(), st.recover_calls)
        };

        let (restarted, tx, mut rx) = fresh_restarted();
        let done_mismatch = run_recovery_sync(&restarted, tx, &mut rx, 2).await;
        assert_eq!(
            done_mismatch["sessions"][0]["state"],
            json!("needs_verification")
        );
        assert_eq!(
            done_mismatch["sessions"][0]["reason"],
            json!("session_binding_changed")
        );
        let (adopted, recover) = {
            let st = fake_state.lock().unwrap();
            (st.adopted_sessions.len(), st.recover_calls)
        };
        assert_eq!(adopted, before_adopted + 1);
        assert_eq!(recover, before_recover + 1);
        restarted.shutdown().await;
    }
}

fn stdio_script(work: &TempDir, name: &str, body: &str) -> PathBuf {
    let script = work.path().join(name);
    std::fs::write(&script, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[tokio::test]
async fn stdio_jsonrpc_helper_bounds_frames_binds_ids_and_redacts_errors() {
    use clowder_daemon::adapter::{
        BoundedFrameReader, RequestIdBinder, StdioRpcError, require_protocol_version,
    };

    let work = TempDir::new().unwrap();
    let script = stdio_script(
        &work,
        "frames.sh",
        "printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}' 'not valid json SECRET_FRAME_BODY' '[1,2,3]'\n",
    );
    let process =
        BoundedStdioProcess::spawn(Command::new(&script), StdioShutdownPolicy::default()).unwrap();
    let stdout = process.take_stdout().expect("piped stdout");
    let mut reader =
        BoundedFrameReader::new(stdout, clowder_daemon::adapter::MAX_STDIO_RPC_FRAME_BYTES);
    let first = reader.next_json().unwrap().unwrap();
    assert_eq!(first["id"], json!(1));
    let malformed = reader.next_json().unwrap_err();
    assert_eq!(malformed, StdioRpcError::MalformedFrame);
    assert!(!malformed.to_string().contains("SECRET_FRAME_BODY"));
    let non_object = reader.next_json().unwrap_err();
    assert_eq!(non_object, StdioRpcError::NonObjectFrame);
    assert!(!non_object.to_string().contains("[1,2,3]"));
    assert_eq!(reader.next_json().unwrap(), None);

    // An oversized line fails closed instead of growing memory.
    let oversized = stdio_script(
        &work,
        "oversized.sh",
        "printf '%s\\n' 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n",
    );
    let process =
        BoundedStdioProcess::spawn(Command::new(&oversized), StdioShutdownPolicy::default())
            .unwrap();
    let stdout = process.take_stdout().expect("piped stdout");
    let mut reader = BoundedFrameReader::new(stdout, 32);
    let too_large = reader.read_frame().unwrap_err();
    assert_eq!(too_large, StdioRpcError::FrameTooLarge);
    assert!(!too_large.to_string().contains("aaaa"));
    let _ = process.shutdown().await;

    // S-05: a bounded run of empty lines is skipped iteratively; an empty-line
    // flood fails closed as MalformedFrame instead of recursing into a stack
    // overflow.
    let bounded_empty = stdio_script(
        &work,
        "bounded-empty.sh",
        "i=0; while [ $i -lt 10 ]; do printf '\\n'; i=$((i+1)); done; printf '%s\\n' '{\"after\":\"empties\"}';",
    );
    let process =
        BoundedStdioProcess::spawn(Command::new(&bounded_empty), StdioShutdownPolicy::default())
            .unwrap();
    let stdout = process.take_stdout().expect("piped stdout");
    let mut reader =
        BoundedFrameReader::new(stdout, clowder_daemon::adapter::MAX_STDIO_RPC_FRAME_BYTES);
    let skipped = reader.next_json().unwrap().unwrap();
    assert_eq!(skipped["after"], json!("empties"));
    let _ = process.shutdown().await;

    let flood = stdio_script(
        &work,
        "empty-flood.sh",
        "i=0; while [ $i -lt 200 ]; do printf '\\n'; i=$((i+1)); done; printf '%s\\n' '{\"late\":true}';",
    );
    let process =
        BoundedStdioProcess::spawn(Command::new(&flood), StdioShutdownPolicy::default()).unwrap();
    let stdout = process.take_stdout().expect("piped stdout");
    let mut reader =
        BoundedFrameReader::new(stdout, clowder_daemon::adapter::MAX_STDIO_RPC_FRAME_BYTES);
    let flooded = reader.next_json().unwrap_err();
    assert_eq!(flooded, StdioRpcError::MalformedFrame);
    let _ = process.shutdown().await;

    // Per-request id binding is generation scoped and single-use.
    let mut binder = RequestIdBinder::new(5);
    assert_eq!(binder.generation(), 5);
    let first_id = binder.bind(5).unwrap();
    assert_eq!(binder.pending_len(), 1);
    assert_eq!(binder.bind(6).unwrap_err(), StdioRpcError::StaleGeneration);
    assert_eq!(
        binder.resolve(&json!(first_id), 6).unwrap_err(),
        StdioRpcError::StaleGeneration
    );
    assert_eq!(
        binder.resolve(&json!(999), 5).unwrap_err(),
        StdioRpcError::UnknownRequestId
    );
    assert_eq!(binder.resolve(&json!(first_id), 5).unwrap(), first_id);
    assert_eq!(
        binder.resolve(&json!(first_id), 5).unwrap_err(),
        StdioRpcError::UnknownRequestId
    );
    let second_id = binder.bind(5).unwrap();
    assert_ne!(second_id, first_id);
    binder.invalidate();
    assert_eq!(binder.pending_len(), 0);
    assert_eq!(
        binder.resolve(&json!(second_id), 5).unwrap_err(),
        StdioRpcError::UnknownRequestId
    );
    // Protocol version is an allowlist, never a range guess.
    assert!(require_protocol_version(&["2026-07-28"], Some("2026-07-28")).is_ok());
    assert_eq!(
        require_protocol_version(&["2026-07-28"], Some("legacy")).unwrap_err(),
        StdioRpcError::ProtocolVersion
    );
    assert_eq!(
        require_protocol_version(&["2026-07-28"], None).unwrap_err(),
        StdioRpcError::ProtocolVersion
    );
}

#[tokio::test]
async fn unknown_capability_clears_generation_cache_and_projects_blocked() {
    use clowder_protocol::{CapabilitySource, CapabilityState, TargetCapabilityProjection};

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
    let (tx, mut rx) = mpsc::unbounded_channel();
    let gen1 = chat.attach_outbound_with_server_generation(tx.clone(), Some(7));
    let mut targets = TargetRegistry::new("env_cap", account(), vec![def])
        .with_adapter_registry(Arc::clone(&adapter_registry))
        .with_capabilities_cache(chat.capabilities_cache())
        .with_connection_generation(gen1);

    // 1. Confirmed probe projects the tri-state DTO for the Server generation.
    let checked = targets
        .handle(TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: "req_cap_check_0001".into(),
            environment_id: "env_cap".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some("codex-work".into()),
            directory: Some(project.to_string_lossy().into_owned()),
            expected_system_account: Some(account()),
        })
        .await;
    assert!(checked.ok, "{checked:?}");
    let projection = checked
        .capabilities
        .clone()
        .expect("confirmed probe must project capabilities");
    assert_eq!(projection.instance_id, "codex-work");
    assert_eq!(projection.connection_generation, 7);
    assert_eq!(
        projection.interactions.permission.state,
        CapabilityState::Supported
    );
    assert_eq!(
        projection.interactions.question.state,
        CapabilityState::Supported
    );
    assert_eq!(
        projection.supports_interrupt.state,
        CapabilityState::Supported
    );
    assert_eq!(
        projection.supports_interrupt.source,
        CapabilitySource::Probe
    );
    assert_eq!(
        projection.supports_history_replay.state,
        CapabilityState::Supported
    );
    assert_eq!(
        projection.supports_permission_reject_message.state,
        CapabilityState::Supported
    );
    assert_eq!(
        projection.supports_steer.state,
        CapabilityState::Unsupported
    );
    assert_eq!(
        projection.supports_tool_injection.state,
        CapabilityState::Supported
    );
    assert_eq!(
        projection.supports_config_options.state,
        CapabilityState::Supported
    );
    assert_eq!(projection.config_options.len(), 1);
    assert_eq!(projection.config_options[0].id, "reasoning_effort");
    assert!(checked.effective_capabilities().is_some());

    // 2. ChatAck projects only the bound instance/session.
    let submit = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_cap_chat_000001".into(),
        session_id: "clw_cap_session_1".into(),
        environment_id: "env_cap".into(),
        instance_id: "codex-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: true,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "high".into(),
        text: "hello projection".into(),

        references: Vec::new(),
    };
    let task = tokio::spawn(Arc::clone(&chat).handle_submit(submit.clone(), tx.clone()));
    let ack = recv_type(&mut rx, "chat_ack").await;
    assert_eq!(ack["ok"], json!(true));
    assert_eq!(ack["capabilities"]["connection_generation"], json!(7));
    assert_eq!(ack["capabilities"]["instance_id"], json!("codex-work"));
    assert_eq!(
        ack["capabilities"]["supports_interrupt"]["state"],
        json!("supported")
    );
    assert_eq!(
        ack["capabilities"]["supports_interrupt"]["source"],
        json!("adapter_projection")
    );
    assert_eq!(
        ack["capabilities"]["interactions"]["permission"]["state"],
        json!("supported")
    );
    assert_eq!(ack["interactions"], json!(["permission", "question"]));
    assert_eq!(ack["supports_interrupt"], json!(true));
    let turn_tx = loop {
        if let Some(sender) = fake_state.lock().unwrap().turn_senders.first().cloned() {
            break sender;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    turn_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: "native-fake-session-1".into(),
        }))
        .unwrap();
    let terminal = recv_chat_kind(&mut rx, "terminal").await;
    assert_eq!(terminal["event"]["status"], json!("succeeded"));
    task.await.unwrap();

    // 3. A new connection generation clears both cache levels and drops late writes.
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    let gen2 = chat.attach_outbound_with_server_generation(tx2.clone(), Some(8));
    assert!(gen2 > gen1);
    assert!(targets.probed_capabilities("codex-work").is_none());
    assert_eq!(
        chat.effective_capabilities("codex-work", Some("clw_cap_session_1")),
        AdapterCapabilities::fail_closed()
    );
    chat.capabilities_cache().set_instance(
        gen1,
        "codex-work",
        AdapterCapabilities {
            interactions: vec!["permission".into()],
            supports_interrupt: true,
            ..AdapterCapabilities::default()
        },
    );
    assert!(
        chat.capabilities_cache()
            .get_instance_current("codex-work")
            .is_none(),
        "a late write for a superseded generation must be dropped"
    );
    chat.capabilities_cache().set_session(
        gen2,
        "codex-work",
        "clw_session_only_after_switch",
        AdapterCapabilities {
            supports_interrupt: true,
            ..AdapterCapabilities::default()
        },
    );
    assert_eq!(
        chat.capabilities_cache()
            .effective_for_session_current("codex-work", "clw_session_only_after_switch"),
        AdapterCapabilities::fail_closed(),
        "a session-only entry cannot widen an unprobed instance"
    );

    // 4. After the switch an acknowledgement omits capabilities and fails closed.
    let submit2 = ChatSubmit {
        bot_memory: None,
        delegation_generation: None,
        bot_prompt: None,
        message_type: CHAT_SUBMIT_TYPE.into(),
        request_id: "req_cap_chat_000002".into(),
        session_id: "clw_cap_session_1".into(),
        environment_id: "env_cap".into(),
        instance_id: "codex-work".into(),
        directory: project.to_string_lossy().into_owned(),
        expected_system_account: Some(account()),
        allow_create_session: false,
        provider_id: "fake-provider".into(),
        model_id: "fake-model-1".into(),
        variant: "high".into(),
        text: "hello after switch".into(),

        references: Vec::new(),
    };
    let task = tokio::spawn(Arc::clone(&chat).handle_submit(submit2, tx2.clone()));
    let ack = recv_type(&mut rx2, "chat_ack").await;
    assert_eq!(ack["ok"], json!(true));
    assert!(
        ack.get("capabilities").is_none(),
        "unprobed ack must omit capabilities: {ack}"
    );
    // Empty interaction list and false interrupt are omitted (wire default false).
    assert!(ack.get("interactions").is_none(), "{ack}");
    assert!(ack.get("supports_interrupt").is_none(), "{ack}");
    let turn_tx = loop {
        if let Some(sender) = fake_state.lock().unwrap().turn_senders.last().cloned() {
            break sender;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    turn_tx
        .send(Ok(AdapterEvent::ExecutionSucceeded {
            session_id: "native-fake-session-1".into(),
        }))
        .unwrap();
    let terminal = recv_chat_kind(&mut rx2, "terminal").await;
    assert_eq!(terminal["event"]["status"], json!("succeeded"));
    task.await.unwrap();

    // 5. The Server's blocked projection for the unprobed generation is all blocked.
    let blocked = TargetCapabilityProjection::blocked("fake-codex", "codex-work", 8);
    assert_eq!(blocked.supports_interrupt.state, CapabilityState::Blocked);
    assert_eq!(blocked.supports_interrupt.source, CapabilitySource::Unknown);
    assert_eq!(
        blocked.interactions.permission.state,
        CapabilityState::Blocked
    );
    assert_eq!(
        blocked.supports_tool_injection.state,
        CapabilityState::Blocked
    );
    assert!(blocked.config_options.is_empty());
    assert!(blocked.is_blocked());

    targets.shutdown().await;
    chat.shutdown().await;
}

/// Unique per-test instance id so a whole-instance cleanup of one concurrent
/// test can never sweep another test's marker processes.
fn mcp_test_instance(work: &TempDir) -> String {
    let tag = clowder_daemon::adapter::mcp_location_marker(&work.path().to_string_lossy());
    format!("oc-mcp-{}", &tag[..16])
}

fn mcp_instance_config(work: &TempDir, dirs: &[PathBuf]) -> InstanceConfig {
    let mut dirs = dirs.to_vec();
    if dirs.is_empty() {
        dirs.push(work.path().to_path_buf());
    }
    InstanceConfig::new(
        mcp_test_instance(work),
        PathBuf::from("/usr/bin/opencode"),
        work.path().join("oc-root"),
        dirs,
        ModelSelection::new("litellm", "glm--glm-5.4", "default"),
    )
}

async fn mcp_adapter(
    work: &TempDir,
    handle: &support::FakeHandle,
    dirs: &[PathBuf],
) -> Arc<OpenCodeAdapter> {
    Arc::new(
        OpenCodeAdapter::connect_trusted(
            mcp_instance_config(work, dirs),
            TrustedEndpoint {
                base_url: handle.base_url(),
                password: "pw".into(),
            },
        )
        .await
        .unwrap(),
    )
}

fn mcp_requests(
    handle: &support::FakeHandle,
    method: &str,
    prefix: &str,
) -> Vec<(String, Option<Value>)> {
    handle
        .requests()
        .into_iter()
        .filter(|(verb, path, _)| verb == method && path.starts_with(prefix))
        .map(|(_, path, body)| (path, body))
        .collect()
}

#[tokio::test]
async fn mcp_injection_is_location_scoped_and_payload_is_memory_only() {
    let work = TempDir::new().unwrap();
    let handle = support::start_fake().await;
    let dir_a = make_project_dir(&work, "loc-a");
    let dir_b = make_project_dir(&work, "loc-b");
    let adapter = mcp_adapter(&work, &handle, &[dir_a.clone(), dir_b.clone()]).await;
    let injection = McpInjection::new(
        "shared",
        "local",
        json!({
            "command": ["/usr/bin/node", "/srv/mcp/server.mjs", "alpha"],
            "env": {"MCP_MODE": "alpha"},
        }),
    );
    // Debug always redacts the payload.
    let debug = format!("{injection:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("server.mjs"));
    assert!(!debug.contains("alpha"));

    // Location-scoped: the same server name in two directories is two
    // independent runtime entries; no session-level field exists anywhere.
    assert_eq!(
        adapter
            .ensure_mcp_injection(&dir_a, &injection)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    assert_eq!(
        adapter
            .ensure_mcp_injection(&dir_b, &injection)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    let puts = mcp_requests(&handle, "PUT", "/api/experimental/mcp/shared?");
    assert_eq!(puts.len(), 2);
    for (path, _) in &puts {
        assert!(path.contains("location%5Bdirectory%5D="));
    }
    assert!(puts[0].0.ends_with(&format!(
        "location%5Bdirectory%5D={}",
        url_encode_for_test(&dir_a.to_string_lossy())
    )));
    assert!(puts[1].0.ends_with(&format!(
        "location%5Bdirectory%5D={}",
        url_encode_for_test(&dir_b.to_string_lossy())
    )));
    // Canonical `MRuntime` payload: local config with argv array and explicit
    // startup timeout; no OpenCode `environment` field, no config file.
    let body = puts[0].1.as_ref().unwrap();
    let config = &body["config"];
    assert_eq!(config["type"], json!("local"));
    assert!(config.get("environment").is_none());
    let command = config["command"].as_array().unwrap();
    assert_eq!(command[0], json!("/usr/bin/env"));
    assert_eq!(command[1], json!("-i"));
    assert!(config["timeout"]["startup"].as_u64().unwrap() >= 1000);
    assert!(!dir_a.join("opencode.json").exists());
    assert!(!dir_b.join("opencode.json").exists());
    assert_eq!(
        mcp_requests(&handle, "PATCH", "/api/config").len()
            + mcp_requests(&handle, "POST", "/api/config").len(),
        0,
        "runtime MCP must not patch deprecated config files"
    );
    {
        let state = handle.state.lock().unwrap();
        let a = state.mcp_servers.get(dir_a.to_str().unwrap()).unwrap();
        let b = state.mcp_servers.get(dir_b.to_str().unwrap()).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(a[0]["name"], json!("shared"));
        assert_eq!(b[0]["name"], json!("shared"));
    }

    // Summaries keep only the frozen bookkeeping fields: no payload, no
    // command, no environment, no session.
    let summaries = adapter.mcp_injection_summaries();
    assert_eq!(summaries.len(), 2);
    let summary_json = serde_json::to_value(&summaries[0]).unwrap();
    let keys: std::collections::BTreeSet<&str> = summary_json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        std::collections::BTreeSet::from([
            "canonical_location",
            "server_id",
            "transport_kind",
            "injection_fingerprint",
            "updated_at_unix",
            "status",
        ])
    );
    assert_eq!(summary_json["status"], json!("connected"));
    assert_eq!(
        summary_json["injection_fingerprint"],
        json!(injection.fingerprint())
    );
    assert_eq!(
        summary_json["canonical_location"],
        json!(dir_a.to_string_lossy())
    );
    let rendered = serde_json::to_string(&summaries).unwrap();
    assert!(!rendered.contains("server.mjs"));
    assert!(!rendered.contains("MCP_MODE"));
    assert!(!rendered.contains("session"));
    // The fingerprint is canonical over equal payloads with different key order.
    let same = McpInjection::new(
        "shared",
        "local",
        json!({
            "env": {"MCP_MODE": "alpha"},
            "command": ["/usr/bin/node", "/srv/mcp/server.mjs", "alpha"],
        }),
    );
    assert_eq!(same.fingerprint(), injection.fingerprint());
    assert_ne!(injection.fingerprint().len(), 0);
    let changed = McpInjection::new(
        "shared",
        "local",
        json!({
            "command": ["/usr/bin/node", "/srv/mcp/server.mjs", "beta"],
            "env": {"MCP_MODE": "alpha"},
        }),
    );
    assert_ne!(changed.fingerprint(), injection.fingerprint());

    adapter.shutdown().await;
}

fn url_encode_for_test(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[tokio::test]
async fn mcp_put_is_synchronous_with_explicit_startup_timeout() {
    use clowder_daemon::adapter::McpInjectionError;

    let work = TempDir::new().unwrap();
    let handle = support::start_fake().await;
    let dir = make_project_dir(&work, "loc");
    let adapter = mcp_adapter(&work, &handle, std::slice::from_ref(&dir)).await;

    // OpenCode answers a runtime PUT only after connect/fail/timeout (V04):
    // gate the handler and prove the adapter future stays pending until then.
    let (entered_tx, mut entered_rx) = tokio::sync::watch::channel(false);
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    handle.state.lock().unwrap().mcp_put_gate = Some((entered_tx, release_rx));
    let injection = McpInjection::new(
        "demo",
        "local",
        json!({
            "command": ["/usr/bin/node", "/srv/mcp/server.mjs"],
            "startup_timeout_ms": 1500,
        }),
    );
    let mut task = tokio::spawn({
        let adapter = Arc::clone(&adapter);
        let dir = dir.clone();
        let injection = injection.clone();
        async move { adapter.ensure_mcp_injection(&dir, &injection).await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !*entered_rx.borrow() {
            if entered_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await
    .expect("PUT must reach the upstream");
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut task)
            .await
            .is_err(),
        "the adapter must wait synchronously for the PUT to finish"
    );
    let puts = mcp_requests(&handle, "PUT", "/api/experimental/mcp/demo?");
    assert_eq!(puts.len(), 1);
    let config = &puts[0].1.as_ref().unwrap()["config"];
    assert_eq!(config["timeout"]["startup"], json!(1500));
    assert_eq!(config["type"], json!("local"));
    assert!(
        mcp_put_deadline_is_shorter(),
        "the Daemon HTTP deadline must be strictly shorter than timeout.startup"
    );
    release_tx.send(true).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("gated PUT must complete once released")
        .unwrap();
    assert_eq!(result.unwrap(), McpInjectionStatus::Connected);

    // A PUT the Daemon gives up on is a timeout, never Connected.
    let (entered_tx, _entered_rx) = tokio::sync::watch::channel(false);
    let (_release_tx, release_rx) = tokio::sync::watch::channel(false);
    handle.state.lock().unwrap().mcp_put_gate = Some((entered_tx, release_rx));
    let slow = McpInjection::new(
        "slow",
        "local",
        json!({
            "command": ["/usr/bin/node", "/srv/mcp/server.mjs"],
            "startup_timeout_ms": 1000,
        }),
    );
    let started = Instant::now();
    let error = adapter.ensure_mcp_injection(&dir, &slow).await.unwrap_err();
    assert_eq!(
        error,
        AdapterError::McpInjection(McpInjectionError::StartTimeout)
    );
    let deletes = mcp_requests(&handle, "DELETE", "/api/experimental/mcp/slow?");
    assert_eq!(
        deletes.len(),
        1,
        "a timed-out PUT must best-effort DELETE the runtime entry before cleanup"
    );
    assert!(deletes[0].0.contains("location%5Bdirectory%5D="));
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "the Daemon deadline (500ms) must fire before the upstream startup timeout"
    );
    let summary = adapter
        .mcp_injection_summaries()
        .into_iter()
        .find(|summary| summary.server_id == "slow")
        .unwrap();
    assert_eq!(summary.status, McpInjectionStatus::Incomplete);
    adapter.shutdown().await;
}

fn mcp_put_deadline_is_shorter() -> bool {
    clowder_daemon::opencode::mcp_put_deadline(1500) < Duration::from_millis(1500)
}

#[tokio::test]
async fn mcp_runtime_put_replays_after_reload_and_restart() {
    let work = TempDir::new().unwrap();
    let handle = support::start_fake().await;
    let dir = make_project_dir(&work, "loc");
    let adapter = mcp_adapter(&work, &handle, std::slice::from_ref(&dir)).await;
    let injection = McpInjection::new(
        "demo",
        "local",
        json!({"command": ["/usr/bin/node", "/srv/mcp/server.mjs", "v1"]}),
    );
    let put_count = || mcp_requests(&handle, "PUT", "/api/experimental/mcp/demo?").len();

    // First injection, then an idempotent repeat while it is still live.
    assert_eq!(
        adapter
            .ensure_mcp_injection(&dir, &injection)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    assert_eq!(put_count(), 1);
    assert_eq!(
        adapter
            .ensure_mcp_injection(&dir, &injection)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    assert_eq!(put_count(), 1, "a live matching injection must not re-PUT");

    // `POST /api/location/reload` clears the runtime set (V04): replay from
    // the kept summary.
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let reload = client
        .post(format!("{}/api/location/reload", handle.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(reload.status().as_u16(), 204);
    assert!(handle.state.lock().unwrap().mcp_servers.is_empty());
    assert_eq!(
        adapter
            .ensure_mcp_injection(&dir, &injection)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    assert_eq!(put_count(), 2, "reload must replay the volatile PUT");

    // Evicting the location clears it too (V04 `DELETE /api/location`).
    let evict = client
        .delete(format!(
            "{}/api/location?location%5Bdirectory%5D={}",
            handle.base_url(),
            url_encode_for_test(&dir.to_string_lossy())
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(evict.status().as_u16(), 204);
    assert!(handle.state.lock().unwrap().mcp_servers.is_empty());
    assert_eq!(
        adapter
            .ensure_mcp_injection(&dir, &injection)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    assert_eq!(put_count(), 3, "evict must replay the volatile PUT");

    // Restart: a new adapter process with an empty runtime set replays too.
    handle.state.lock().unwrap().mcp_servers.clear();
    let restarted = mcp_adapter(&work, &handle, std::slice::from_ref(&dir)).await;
    assert_eq!(
        restarted
            .ensure_mcp_injection(&dir, &injection)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    assert_eq!(put_count(), 4, "restart must replay the volatile PUT");

    // A different fingerprint stops the old child (DELETE) before the new PUT.
    let changed = McpInjection::new(
        "demo",
        "local",
        json!({"command": ["/usr/bin/node", "/srv/mcp/server.mjs", "v2"]}),
    );
    assert_eq!(
        restarted
            .ensure_mcp_injection(&dir, &changed)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    let requests: Vec<(String, String)> = handle
        .requests()
        .into_iter()
        .map(|(method, path, _)| (method, path))
        .collect();
    let delete_index = requests
        .iter()
        .position(|(method, path)| {
            method == "DELETE" && path.starts_with("/api/experimental/mcp/demo")
        })
        .expect("replacement must stop the old runtime entry first");
    let last_put_index = requests
        .iter()
        .rposition(|(method, path)| {
            method == "PUT" && path.starts_with("/api/experimental/mcp/demo")
        })
        .unwrap();
    assert!(delete_index < last_put_index);
    assert_eq!(put_count(), 5);
    let summary = restarted
        .mcp_injection_summaries()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(summary.injection_fingerprint, changed.fingerprint());
    assert_eq!(summary.status, McpInjectionStatus::Connected);

    adapter.shutdown().await;
    restarted.shutdown().await;
}

#[tokio::test]
async fn mcp_status_changed_is_reconciled() {
    use clowder_daemon::adapter::McpInjectionError;

    let work = TempDir::new().unwrap();
    let handle = support::start_fake().await;
    let dir = make_project_dir(&work, "loc");
    let mut cfg = mcp_instance_config(&work, std::slice::from_ref(&dir));
    cfg.mcp_reconcile_timeout = Duration::from_millis(1500);
    // Only the event may wake the reconcile in this test; polling is disabled.
    cfg.mcp_reconcile_poll_interval = Duration::from_secs(10);
    let adapter = Arc::new(
        OpenCodeAdapter::connect_trusted(
            cfg,
            TrustedEndpoint {
                base_url: handle.base_url(),
                password: "pw".into(),
            },
        )
        .await
        .unwrap(),
    );
    // The PUT returns 204 while the entry is only `pending`: never Connected yet.
    handle.state.lock().unwrap().mcp_put_status = json!({"status": "pending"});
    let injection = McpInjection::new(
        "demo",
        "local",
        json!({"command": ["/usr/bin/node", "/srv/mcp/server.mjs"]}),
    );
    let mut task = tokio::spawn({
        let adapter = Arc::clone(&adapter);
        let dir = dir.clone();
        let injection = injection.clone();
        async move { adapter.ensure_mcp_injection(&dir, &injection).await }
    });
    // Wait until the adapter has issued `GET /api/mcp` and opened the event stream.
    assert!(
        handle.wait_for_sse_writes(1).await,
        "event stream must be opened"
    );
    let directory_text = dir.to_string_lossy().into_owned();
    assert!(
        mcp_requests(&handle, "GET", "/api/mcp?")
            .iter()
            .any(|(path, _)| { path.contains(&url_encode_for_test(&directory_text)) }),
        "reconcile must read GET /api/mcp for the location"
    );
    // Flip the upstream entry, then emit an `mcp.status.changed` for another
    // location carrying the same server id: it must NOT wake this location's
    // reconcile (real v2.5.1 puts `location` at the envelope top level).
    {
        let mut state = handle.state.lock().unwrap();
        let entries = state
            .mcp_servers
            .get_mut(directory_text.as_str())
            .expect("runtime entry exists");
        for entry in entries.iter_mut() {
            entry["status"] = json!({"status": "connected"});
        }
    }
    handle.send_event(json!({
        "id": "evt_mcp_status_other_location",
        "type": "mcp.status.changed",
        "location": {"directory": format!("{directory_text}/other-location")},
        "data": {"server": "demo"},
    }));
    assert!(
        tokio::time::timeout(Duration::from_millis(400), &mut task)
            .await
            .is_err(),
        "an mcp.status.changed for another location must not wake this location's reconcile"
    );
    handle.send_event(json!({
        "id": "evt_mcp_status_1",
        "type": "mcp.status.changed",
        "location": {"directory": directory_text},
        "data": {"server": "demo"},
    }));
    let result = tokio::time::timeout(Duration::from_secs(5), &mut task)
        .await
        .expect("reconcile must finish once the matching event arrives")
        .unwrap();
    assert_eq!(result.unwrap(), McpInjectionStatus::Connected);

    // Without the event the reconcile deadline fires and reports Pending/timeout.
    handle.state.lock().unwrap().mcp_put_status = json!({"status": "pending"});
    let stuck = McpInjection::new(
        "never",
        "local",
        json!({"command": ["/usr/bin/node", "/srv/mcp/server.mjs"]}),
    );
    let started = Instant::now();
    let error = adapter
        .ensure_mcp_injection(&dir, &stuck)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        AdapterError::McpInjection(McpInjectionError::StartTimeout)
    );
    assert!(started.elapsed() >= Duration::from_millis(1400));
    let summary = adapter
        .mcp_injection_summaries()
        .into_iter()
        .find(|summary| summary.server_id == "never")
        .unwrap();
    assert_eq!(summary.status, McpInjectionStatus::Incomplete);
    adapter.shutdown().await;
}

#[tokio::test]
async fn mcp_status_error_and_logs_never_contain_stderr() {
    use clowder_daemon::adapter::McpInjectionError;

    let work = TempDir::new().unwrap();
    let handle = support::start_fake().await;
    let dir = make_project_dir(&work, "loc");
    let adapter = mcp_adapter(&work, &handle, std::slice::from_ref(&dir)).await;
    // V04: `status.error` carries the child stderr verbatim; it must never be
    // propagated into errors, summaries or logs.
    handle.state.lock().unwrap().mcp_put_status = json!({
        "status": "failed",
        "error": "Connection closed: MCP server process exited with code 3: UPSTREAM_STDERR_MARKER_XYZ synthetic crash at /srv/secret/path",
    });
    let injection = McpInjection::new(
        "demo",
        "local",
        json!({"command": ["/usr/bin/node", "/srv/mcp/server.mjs"], "env": {"MCP_MODE": "secret-mode"}}),
    );
    let error = adapter
        .ensure_mcp_injection(&dir, &injection)
        .await
        .unwrap_err();
    for rendered in [error.to_string(), format!("{error:?}")] {
        assert!(!rendered.contains("UPSTREAM_STDERR_MARKER_XYZ"));
        assert!(!rendered.contains("synthetic crash"));
        assert!(!rendered.contains("/srv/secret/path"));
        assert!(!rendered.contains("secret-mode"));
    }
    assert_eq!(
        error,
        AdapterError::McpInjection(McpInjectionError::Protocol)
    );
    let deletes = mcp_requests(&handle, "DELETE", "/api/experimental/mcp/demo?");
    assert_eq!(
        deletes.len(),
        1,
        "failed reconciliation must best-effort DELETE the runtime entry before cleanup"
    );
    let summaries = adapter.mcp_injection_summaries();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].status, McpInjectionStatus::Failed);
    let rendered = format!(
        "{:?} {}",
        summaries,
        serde_json::to_string(&summaries).unwrap()
    );
    for leaked in [
        "UPSTREAM_STDERR_MARKER_XYZ",
        "synthetic crash",
        "/srv/secret/path",
        "server.mjs",
        "secret-mode",
        "MCP_MODE",
    ] {
        assert!(!rendered.contains(leaked), "summary leaked {leaked}");
    }
    // The same safe error surfaces through the AgentAdapter session seam.
    let trait_adapter: &dyn AgentAdapter = adapter.as_ref();
    let create_error = trait_adapter
        .create_session(SessionCreateRequest {
            directory: dir.clone(),
            model: ModelSelection::new("litellm", "glm--glm-5.4", "default"),
            config_options: Vec::new(),
            mcp_injection: Some(injection.clone()),
        })
        .await
        .unwrap_err();
    assert_eq!(create_error, error);
    assert!(
        !create_error
            .to_string()
            .contains("UPSTREAM_STDERR_MARKER_XYZ")
    );
    adapter.shutdown().await;
}

#[test]
fn registry_register_rejects_factory_label_mismatch() {
    let state = Arc::new(Mutex::new(FakeToolState::default()));
    let mut registry = AdapterRegistry::with_builtin_tools();
    // Built-in factories resolve the shared `(tool, tool_label)` table.
    assert_eq!(registry.tool_label("opencode"), "OpenCode");
    assert_eq!(registry.tool_label("codex"), "Codex");
    assert_eq!(registry.tool_label("hermes"), "Hermes");
    let builtin = registry.get("codex").expect("codex stub registered");
    assert_eq!(builtin.tool_label(), "Codex");

    // A known tool with a mismatched label is rejected fail-closed and leaves
    // the existing registration untouched.
    let mismatch = Arc::new(
        FakeAdapterFactory::new(
            "codex",
            ProcessLifecyclePolicy::PerSession,
            Arc::clone(&state),
        )
        .with_label("OpenCode"),
    );
    assert!(!registry.register(mismatch));
    assert_eq!(registry.get("codex").unwrap().tool_label(), "Codex");

    // A matching label replaces the registration.
    let matching = Arc::new(
        FakeAdapterFactory::new(
            "codex",
            ProcessLifecyclePolicy::PerSession,
            Arc::clone(&state),
        )
        .with_label("Codex"),
    );
    assert!(registry.register(matching));
    assert_eq!(registry.get("codex").unwrap().tool_label(), "Codex");

    // Custom tool ids outside the shared table (test seams only) keep their
    // own factory label.
    let custom = Arc::new(FakeAdapterFactory::new(
        "fake-codex",
        ProcessLifecyclePolicy::LongLivedShared,
        Arc::clone(&state),
    ));
    assert!(registry.register(custom));
    assert_eq!(registry.tool_label("fake-codex"), "Fake Tool");
}

#[cfg(unix)]
struct MarkerProcess {
    child: std::process::Child,
}

#[cfg(unix)]
impl MarkerProcess {
    fn spawn(instance: &str, location: &str, server: &str) -> Self {
        use std::process::{Command, Stdio};
        Self {
            child: Command::new("sleep")
                .arg("30")
                .env("CLOWDER_MCP_INSTANCE", instance)
                .env(
                    "CLOWDER_MCP_LOCATION",
                    clowder_daemon::adapter::mcp_location_marker(location),
                )
                .env("CLOWDER_MCP_SERVER", server)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        }
    }

    /// True when the process exited within `timeout` (reaping it).
    fn exited_within(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

#[cfg(unix)]
impl Drop for MarkerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_location_scoped_cleanup_spares_other_location_healthy_server() {
    use clowder_daemon::adapter::McpInjectionError;

    let work = TempDir::new().unwrap();
    let handle = support::start_fake().await;
    let dir_a = make_project_dir(&work, "loc-a");
    let dir_b = make_project_dir(&work, "loc-b");
    let adapter = mcp_adapter(&work, &handle, &[dir_a.clone(), dir_b.clone()]).await;
    let instance = mcp_test_instance(&work);
    let location_a = dir_a.to_string_lossy().into_owned();
    let location_b = dir_b.to_string_lossy().into_owned();

    // Real marker processes for the same server name at two locations.
    let mut a_shared = MarkerProcess::spawn(&instance, &location_a, "shared");
    let mut b_shared = MarkerProcess::spawn(&instance, &location_b, "shared");
    let mut a_boom = MarkerProcess::spawn(&instance, &location_a, "boom");
    let mut b_boom = MarkerProcess::spawn(&instance, &location_b, "boom");

    // The same server name is injected independently at each location; the
    // put carries the launcher-owned location marker.
    let injection_v1 = McpInjection::new(
        "shared",
        "local",
        json!({"command": ["/usr/bin/node", "/srv/mcp/server.mjs", "v1"]}),
    );
    assert_eq!(
        adapter
            .ensure_mcp_injection(&dir_a, &injection_v1)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    assert_eq!(
        adapter
            .ensure_mcp_injection(&dir_b, &injection_v1)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    let puts = mcp_requests(&handle, "PUT", "/api/experimental/mcp/shared?");
    assert!(puts.iter().any(|(_, body)| {
        body.as_ref().unwrap()["config"]["command"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item.as_str()
                    == Some(
                        format!(
                            "CLOWDER_MCP_LOCATION={}",
                            clowder_daemon::adapter::mcp_location_marker(&location_a)
                        )
                        .as_str(),
                    )
            })
    }));
    assert!(a_shared.alive() && b_shared.alive());

    // Replacing location B's injection sweeps only location B's marker tree;
    // location A's healthy same-named server is untouched.
    let injection_v2 = McpInjection::new(
        "shared",
        "local",
        json!({"command": ["/usr/bin/node", "/srv/mcp/server.mjs", "v2"]}),
    );
    assert_eq!(
        adapter
            .ensure_mcp_injection(&dir_b, &injection_v2)
            .await
            .unwrap(),
        McpInjectionStatus::Connected
    );
    assert!(
        b_shared.exited_within(Duration::from_secs(2)),
        "replaced location B child must be cleaned up"
    );
    assert!(
        a_shared.alive(),
        "location A's healthy same-named server must survive location B's replacement"
    );

    // A failed PUT at location A sweeps only (A, boom); the same-named server
    // at location B stays alive.
    handle.state.lock().unwrap().mcp_put_status =
        json!({"status": "failed", "error": "transport failed"});
    let boom = McpInjection::new(
        "boom",
        "local",
        json!({"command": ["/usr/bin/node", "/srv/mcp/server.mjs"]}),
    );
    let error = adapter
        .ensure_mcp_injection(&dir_a, &boom)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AdapterError::McpInjection(McpInjectionError::Protocol)
    ));
    assert!(
        a_boom.exited_within(Duration::from_secs(2)),
        "failed PUT at location A must sweep (A, boom)"
    );
    assert!(
        b_boom.alive(),
        "failure at location A must not touch location B's same-named server"
    );

    // Whole-instance cleanup on shutdown removes every remaining marker
    // process of the instance regardless of location.
    adapter.shutdown().await;
    assert!(
        a_shared.exited_within(Duration::from_secs(2)),
        "shutdown must sweep the whole instance"
    );
    assert!(b_boom.exited_within(Duration::from_secs(2)));
}
