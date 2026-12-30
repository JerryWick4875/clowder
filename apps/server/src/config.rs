use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

/// Arguments for local first-run initialization.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct InitArgs {
    pub database: PathBuf,
    pub username: String,
}

/// Raw serve options before environment fallback and validation.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ServeArgs {
    pub ticket_trial: bool,
    pub database: Option<PathBuf>,
    pub bind: Option<String>,
    pub port: Option<String>,
    pub http: bool,
    pub https_port: Option<String>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub web_dir: Option<PathBuf>,
    pub session_ttl_secs: Option<String>,
    pub pairing_ttl_secs: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HttpsConfig {
    pub port: u16,
    pub cert: PathBuf,
    pub key: PathBuf,
}

pub(crate) fn lan_address(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.is_loopback() || v4.is_private())
}

/// Validated runtime configuration for one or both listeners.
#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub ticket_trial: bool,
    pub database: PathBuf,
    pub bind: IpAddr,
    pub http_port: Option<u16>,
    pub https: Option<HttpsConfig>,
    pub web_dir: PathBuf,
    pub session_ttl: Duration,
    pub pairing_ttl: Duration,
}

pub const DEFAULT_DATABASE: &str = "clowder.db";
pub const DEFAULT_BIND: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8443;
pub const DEFAULT_WEB_DIR: &str = "apps/web/dist";
pub const DEFAULT_SESSION_TTL_SECS: u64 = 12 * 60 * 60;
pub const DEFAULT_PAIRING_TTL_SECS: u64 = 5 * 60;

#[derive(Debug)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

impl ServeArgs {
    pub fn resolve(self) -> Result<ServeConfig, ConfigError> {
        if self.ticket_trial && (self.http || self.database.is_none()) {
            return Err(ConfigError(
                "选票试用只能在独立 HTTPS 服务上运行，须指定 --database。".into(),
            ));
        }
        let database = self
            .database
            .or_else(|| env_path("CLOWDER_DATABASE"))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DATABASE));

        let bind_text = self
            .bind
            .or_else(|| env_string("CLOWDER_BIND"))
            .unwrap_or_else(|| DEFAULT_BIND.to_owned());
        let bind: IpAddr = match bind_text.parse() {
            Ok(ip) if !self.http || lan_address(ip) => ip,
            _ if self.http => {
                return Err(ConfigError(
                    "--http 仅允许回环或 RFC1918 私有 IPv4 地址，例如 127.0.0.1。".into(),
                ));
            }
            _ => {
                return Err(ConfigError(format!(
                    "监听地址无效：{bind_text}。请用 --bind 或 CLOWDER_BIND 指定 IP 地址，例如 127.0.0.1 或 0.0.0.0。"
                )));
            }
        };

        let port_text = self
            .port
            .or_else(|| env_string("CLOWDER_PORT"))
            .unwrap_or_else(|| if self.http { 8080 } else { DEFAULT_PORT }.to_string());
        let port: u16 = port_text.parse().map_err(|_| {
            ConfigError(format!(
                "监听端口无效：{port_text}。请用 --port 或 CLOWDER_PORT 指定 1-65535 的端口。"
            ))
        })?;

        let cert = self.cert.or_else(|| env_path("CLOWDER_TLS_CERT"));
        let key = self.key.or_else(|| env_path("CLOWDER_TLS_KEY"));
        let tls_port = match (self.http, self.https_port) {
            (false, None) => Some(port),
            (false, Some(_)) => {
                return Err(ConfigError("--https-port 只能与 --http 一起使用。".into()));
            }
            (true, None) => None,
            (true, Some(value)) => Some(
                value
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0 && *p != port)
                    .ok_or_else(|| {
                        ConfigError("--https-port 应在 1-65535 之间且与 HTTP 端口不同。".into())
                    })?,
            ),
        };
        let https = match (tls_port, cert, key) {
            (None, None, None) => None,
            (None, _, _) => {
                return Err(ConfigError(
                    "配置证书或私钥时请通过 --https-port 同时启用 HTTPS，或移除 --http。".into(),
                ));
            }
            (Some(port), Some(cert), Some(key)) => Some(HttpsConfig { port, cert, key }),
            _ => {
                return Err(ConfigError(
                    "缺少 HTTPS 证书或私钥。请用 --cert/--key 或 CLOWDER_TLS_CERT/CLOWDER_TLS_KEY 显式指定可读的 PEM 证书链和私钥文件；未配置可用证书时不会启动服务。"
                        .to_owned(),
                ));
            }
        };

        let web_dir = self
            .web_dir
            .or_else(|| env_path("CLOWDER_WEB_DIR"))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_WEB_DIR));

        let ttl_text = self
            .session_ttl_secs
            .or_else(|| env_string("CLOWDER_SESSION_TTL_SECS"))
            .unwrap_or_else(|| DEFAULT_SESSION_TTL_SECS.to_string());
        let ttl_secs: u64 = ttl_text.parse().map_err(|_| {
            ConfigError(format!(
                "登录有效期无效：{ttl_text}。请用 --session-ttl-secs 或 CLOWDER_SESSION_TTL_SECS 指定正整数秒数。"
            ))
        })?;
        if ttl_secs == 0 {
            return Err(ConfigError(
                "登录有效期必须大于 0 秒。请用 --session-ttl-secs 或 CLOWDER_SESSION_TTL_SECS 指定正整数秒数。"
                    .to_owned(),
            ));
        }

        let pairing_ttl_text = self
            .pairing_ttl_secs
            .or_else(|| env_string("CLOWDER_PAIRING_TTL_SECS"))
            .unwrap_or_else(|| DEFAULT_PAIRING_TTL_SECS.to_string());
        let pairing_ttl_secs: u64 = pairing_ttl_text.parse().map_err(|_| {
            ConfigError(format!(
                "配对邀请有效期无效：{pairing_ttl_text}。请用 --pairing-ttl-secs 或 CLOWDER_PAIRING_TTL_SECS 指定正整数秒数。"
            ))
        })?;
        if pairing_ttl_secs == 0 {
            return Err(ConfigError(
                "配对邀请有效期必须大于 0 秒。请用 --pairing-ttl-secs 或 CLOWDER_PAIRING_TTL_SECS 指定正整数秒数。"
                    .to_owned(),
            ));
        }

        Ok(ServeConfig {
            ticket_trial: self.ticket_trial,
            database,
            bind,
            http_port: self.http.then_some(port),
            https,
            web_dir,
            session_ttl: Duration::from_secs(ttl_secs),
            pairing_ttl: Duration::from_secs(pairing_ttl_secs),
        })
    }
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}
