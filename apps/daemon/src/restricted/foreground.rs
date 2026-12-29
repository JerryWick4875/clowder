//! Foreground presence upgrades only after the controlled instance is verified.
use clowder_daemon::{
    chat::ChatService,
    targets::{self, TargetProbeCoordinator, TargetRegistry},
};
use std::io::IsTerminal;
use std::sync::{Arc, OnceLock};

use clowder_daemon::targets::{WindowsOpenCode, WindowsState};
use clowder_protocol::{
    CHAT_EVENT_ACK_TYPE, CHAT_SUBMIT_TYPE, CHAT_SYNC_REQUEST_TYPE, ChatEventAck, ChatSubmit,
    ChatSyncRequest, DAEMON_WS_PATH, StrictJson, TARGET_REQUEST_TYPE, TargetCancel, TargetRequest,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, interval, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;

use super::{Options, bound, presence_reply};
use crate::{
    error::DaemonError,
    pairing::{self, Identity},
    tls,
    wire::{self, ConnectFailure},
};

pub(super) async fn run(options: Options) -> Result<(), DaemonError> {
    let origin = tls::normalize_server(&options.server).map_err(DaemonError::usage)?;
    let store = WindowsState::open(&options.state_dir).map_err(DaemonError::runtime)?;
    let pem = store
        .ca_certificate(&options.ca_cert)
        .map_err(DaemonError::runtime)?;
    if let Some(device) = options.device {
        if std::io::stdin().is_terminal() {
            return Err(DaemonError::runtime(
                "请通过标准输入管道传入一次性邀请，避免终端回显。",
            ));
        }
        let client = tls::http_from_pem(&pem).map_err(DaemonError::runtime)?;
        let invite = pairing::read_invitation()?;
        let pending = store.reserve().map_err(DaemonError::runtime)?;
        let account = store.account();
        let identity = pairing::claim_identity(
            origin.clone(),
            client,
            invite,
            device.clone(),
            account.to_owned(),
        )
        .await?;
        let invalid =
            || DaemonError::runtime("未能确认新身份。请先在 Web 撤销该身份，再重新配对。");
        if !bound(&identity, &origin, account, Some(&device)) {
            return Err(invalid());
        }
        pending
            .publish(&serde_json::to_vec(&identity).map_err(|_| invalid())?)
            .map_err(DaemonError::runtime)?;
        println!("已配对运行环境。请使用 connect 前台连接。");
        return Ok(());
    }

    let tls = tls::wss_from_pem(&pem).map_err(DaemonError::runtime)?;
    let store = Arc::new(store);
    let (connected, ready) = oneshot::channel();
    let mut instance = None;
    let direct = OnceLock::new();
    let result = tokio::select! {
        result = connect(&store, origin, tls, options.launch.as_ref().map(|_| connected), &direct) => result,
        result = supervise(&mut instance, store.clone(), &options, ready, &direct) => result,
        signal = tokio::signal::ctrl_c() => signal.map_err(|_| DaemonError::runtime("无法监听退出信号。")),
    };
    if let Some(service) = direct.get() {
        service.chat.shutdown().await;
    }
    if let Some(child) = instance {
        child.shutdown().map_err(DaemonError::runtime)?;
    }
    result
}

// Execution belongs to the foreground process, not an individual socket.
// Keep the job outside the cancellable future so even startup is reaped.
async fn supervise(
    instance: &mut Option<Arc<WindowsOpenCode>>,
    store: Arc<WindowsState>,
    options: &Options,
    ready: oneshot::Receiver<String>,
    direct: &OnceLock<Direct>,
) -> Result<(), DaemonError> {
    let Some((scope, config)) = &options.launch else {
        return std::future::pending().await;
    };
    let environment = ready
        .await
        .map_err(|_| DaemonError::runtime("尚未确认中心连接。"))?;
    let child = instance.insert(Arc::new(
        store
            .clone()
            .launch_opencode(scope, config)
            .await
            .map_err(|reason| {
                DaemonError::runtime(format!("OpenCode 未启动。{}", super::launch_error(reason)))
            })?,
    ));
    child.wait_ready().await.map_err(DaemonError::runtime)?;
    if child.has_model_settings() {
        let registry = child.registry().await.map_err(DaemonError::runtime)?;
        let def = child.definition().clone();
        let chat = ChatService::new(
            environment,
            store.account(),
            vec![def.clone()],
            std::path::Path::new(&options.state_dir),
        )
        .map_err(|error| {
            DaemonError::runtime(format!(
                "无法打开私有聊天库，请核对目录权限、占用与文件完整性（{error}）。"
            ))
        })?
        .with_adapter_registry(registry);
        direct
            .set(Direct {
                chat: Arc::new(chat),
                def,
            })
            .map_err(|_| DaemonError::runtime("已有直聊实例。"))?;
    } else {
        println!("OpenCode 2.5.1 已就绪，仅限本机，未配置受控模型，未启用直聊。");
    }
    while child.running() {
        sleep(wire::RECONNECT_DELAY).await;
    }
    Err(DaemonError::runtime(
        "OpenCode 意外退出，请核对实例后重新连接。",
    ))
}

struct Direct {
    chat: Arc<ChatService>,
    def: targets::InstanceDef,
}

async fn connect(
    store: &WindowsState,
    origin: String,
    tls: Arc<rustls::ClientConfig>,
    mut connected: Option<oneshot::Sender<String>>,
    direct: &OnceLock<Direct>,
) -> Result<(), DaemonError> {
    let url = format!(
        "{}{DAEMON_WS_PATH}",
        origin.replacen("https://", "wss://", 1)
    );
    let mut environment = None;
    let selected = connected.is_some();
    loop {
        let bytes = store.load().map_err(DaemonError::runtime)?;
        let identity: Identity = serde_json::from_slice(&bytes)
            .map_err(|_| DaemonError::runtime("身份文件无效，请先在 Web 撤销再配对。"))?;
        if !bound(&identity, &origin, store.account(), None)
            || environment.get_or_insert_with(|| identity.environment_id.clone())
                != &identity.environment_id
        {
            return Err(DaemonError::runtime(
                "身份与本机账号、服务器或原运行环境不符，拒绝连接。",
            ));
        }
        let advertised = direct.get().is_some();
        match online(
            &url,
            tls.clone(),
            &identity,
            selected,
            &mut connected,
            direct,
        )
        .await
        {
            Ok(()) if !advertised && direct.get().is_some() => continue,
            Ok(()) => eprintln!("连接已断开，正在重连…"),
            Err(error) => wire::retry(error)?,
        }
        sleep(wire::RECONNECT_DELAY).await;
    }
}

async fn online(
    url: &str,
    tls: Arc<rustls::ClientConfig>,
    identity: &Identity,
    selected: bool,
    connected: &mut Option<oneshot::Sender<String>>,
    direct: &OnceLock<Direct>,
) -> Result<(), ConnectFailure> {
    let service = direct.get();
    let request = super::foreground_upgrade(url, &identity.credential, service.is_some())?;
    let (mut socket, ready) = timeout(wire::HANDSHAKE_TIMEOUT, wire::handshake(request, tls))
        .await
        .map_err(|_| ConnectFailure::Transient("实时握手超时，正在重连…".into()))??;
    if ready.environment_id != identity.environment_id
        || (service.is_some() && ready.connection_generation.is_none())
    {
        return Err(ConnectFailure::Protocol);
    }
    if service.is_some() {
        println!("OpenCode 2.5.1 已就绪，前台直聊已连接。");
    } else if selected {
        println!("运行环境已连接中心服务，未启用直聊。");
        if let Some(sender) = connected.take() {
            sender
                .send(identity.environment_id.clone())
                .map_err(|_| ConnectFailure::Protocol)?;
        }
    } else {
        println!("运行环境已连接中心服务，仅上线，未启用工具。");
    }
    let (control, mut controls) = mpsc::unbounded_channel();
    let (events, mut outbound) = mpsc::channel(256);
    let (targets, mut responses) = mpsc::channel(targets::DAEMON_TARGET_OUTBOUND_CAPACITY);
    let (cancel, cancelled) = watch::channel(false);
    let coordinator = Arc::new(TargetProbeCoordinator::new(1));
    let mut tasks = tokio::task::JoinSet::new();
    let dispatch = service.map(|s| {
        let generation = if ready.sync_required {
            s.chat
                .attach_bounded_outbound_for_sync_with_server_generation(
                    events.clone(),
                    ready.connection_generation,
                )
        } else {
            s.chat.attach_bounded_outbound_with_server_generation(
                events.clone(),
                ready.connection_generation,
            )
        };
        let registry = TargetRegistry::new(
            &identity.environment_id,
            &identity.system_account,
            vec![s.def.clone()],
        )
        .with_adapter_registry(s.chat.adapter_registry())
        .with_capabilities_cache(s.chat.capabilities_cache())
        .with_connection_generation(generation);
        (&s.chat, Arc::new(registry), generation)
    });
    let mut heartbeat = interval(wire::HEARTBEAT_INTERVAL);
    let mut last = Instant::now();
    let result = async {
        loop {
            let message = tokio::select! {
                Some(frame) = controls.recv() => frame,
                Some(frame) = outbound.recv() => frame,
                Some(frame) = responses.recv() => frame,
                _ = heartbeat.tick() => {
                    // Advertise on a fresh authenticated generation after launch.
                    if service.is_none() && direct.get().is_some() { return Ok(()); }
                    if last.elapsed() >= wire::LIVENESS_TIMEOUT { return Ok(()); }
                    Message::Text("ping".into())
                }
                frame = socket.next() => {
                    let Some(frame) = frame else { return Ok(()); };
                    last = Instant::now();
                    match frame.map_err(wire::classify_connect_error)? {
                        Message::Close(frame) => {
                            if let Some(frame) = frame { wire::check_close(frame.code.into())?; }
                            return Ok(());
                        }
                        Message::Ping(payload) => Message::Pong(payload),
                        Message::Text(text) if text.trim() == "ping" => {
                            Message::Text(r#"{"type":"pong"}"#.into())
                        }
                        Message::Text(text) => {
                            let Some((chat, registry, generation)) = &dispatch else {
                                let Some(response) = presence_reply(
                                    &text, &identity.environment_id, &identity.system_account,
                                ) else { continue; };
                                if control.send(Message::Text(response.into())).is_err() { return Ok(()); }
                                continue;
                            };
                            if let Ok(StrictJson(request)) = serde_json::from_str::<StrictJson<TargetRequest>>(&text)
                                && request.message_type == TARGET_REQUEST_TYPE
                            {
                                coordinator.dispatch(
                                    registry.clone(), request, targets.clone(), cancelled.clone(),
                                    Instant::now() + std::time::Duration::from_secs(12), &mut tasks,
                                );
                            } else if let Ok(StrictJson(cancel)) = serde_json::from_str::<StrictJson<TargetCancel>>(&text)
                                && targets::valid_target_cancel(&cancel, &identity.environment_id, ready.connection_generation)
                            {
                                coordinator.cancel_request(&cancel.request_id);
                            } else if let Ok(StrictJson(submit)) = serde_json::from_str::<StrictJson<ChatSubmit>>(&text)
                                && submit.message_type == CHAT_SUBMIT_TYPE
                            {
                                chat.spawn_submit(submit, control.clone());
                            } else if let Ok(StrictJson(request)) = serde_json::from_str::<StrictJson<ChatSyncRequest>>(&text)
                                && request.message_type == CHAT_SYNC_REQUEST_TYPE
                            {
                                chat.spawn_sync(request, events.clone(), *generation);
                            } else if let Ok(StrictJson(ack)) = serde_json::from_str::<StrictJson<ChatEventAck>>(&text)
                                && ack.message_type == CHAT_EVENT_ACK_TYPE
                            {
                                chat.handle_event_ack(ack);
                            }
                            continue;
                        }
                        _ => continue,
                    }
                }
            };
            if !matches!(
                timeout(wire::OUTBOUND_SEND_TIMEOUT, socket.send(message)).await,
                Ok(Ok(()))
            ) {
                return Ok(());
            }
        }
    }.await;
    if let Some((chat, registry, generation)) = dispatch {
        chat.detach_outbound(generation);
        coordinator.close();
        let _ = cancel.send(true);
        tasks.shutdown().await;
        registry.shutdown_shared().await;
    }
    result
}
