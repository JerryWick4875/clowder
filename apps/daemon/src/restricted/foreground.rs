//! Foreground presence has no tool registry, task dispatch, or chat database.
use std::io::IsTerminal;
use std::sync::Arc;

use clowder_daemon::targets::{WindowsOpenCode, WindowsState};
use clowder_protocol::DAEMON_WS_PATH;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::oneshot;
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
    let result = tokio::select! {
        result = connect(&store, origin, tls, options.launch.as_ref().map(|_| connected)) => result,
        result = supervise(&mut instance, store.clone(), options.launch.as_ref(), ready) => result,
        signal = tokio::signal::ctrl_c() => signal.map_err(|_| DaemonError::runtime("无法监听退出信号。")),
    };
    if let Some(child) = instance {
        child.shutdown().map_err(DaemonError::runtime)?;
    }
    result
}

// Execution belongs to the foreground process, not an individual socket.
// Keep the job outside the cancellable future so even startup is reaped.
async fn supervise(
    instance: &mut Option<WindowsOpenCode>,
    store: Arc<WindowsState>,
    launch: Option<&(String, String)>,
    ready: oneshot::Receiver<()>,
) -> Result<(), DaemonError> {
    let Some((scope, config)) = launch else {
        return std::future::pending().await;
    };
    ready
        .await
        .map_err(|_| DaemonError::runtime("尚未确认中心连接。"))?;
    let child = instance.insert(
        store
            .launch_opencode(scope, config)
            .await
            .map_err(|reason| {
                DaemonError::runtime(format!("OpenCode 未启动。{}", super::launch_error(reason)))
            })?,
    );
    child.wait_ready().await.map_err(DaemonError::runtime)?;
    println!("OpenCode 2.5.1 已就绪，仅限本机，未启用直聊。");
    while child.running() {
        sleep(wire::RECONNECT_DELAY).await;
    }
    Err(DaemonError::runtime(
        "OpenCode 意外退出，请核对实例后重新连接。",
    ))
}

async fn connect(
    store: &WindowsState,
    origin: String,
    tls: Arc<rustls::ClientConfig>,
    mut connected: Option<oneshot::Sender<()>>,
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
        match online(&url, tls.clone(), &identity, selected, &mut connected).await {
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
    connected: &mut Option<oneshot::Sender<()>>,
) -> Result<(), ConnectFailure> {
    let request = wire::upgrade(url, &identity.credential)?;
    let (mut socket, ready) = timeout(wire::HANDSHAKE_TIMEOUT, wire::handshake(request, tls))
        .await
        .map_err(|_| ConnectFailure::Transient("实时握手超时，正在重连…".into()))??;
    if ready.environment_id != identity.environment_id || ready.sync_required {
        return Err(ConnectFailure::Protocol);
    }
    if selected {
        println!("运行环境已连接中心服务，未启用直聊。");
        if let Some(sender) = connected.take() {
            sender.send(()).map_err(|_| ConnectFailure::Protocol)?;
        }
    } else {
        println!("运行环境已连接中心服务，仅上线，未启用工具。");
    }
    let mut heartbeat = interval(wire::HEARTBEAT_INTERVAL);
    let mut last = Instant::now();
    loop {
        let message = tokio::select! {
            _ = heartbeat.tick() => {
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
                    Message::Text(text) if text.trim() == "ping" => Message::Text(r#"{"type":"pong"}"#.into()),
                    Message::Text(text) => {
                        let Some(response) = presence_reply(&text, &identity.environment_id, &identity.system_account) else { continue; };
                        Message::Text(response.into())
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
}
