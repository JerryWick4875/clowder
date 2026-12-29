//! Shared authenticated WSS transport. Capability advertisements belong to the runtime.
use crate::error::DaemonError;
use clowder_protocol::{DAEMON_WS_MAX_MESSAGE_BYTES, DaemonReady, PROTOCOL_VERSION, StrictJson};
use futures_util::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub(crate) const RECONNECT_DELAY: Duration = Duration::from_millis(300);
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);
pub(crate) const LIVENESS_TIMEOUT: Duration = Duration::from_millis(3000);
pub(crate) const OUTBOUND_SEND_TIMEOUT: Duration = Duration::from_secs(3);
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

#[derive(Debug)]
pub(crate) enum ConnectFailure {
    Revoked,
    Replaced,
    Unauthorized,
    Protocol,
    Certificate(String),
    Transient(String),
}

pub(crate) fn classify_connect_error(error: WsError) -> ConnectFailure {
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

pub(crate) fn upgrade(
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
    Ok(request)
}

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) async fn handshake(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
    tls_config: Arc<rustls::ClientConfig>,
) -> Result<(Socket, DaemonReady), ConnectFailure> {
    let connector = Connector::Rustls(tls_config);
    let config = WebSocketConfig::default()
        .max_message_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(DAEMON_WS_MAX_MESSAGE_BYTES));

    let (mut socket, _) = tokio_tungstenite::connect_async_tls_with_config(
        request,
        Some(config),
        false,
        Some(connector),
    )
    .await
    .map_err(classify_connect_error)?;

    let ready_frame = tokio::time::timeout(HANDSHAKE_TIMEOUT, socket.next()).await;
    let text = match ready_frame.ok().flatten() {
        Some(Ok(Message::Text(text))) => text,
        Some(Ok(Message::Close(Some(frame)))) => {
            check_close(u16::from(frame.code))?;
            return Err(ConnectFailure::Transient(
                "连接已关闭，正在重连…".to_owned(),
            ));
        }
        _ => {
            return Err(ConnectFailure::Transient(
                "中心服务没有完成实时握手，正在重连…".to_owned(),
            ));
        }
    };
    let StrictJson(ready): StrictJson<DaemonReady> =
        serde_json::from_str(text.as_str()).map_err(|_| ConnectFailure::Protocol)?;
    if ready.message_type != "daemon_ready"
        || ready.protocol != PROTOCOL_VERSION
        || ready.environment_id.is_empty()
        || ready.connection_generation == Some(0)
    {
        return Err(ConnectFailure::Protocol);
    }
    Ok((socket, ready))
}

pub(crate) fn check_close(code: u16) -> Result<(), ConnectFailure> {
    match code {
        4403 => Err(ConnectFailure::Revoked),
        4409 => Err(ConnectFailure::Replaced),
        4401 => Err(ConnectFailure::Unauthorized),
        _ => Ok(()),
    }
}

pub(crate) fn retry(error: ConnectFailure) -> Result<(), DaemonError> {
    match error {
        ConnectFailure::Revoked => Err(DaemonError::runtime("运行环境身份已被撤销，停止连接。")),
        ConnectFailure::Replaced => Err(DaemonError::runtime(
            "当前运行环境已由更新的连接接管，停止连接。",
        )),
        ConnectFailure::Unauthorized => Err(DaemonError::runtime(
            "中心服务拒绝了当前运行环境凭据（可能已被撤销或失效）。",
        )),
        ConnectFailure::Protocol => Err(DaemonError::runtime("中心服务协议不兼容，停止连接。")),
        ConnectFailure::Certificate(message) => Err(DaemonError::runtime(message)),
        ConnectFailure::Transient(message) => {
            eprintln!("{message}");
            Ok(())
        }
    }
}
