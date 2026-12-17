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
    pub database: Option<PathBuf>,
    pub bind: Option<String>,
    pub port: Option<String>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub web_dir: Option<PathBuf>,
    pub session_ttl_secs: Option<String>,
    pub pairing_ttl_secs: Option<String>,
}

/// Validated runtime configuration for the HTTPS server.
#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub database: PathBuf,
    pub bind: IpAddr,
    pub port: u16,
    pub cert: PathBuf,
    pub key: PathBuf,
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
        let database = self
            .database
            .or_else(|| env_path("CLOWDER_DATABASE"))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DATABASE));

        let bind_text = self
            .bind
            .or_else(|| env_string("CLOWDER_BIND"))
            .unwrap_or_else(|| DEFAULT_BIND.to_owned());
        let bind: IpAddr = bind_text.parse().map_err(|_| {
            ConfigError(format!(
                "监听地址无效：{bind_text}。请用 --bind 或 CLOWDER_BIND 指定 IP 地址，例如 127.0.0.1 或 0.0.0.0。"
            ))
        })?;

        let port_text = self
            .port
            .or_else(|| env_string("CLOWDER_PORT"))
            .unwrap_or_else(|| DEFAULT_PORT.to_string());
        let port: u16 = port_text.parse().map_err(|_| {
            ConfigError(format!(
                "监听端口无效：{port_text}。请用 --port 或 CLOWDER_PORT 指定 1-65535 的端口。"
            ))
        })?;

        let cert = self.cert.or_else(|| env_path("CLOWDER_TLS_CERT"));
        let key = self.key.or_else(|| env_path("CLOWDER_TLS_KEY"));
        let (cert, key) = match (cert, key) {
            (Some(cert), Some(key)) => (cert, key),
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
            database,
            bind,
            port,
            cert,
            key,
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
