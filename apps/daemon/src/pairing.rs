use std::io::{BufRead, Read};
use std::time::Duration;

use clowder_protocol::{
    DAEMON_CLAIM_PATH, DAEMON_COMPLETE_PATH, DAEMON_STATUS_PATH, DaemonClaimAuthRequest,
    DaemonClaimRequest, DaemonClaimResponse, DaemonCompleteResponse, PAIRING_STATUS_APPROVED,
    PAIRING_STATUS_CLAIMED, PAIRING_STATUS_CONSUMED, PAIRING_STATUS_EXPIRED,
    PAIRING_STATUS_PENDING, PAIRING_STATUS_REJECTED, StrictJson, StrictValue,
};

#[cfg(unix)]
use crate::cli::PairArgs;
use crate::error::DaemonError;
#[cfg(unix)]
use crate::state;
#[cfg(unix)]
use crate::tls;

use serde::{Deserialize, Serialize};

/// Local daemon identity for one paired environment. Contains a long-term
/// credential, so the file and its directory are restricted to the owner.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    /// Normalized HTTPS origin of the Server this identity is bound to.
    pub server: String,
    pub environment_id: String,
    pub device_name: String,
    pub system_account: String,
    pub credential: String,
}

const MAX_INVITATION_BYTES: usize = 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const MAX_TRANSIENT_FAILURES: u32 = 20;

pub(crate) fn read_invitation() -> Result<String, DaemonError> {
    let stdin = std::io::stdin();
    let mut line = String::new();
    stdin
        .lock()
        .take(MAX_INVITATION_BYTES as u64 + 3)
        .read_line(&mut line)
        .map_err(|_| DaemonError::runtime("无法从标准输入读取配对邀请。"))?;
    while matches!(line.chars().last(), Some('\n' | '\r')) {
        line.pop();
    }
    if line.is_empty() {
        return Err(DaemonError::runtime(
            "标准输入未提供配对邀请。请通过标准输入传入邀请代码。",
        ));
    }
    if line.len() > MAX_INVITATION_BYTES {
        return Err(DaemonError::runtime("配对邀请输入过长。"));
    }
    Ok(line)
}

fn status_error(status: u16) -> DaemonError {
    match status {
        409 | 410 | 404 => {
            DaemonError::runtime("配对邀请无效、已过期或已被使用，未授予运行环境身份。")
        }
        500..=599 => DaemonError::runtime("中心服务暂时不可用，请稍后重试。"),
        _ => DaemonError::runtime(format!("配对失败（HTTP {status}）。")),
    }
}

fn request_error(context: &str) -> DaemonError {
    DaemonError::runtime(format!(
        "无法{context}。请确认服务器地址、HTTPS 证书主机名和 CA 证书有效。"
    ))
}

#[cfg(unix)]
pub async fn run_pair(args: PairArgs, state_dir: std::path::PathBuf) -> Result<(), DaemonError> {
    let invite = read_invitation()?;
    if state::identity_path(&state_dir).exists() {
        return Err(DaemonError::runtime(
            "状态目录已存在运行环境身份文件，不会覆盖。请先确认旧身份或改用新的 --state-dir。",
        ));
    }
    let origin = tls::normalize_server(&args.server).map_err(DaemonError::usage)?;
    let client = tls::http_client(&args.ca_cert).map_err(DaemonError::runtime)?;

    let identity = claim_identity(
        origin,
        client,
        invite,
        args.device_name,
        args.system_account,
    )
    .await?;
    state::save_identity(&state_dir, &identity).map_err(DaemonError::runtime)?;
    println!("已配对运行环境 {}。", identity.environment_id);
    Ok(())
}

pub(crate) async fn claim_identity(
    origin: String,
    client: reqwest::Client,
    invite: String,
    device_name: String,
    system_account: String,
) -> Result<Identity, DaemonError> {
    let claim_url = format!("{origin}{DAEMON_CLAIM_PATH}");
    let response = client
        .post(&claim_url)
        .json(&DaemonClaimRequest {
            invite,
            device_name,
            system_account,
        })
        .send()
        .await
        .map_err(|_| request_error("登记候选设备"))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(status_error(response.status().as_u16()));
    }
    let StrictJson(claimed): StrictJson<DaemonClaimResponse> = response
        .json()
        .await
        .map_err(|_| DaemonError::runtime("中心服务返回了无法识别的认领结果。"))?;
    if claimed.status != PAIRING_STATUS_CLAIMED || claimed.claim_credential.len() < 32 {
        return Err(DaemonError::runtime(
            "中心服务返回的认领凭证不完整，未授予运行环境身份。",
        ));
    }
    let claim_credential = claimed.claim_credential;
    println!("已登记候选设备，等待已登录用户在 Web 核对并确认…");

    let status_url = format!("{origin}{DAEMON_STATUS_PATH}");
    let complete_url = format!("{origin}{DAEMON_COMPLETE_PATH}");
    let mut transient_failures = 0u32;
    loop {
        let response = client
            .post(&status_url)
            .json(&DaemonClaimAuthRequest {
                claim_credential: claim_credential.clone(),
            })
            .send()
            .await;
        match response {
            Ok(response) if response.status() == reqwest::StatusCode::OK => {
                transient_failures = 0;
                let body: StrictValue = response
                    .json()
                    .await
                    .map_err(|_| DaemonError::runtime("中心服务返回了无法识别的配对状态。"))?;
                match body
                    .into_inner()
                    .get("status")
                    .and_then(|value| value.as_str())
                {
                    Some(PAIRING_STATUS_APPROVED) => break,
                    Some(PAIRING_STATUS_PENDING) | Some(PAIRING_STATUS_CLAIMED) => {}
                    Some(PAIRING_STATUS_REJECTED) => {
                        return Err(DaemonError::runtime(
                            "配对邀请已被拒绝，未授予运行环境身份。",
                        ));
                    }
                    Some(PAIRING_STATUS_EXPIRED) => {
                        return Err(DaemonError::runtime("配对邀请已过期，未授予运行环境身份。"));
                    }
                    Some(PAIRING_STATUS_CONSUMED) => {
                        return Err(DaemonError::runtime(
                            "配对邀请已被使用，未授予运行环境身份。",
                        ));
                    }
                    _ => {
                        return Err(DaemonError::runtime("中心服务返回了无法识别的配对状态。"));
                    }
                }
            }
            Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
                return Err(DaemonError::runtime(
                    "配对邀请无效或已被撤销，未授予运行环境身份。",
                ));
            }
            Ok(response) if response.status().is_server_error() => {
                transient_failures += 1;
                if transient_failures > MAX_TRANSIENT_FAILURES {
                    return Err(DaemonError::runtime("中心服务暂时不可用，配对未完成。"));
                }
            }
            Ok(response) => return Err(status_error(response.status().as_u16())),
            Err(_) => {
                transient_failures += 1;
                if transient_failures > MAX_TRANSIENT_FAILURES {
                    return Err(DaemonError::runtime("中心服务暂时不可达，配对未完成。"));
                }
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    // A lost completion response can still mean the Server issued an identity.
    let uncertain = || {
        DaemonError::runtime(
            "未能确认配对结果。请在 Web 检查是否已签发身份，如已签发请撤销后重新配对。",
        )
    };
    let response = client
        .post(&complete_url)
        .json(&DaemonClaimAuthRequest { claim_credential })
        .send()
        .await
        .map_err(|_| uncertain())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(status_error(response.status().as_u16()));
    }
    let StrictJson(completed): StrictJson<DaemonCompleteResponse> =
        response.json().await.map_err(|_| uncertain())?;
    if completed.environment_id.is_empty()
        || completed.device_name.is_empty()
        || completed.system_account.is_empty()
        || completed.credential.len() < 32
    {
        return Err(uncertain());
    }
    let identity = Identity {
        server: origin,
        environment_id: completed.environment_id,
        device_name: completed.device_name,
        system_account: completed.system_account,
        credential: completed.credential,
    };
    Ok(identity)
}
