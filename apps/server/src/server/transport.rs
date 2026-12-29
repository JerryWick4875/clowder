use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, header};

use crate::config::lan_address;

/// Supplied by the listener's router, never by a request or proxy.
#[derive(Debug, Clone, Copy)]
pub enum Transport {
    Https,
    Lan {
        addr: SocketAddr,
        https_port: Option<u16>,
    },
}

impl Transport {
    pub(super) fn permits(self, request: &Request<Body>) -> bool {
        let Self::Lan { addr, .. } = self else {
            return true;
        };
        let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
            return false;
        };
        let headers = request.headers();
        let uri = request.uri();
        let authority = addr.to_string();
        let default_host = addr.ip().to_string();
        let valid_host =
            |host: &str| host == authority || (addr.port() == 80 && host == default_host);
        lan_address(peer.ip())
            && !headers.keys().any(|key| {
                matches!(key.as_str(), "forwarded" | "x-real-ip")
                    || key.as_str().starts_with("x-forwarded-")
            })
            && !headers.contains_key(header::AUTHORIZATION)
            && headers.get_all(header::HOST).iter().count() == 1
            && headers[header::HOST].to_str().is_ok_and(valid_host)
            && uri
                .authority()
                .is_none_or(|value| valid_host(value.as_str()))
            && uri.scheme_str().is_none_or(|scheme| scheme == "http")
            && headers.get_all(header::ORIGIN).iter().count() <= 1
            && headers.get_all(header::ORIGIN).iter().all(|value| {
                value
                    .to_str()
                    .ok()
                    .and_then(|origin| origin.strip_prefix("http://"))
                    .is_some_and(valid_host)
            })
            && (!uri.path().starts_with("/api/")
                || headers
                    .get_all("sec-fetch-site")
                    .iter()
                    .all(|site| site == "same-origin"))
    }

    pub(super) fn supports_pairing(self) -> bool {
        match self {
            Self::Https => true,
            Self::Lan { https_port, .. } => https_port.is_some(),
        }
    }

    pub(super) fn session_name(self) -> &'static str {
        match self {
            Self::Https => "clowder_session",
            Self::Lan { .. } => "clowder_lan_session",
        }
    }

    pub(super) fn session_hash(self, token: &str) -> [u8; 32] {
        match self {
            Self::Https => crate::auth::hash_token(token),
            // The NUL separator cannot occur in a Cookie header, even for legacy HTTPS logins.
            Self::Lan { .. } => crate::auth::hash_token(&format!("lan-web\0{token}")),
        }
    }

    pub(super) fn cookies(self, session: &str, csrf: &str, ttl: u64) -> [String; 2] {
        let (csrf_name, secure) = match self {
            Self::Https => ("clowder_csrf", "; Secure"),
            Self::Lan { .. } => ("clowder_lan_csrf", ""),
        };
        let expiry = if ttl == 0 {
            "; Expires=Thu, 01 Jan 1970 00:00:00 GMT"
        } else {
            ""
        };
        let attrs = format!("Path=/; Max-Age={ttl}{expiry}");
        [
            format!(
                "{}={session}; {attrs}; HttpOnly{secure}; SameSite=Strict",
                self.session_name()
            ),
            format!("{csrf_name}={csrf}; {attrs}{secure}; SameSite=Strict"),
        ]
    }
}
