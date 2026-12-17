use std::sync::Arc;
use std::time::Duration;

use clowder_protocol::{DAEMON_WS_PATH, DaemonReady, PROTOCOL_VERSION};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::cli::ConnectArgs;
use crate::error::DaemonError;
use crate::state;
use crate::tls;

const RECONNECT_DELAY: Duration = Duration::from_millis(300);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);
const LIVENESS_TIMEOUT: Duration = Duration::from_millis(3000);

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

async fn connect_once(
    url: &str,
    credential: &str,
    tls_config: Arc<rustls::ClientConfig>,
) -> Result<(), ConnectFailure> {
    let mut request = url
        .into_client_request()
        .map_err(|_| ConnectFailure::Protocol)?;
    let authorization = HeaderValue::from_str(&format!("Bearer {credential}"))
        .map_err(|_| ConnectFailure::Protocol)?;
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
        authorization,
    );
    let connector = Connector::Rustls(tls_config);
    let (mut socket, _) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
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
    {
        return Err(ConnectFailure::Protocol);
    }
    println!("运行环境 {} 已连接中心服务。", ready.environment_id);

    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
        HEARTBEAT_INTERVAL,
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_rx = std::time::Instant::now();
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if last_rx.elapsed() >= LIVENESS_TIMEOUT {
                    return Err(ConnectFailure::Transient(
                        "中心服务探活响应超时，正在重连…".to_owned(),
                    ));
                }
                if socket.send(Message::Text("ping".into())).await.is_err() {
                    return Ok(());
                }
            }
            frame = socket.next() => {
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
                        last_rx = std::time::Instant::now();
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            return Ok(());
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        last_rx = std::time::Instant::now();
                        if text.trim() == "ping" {
                            let pong = serde_json::json!({ "type": "pong" }).to_string();
                            if socket.send(Message::Text(pong.into())).await.is_err() {
                                return Ok(());
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_)))
                    | Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Frame(_))) => {
                        last_rx = std::time::Instant::now();
                    }
                    Some(Err(WsError::ConnectionClosed)) => return Ok(()),
                    Some(Err(error)) => return Err(classify_connect_error(error)),
                    None => return Ok(()),
                }
            }
        }
    }
}

pub async fn run_connect(
    args: ConnectArgs,
    state_dir: std::path::PathBuf,
) -> Result<(), DaemonError> {
    let identity = state::load_identity(&state_dir).map_err(DaemonError::runtime)?;
    let origin = tls::normalize_server(&args.server).map_err(DaemonError::usage)?;
    if origin != identity.server {
        return Err(DaemonError::runtime(
            "身份文件绑定的服务器地址与 --server 不一致，拒绝发送凭据。",
        ));
    }
    let tls_config = tls::wss_client_config(&args.ca_cert).map_err(DaemonError::runtime)?;
    let wss_origin = origin.replacen("https://", "wss://", 1);
    let url = format!("{wss_origin}{DAEMON_WS_PATH}");

    loop {
        match connect_once(&url, &identity.credential, tls_config.clone()).await {
            Ok(()) => {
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
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}
