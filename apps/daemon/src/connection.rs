use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::wire::{
    self, ConnectFailure, HEARTBEAT_INTERVAL, LIVENESS_TIMEOUT, OUTBOUND_SEND_TIMEOUT,
    RECONNECT_DELAY, classify_connect_error,
};
use clowder_protocol::{
    CHAT_EVENT_ACK_TYPE, CHAT_INTERACTION_REPLY_TYPE, CHAT_STOP_TYPE, CHAT_SUBMIT_TYPE,
    CHAT_SYNC_REQUEST_TYPE, ChatEventAck, ChatInteractionReply, ChatStop, ChatSubmit,
    ChatSyncRequest, DAEMON_WS_PATH, FILE_REQUEST_TYPE, FileRequest, GIT_REQUEST_TYPE, GitRequest,
    StrictJson, StrictValue, TARGET_CANCEL_TYPE, TARGET_REQUEST_TYPE, TargetCancel, TargetRequest,
    WorktreeFrame, WorktreeInspection, WorktreePermit,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::cli::ConnectArgs;
use crate::error::DaemonError;
use crate::state;
use crate::tls;
use clowder_daemon::chat::ChatService;
use clowder_daemon::delegation::{DelegationInbound, DelegationService, parse_delegation_inbound};
use clowder_daemon::files::FileService;
use clowder_daemon::git::GitService;
use clowder_daemon::mcp_bridge::{
    BridgeError, BridgeHostConfig, BridgeRuntimeCleanupGuard, BridgeRuntimeCleanupWorker,
    BridgeRuntimeInstance, FailClosedBridgeHandler, LockedBinary, McpBridgeHost,
    sweep_stale_bridge_runtimes,
};
use clowder_daemon::targets::{self, InstanceDef, TargetRegistry};

#[cfg(target_os = "linux")]
mod development;

const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(35);

fn probe_timeout() -> Duration {
    std::env::var("CLOWDER_DAEMON_PROBE_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_PROBE_TIMEOUT)
}

enum ConnectOutcome {
    Disconnected,
    Shutdown,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckRegistration {
    #[cfg(target_os = "linux")]
    review_delivery_v1: Option<development::DeliveryRegistration>,
    #[serde(default)]
    worktree_release_v1: bool,
    task_worktree_v1: Option<clowder_protocol::TaskWorktreePermit>,
    binding: WorktreePermit,
    check_recipe: Option<String>,
    #[serde(default)]
    resource_sample_v1: bool,
    candidate_commit_v1: Option<clowder_protocol::CommitPermit>,
    candidate_push_v1: Option<clowder_protocol::PushPermit>,
}

struct ConnectOnceRequest<'a, F> {
    url: &'a str,
    credential: &'a str,
    tls_config: Arc<rustls::ClientConfig>,
    identity_environment_id: &'a str,
    identity_system_account: &'a str,
    chat: Arc<ChatService>,
    registry: Arc<TargetRegistry>,
    shutdown: Pin<&'a mut F>,
    definitions: Vec<InstanceDef>,
    #[cfg(target_os = "linux")]
    development: Option<Arc<development::Instance>>,
    #[cfg(target_os = "linux")]
    delivery: Option<Arc<development::Delivery>>,
    binding: Option<Arc<WorktreePermit>>,
    release: bool,
    creation: Option<(PathBuf, clowder_protocol::TaskWorktreePermit)>,
    check_state: Option<PathBuf>,
    resource_sample: bool,
    commit_state: Option<(PathBuf, clowder_protocol::CommitPermit)>,
    push_state: Option<(PathBuf, clowder_protocol::PushPermit)>,
    bridge_runtime: Option<Arc<BridgeRuntimeInstance>>,
    bridge_binary: Option<PathBuf>,
    bridge_has_residuals: Arc<AtomicBool>,
}

/// Ensures that if `connect_once` is cancelled while an `McpBridgeHost` is
/// active (before `host.shutdown().await` runs), any active grants or residuals
/// conservatively set `bridge_has_residuals = true` so the outer
/// `BridgeRuntimeCleanupGuard::drop` handoff retains ledgers instead of racing
/// child reaping.
struct BridgeHostCancelGuard {
    host: Option<McpBridgeHost>,
    has_residuals: Arc<AtomicBool>,
}

impl Drop for BridgeHostCancelGuard {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            if host.has_pending_work_or_residuals_nonblocking() {
                self.has_residuals.store(true, Ordering::Release);
            }
            drop(host);
        }
    }
}

async fn send_outbound<F, T, E>(timeout: Duration, future: F) -> Result<T, ()>
where
    F: std::future::Future<Output = Result<T, E>>,
{
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

fn daemon_upgrade_request(
    url: &str,
    credential: &str,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, ConnectFailure> {
    let mut request = wire::upgrade(url, credential)?;
    let capabilities = HeaderValue::from_str(&format!(
        "{}, {}, {}, {}, {}",
        clowder_protocol::DAEMON_CAPABILITY_DELEGATION_INTERACTIONS,
        clowder_protocol::DAEMON_CAPABILITY_CHAT_REFERENCES,
        clowder_protocol::DAEMON_CAPABILITY_BOT_PROMPT,
        clowder_protocol::DAEMON_CAPABILITY_DELEGATION_SUPPLEMENT,
        clowder_protocol::DAEMON_CAPABILITY_BOT_MEMORY
    ))
    .map_err(|_| ConnectFailure::Protocol)?;
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::HeaderName::from_static(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
        ),
        capabilities,
    );
    Ok(request)
}

async fn connect_once<F>(
    request: ConnectOnceRequest<'_, F>,
) -> Result<ConnectOutcome, ConnectFailure>
where
    F: Future<Output = ()>,
{
    let ConnectOnceRequest {
        url,
        credential,
        tls_config,
        identity_environment_id,
        identity_system_account,
        chat,
        registry,
        mut shutdown,
        definitions,
        #[cfg(target_os = "linux")]
        development,
        #[cfg(target_os = "linux")]
        delivery,
        binding,
        creation,
        release,
        check_state,
        resource_sample,
        commit_state,
        push_state,
        bridge_runtime,
        bridge_binary,
        bridge_has_residuals,
    } = request;
    // Target probes remain connection-scoped, while probed instance capabilities
    // are shared with ChatService so reconnect sync reports real capabilities.
    // ChatService is owned by run_connect so established turns and their
    // adapters survive reconnects.
    let files = Arc::new(FileService::new(
        identity_environment_id,
        identity_system_account,
        definitions.clone(),
        Arc::clone(&chat),
    ));
    let git = Arc::new(GitService::new(
        identity_environment_id,
        identity_system_account,
        definitions,
        Arc::clone(&chat),
    ));
    let mut request = daemon_upgrade_request(url, credential)?;
    request.headers_mut().append(
        clowder_protocol::DAEMON_CAPABILITIES_HEADER,
        HeaderValue::from_static(clowder_protocol::DELEGATION_RECEIPT),
    );
    if commit_state.is_some() {
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::CANDIDATE_COMMIT),
        );
    }
    if push_state.is_some() {
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::CANDIDATE_PUSH),
        );
    }
    if resource_sample {
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::RESOURCE_SAMPLE),
        );
    }
    if check_state.is_some() {
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::PROJECT_CHECK),
        );
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::PROJECT_LOOKUP),
        );
    }
    #[cfg(target_os = "linux")]
    if development
        .as_ref()
        .is_some_and(|d| !d.reviewer() && d.offline_model_port.is_some())
    {
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::PATCH_CAPABILITY),
        );
    }
    #[cfg(target_os = "linux")]
    if let Some(instance) = &development {
        if instance.reviewer() {
            request.headers_mut().append(
                clowder_protocol::DAEMON_CAPABILITIES_HEADER,
                HeaderValue::from_static(clowder_protocol::REVIEW_LOOKUP),
            );
            request.headers_mut().append(
                clowder_protocol::DAEMON_CAPABILITIES_HEADER,
                HeaderValue::from_static(clowder_protocol::REVIEW_RECEIPT),
            );
        }
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(if instance.reviewer() {
                clowder_protocol::REVIEW_CAPABILITY
            } else {
                clowder_protocol::DEVELOPMENT_CAPABILITY
            }),
        );
    }
    if release {
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::WORKTREE_RELEASE),
        );
    }
    if creation.is_some() {
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::TASK_WORKTREE),
        );
    }
    let inspection = binding.as_ref().filter(|_| creation.is_none());
    #[cfg(target_os = "linux")]
    let inspection = inspection.filter(|_| development.is_none());
    #[cfg(target_os = "linux")]
    if delivery.is_some() && inspection.is_some() {
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::REVIEW_DELIVERY),
        );
    }
    if inspection.is_some() {
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::CANDIDATE_DIFF_CAPABILITY),
        );
        request.headers_mut().append(
            clowder_protocol::DAEMON_CAPABILITIES_HEADER,
            HeaderValue::from_static(clowder_protocol::WORKTREE_CAPABILITY),
        );
    }
    let (socket, ready) = tokio::select! {
        _ = shutdown.as_mut() => return Ok(ConnectOutcome::Shutdown),
        result = wire::handshake(request, tls_config) => result?,
    };
    println!("运行环境 {} 已连接中心服务。", ready.environment_id);
    let account_error = registry.account_error();
    let mut bridge_host = BridgeHostCancelGuard {
        host: match (
            ready
                .connection_generation
                .filter(|generation| *generation > 0),
            bridge_runtime,
            bridge_binary,
        ) {
            (Some(generation), Some(runtime), Some(binary)) => {
                let mut cfg = BridgeHostConfig::new(
                    identity_environment_id,
                    identity_system_account,
                    generation,
                    binary,
                );
                cfg.runtime_instance = Some(runtime);
                match McpBridgeHost::new(cfg, Arc::new(FailClosedBridgeHandler)) {
                    Ok(host) => Some(host),
                    Err(BridgeError::UnsupportedPlatform) => None,
                    Err(error) => {
                        eprintln!(
                            "警告：本地 MCP bridge 宿主初始化失败（{}），该连接将不启用本地桥接。",
                            error
                        );
                        None
                    }
                }
            }
            _ => None,
        },
        has_residuals: Arc::clone(&bridge_has_residuals),
    };
    if let Some(error) = account_error {
        eprintln!(
            "警告：当前运行环境实际系统账号核对未通过（{}），已拒绝目标探测。",
            error
        );
    }

    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let (chat_out_tx, mut chat_out_rx) = mpsc::channel::<Message>(256);
    let (delegation_out_tx, mut delegation_out_rx) = mpsc::channel::<Message>(64);
    let (target_out_tx, mut target_out_rx) =
        mpsc::channel::<Message>(targets::DAEMON_TARGET_OUTBOUND_CAPACITY);
    let chat_generation = if ready.sync_required {
        chat.attach_bounded_outbound_for_sync_with_server_generation(
            chat_out_tx.clone(),
            ready.connection_generation,
        )
    } else {
        chat.attach_bounded_outbound_with_server_generation(
            chat_out_tx.clone(),
            ready.connection_generation,
        )
    };
    registry.set_connection_generation_shared(chat_generation);
    let server_generation = ready.connection_generation;
    #[cfg(target_os = "linux")]
    let active_patch = Arc::new(development::Active::default());
    let coordinator = Arc::new(targets::TargetProbeCoordinator::new(
        registry.instance_count(),
    ));
    // Connection-scoped delegation outbox and replay window; disconnect drops
    // every unconfirmed row and never reuses the ordinary chat channel.
    let delegation = Arc::new(DelegationService::new(
        Arc::clone(&chat),
        server_generation,
        delegation_out_tx,
    ));
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let mut probe_tasks: JoinSet<()> = JoinSet::new();
    let mut file_tasks: JoinSet<()> = JoinSet::new();
    let mut git_tasks: JoinSet<()> = JoinSet::new();

    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
        HEARTBEAT_INTERVAL,
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_rx = tokio::time::Instant::now();
    let mut shutdown_requested = false;
    let outcome: Result<(), ConnectFailure> = async {
    loop {
        tokio::select! {
            _ = shutdown.as_mut() => {
                shutdown_requested = true;
                return Ok(());
            }
            _ = heartbeat.tick() => {
                if last_rx.elapsed() >= LIVENESS_TIMEOUT {
                    return Err(ConnectFailure::Transient(
                        "中心服务探活响应超时，正在重连…".to_owned(),
                    ));
                }
                if out_tx.send(Message::Text("ping".into())).is_err() {
                    return Ok(());
                }
            }
            chat_outgoing = chat_out_rx.recv() => {
                match chat_outgoing {
                    Some(message) => {
                        if send_outbound(OUTBOUND_SEND_TIMEOUT, sink.send(message))
                            .await
                            .is_err()
                        {
                            eprintln!("中心服务出站写入超时或失败，正在重连…");
                            return Ok(());
                        }
                    }
                    None => return Ok(()),
                }
            }
            delegation_outgoing = delegation_out_rx.recv() => {
                match delegation_outgoing {
                    Some(message) => {
                        if send_outbound(OUTBOUND_SEND_TIMEOUT, sink.send(message))
                            .await
                            .is_err()
                        {
                            eprintln!("中心服务出站写入超时或失败，正在重连…");
                            return Ok(());
                        }
                    }
                    None => return Ok(()),
                }
            }
            target_outgoing = target_out_rx.recv() => {
                match target_outgoing {
                    Some(message) => {
                        if send_outbound(OUTBOUND_SEND_TIMEOUT, sink.send(message))
                            .await
                            .is_err()
                        {
                            eprintln!("中心服务出站写入超时或失败，正在重连…");
                            return Ok(());
                        }
                    }
                    None => return Ok(()),
                }
            }
            outgoing = out_rx.recv() => {
                match outgoing {
                    Some(message) => {
                        if send_outbound(OUTBOUND_SEND_TIMEOUT, sink.send(message))
                            .await
                            .is_err()
                        {
                            eprintln!("中心服务出站写入超时或失败，正在重连…");
                            return Ok(());
                        }
                    }
                    None => return Ok(()),
                }
            }
            frame = stream.next() => {
                match frame {
                    Some(Ok(Message::Close(frame))) => {
                        if let Some(frame) = frame {
                            wire::check_close(u16::from(frame.code))?;
                        }
                        return Ok(());
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_rx = tokio::time::Instant::now();
                        if out_tx.send(Message::Pong(payload)).is_err() {
                            return Ok(());
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        last_rx = tokio::time::Instant::now();
                        // Stage 1 strict delegation decode before any side-effect
                        // dispatch: malformed/unknown/invalid frames collapse to
                        // Ignore and keep the connection alive with zero effects.
                        if text.trim() == "ping" {
                            let pong = serde_json::json!({ "type": "pong" }).to_string();
                            if out_tx.send(Message::Text(pong.into())).is_err() {
                                return Ok(());
                            }
                            continue;
                        }
                        // A failed decode must not fall through to non-delegation handlers.
                        let Ok(value) = serde_json::from_str::<StrictValue>(text.as_str()) else {
                            continue;
                        };
                        let delegation_inbound = parse_delegation_inbound(value);
                        let delegation_handled = match delegation_inbound {
                            DelegationInbound::Submit(submit) => {
                                delegation.spawn_submit(submit);
                                true
                            }
                            DelegationInbound::Cancel(cancel) => {
                                delegation.spawn_cancel(cancel);
                                true
                            }
                            DelegationInbound::EventAck(ack) => {
                                delegation.handle_event_ack(ack);
                                true
                            }
                            DelegationInbound::SyncRequest(request) => {
                                delegation.handle_sync_request(request).await;
                                true
                            }
                            DelegationInbound::Ignore => false,
                        };
                        if !delegation_handled
                            && let Ok(cancel) = serde_json::from_str::<TargetCancel>(text.as_str())
                            && cancel.message_type == TARGET_CANCEL_TYPE
                        {
                            // Additive control frame: mismatched/unknown cancels are
                            // silent idempotent no-ops and never close the connection.
                            if targets::valid_target_cancel(
                                &cancel,
                                identity_environment_id,
                                server_generation,
                            ) {
                                coordinator.cancel_request(&cancel.request_id);
                            }
                        } else if !delegation_handled && let Ok(request) = serde_json::from_str::<TargetRequest>(text.as_str())
                            && request.message_type == TARGET_REQUEST_TYPE
                        {
                            // Target probing may start an isolated tool process; keep the
                            // connection loop responsive to heartbeats while it runs.
                            // Tasks are scoped to this connection and cancelled on disconnect.
                            let now = tokio::time::Instant::now();
                            let deadline = now
                                .checked_add(probe_timeout())
                                .unwrap_or(now + DEFAULT_PROBE_TIMEOUT);
                            let _ = coordinator.dispatch(
                                Arc::clone(&registry),
                                request,
                                target_out_tx.clone(),
                                cancel_rx.clone(),
                                deadline,
                                &mut probe_tasks,
                            );
                        } else if let Ok(submit) = serde_json::from_str::<ChatSubmit>(text.as_str())
                            && submit.message_type == CHAT_SUBMIT_TYPE
                        {
                            chat.spawn_submit(submit, out_tx.clone());
                        } else if let Ok(stop) = serde_json::from_str::<ChatStop>(text.as_str())
                            && stop.message_type == CHAT_STOP_TYPE
                        {
                            chat.spawn_stop(stop, out_tx.clone());
                        } else if let Ok(reply) = serde_json::from_str::<ChatInteractionReply>(text.as_str())
                            && reply.message_type == CHAT_INTERACTION_REPLY_TYPE
                        {
                            chat.spawn_interaction(reply, out_tx.clone());
                        } else if let Ok(sync_request) =
                            serde_json::from_str::<ChatSyncRequest>(text.as_str())
                            && sync_request.message_type == CHAT_SYNC_REQUEST_TYPE
                        {
                            chat.spawn_sync(sync_request, chat_out_tx.clone(), chat_generation);
                        } else if let Ok(ack) =
                            serde_json::from_str::<ChatEventAck>(text.as_str())
                            && ack.message_type == CHAT_EVENT_ACK_TYPE
                        {
                            chat.handle_event_ack(ack);
                        } else if let Ok(file_request) =
                            serde_json::from_str::<FileRequest>(text.as_str())
                            && file_request.message_type == FILE_REQUEST_TYPE
                        {
                            let files = Arc::clone(&files);
                            let replies = out_tx.clone();
                            let mut cancelled = cancel_rx.clone();
                            file_tasks.spawn(async move {
                                if *cancelled.borrow() {
                                    return;
                                }
                                let response = tokio::select! {
                                    biased;
                                    _ = cancelled.changed() => return,
                                    response = files.handle(file_request, server_generation) => response,
                                };
                                if *cancelled.borrow() {
                                    return;
                                }
                                if let Ok(serialized) = serde_json::to_string(&response) {
                                    let _ = replies.send(Message::Text(serialized.into()));
                                }
                            });
                        } else if let Some(permit) = inspection
                            && let Ok(clowder_protocol::CandidateFrame::CompareCandidate(request)) = serde_json::from_str(text.as_str())
                        {
                            let git = Arc::clone(&git);
                            let permit = Arc::clone(permit);
                            let replies = out_tx.clone();
                            let mut cancelled = cancel_rx.clone();
                            git_tasks.spawn(async move {
                                #[cfg(target_os="linux")]
                                let diff = tokio::select! {
                                    biased;
                                    _ = cancelled.changed() => return,
                                    diff = git.candidate_diff(&permit, request.probe.clone(), server_generation, request.base.clone()) => diff,
                                };
                                #[cfg(not(target_os="linux"))]
                                let diff = { drop((permit, git, &mut cancelled)); None };
                                let reply = clowder_protocol::CandidateFrame::CandidateComparison(
                                    clowder_protocol::CandidateComparison { request, diff }
                                );
                                if let Ok(text) = serde_json::to_string(&reply)
                                    && text.len() <= clowder_protocol::GIT_RESPONSE_MAX_BYTES {
                                    let _ = replies.send(Message::Text(text.into()));
                                }
                            });
                        } else if let Some(permit) = inspection
                            && let Ok(StrictJson(clowder_protocol::DeliveryFrame::ReviewDelivery(request))) =
                                serde_json::from_str::<StrictJson<clowder_protocol::DeliveryFrame>>(text.as_str()) {
                            #[cfg(target_os = "linux")]
                            if let Some(instance) = delivery.clone() {
                                let (git, permit, mut cancel, replies) = (git.clone(), permit.clone(), cancel_rx.clone(), out_tx.clone());
                                git_tasks.spawn(async move {
                                    if *cancel.borrow() { return; }
                                    let job = instance.handle(&git, &permit, &request, server_generation);
                                    let verified = tokio::select! {
                                        biased;
                                        _ = cancel.changed() => return,
                                        result = tokio::time::timeout(Duration::from_secs(90), job) => matches!(result, Ok(Some(()))),
                                    };
                                    let reply = clowder_protocol::DeliveryReply { request: *request, verified };
                                    let frame = clowder_protocol::DeliveryFrame::DeliveryReply(Box::new(reply));
                                    if let Ok(text) = serde_json::to_string(&frame)
                                        && text.len() <= clowder_protocol::DAEMON_WS_MAX_MESSAGE_BYTES {
                                        let _ = replies.send(Message::Text(text.into()));
                                    }
                                });
                            }
                            #[cfg(not(target_os = "linux"))]
                            let _ = (permit, request);
                        } else if let Some(local)=binding.as_ref()
                            && let Ok(StrictJson(frame))=serde_json::from_str::<StrictJson<clowder_protocol::ReviewFrame>>(text.as_str()){
                            use clowder_protocol::ReviewFrame;
                            let (request,lookup,lookup_id)=match frame {
                                ReviewFrame::ReviewRequest(request)=>(request,None,None),
                                ReviewFrame::LookupReview{request,generation}=>(request,Some((generation,false)),None),
                                ReviewFrame::RecoverReview{request,generation,lookup_id}=>{
                                    if !clowder_protocol::is_valid_chat_request_id(&lookup_id) || lookup_id == request.request_id {continue;}
                                    (request,Some((generation,true)),Some(lookup_id))
                                }
                                ReviewFrame::ReviewReply(_)=>continue,
                            };
                            #[cfg(target_os="linux")]
                            if let Some(instance)=development.clone(){
                                let (git,local,mut cancel,replies)=(git.clone(),local.clone(),cancel_rx.clone(),out_tx.clone());
                                git_tasks.spawn(async move{
                                    if *cancel.borrow(){return;}
                                    let job=instance.review(&git,&local,&request,server_generation,lookup);
                                    let result=tokio::select! {
                                        biased;
                                        _=cancel.changed()=>return,
                                        r=tokio::time::timeout(Duration::from_secs(90),job)=>r.ok().flatten(),
                                    };
                                    let mut request = *request;
                                    if let Some(id) = lookup_id {request.request_id = id;}
                                    let frame=clowder_protocol::ReviewFrame::ReviewReply(Box::new(clowder_protocol::ReviewReply{request,result}));
                                    if let Ok(text)=serde_json::to_string(&frame) && text.len()<=clowder_protocol::DAEMON_WS_MAX_MESSAGE_BYTES{
                                        let _=replies.send(Message::Text(text.into()));
                                    }
                                });
                            }
                            #[cfg(not(target_os="linux"))]
                            let _=(local,request,lookup,lookup_id);
                        } else if let Some(local)=binding.as_ref()
                            && let Ok(StrictJson(WorktreeFrame::RunPatch(request)))=serde_json::from_str::<StrictJson<WorktreeFrame>>(text.as_str()){
                            #[cfg(target_os="linux")]
                            if let Some(instance)=development.clone(){
                                let (git,local,active,cancel,replies)=(git.clone(),local.clone(),active_patch.clone(),cancel_rx.clone(),out_tx.clone());
                                git_tasks.spawn(async move{
                                    let job=instance.execute(&git,&local,&request,server_generation,&active,&cancel);
                                    let progress=tokio::time::timeout(Duration::from_secs(90),job).await.ok().flatten();
                                    let frame=WorktreeFrame::PatchReply(Box::new(clowder_protocol::PatchReply{request:*request,progress}));
                                    if let Ok(text)=serde_json::to_string(&frame){
                                        let _=replies.send(Message::Text(text.into()));
                                    }
                                });
                            }
                            #[cfg(not(target_os="linux"))]
                            let _=(local,request);
                        } else if let Some(local) = binding.as_ref()
                            && let Ok(WorktreeFrame::InspectDevelopment(probe)) = serde_json::from_str(text.as_str())
                        {
                            #[cfg(target_os="linux")]
                            if let Some(instance) = development.clone() {
                                let git = git.clone();
                                let replies = out_tx.clone();
                                let local = local.clone();
                                let active=active_patch.clone();
                                git_tasks.spawn(async move {
                                    let job = instance.inspect(&git, &local, *probe.clone(), server_generation,&active);
                                    let version = tokio::time::timeout(Duration::from_secs(5), job).await.ok().flatten();
                                    let reply = WorktreeFrame::DevelopmentInspection(Box::new(
                                        clowder_protocol::DevelopmentInspection { request: *probe, version }));
                                    if let Ok(text) = serde_json::to_string(&reply) {
                                        let _ = replies.send(Message::Text(text.into()));
                                    }
                                });
                            }
                            #[cfg(not(target_os="linux"))]
                            let _ = (local,probe);
                        } else if let (Some(local),Some((state,grant)))=(binding.as_ref(),creation.as_ref())
                            && let Ok(StrictJson(WorktreeFrame::TaskWorktree(request)))=serde_json::from_str::<StrictJson<WorktreeFrame>>(text.as_str()){
                            #[cfg(target_os="linux")]
                            {
                                let (git,local,grant,state,cancel,replies)=(git.clone(),local.clone(),grant.clone(),state.clone(),cancel_rx.clone(),out_tx.clone());
                                git_tasks.spawn_blocking(move|| {
                                    let reply=git.task_worktree(&local,&grant,*request,server_generation,&state,cancel);
                                    if let Ok(text)=serde_json::to_string(&WorktreeFrame::TaskWorktreeReply(Box::new(reply))) {
                                        let _=replies.send(Message::Text(text.into()));
                                    }
                                });
                            }
                            #[cfg(not(target_os="linux"))]
                            let _=(local,state,grant,request);
                        } else if release && let (Some(local),Some((state,grant)))=(binding.as_ref(),creation.as_ref())
                            && let Ok(StrictJson(WorktreeFrame::ReleaseWorktree(request)))=serde_json::from_str::<StrictJson<WorktreeFrame>>(text.as_str()){
                            #[cfg(target_os="linux")]
                            {
                                let (git,local,grant,state,cancel,replies)=(git.clone(),local.clone(),grant.clone(),state.clone(),cancel_rx.clone(),out_tx.clone());
                                git_tasks.spawn_blocking(move|| {
                                    let reply=git.release_worktree(&local,&grant,*request,server_generation,&state,cancel);
                                    if let Ok(text)=serde_json::to_string(&WorktreeFrame::ReleaseWorktreeReply(Box::new(reply))) {
                                        let _=replies.send(Message::Text(text.into()));
                                    }
                                });
                            }
                            #[cfg(not(target_os="linux"))]
                            let _=(local,state,grant,request);
                        } else if resource_sample && let Some(permit) = inspection
                            && let Ok(StrictJson(WorktreeFrame::SampleResources(probe))) = serde_json::from_str::<StrictJson<WorktreeFrame>>(text.as_str())
                        {
                            #[cfg(target_os="linux")]
                            {
                                let (git, permit, replies) = (git.clone(), permit.clone(), out_tx.clone());
                                git_tasks.spawn_blocking(move || {
                                    let sample = git.sample_resources(&permit, &probe, server_generation);
                                    let reply = WorktreeFrame::ResourceSample(Box::new(clowder_protocol::ResourceReply { probe, sample }));
                                    if let Ok(text) = serde_json::to_string(&reply) {
                                        let _ = replies.send(Message::Text(text.into()));
                                    }
                                });
                            }
                            #[cfg(not(target_os="linux"))]
                            let _ = (permit, probe);
                        } else if let Some(permit) = inspection
                            && let Ok(WorktreeFrame::InspectWorktree(probe)) = serde_json::from_str(text.as_str())
                        {
                            let git = Arc::clone(&git);
                            let replies = out_tx.clone();
                            let permit = Arc::clone(permit);
                            git_tasks.spawn(async move {
                                #[cfg(target_os="linux")]
                                let version = git.inspect_worktree(&permit, probe.clone(), server_generation).await;
                                #[cfg(not(target_os="linux"))]
                                let version = { drop((permit, git)); None };
                                let reply = WorktreeFrame::WorktreeInspection(WorktreeInspection { probe, version });
                                if let Ok(text) = serde_json::to_string(&reply) {
                                    let _ = replies.send(Message::Text(text.into()));
                                }
                            });
                        } else if let (Some(local),Some((state,permit)))=(binding.as_ref(),commit_state.as_ref())
                            && let Ok(clowder_protocol::CommitFrame::CandidateCommit(request))=serde_json::from_str(text.as_str())
                        {
                            let local=local.clone();
                            let permit=permit.clone();
                            let git=git.clone();
                            let state=state.clone();
                            let replies=out_tx.clone();
                            let cancel=cancel_rx.clone();
                            git_tasks.spawn_blocking(move||{
                                #[cfg(target_os="linux")]
                                {
                                    let reply=git.commit_request(&local,&permit,request,server_generation,&state,cancel);
                                    if let Ok(text)=serde_json::to_string(&clowder_protocol::CommitFrame::CommitReply(reply)){
                                        let _=replies.send(Message::Text(text.into()));
                                    }
                                }
                                #[cfg(not(target_os="linux"))]
                                drop((local,permit,git,request,state,cancel,replies));
                            });
                        } else if let (Some(local),Some((state,permit)))=(binding.as_ref(),push_state.as_ref())
                            && let Ok(clowder_protocol::PushFrame::CandidatePush(request))=serde_json::from_str(text.as_str())
                        {
                            let local=local.clone();
                            let permit=permit.clone();
                            let git=git.clone();
                            let state=state.clone();
                            let replies=out_tx.clone();
                            let cancel=cancel_rx.clone();
                            git_tasks.spawn_blocking(move||{
                                #[cfg(target_os="linux")]
                                {
                                    let reply=git.push_request(&local,&permit,request,server_generation,&state,cancel);
                                    if let Ok(text)=serde_json::to_string(&clowder_protocol::PushFrame::PushReply(reply)){
                                        let _=replies.send(Message::Text(text.into()));
                                    }
                                }
                                #[cfg(not(target_os="linux"))]
                                drop((local,permit,git,request,state,cancel,replies));
                            });
                        } else if let (Some(permit), Some(state)) = (binding.as_ref(), check_state.as_ref())
                            && let Some((check,lookup)) = serde_json::from_str(text.as_str()).ok().and_then(|frame|match frame{
                                WorktreeFrame::RunProjectCheck(check)=>Some((check,None)),
                                WorktreeFrame::LookupProjectCheck{generation,check}=>Some((check,Some(generation))),
                                _=>None
                            })
                        {
                            let permit = Arc::clone(permit);
                            let git = Arc::clone(&git);
                            let state = state.clone();
                            let replies = out_tx.clone();
                            let cancelled = cancel_rx.clone();
                            git_tasks.spawn_blocking(move || {
                                #[cfg(target_os="linux")]
                                let report = git.run_project_check(&permit, &check, server_generation, &state, cancelled,lookup);
                                #[cfg(not(target_os="linux"))]
                                let report = { drop((permit, git, state, cancelled,lookup)); None };
                                let receipt = clowder_protocol::ProjectReceipt {
                                    check: *check,
                                    report: report.unwrap_or_else(clowder_protocol::CheckReport::unknown),
                                };
                                if let Ok(text) = serde_json::to_string(&WorktreeFrame::ProjectReceipt(Box::new(receipt))) {
                                    let _ = replies.send(Message::Text(text.into()));
                                }
                            });
                        } else if let Ok(git_request) =
                            serde_json::from_str::<GitRequest>(text.as_str())
                            && git_request.message_type == GIT_REQUEST_TYPE
                        {
                            let git = Arc::clone(&git);
                            let replies = out_tx.clone();
                            let mut cancelled = cancel_rx.clone();
                            git_tasks.spawn(async move {
                                if *cancelled.borrow() {
                                    return;
                                }
                                let response = tokio::select! {
                                    biased;
                                    _ = cancelled.changed() => return,
                                    response = git.handle(git_request, server_generation) => response,
                                };
                                if *cancelled.borrow() {
                                    return;
                                }
                                if let Ok(serialized) = serde_json::to_string(&response) {
                                    let _ = replies.send(Message::Text(serialized.into()));
                                }
                            });
                        }
                    }
                    Some(Ok(Message::Binary(_)))
                    | Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Frame(_))) => {
                        last_rx = tokio::time::Instant::now();
                    }
                    Some(Err(WsError::ConnectionClosed)) => return Ok(()),
                    Some(Err(error)) => return Err(classify_connect_error(error)),
                    None => return Ok(()),
                }
            }
            Some(_) = probe_tasks.join_next(), if !probe_tasks.is_empty() => {}
            Some(_) = file_tasks.join_next(), if !file_tasks.is_empty() => {}
            Some(_) = git_tasks.join_next(), if !git_tasks.is_empty() => {}
        }
    }
    }.await;
    let cleanup = async move {
        drop(delegation_out_rx);
        delegation.disconnect().await;
        if let Some(host) = bridge_host.host.take() {
            let report = host.shutdown().await;
            if !report.residual_pids.is_empty() || report.runtime_cleanup_inconsistent {
                bridge_has_residuals.store(true, Ordering::Release);
            }
        }
    };
    teardown_connection(
        &cancel_tx,
        &coordinator,
        [&mut probe_tasks, &mut file_tasks, &mut git_tasks],
        &registry,
        || chat.detach_outbound(chat_generation),
        cleanup,
    )
    .await;
    outcome.map(|()| {
        if shutdown_requested {
            ConnectOutcome::Shutdown
        } else {
            ConnectOutcome::Disconnected
        }
    })
}

/// Post-loop connection teardown ordering. Target admission is closed and
/// every active target request is signalled for cancellation synchronously,
/// before the potentially blocking delegation/bridge cleanup future is
/// awaited. Probe tasks are aborted before that await and drained after it;
/// the connection-scoped probe registry shuts down only once all probe tasks
/// are drained. The chat outbound detach is also synchronous and never cancels
/// an established chat turn.
async fn teardown_connection<D, C>(
    cancel_tx: &watch::Sender<bool>,
    coordinator: &targets::TargetProbeCoordinator,
    mut task_sets: [&mut JoinSet<()>; 3],
    registry: &TargetRegistry,
    detach_chat: D,
    cleanup: C,
) where
    D: FnOnce(),
    C: Future<Output = ()>,
{
    let _ = cancel_tx.send(true);
    coordinator.close();
    for tasks in &mut task_sets {
        tasks.abort_all();
    }
    detach_chat();
    cleanup.await;
    for tasks in &mut task_sets {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
    registry.shutdown_shared().await;
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn run_connect(
    args: ConnectArgs,
    state_dir: std::path::PathBuf,
) -> Result<(), DaemonError> {
    run_connect_with_runtime_dir(args, state_dir, None).await
}

async fn run_connect_with_runtime_dir(
    args: ConnectArgs,
    state_dir: std::path::PathBuf,
    explicit_bridge_runtime_dir: Option<&Path>,
) -> Result<(), DaemonError> {
    // Join any dedicated runtime-cleanup reapers an earlier `run_connect` in
    // this process had to leave lingering after its bounded exit (B1 owner) and
    // surface their residuals; never blocks on a still-live reaper.
    let lingering = BridgeRuntimeCleanupWorker::reap_lingering();
    if !lingering.is_empty() {
        eprintln!(
            "本地 MCP bridge 后台清理线程回收摘要：残留={}。",
            lingering.len()
        );
    }
    let identity = state::load_identity(&state_dir).map_err(DaemonError::runtime)?;
    let origin = tls::normalize_server(&args.server).map_err(DaemonError::usage)?;
    if origin != identity.server {
        return Err(DaemonError::runtime(
            "身份文件绑定的服务器地址与 --server 不一致，拒绝发送凭据。",
        ));
    }
    #[cfg(target_os = "linux")]
    let mut development = None;
    #[cfg(target_os = "linux")]
    let mut delivery = None;
    let mut creation = None;
    let mut release = false;
    let mut check_state = None;
    let mut resource_sample = false;
    let mut commit_state = None;
    let mut push_state = None;
    let binding = if args.binding_trial {
        use std::io::{IsTerminal, Read};
        let invalid = || DaemonError::usage("请从可信本机管道提供独占工作树登记。");
        let mut bytes = Vec::new();
        if std::io::stdin().is_terminal()
            || std::io::stdin().take(8193).read_to_end(&mut bytes).is_err()
            || bytes.len() > 8192
        {
            return Err(invalid());
        }
        let permit = if let Ok(StrictJson(entry)) =
            serde_json::from_slice::<StrictJson<CheckRegistration>>(&bytes)
        {
            if (entry.check_recipe.is_none()
                && entry.candidate_commit_v1.is_none()
                && entry.task_worktree_v1.is_none())
                || entry.worktree_release_v1 && entry.task_worktree_v1.is_none()
                || entry.task_worktree_v1.as_ref().is_some_and(|grant| {
                    !cfg!(target_os = "linux")
                        || !grant.valid_for(&entry.binding)
                        || entry.check_recipe.is_some()
                        || entry.candidate_commit_v1.is_some()
                        || args.instances.is_some()
                })
                || entry.resource_sample_v1
                    && (!cfg!(target_os = "linux")
                        || entry.check_recipe.is_none() && entry.candidate_push_v1.is_none())
                || !state_dir.is_absolute()
                || entry.check_recipe.as_ref().is_some_and(|v| {
                    v != clowder_protocol::PROJECT_CHECK
                        || !state_dir.join("check-root/usr/bin/just").is_file()
                })
                || entry.candidate_push_v1.as_ref().is_some_and(|v| {
                    entry.candidate_commit_v1.is_none() || !v.valid_for(&entry.binding.branch)
                })
                || entry.candidate_commit_v1.as_ref().is_some_and(|v| {
                    !cfg!(target_os = "linux")
                        || !v.valid()
                        || !state_dir.join("check-root/usr/bin/git").is_file()
                })
                || entry.task_worktree_v1.is_none() && !Path::new("/usr/bin/bwrap").is_file()
            {
                return Err(invalid());
            }
            #[cfg(target_os = "linux")]
            if let Some(registration) = entry.review_delivery_v1 {
                if entry.task_worktree_v1.is_some() || entry.check_recipe.is_none() {
                    return Err(invalid());
                }
                delivery = Some(Arc::new(
                    development::Delivery::register(registration, &entry.binding, &state_dir)
                        .ok_or_else(invalid)?,
                ));
            }
            release = entry.worktree_release_v1;
            creation = entry
                .task_worktree_v1
                .map(|grant| (state_dir.clone(), grant));
            resource_sample = entry.resource_sample_v1;
            check_state = entry.check_recipe.map(|_| state_dir.clone());
            commit_state = entry.candidate_commit_v1.map(|v| (state_dir.clone(), v));
            push_state = entry.candidate_push_v1.map(|v| (state_dir.clone(), v));
            entry.binding
        } else {
            #[cfg(target_os = "linux")]
            let registration =
                serde_json::from_slice::<StrictJson<development::Registration>>(&bytes);
            #[cfg(target_os = "linux")]
            let new = if let Ok(StrictJson(entry)) = registration {
                development = Some(Arc::new(
                    development::Instance::register(&entry, &state_dir).ok_or_else(invalid)?,
                ));
                Some(entry.binding)
            } else {
                None
            };
            #[cfg(not(target_os = "linux"))]
            let new: Option<WorktreePermit> = None;
            new.or_else(|| {
                serde_json::from_slice::<StrictJson<WorktreePermit>>(&bytes)
                    .ok()
                    .map(|v| v.0)
            })
            .ok_or_else(invalid)?
        };
        if !permit.valid()
            || permit.environment_id != identity.environment_id
            || permit.system_account != identity.system_account
        {
            return Err(invalid());
        }
        Some(Arc::new(permit))
    } else {
        None
    };
    let definitions = match &args.instances {
        Some(path) => targets::load_instances(path).map_err(DaemonError::runtime)?,
        None => Vec::new(),
    };
    let tls_config = tls::wss_client_config(&args.ca_cert).map_err(DaemonError::runtime)?;
    let wss_origin = origin.replacen("https://", "wss://", 1);
    let url = format!("{wss_origin}{DAEMON_WS_PATH}");
    let chat = Arc::new(
        ChatService::new(
            &identity.environment_id,
            &identity.system_account,
            definitions.clone(),
            &state_dir,
        )
        .map_err(|error| {
            DaemonError::runtime(format!(
                "本地会话状态初始化失败（{}），已停止连接。",
                error.category()
            ))
        })?,
    );

    let bridge_has_residuals = Arc::new(AtomicBool::new(false));
    let bridge_binary = std::env::current_exe().ok();
    let bridge_runtime = match LockedBinary::current_exe() {
        Ok(locked_exe) => {
            match sweep_stale_bridge_runtimes(
                explicit_bridge_runtime_dir,
                Some(&state_dir),
                &identity.environment_id,
                &locked_exe,
            ) {
                Ok(report) => {
                    if report.terminated_orphans > 0
                        || !report.residual_pids.is_empty()
                        || report.skipped_inconsistent_ledger > 0
                    {
                        eprintln!(
                            "本地 MCP bridge 启动清扫摘要：已回收孤儿={}，残留={}，跳过活跃={}，跳过重用={}，跳过不一致={}。",
                            report.terminated_orphans,
                            report.residual_pids.len(),
                            report.skipped_active_instances,
                            report.skipped_pid_reused,
                            report.skipped_inconsistent_ledger
                        );
                    }
                }
                Err(BridgeError::UnsupportedPlatform) => {}
                Err(error) => {
                    eprintln!("警告：本地 MCP bridge 启动清扫未完成（{}）。", error);
                }
            }
            let acquire_residuals = std::sync::Mutex::new(Vec::new());
            match BridgeRuntimeInstance::acquire_with_residuals(
                explicit_bridge_runtime_dir,
                Some(&state_dir),
                &identity.environment_id,
                &locked_exe,
                Some(&acquire_residuals),
            ) {
                Ok(instance) => Some(Arc::new(instance)),
                Err(BridgeError::UnsupportedPlatform) => None,
                Err(error) => {
                    let residual_count = acquire_residuals
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .len();
                    if residual_count > 0 {
                        bridge_has_residuals.store(true, Ordering::Release);
                    }
                    eprintln!(
                        "警告：本地 MCP bridge 运行目录加锁失败（{}，残留记录={}），当前连接不启用本地桥接。",
                        error, residual_count
                    );
                    None
                }
            }
        }
        Err(BridgeError::UnsupportedPlatform) => None,
        Err(error) => {
            eprintln!(
                "警告：无法锁定当前可执行文件用于本地 MCP bridge（{}）。",
                error
            );
            None
        }
    };
    let mut bridge_runtime_guard =
        BridgeRuntimeCleanupGuard::new(bridge_runtime.clone(), Arc::clone(&bridge_has_residuals));

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let outcome = async {
        loop {
            let registry = Arc::new(
                TargetRegistry::new(
                    &identity.environment_id,
                    &identity.system_account,
                    definitions.clone(),
                )
                .with_adapter_registry(chat.adapter_registry())
                .with_capabilities_cache(chat.capabilities_cache()),
            );
            let result = connect_once(ConnectOnceRequest {
                url: &url,
                credential: &identity.credential,
                tls_config: tls_config.clone(),
                identity_environment_id: &identity.environment_id,
                identity_system_account: &identity.system_account,
                chat: Arc::clone(&chat),
                registry: Arc::clone(&registry),
                shutdown: shutdown.as_mut(),
                definitions: definitions.clone(),
                #[cfg(target_os = "linux")]
                development: development.clone(),
                #[cfg(target_os = "linux")]
                delivery: delivery.clone(),
                binding: binding.clone(),
                creation: creation.clone(),
                release,
                check_state: check_state.clone(),
                resource_sample,
                commit_state: commit_state.clone(),
                push_state: push_state.clone(),
                bridge_runtime: bridge_runtime.clone(),
                bridge_binary: bridge_binary.clone(),
                bridge_has_residuals: Arc::clone(&bridge_has_residuals),
            })
            .await;
            match result {
                Ok(ConnectOutcome::Shutdown) => {
                    // Terminal cleanup is explicit and symmetric with
                    // `chat.shutdown()` below. `connect_once` already ran the
                    // bounded cleanup on graceful loop exit; awaiting here also
                    // covers a canceled connection/setup future.
                    registry.shutdown_shared().await;
                    return Ok(());
                }
                Ok(ConnectOutcome::Disconnected) => {
                    eprintln!("与中心服务的连接已断开，正在重连…");
                }
                Err(error) => wire::retry(error)?,
            }
            tokio::select! {
                _ = shutdown.as_mut() => {
                    registry.shutdown_shared().await;
                    return Ok(());
                }
                _ = tokio::time::sleep(RECONNECT_DELAY) => {}
            }
        }
    }
    .await;
    chat.shutdown().await;
    // Bounded, ordered runtime cleanup (B1): the reaper is stopped (or its
    // ownership transferred to the process-wide lingering owner) BEFORE the
    // ledger decision, so a wedged reaper can never race ledger deletion and
    // nothing is ever detached or lost. Residuals are exported in the report.
    let cleanup = bridge_runtime_guard.shutdown_now();
    if !cleanup.residuals.is_empty() || !cleanup.reaper_stopped {
        eprintln!(
            "本地 MCP bridge 运行目录清理摘要：后台清理线程已停止={}，账本保留={}，残留={}。",
            cleanup.reaper_stopped,
            cleanup.ledger_retained,
            cleanup.residuals.len()
        );
    }
    outcome
}

#[cfg(test)]
mod outbound_timeout_tests {
    use super::*;

    #[tokio::test]
    async fn bounded_outbound_send_times_out_when_write_stays_pending() {
        // Real 20ms bound with a pending future is deterministic enough here; avoiding
        // wall-clock upper-bound assertions prevents load-related flakes.
        let result = send_outbound(
            Duration::from_millis(20),
            std::future::pending::<Result<(), ()>>(),
        )
        .await;
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod chat_reference_tests {
    use super::*;

    #[test]
    fn chat_reference_daemon_upgrade_request_declares_capability_header() {
        let request = daemon_upgrade_request(
            "wss://test.local/api/daemon/ws",
            "clw_credential_0123456789abcdefghijklmnop",
        )
        .expect("valid upgrade request");
        assert_eq!(
            request
                .headers()
                .get(clowder_protocol::DAEMON_CAPABILITIES_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some(
                "delegation_interactions, chat_references, bot_prompt, delegation_supplement, bot_memory"
            )
        );
        assert!(request.headers().contains_key("authorization"));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod bridge_runtime_cleanup_guard_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn make_secure_tempdir() -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .expect("create 0700 tempdir in /tmp");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod 0700");
        dir
    }

    /// B3-1 end-to-end production cancellation regression:
    /// runs the REAL production `run_connect` path (no test-only handoff injection),
    /// waits until `BridgeRuntimeInstance` is acquired and `connect_once` is in flight,
    /// then cancels (aborts/drops) the `run_connect` future mid-flight.
    /// Verifies Drop returns non-blockingly AND the production `"bridge-runtime-reaper"`
    /// removes `owner.json`, `instance.lock`, and the instance directory off-thread.
    #[tokio::test]
    async fn b3_1_production_run_connect_cancellation_hands_off_runtime_cleanup_to_reaper() {
        let tmp = make_secure_tempdir();
        let state_dir = tmp.path().join("state");
        std::fs::create_dir(&state_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let runtime_dir = tmp.path().join("bridge_rt");
        std::fs::create_dir(&runtime_dir).unwrap();
        std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        // Bind a local TCP listener that accepts and holds the socket open so
        // `run_connect` stays inside `connect_once`'s TLS/WS connect future.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold_accept = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
        let ca_path = tmp.path().join("ca.pem");
        std::fs::write(&ca_path, cert.cert.pem()).unwrap();

        let server_origin = format!("https://127.0.0.1:{}", addr.port());
        let env_id = "env_prod_cancel_194";
        state::save_identity(
            &state_dir,
            &state::Identity {
                server: server_origin.clone(),
                environment_id: env_id.to_owned(),
                device_name: "test-host".to_owned(),
                system_account: "tester".to_owned(),
                credential: "clw_credential_0123456789abcdefghijklmnop".to_owned(),
            },
        )
        .expect("save test identity");

        let args = ConnectArgs {
            server: server_origin,
            ca_cert: ca_path,
            state_dir: Some(state_dir.clone()),
            instances: None,
            binding_trial: false,
        };

        let rt_for_task = runtime_dir.clone();
        let connect_task = tokio::spawn(async move {
            run_connect_with_runtime_dir(args, state_dir, Some(&rt_for_task)).await
        });

        // Wait until `run_connect` has acquired `BridgeRuntimeInstance` and written
        // `owner.json` + `instance.lock` under `runtime_dir/<env_hash>/d<pid>-<nonce>/`.
        let wait_deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut acquired_inst_path: Option<PathBuf> = None;
        while std::time::Instant::now() < wait_deadline {
            if let Ok(env_dirs) = std::fs::read_dir(&runtime_dir) {
                for env_entry in env_dirs.flatten() {
                    if let Ok(inst_dirs) = std::fs::read_dir(env_entry.path()) {
                        for inst_entry in inst_dirs.flatten() {
                            let p = inst_entry.path();
                            if p.join("owner.json").exists() && p.join("instance.lock").exists() {
                                acquired_inst_path = Some(p);
                                break;
                            }
                        }
                    }
                }
            }
            if acquired_inst_path.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let inst_path = acquired_inst_path.expect(
            "run_connect must acquire BridgeRuntimeInstance and create owner.json/instance.lock",
        );

        // Cancel the real `run_connect` future mid-flight!
        let cancel_started = std::time::Instant::now();
        connect_task.abort();
        let join_err = connect_task
            .await
            .expect_err("aborted run_connect task must report cancellation");
        assert!(join_err.is_cancelled());
        assert!(
            cancel_started.elapsed() < Duration::from_millis(200),
            "cancelling run_connect must drop guard non-blockingly"
        );

        // Production `BridgeRuntimeCleanupGuard::drop` handed off `ShutdownRuntime`
        // to the dedicated `"bridge-runtime-reaper"` thread, which removes
        // `owner.json`, `instance.lock`, and the instance directory off-thread.
        let cleanup_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while inst_path.exists() && std::time::Instant::now() < cleanup_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !inst_path.exists(),
            "production run_connect cancellation must clean up {} via reaper handoff",
            inst_path.display()
        );
        hold_accept.abort();

        // Also verify `BridgeHostCancelGuard` + production `BridgeRuntimeCleanupGuard::new`:
        // when an `McpBridgeHost` is cancelled without `shutdown().await` while idle,
        // `has_residuals` remains `false` and the dedicated reaper removes the inst dir.
        let rt_idle = tmp.path().join("bridge_rt_idle_host");
        let locked_exe = LockedBinary::current_exe().expect("lock exe");
        let inst_idle = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt_idle), None, "env_idle_host", &locked_exe)
                .expect("acquire idle"),
        );
        let inst_idle_name = inst_idle.inst_dir_name().to_owned();
        let env_idle_entries: Vec<_> = std::fs::read_dir(&rt_idle)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(env_idle_entries.len(), 1);
        let inst_idle_path = env_idle_entries[0].join(&inst_idle_name);
        assert!(inst_idle_path.join("owner.json").is_file());
        assert!(inst_idle_path.join("instance.lock").is_file());
        let has_res_idle = Arc::new(AtomicBool::new(false));
        {
            let _rt_guard = BridgeRuntimeCleanupGuard::new(
                Some(Arc::clone(&inst_idle)),
                Arc::clone(&has_res_idle),
            );
            let mut host_cfg = BridgeHostConfig::new(
                "env_idle_host",
                "tester",
                1,
                std::env::current_exe().unwrap(),
            );
            host_cfg.runtime_instance = Some(Arc::clone(&inst_idle));
            let host = McpBridgeHost::new(host_cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
            let _host_guard = BridgeHostCancelGuard {
                host: Some(host),
                has_residuals: Arc::clone(&has_res_idle),
            };
            // Drop both guards simulating cancelled `connect_once` + `run_connect`.
        }
        assert!(!has_res_idle.load(Ordering::Acquire));
        let idle_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while inst_idle_path.exists() && std::time::Instant::now() < idle_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !inst_idle_path.exists(),
            "cancelled idle host + production guard must clean up runtime dir via reaper handoff"
        );
    }
}

#[cfg(test)]
mod disconnect_order_tests {
    use super::*;
    use clowder_daemon::targets::{
        InstanceDef, TargetProbeCoordinator, TargetProbeLimits, current_system_account,
    };
    use clowder_protocol::{TARGET_ACTION_CHECK_DIRECTORY, TARGET_REQUEST_TYPE, TargetRequest};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    fn script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disconnect_closes_target_admission_before_slow_cleanup_so_queued_probe_never_starts() {
        let work = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(work.path()).unwrap();
        let account = current_system_account().expect("effective account");
        let slow_marker = canonical.join("slow-started");
        let slow_pid_file = canonical.join("slow.pid");
        let slow_script = canonical.join("slow-opencode.sh");
        script(
            &slow_script,
            &format!(
                "#!/bin/sh\necho $$ > '{}'\necho started > '{}'\nexec sleep 30\n",
                slow_pid_file.display(),
                slow_marker.display()
            ),
        );
        let queued_marker = canonical.join("queued-started");
        let queued_script = canonical.join("queued-opencode.sh");
        script(
            &queued_script,
            &format!(
                "#!/bin/sh\necho started > '{}'\nexec sleep 30\n",
                queued_marker.display()
            ),
        );
        let make_def = |id: &str, binary: &Path| InstanceDef {
            id: id.to_owned(),
            tool: "opencode".to_owned(),
            binary: binary.to_path_buf(),
            args: Vec::new(),
            env_allowlist: Vec::new(),
            config_sources: Vec::new(),
            root: canonical.join(format!("root-{id}")),
            allowed_directories: vec![canonical.clone()],
            allowed_git_metadata_roots: Vec::new(),
            system_account: Some(account.clone()),
        };
        let registry = Arc::new(TargetRegistry::new(
            "env_pair",
            account.clone(),
            vec![
                make_def("slow", &slow_script),
                make_def("queued", &queued_script),
            ],
        ));
        let limits = TargetProbeLimits {
            max_concurrent_checks: 1,
            max_queued_checks: 12,
            max_in_flight_per_instance: 4,
            max_in_flight_list_instances: 4,
        };
        let coordinator = Arc::new(TargetProbeCoordinator::with_limits(
            registry.instance_count(),
            limits,
        ));
        let (outbound, _outbound_rx) = mpsc::channel(32);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut probe_tasks: JoinSet<()> = JoinSet::new();
        let mut file_tasks: JoinSet<()> = JoinSet::new();
        let mut git_tasks: JoinSet<()> = JoinSet::new();
        let directory = canonical.to_string_lossy().into_owned();
        let check_request = |id: &str, instance: &str| TargetRequest {
            message_type: TARGET_REQUEST_TYPE.into(),
            request_id: id.into(),
            environment_id: "env_pair".into(),
            action: TARGET_ACTION_CHECK_DIRECTORY.into(),
            instance_id: Some(instance.into()),
            directory: Some(directory.clone()),
            expected_system_account: Some(account.clone()),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_slow", "slow"),
            outbound.clone(),
            cancel_rx.clone(),
            deadline,
            &mut probe_tasks,
        ));
        let wait_until = |predicate: &dyn Fn() -> bool, what: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !predicate() {
                assert!(Instant::now() < deadline, "timeout waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait_until(&|| slow_marker.exists(), "slow launch to start");
        assert!(coordinator.dispatch(
            Arc::clone(&registry),
            check_request("req_queued", "queued"),
            outbound.clone(),
            cancel_rx.clone(),
            deadline,
            &mut probe_tasks,
        ));
        wait_until(
            &|| coordinator.metrics().active_requests == 2,
            "queued request admission",
        );
        assert!(!queued_marker.exists());

        let (cleanup_started_tx, cleanup_started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let detached = Arc::new(AtomicBool::new(false));
        let detached_for_closure = Arc::clone(&detached);
        let cleanup = async move {
            let _ = cleanup_started_tx.send(());
            let _ = release_rx.await;
        };
        let teardown = tokio::spawn(async move {
            teardown_connection(
                &cancel_tx,
                &coordinator,
                [&mut probe_tasks, &mut file_tasks, &mut git_tasks],
                registry.as_ref(),
                || detached_for_closure.store(true, Ordering::SeqCst),
                cleanup,
            )
            .await;
        });
        cleanup_started_rx
            .await
            .expect("teardown must reach cleanup await");
        // The slow cleanup is now deliberately blocked. Admission must already
        // be closed and every queued target request cancelled: no tool marker
        // may appear while we hold cleanup open, even though the slow launch
        // held the only execution permit and it is being torn down.
        assert!(!queued_marker.exists());
        assert!(*cancel_rx.borrow());
        assert!(detached.load(Ordering::SeqCst));
        for _ in 0..200 {
            tokio::task::yield_now().await;
            assert!(
                !queued_marker.exists(),
                "queued probe started after disconnect was identified"
            );
        }
        release_tx.send(()).unwrap();
        timeout(Duration::from_secs(5), teardown)
            .await
            .expect("teardown timeout")
            .expect("teardown join");
        assert!(!queued_marker.exists(), "queued marker must never appear");
        if let Ok(text) = std::fs::read_to_string(&slow_pid_file)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            let deadline = Instant::now() + Duration::from_secs(3);
            while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                assert!(Instant::now() < deadline, "slow probe pid {pid} survived");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
}
