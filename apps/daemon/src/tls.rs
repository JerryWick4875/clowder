use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use url::Url;

/// Normalize and validate the Server URL. Only HTTPS origins without embedded
/// credentials, query strings, fragments or non-root paths are accepted.
pub fn normalize_server(raw: &str) -> Result<String, String> {
    let url =
        Url::parse(raw).map_err(|_| "服务器地址无效，请使用 https://主机:端口。".to_owned())?;
    if url.scheme() != "https" {
        return Err("服务器地址必须使用 https://；不会在明文连接上发送配对信息或凭据。".to_owned());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("服务器地址不能包含用户名或密码。".to_owned());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("服务器地址不能包含查询参数或片段；邀请和凭据不会写入 URL。".to_owned());
    }
    if url.path() != "/" && !url.path().is_empty() {
        return Err("服务器地址只接受 https://主机:端口 形式的源地址。".to_owned());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "服务器地址缺少主机名。".to_owned())?;
    if host.is_empty() {
        return Err("服务器地址缺少主机名。".to_owned());
    }
    Ok(url.origin().ascii_serialization())
}

fn load_roots(ca_cert: &Path) -> Result<rustls::RootCertStore, String> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(ca_cert)
        .map_err(|err| format!("无法读取 CA 证书 {}：{err}", ca_cert.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("无法解析 CA 证书 {}：{err}", ca_cert.display()))?;
    if certs.is_empty() {
        return Err(format!(
            "CA 证书 {} 中没有可用的 CERTIFICATE PEM 块。",
            ca_cert.display()
        ));
    }
    let mut roots = rustls::RootCertStore::empty();
    for cert in certs {
        roots
            .add(cert)
            .map_err(|_| format!("CA 证书 {} 无效。", ca_cert.display()))?;
    }
    Ok(roots)
}

/// Build a rustls client config that trusts only the configured CA and verifies
/// the server hostname from the request URL.
pub fn wss_client_config(ca_cert: &Path) -> Result<Arc<rustls::ClientConfig>, String> {
    let roots = load_roots(ca_cert)?;
    // Only `ring` is enabled in this build; its convenience provider is
    // deprecated because it lacks post-quantum support, so scope the allowance
    // to this single construction until a post-quantum provider is enabled.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "无法初始化 TLS 配置。".to_owned())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// HTTPS client that verifies the configured CA and hostname, never follows
/// redirects and never routes secrets through a proxy.
pub fn http_client(ca_cert: &Path) -> Result<reqwest::Client, String> {
    let pem = std::fs::read(ca_cert)
        .map_err(|err| format!("无法读取 CA 证书 {}：{err}", ca_cert.display()))?;
    let certificate = reqwest::Certificate::from_pem(&pem)
        .map_err(|_| format!("CA 证书 {} 格式无效。", ca_cert.display()))?;
    reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        // An explicit CA is the complete trust premise for pairing as well:
        // never add the platform or webpki built-in roots on top of it.
        .tls_built_in_root_certs(false)
        .add_root_certificate(certificate)
        .build()
        .map_err(|_| "无法初始化 HTTPS 客户端。".to_owned())
}
