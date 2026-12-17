use std::path::Path;

use axum_server::tls_rustls::RustlsConfig;

use crate::config::ConfigError;

/// Load an explicit PEM certificate chain and private key for rustls.
///
/// Errors name the path and the configuration flags so operators can fix them
/// without falling back to plaintext HTTP.
pub async fn load_tls_config(
    cert_path: &Path,
    key_path: &Path,
) -> Result<RustlsConfig, ConfigError> {
    let cert = std::fs::read(cert_path).map_err(|err| {
        ConfigError(format!(
            "无法读取 HTTPS 证书 {}：{err}。请通过 --cert 或 CLOWDER_TLS_CERT 指定可读的 PEM 证书链文件。",
            cert_path.display()
        ))
    })?;
    let key = std::fs::read(key_path).map_err(|err| {
        ConfigError(format!(
            "无法读取 HTTPS 私钥 {}：{err}。请通过 --key 或 CLOWDER_TLS_KEY 指定可读的 PEM 私钥文件。",
            key_path.display()
        ))
    })?;
    RustlsConfig::from_pem(cert, key).await.map_err(|err| {
        ConfigError(format!(
            "无法解析 HTTPS 证书或私钥（证书：{}，私钥：{}）：{err}。请确认提供有效的 PEM 证书链和单把未加密私钥，并通过 --cert/--key 或 CLOWDER_TLS_CERT/CLOWDER_TLS_KEY 配置。",
            cert_path.display(),
            key_path.display()
        ))
    })
}
