use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clowder_protocol::{
    CHAT_EVENT_ACK_TYPE, CHAT_INTERACTION_REPLY_TYPE, CHAT_STOP_TYPE, CHAT_SUBMIT_TYPE,
    CHAT_SYNC_REQUEST_TYPE, ChatEventAck, ChatInteractionReply, ChatStop, ChatSubmit,
    ChatSyncRequest, DAEMON_WS_MAX_MESSAGE_BYTES, DAEMON_WS_PATH, DaemonReady, FILE_REQUEST_TYPE,
    FileRequest, GIT_REQUEST_TYPE, GitRequest, PROTOCOL_VERSION, TARGET_REQUEST_TYPE,
    TargetRequest,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::cli::ConnectArgs;
use crate::error::DaemonError;
use crate::state;
use crate::tls;
use clowder_daemon::chat::ChatService;
use clowder_daemon::delegation::{
    DelegationInbound, DelegationService, parse_delegation_inbound_text,
};
use clowder_daemon::files::FileService;
use clowder_daemon::git::GitService;
use clowder_daemon::mcp_bridge::{
    BridgeError, BridgeHostConfig, BridgeRuntimeCleanupHandoff, BridgeRuntimeCleanupWorker,
    BridgeRuntimeInstance, FailClosedBridgeHandler, LockedBinary, McpBridgeHost,
    RuntimeReaperStopOutcome, sweep_stale_bridge_runtimes,
};
use clowder_daemon::targets::{self, InstanceDef, TargetRegistry};

const RECONNECT_DELAY: Duration = Duration::from_millis(300);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);
const LIVENESS_TIMEOUT: Duration = Duration::from_millis(3000);
const OUTBOUND_SEND_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(35);

fn probe_timeout() -> Duration {
    std::env::var("CLOWDER_DAEMON_PROBE_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_PROBE_TIMEOUT)
}

const CERTIFICATE_ERROR: &str = "无法验证服务器证书或主机名。请确认 --server 地址与 --ca-cert 指向正确的服务端和 CA 证书后重试。";

/// tokio-tungstenite 0.30 surfaces rustls certificate/hostname verification
/// failures as `WsError::Io`, sometimes with the `rustls::Error` nested in the
/// io error source chain. Walk the whole chain so these terminal trust errors
/// are not retried like transient network failures.
fn contains_certificate_error(error: &std::io::Error) -> bool {
    // `io::Error`'s own `source()` starts below the custom inner error, so
    // inspect `get_ref()` first and then walk its source chain.
    let mut current: Option<&(dyn std::error::Error + 'static)> = error
        .get_ref()
        .map(|inner| inner as &(dyn std::error::Error + 'static))
        .or_else(|| std::error::Error::source(error));
    while let Some(item) = current {
        if item.is::<rustls::Error>() {
            return true;
        }
        current = item.source();
    }
    false
}

enum ConnectFailure {
    Revoked,
    Replaced,
    Unauthorized,
    Protocol,
    Certificate(String),
    Transient(String),
}

enum ConnectOutcome {
    Disconnected,
    Shutdown,
}

struct ConnectOnceRequest<'a, F> {
    url: &'a str,
    credential: &'a str,
    tls_config: Arc<rustls::ClientConfig>,
    identity_environment_id: &'a str,
    identity_system_account: &'a str,
    chat: Arc<ChatService>,
    registry: Arc<Mutex<TargetRegistry>>,
    shutdown: Pin<&'a mut F>,
    definitions: Vec<InstanceDef>,
    bridge_runtime: Option<Arc<BridgeRuntimeInstance>>,
    bridge_binary: Option<PathBuf>,
    bridge_has_residuals: Arc<AtomicBool>,
}

struct BridgeRuntimeCleanupGuard {
    runtime: Option<Arc<BridgeRuntimeInstance>>,
    has_residuals: Arc<AtomicBool>,
    handoff: Option<BridgeRuntimeCleanupHandoff>,
    worker: Option<BridgeRuntimeCleanupWorker>,
}

impl BridgeRuntimeCleanupGuard {
    fn new(runtime: Option<Arc<BridgeRuntimeInstance>>, has_residuals: Arc<AtomicBool>) -> Self {
        let (handoff, worker) = if runtime.is_some() {
            match BridgeRuntimeCleanupHandoff::spawn_dedicated() {
                Ok((handoff, worker)) => (Some(handoff), Some(worker)),
                Err(BridgeError::UnsupportedPlatform) => (None, None),
                Err(error) => {
                    eprintln!(
                        "警告：本地 MCP bridge 运行目录后台清理线程启动失败（{}），异常取消时将保守保留账本供下次启动清扫。",
                        error
                    );
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        Self {
            runtime,
            has_residuals,
            handoff,
            worker,
        }
    }

    #[cfg(test)]
    fn with_handoff(
        runtime: Option<Arc<BridgeRuntimeInstance>>,
        has_residuals: Arc<AtomicBool>,
        handoff: BridgeRuntimeCleanupHandoff,
    ) -> Self {
        Self {
            runtime,
            has_residuals,
            handoff: Some(handoff),
            worker: None,
        }
    }

    #[cfg(test)]
    fn without_handoff_for_spawn_failure_fallback(
        runtime: Option<Arc<BridgeRuntimeInstance>>,
        has_residuals: Arc<AtomicBool>,
    ) -> Self {
        Self {
            runtime,
            has_residuals,
            handoff: None,
            worker: None,
        }
    }

    /// Explicit non-Drop cleanup invoked on normal `run_connect` exit paths.
    /// Every step is bounded (B1): a background reaper wedged inside
    /// `safe_unlinkat` / `safe_rmdir_child` / any blocking path never blocks
    /// daemon exit; its ledgers stay on disk for the next startup sweep.
    fn shutdown_now(&mut self) {
        if let Some(rt) = self.runtime.take()
            && let Err(error) = rt.shutdown(self.has_residuals.load(Ordering::Acquire))
        {
            self.has_residuals.store(true, Ordering::Release);
            eprintln!(
                "警告：本地 MCP bridge 运行目录清理未完全完成（{}）。",
                error
            );
        }
        // Drop the handoff sender first so the dedicated reaper observes channel
        // disconnect / stop signal and exits cleanly on normal exit.
        drop(self.handoff.take());
        if let Some(mut worker) = self.worker.take()
            && worker.stop_and_join() == RuntimeReaperStopOutcome::TimedOut
        {
            // Bounded join timed out: do NOT block, do NOT touch ledgers,
            // flag residuals so nothing is reported as cleanly completed.
            // The residual itself is recorded lock-free inside the worker.
            self.has_residuals.store(true, Ordering::Release);
            eprintln!(
                "警告：本地 MCP bridge 运行目录后台清理线程未在限定时间内退出，已保留账本供下次启动清扫。"
            );
        }
    }
}

impl Drop for BridgeRuntimeCleanupGuard {
    fn drop(&mut self) {
        // Strictly O(1) non-blocking Drop (B3-1): NEVER call synchronous
        // `BridgeRuntimeInstance::shutdown`, unlink/rmdir I/O, Mutex::lock(),
        // thread::join(), or stderr writes inside Drop.
        if let Some(rt) = self.runtime.take() {
            let has_residuals = self.has_residuals.load(Ordering::Acquire);
            if let Some(handoff) = self.handoff.take() {
                if handoff.try_handoff_shutdown(rt, has_residuals).is_err() {
                    self.has_residuals.store(true, Ordering::Release);
                }
                // Drop `handoff` immediately after enqueueing `ShutdownRuntime`
                // so the dedicated reaper sees `Disconnected` after completing
                // cleanup and exits cleanly without leaking a thread.
                drop(handoff);
            } else {
                // Defensive fallback ONLY reachable when OS thread spawn fails
                // (`EAGAIN`/`ENOMEM`) during `BridgeRuntimeCleanupGuard::new()`
                // (or on non-Linux platforms where `runtime` is already `None`).
                // Normal Linux production always attaches a dedicated handoff.
                self.has_residuals.store(true, Ordering::Release);
                rt.release_locks_nonblocking();
            }
        } else {
            drop(self.handoff.take());
        }
        // Detach the dedicated worker without joining inside Drop.
        drop(self.worker.take());
    }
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

fn classify_connect_error(error: WsError) -> ConnectFailure {
    match error {
        WsError::Http(response) => match response.status().as_u16() {
            401 | 403 => ConnectFailure::Unauthorized,
            code if code >= 500 => {
                ConnectFailure::Transient("中心服务暂时不可用，正在重连…".to_owned())
            }
            _ => ConnectFailure::Unauthorized,
        },
        WsError::Tls(_) => ConnectFailure::Certificate(CERTIFICATE_ERROR.to_owned()),
        WsError::Io(err) if contains_certificate_error(&err) => {
            ConnectFailure::Certificate(CERTIFICATE_ERROR.to_owned())
        }
        WsError::Url(_) | WsError::HttpFormat(_) => ConnectFailure::Protocol,
        _ => ConnectFailure::Transient("无法连接中心服务，正在重连…".to_owned()),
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
    let mut request = url
        .into_client_request()
        .map_err(|_| ConnectFailure::Protocol)?;
    let authorization = HeaderValue::from_str(&format!("Bearer {credential}"))
        .map_err(|_| ConnectFailure::Protocol)?;
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
        authorization,
    );
    let capabilities =
        HeaderValue::from_static(clowder_protocol::DAEMON_CAPABILITY_CHAT_REFERENCES);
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
    let request = daemon_upgrade_request(url, credential)?;
    let connector = Connector::Rustls(tls_config);
    let config = WebSocketConfig::default()
        .max_message_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES));
    let (socket, ready) = tokio::select! {
        _ = shutdown.as_mut() => return Ok(ConnectOutcome::Shutdown),
        result = async move {
            let (mut socket, _) = tokio_tungstenite::connect_async_tls_with_config(
                request,
                Some(config),
                false,
                Some(connector),
            )
            .await
            .map_err(classify_connect_error)?;

            let ready_frame = tokio::time::timeout(HANDSHAKE_TIMEOUT, socket.next()).await;
            let Some(Ok(Message::Text(text))) = ready_frame.ok().flatten() else {
                return Err(ConnectFailure::Transient(
                    "中心服务没有完成实时握手，正在重连…".to_owned(),
                ));
            };
            let ready: DaemonReady =
                serde_json::from_str(text.as_str()).map_err(|_| ConnectFailure::Protocol)?;
            if ready.message_type != "daemon_ready"
                || ready.protocol != PROTOCOL_VERSION
                || ready.environment_id.is_empty()
                || ready.connection_generation == Some(0)
            {
                return Err(ConnectFailure::Protocol);
            }
            Ok::<_, ConnectFailure>((socket, ready))
        } => result?,
    };
    println!("运行环境 {} 已连接中心服务。", ready.environment_id);
    let account_error = registry.lock().await.account_error();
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
    registry
        .lock()
        .await
        .set_connection_generation(chat_generation);
    let server_generation = ready.connection_generation;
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
                            match u16::from(frame.code) {
                                4403 => return Err(ConnectFailure::Revoked),
                                4409 => return Err(ConnectFailure::Replaced),
                                4401 => return Err(ConnectFailure::Unauthorized),
                                _ => return Ok(()),
                            }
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
                        let delegation_inbound = parse_delegation_inbound_text(text.as_str());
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
                        if text.trim() == "ping" {
                            let pong = serde_json::json!({ "type": "pong" }).to_string();
                            if out_tx.send(Message::Text(pong.into())).is_err() {
                                return Ok(());
                            }
                        } else if !delegation_handled && let Ok(request) = serde_json::from_str::<TargetRequest>(text.as_str())
                            && request.message_type == TARGET_REQUEST_TYPE
                        {
                            // Target probing may start an isolated tool process; keep the
                            // connection loop responsive to heartbeats while it runs.
                            // Tasks are scoped to this connection and cancelled on disconnect.
                            let registry = Arc::clone(&registry);
                            let replies = out_tx.clone();
                            let mut cancelled = cancel_rx.clone();
                            let now = tokio::time::Instant::now();
                            let deadline = now
                                .checked_add(probe_timeout())
                                .unwrap_or(now + DEFAULT_PROBE_TIMEOUT);
                            probe_tasks.spawn(async move {
                                if *cancelled.borrow() {
                                    return;
                                }
                                let wait_failure = request.clone();
                                let mut guard = tokio::select! {
                                    biased;
                                    _ = cancelled.changed() => return,
                                    _ = tokio::time::sleep_until(deadline) => {
                                        let response = targets::query_failed_response(&wait_failure);
                                        if let Ok(serialized) = serde_json::to_string(&response) {
                                            let _ = replies.send(Message::Text(serialized.into()));
                                        }
                                        return;
                                    }
                                    guard = registry.lock() => guard,
                                };
                                if *cancelled.borrow() {
                                    return;
                                }
                                let run_failure = request.clone();
                                let response = tokio::select! {
                                    biased;
                                    _ = cancelled.changed() => return,
                                    _ = tokio::time::sleep_until(deadline) => {
                                        if let Some(instance_id) = run_failure.instance_id.as_deref() {
                                            guard.clear_adapter(instance_id).await;
                                        }
                                        targets::query_failed_response(&run_failure)
                                    }
                                    response = guard.handle(request) => response,
                                };
                                if let Ok(serialized) = serde_json::to_string(&response) {
                                    let _ = replies.send(Message::Text(serialized.into()));
                                }
                            });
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
    delegation.disconnect().await;
    if let Some(host) = bridge_host.host.take() {
        let report = host.shutdown().await;
        if !report.residual_pids.is_empty() || report.runtime_cleanup_inconsistent {
            bridge_has_residuals.store(true, Ordering::Release);
        }
    }
    chat.detach_outbound(chat_generation);
    let _ = cancel_tx.send(true);
    probe_tasks.abort_all();
    while probe_tasks.join_next().await.is_some() {}
    file_tasks.abort_all();
    while file_tasks.join_next().await.is_some() {}
    git_tasks.abort_all();
    while git_tasks.join_next().await.is_some() {}
    // Bounded cleanup of connection-scoped probe adapters; ChatService-owned
    // execution adapters and active turns stay alive across reconnects.
    registry.lock().await.shutdown().await;
    outcome.map(|()| {
        if shutdown_requested {
            ConnectOutcome::Shutdown
        } else {
            ConnectOutcome::Disconnected
        }
    })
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
    let identity = state::load_identity(&state_dir).map_err(DaemonError::runtime)?;
    let origin = tls::normalize_server(&args.server).map_err(DaemonError::usage)?;
    if origin != identity.server {
        return Err(DaemonError::runtime(
            "身份文件绑定的服务器地址与 --server 不一致，拒绝发送凭据。",
        ));
    }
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
            let registry = Arc::new(Mutex::new(
                TargetRegistry::new(
                    &identity.environment_id,
                    &identity.system_account,
                    definitions.clone(),
                )
                .with_adapter_registry(chat.adapter_registry())
                .with_capabilities_cache(chat.capabilities_cache()),
            ));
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
                    registry.lock().await.shutdown().await;
                    return Ok(());
                }
                Ok(ConnectOutcome::Disconnected) => {
                    eprintln!("与中心服务的连接已断开，正在重连…");
                }
                Err(ConnectFailure::Revoked) => {
                    return Err(DaemonError::runtime("运行环境身份已被撤销，停止连接。"));
                }
                Err(ConnectFailure::Replaced) => {
                    return Err(DaemonError::runtime(
                        "当前运行环境已由更新的连接接管，停止连接。",
                    ));
                }
                Err(ConnectFailure::Unauthorized) => {
                    return Err(DaemonError::runtime(
                        "中心服务拒绝了当前运行环境凭据（可能已被撤销或失效）。",
                    ));
                }
                Err(ConnectFailure::Protocol) => {
                    return Err(DaemonError::runtime("中心服务协议不兼容，停止连接。"));
                }
                Err(ConnectFailure::Certificate(message)) => {
                    return Err(DaemonError::runtime(message));
                }
                Err(ConnectFailure::Transient(message)) => {
                    eprintln!("{message}");
                }
            }
            tokio::select! {
                _ = shutdown.as_mut() => {
                    registry.lock().await.shutdown().await;
                    return Ok(());
                }
                _ = tokio::time::sleep(RECONNECT_DELAY) => {}
            }
        }
    }
    .await;
    chat.shutdown().await;
    bridge_runtime_guard.shutdown_now();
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
        .ok()
        .expect("valid upgrade request");
        assert_eq!(
            request
                .headers()
                .get(clowder_protocol::DAEMON_CAPABILITIES_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some(clowder_protocol::DAEMON_CAPABILITY_CHAT_REFERENCES)
        );
        assert!(request.headers().contains_key("authorization"));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod bridge_runtime_cleanup_guard_tests {
    use super::*;
    use clowder_daemon::mcp_bridge::{ResidualProcess, ResidualReason};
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

    #[tokio::test]
    async fn b3_1_connection_cleanup_guard_drop_never_runs_sync_shutdown_and_supports_handoff() {
        let tmp = make_secure_tempdir();
        let locked_exe = LockedBinary::current_exe().expect("lock current exe");

        // 1. Defensive spawn-failure fallback Drop (unreachable in healthy Linux
        //    production where `new()` always attaches a dedicated handoff):
        //    strictly non-blocking, NEVER unlinks files synchronously, sets
        //    `has_residuals = true`, and releases lock FD for next startup sweep.
        let rt1 = tmp.path().join("conn_guard_detached");
        let inst1 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt1), None, "env_conn_1", &locked_exe)
                .expect("acquire"),
        );
        let inst1_dir_name = inst1.inst_dir_name().to_owned();
        let has_res1 = Arc::new(AtomicBool::new(false));
        let started1 = std::time::Instant::now();
        {
            let guard = BridgeRuntimeCleanupGuard::without_handoff_for_spawn_failure_fallback(
                Some(inst1),
                Arc::clone(&has_res1),
            );
            drop(guard);
        }
        assert!(started1.elapsed() < Duration::from_millis(50));
        assert!(
            has_res1.load(Ordering::Acquire),
            "detached Drop must conservatively mark has_residuals"
        );
        let env1_entries: Vec<_> = std::fs::read_dir(&rt1)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(env1_entries.len(), 1);
        let inst1_path = env1_entries[0].join(&inst1_dir_name);
        assert!(
            inst1_path.join("owner.json").exists(),
            "BridgeRuntimeCleanupGuard::drop MUST NOT synchronously unlink owner.json"
        );
        assert!(
            inst1_path.join("instance.lock").exists(),
            "BridgeRuntimeCleanupGuard::drop MUST NOT synchronously unlink instance.lock"
        );

        // 2. Guard with live `BridgeRuntimeCleanupHandoff`: Drop hands off `ShutdownRuntime`
        //    non-blockingly and the reaper cleans up owner.json / instance.lock / dir off-thread!
        let rt2_host = tmp.path().join("conn_guard_host");
        let mut host_cfg =
            BridgeHostConfig::new("env_conn_host", "acct", 1, std::env::current_exe().unwrap());
        host_cfg.runtime_dir = Some(rt2_host);
        let host = McpBridgeHost::new(host_cfg, Arc::new(FailClosedBridgeHandler)).unwrap();
        let handoff_live = host.runtime_cleanup_handoff();

        let rt2 = tmp.path().join("conn_guard_handoff_ok");
        let inst2 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt2), None, "env_conn_2", &locked_exe)
                .expect("acquire"),
        );
        let inst2_dir_name = inst2.inst_dir_name().to_owned();
        let has_res2 = Arc::new(AtomicBool::new(false));
        let started2 = std::time::Instant::now();
        {
            let guard = BridgeRuntimeCleanupGuard::with_handoff(
                Some(inst2),
                Arc::clone(&has_res2),
                handoff_live,
            );
            drop(guard);
        }
        assert!(started2.elapsed() < Duration::from_millis(50));
        assert!(!has_res2.load(Ordering::Acquire));

        let host_rep = host.shutdown().await;
        assert!(host_rep.residual_pids.is_empty());
        let env2_entries: Vec<_> = std::fs::read_dir(&rt2)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(env2_entries.len(), 1);
        assert!(
            !env2_entries[0].join(&inst2_dir_name).exists(),
            "reaper must clean up handed-off BridgeRuntimeInstance off-thread"
        );

        // 3. Guard with DISCONNECTED `BridgeRuntimeCleanupHandoff` (host already shut down):
        //    Drop stays non-blocking, sets `has_residuals = true`, retains files on disk,
        //    and records `ResidualReason::ReaperHandoffFailed` in host residuals!
        let handoff_dead = host.runtime_cleanup_handoff();
        let rt3 = tmp.path().join("conn_guard_handoff_dead");
        let inst3 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt3), None, "env_conn_3", &locked_exe)
                .expect("acquire"),
        );
        let owner_pid3 = inst3.owner_identity().pid;
        let inst3_dir_name = inst3.inst_dir_name().to_owned();
        let has_res3 = Arc::new(AtomicBool::new(false));
        {
            let guard = BridgeRuntimeCleanupGuard::with_handoff(
                Some(inst3),
                Arc::clone(&has_res3),
                handoff_dead,
            );
            drop(guard);
        }
        assert!(has_res3.load(Ordering::Acquire));
        assert!(host.residual_snapshot().contains(&ResidualProcess {
            pid: owner_pid3,
            reason: ResidualReason::ReaperHandoffFailed,
        }));
        let env3_entries: Vec<_> = std::fs::read_dir(&rt3)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert!(
            env3_entries[0]
                .join(&inst3_dir_name)
                .join("owner.json")
                .exists()
        );

        // 4. Explicit `shutdown_now()` (non-Drop normal exit) cleans up files & dir cleanly.
        //    B1: the bounded `stop_and_join()` of the real dedicated reaper completes well
        //    inside its budget on the healthy path, consumes the worker exactly once,
        //    and a repeated `shutdown_now()` is an idempotent no-op.
        let rt4 = tmp.path().join("conn_guard_explicit");
        let inst4 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt4), None, "env_conn_4", &locked_exe)
                .expect("acquire"),
        );
        let inst4_dir_name = inst4.inst_dir_name().to_owned();
        let has_res4 = Arc::new(AtomicBool::new(false));
        let mut guard4 = BridgeRuntimeCleanupGuard::new(Some(inst4), Arc::clone(&has_res4));
        let started4 = std::time::Instant::now();
        guard4.shutdown_now();
        assert!(
            started4.elapsed() < clowder_daemon::mcp_bridge::RUNTIME_REAPER_JOIN_BUDGET,
            "healthy dedicated reaper must be joined promptly, took {:?}",
            started4.elapsed()
        );
        assert!(
            guard4.worker.is_none(),
            "worker must be consumed exactly once"
        );
        assert!(guard4.handoff.is_none());
        guard4.shutdown_now();
        assert!(!has_res4.load(Ordering::Acquire));
        drop(guard4);
        assert!(!has_res4.load(Ordering::Acquire));
        let env4_entries: Vec<_> = std::fs::read_dir(&rt4)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert!(!env4_entries[0].join(&inst4_dir_name).exists());

        // 5. Production `BridgeRuntimeCleanupGuard::new(...)` Drop (ZERO test-only
        //    handoff injection): spawns the real dedicated `"bridge-runtime-reaper"`
        //    and hands off `ShutdownRuntime` non-blockingly on Drop so the reaper
        //    removes `owner.json`, `instance.lock`, and the instance dir off-thread.
        let rt5 = tmp.path().join("conn_guard_prod_new");
        let inst5 = Arc::new(
            BridgeRuntimeInstance::acquire(Some(&rt5), None, "env_conn_5", &locked_exe)
                .expect("acquire"),
        );
        let inst5_dir_name = inst5.inst_dir_name().to_owned();
        let has_res5 = Arc::new(AtomicBool::new(false));
        let started5 = std::time::Instant::now();
        {
            let guard = BridgeRuntimeCleanupGuard::new(Some(inst5), Arc::clone(&has_res5));
            assert!(
                guard.handoff.is_some() && guard.worker.is_some(),
                "production BridgeRuntimeCleanupGuard::new must attach dedicated handoff & worker"
            );
            drop(guard);
        }
        assert!(started5.elapsed() < Duration::from_millis(50));
        assert!(!has_res5.load(Ordering::Acquire));

        let env5_entries: Vec<_> = std::fs::read_dir(&rt5)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(env5_entries.len(), 1);
        let inst5_path = env5_entries[0].join(&inst5_dir_name);
        let poll_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while inst5_path.exists() && std::time::Instant::now() < poll_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !inst5_path.exists(),
            "production BridgeRuntimeCleanupGuard::new Drop must hand off ShutdownRuntime to reaper and remove inst dir"
        );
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
        let env_idle_entries: Vec<_> = std::fs::read_dir(&rt_idle)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        let inst_idle_path = env_idle_entries[0].join(&inst_idle_name);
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
