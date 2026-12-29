//! Verify both the listening process and the actual TCP connection before
//! sending Basic auth. Port reuse cannot redirect a request to another server.
use super::job::Job;
use base64::Engine;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::net::Ipv4Addr;
use windows_sys::Win32::{
    Foundation::ERROR_INSUFFICIENT_BUFFER, NetworkManagement::IpHelper::*,
    Networking::WinSock::AF_INET,
};

const LOCAL: u32 = u32::from_ne_bytes([127, 0, 0, 1]);
const CONNECT: &str = "无法核对 OpenCode 回环连接的归属。";

fn rows() -> Result<Vec<MIB_TCPROW_OWNER_PID>, &'static str> {
    let mut size = 4096u32;
    for _ in 0..4 {
        if size > 16 * 1024 * 1024 {
            break;
        }
        let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
        // SAFETY: GetExtendedTcpTable writes at most size bytes to storage
        // aligned for DWORDs. The first DWORD counts the following rows.
        let result = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &mut size,
                0,
                u32::from(AF_INET),
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if result == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if result != 0 {
            break;
        }
        let count = buffer[0] as usize;
        if count > (buffer.len() - 1) * 4 / size_of::<MIB_TCPROW_OWNER_PID>() {
            break;
        }
        // SAFETY: the Windows PID row is a C struct of six DWORDs. The
        // checked range is aligned and initialized, and copied before drop.
        let rows = unsafe {
            std::slice::from_raw_parts(buffer[1..].as_ptr().cast::<MIB_TCPROW_OWNER_PID>(), count)
        };
        return Ok(rows.to_vec());
    }
    Err(CONNECT)
}

pub(super) fn listener(pid: u32) -> Result<Option<u16>, &'static str> {
    let mut port = None;
    for row in rows()? {
        if row.dwOwningPid == pid && row.dwState == MIB_TCP_STATE_LISTEN as u32 {
            let value = u16::from_be(row.dwLocalPort as u16);
            if port.is_some() || value == 0 || row.dwLocalAddr != LOCAL {
                return Err("OpenCode 未独占单个回环监听地址。");
            }
            port = Some(value);
        }
    }
    Ok(port)
}

fn owns_connection(pid: u32, port: u16, client: u16) -> bool {
    rows().is_ok_and(|table| {
        table.iter().any(|row| {
            row.dwOwningPid == pid
                && row.dwState == MIB_TCP_STATE_ESTAB as u32
                && row.dwLocalAddr == LOCAL
                && u16::from_be(row.dwLocalPort as u16) == port
                && row.dwRemoteAddr == LOCAL
                && u16::from_be(row.dwRemotePort as u16) == client
        })
    })
}

pub(super) async fn info(
    job: &Job,
    port: u16,
    password: &str,
) -> Result<Option<serde_json::Value>, &'static str> {
    request(
        job,
        port,
        password,
        Request::get("/api/info"),
        Bytes::new(),
        async |response| {
            let status = response.status().as_u16();
            super::opencode::read_info(status, async move {
                Limited::new(response.into_body(), 64 * 1024)
                    .collect()
                    .await
                    .map(|body| body.to_bytes())
                    .map_err(|_| "OpenCode 就绪响应正文无法读取。")
            })
            .await
        },
    )
    .await
}

// One authenticated exchange. Only the startup policy can retry GET /api/info.
pub(super) async fn request<T>(
    job: &Job,
    port: u16,
    password: &str,
    builder: hyper::http::request::Builder,
    body: Bytes,
    receive: impl AsyncFnOnce(hyper::Response<hyper::body::Incoming>) -> Result<T, &'static str>,
) -> Result<T, &'static str> {
    let stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|_| "OpenCode 回环连接失败。")?;
    let client = stream.local_addr().map_err(|_| CONNECT)?.port();
    if !owns_connection(job.pid, port, client) || !job.running() {
        return Err(CONNECT);
    }
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| "OpenCode HTTP 握手失败。")?;
    let token = base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
    let request = builder
        .header("host", format!("127.0.0.1:{port}"))
        .header("authorization", format!("Basic {token}"))
        .header("connection", "close")
        .body(Full::new(body))
        .map_err(|_| "OpenCode 就绪请求构造失败。")?;
    let response = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|_| "OpenCode 就绪请求失败。")?;
        receive(response).await
    };
    let (result, _) = tokio::try_join!(response, async {
        connection.await.map_err(|_| "OpenCode 就绪连接异常断开。")
    })?;
    Ok(result)
}

#[cfg(test)]
#[tokio::test]
async fn established_socket_must_belong_to_the_selected_process() {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let client = stream.local_addr().unwrap().port();
    assert!(owns_connection(std::process::id(), addr.port(), client));
    assert!(!owns_connection(0, addr.port(), client));
}
