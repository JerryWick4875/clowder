mod session_activity;
mod ticket;
mod transport;

pub(crate) use transport::Transport;

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRef, Path as AxumPath, State};
use axum::handler::Handler;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use axum_server::Handle;
use clowder_protocol::{
    CHAT_ACK_TYPE, CHAT_EVENT_ACK_TYPE, CHAT_EVENT_TYPE, CHAT_INTERACTION_ACK_TYPE,
    CHAT_STOP_ACK_TYPE, CHAT_STOP_TYPE, CHAT_SUBMIT_TYPE, CHAT_SYNC_BATCH_TYPE,
    CHAT_SYNC_DONE_TYPE, CHAT_SYNC_REQUEST_TYPE, ChatAck, ChatEventAck, ChatEventData,
    ChatEventFrame, ChatInteractionAck, ChatInteractionReply, ChatReference, ChatStop, ChatStopAck,
    ChatSubmit, ChatSyncBatch, ChatSyncDone, ChatSyncRequest, ChatSyncSessionCursor,
    ChatSyncSessionState, DAEMON_CAPABILITIES_HEADER, DAEMON_CAPABILITY_CHAT_REFERENCES,
    DAEMON_WS_MAX_MESSAGE_BYTES, DELEGATION_CALL_TYPE, DELEGATION_CANCEL_ACK_TYPE,
    DELEGATION_EVENT_TYPE, DELEGATION_SUBMIT_ACK_TYPE, DELEGATION_SYNC_BATCH_TYPE,
    DELEGATION_SYNC_DONE_TYPE, DELEGATION_TARGET_RESOLVE_TYPE, DelegationCall, DelegationCancelAck,
    DelegationEventFrame, DelegationSubmitAck, DelegationSyncBatch, DelegationSyncDone,
    DelegationTargetResolve, FILE_ACTION_READ, FILE_ACTION_TREE, FILE_REQUEST_TYPE,
    FILE_RESPONSE_TYPE, FILE_TREE_MAX_DEPTH, FileEnvelope, FileRequest, FileResponse,
    FileSessionBinding, GIT_ACTION_DIFF, GIT_ACTION_STATUS, GIT_REQUEST_TYPE, GIT_RESPONSE_TYPE,
    GitDiffScope, GitEnvelope, GitRequest, GitResponse, InteractionAnswerValue,
    InteractionDecision, InteractionKind, InteractionOutcome, MAX_CHAT_EVENT_TEXT_BYTES,
    MAX_CHAT_SYNC_SESSIONS, MAX_DELEGATION_HTTP_BODY_BYTES, PROTOCOL_VERSION, StopOutcome,
    StrictJson, StrictValue, TARGET_RESPONSE_TYPE, TargetResponse, canonical_chat_references,
    is_delegation_frame_type, is_valid_daemon_event_identity, is_valid_instance_id,
    parse_chat_references_json, parse_target_response_value, validate_chat_sync_batch,
    validate_chat_sync_done, validate_interaction_event, validate_interaction_reply,
    validate_relative_file_path, validate_target_capability_projection,
};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use rand::{RngCore, rngs::OsRng};
use serde_json::json;
use tokio::sync::{Semaphore, broadcast};

use crate::auth::{self, MAX_PASSWORD_BYTES, constant_time_eq, is_valid_username};
use crate::config::{ConfigError, ServeConfig};
use crate::db::{
    AppendChatEventResult, CHAT_EVENTS_DEFAULT_LIMIT, CHAT_EVENTS_MAX_LIMIT, ChatEventCursor,
    ChatEventPage, LoginSession, Store, StoreError,
};
use crate::error::CliError;
use crate::limiter::{LoginRateLimiter, RateLimitDecision, RateLimiter};
use crate::pairing;
use crate::presence::{EnvironmentEvent, Presence};
use crate::targets::{
    ChatOutbound, DelegationCancelOutbound, DelegationSubmitOutbound, FileOutbound, GitOutbound,
    InteractionOutbound, SessionCapabilityUpdate, StopOutbound, TargetBroker, TargetCancelOutbound,
    TargetError, TargetOutbound, classify_target_error,
};
use crate::tls;
use crate::web::{self, WebState};

const LOGIN_BODY_LIMIT: usize = 8 * 1024;
const SEND_CHAT_BODY_LIMIT: usize = 80 * 1024;
const RATE_LIMIT_ATTEMPTS: u32 = 5;
const RATE_LIMIT_WINDOW_SECS: u64 = 60;
const RATE_LIMIT_MAX_ENTRIES: usize = 1024;
const WS_MAX_MESSAGE_BYTES: usize = 64 * 1024;
const WS_SESSION_POLL_INTERVAL: Duration = Duration::from_millis(200);
const WS_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);
const WS_LIVENESS_TIMEOUT: Duration = Duration::from_millis(3000);
const WS_OUTBOUND_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CHAT_TEXT_BYTES: usize = 6000;
const MAX_CHAT_ID_CHARS: usize = 200;
const DEVICE_CODE_TTL_SECS: i64 = 300;
const DEVICE_CREATE_LIMIT: u32 = 30;
const DEVICE_POLL_LIMIT: u32 = 120;
const DEVICE_CANCEL_LIMIT: u32 = 30;
const DEVICE_RATE_WINDOW_SECS: u64 = 60;
const DEVICE_RATE_MAX_ENTRIES: usize = 1024;
const DEVICE_SECRET_MAX_ENTRIES: usize = 1000;

#[derive(Clone)]
pub struct AppState {
    pub web: WebState,
    pub store: Arc<Store>,
    pub session_ttl_secs: u64,
    pub pairing_ttl_secs: u64,
    pub limiter: Arc<LoginRateLimiter>,
    pub token_create_limiter: Arc<RateLimiter<i64>>,
    pub token_revoke_limiter: Arc<RateLimiter<i64>>,
    pub token_validation_limiter: Arc<RateLimiter<IpAddr>>,
    pub device_create_limiter: Arc<RateLimiter<IpAddr>>,
    pub device_poll_limiter: Arc<RateLimiter<IpAddr>>,
    pub device_cancel_limiter: Arc<RateLimiter<IpAddr>>,
    pub device_secrets: Arc<Mutex<HashMap<[u8; 32], DeviceSecretEntry>>>,
    pub device_flow_gate: Arc<Mutex<()>>,
    pub dummy_hash: Arc<String>,
    pub hash_semaphore: Arc<Semaphore>,
    pub revocations: broadcast::Sender<i64>,
    pub presence: Arc<Presence>,
    pub targets: Arc<TargetBroker>,
    pub chat_events: broadcast::Sender<ChatBroadcast>,
    pub delegation_updates: broadcast::Sender<String>,
    pub delegation_handles: Arc<crate::delegation::DelegationHandleManager>,
    pub chat_stop_handoffs: Arc<crate::delegation::ChatStopTimeoutHandoffs>,
    pub chat_attempts: Arc<ChatAttemptTracker>,
}

#[derive(Clone)]
pub struct DeviceSecretEntry {
    pub secret: String,
    pub expires_at: i64,
}

fn cleanup_device_secrets(state: &AppState, now: i64) {
    if let Ok(mut secrets) = state.device_secrets.lock() {
        secrets.retain(|_, entry| entry.expires_at > now);
    }
}

#[derive(Default)]
pub struct ChatAttemptTracker {
    active: std::sync::Mutex<HashSet<String>>,
}

impl ChatAttemptTracker {
    pub fn register(&self, attempt_id: &str) {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(attempt_id.to_owned());
    }

    pub fn finish(&self, attempt_id: &str) {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(attempt_id);
    }

    pub fn is_active(&self, attempt_id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(attempt_id)
    }
}

#[derive(Clone)]
pub struct ChatBroadcast {
    pub account_id: i64,
    pub session_id: String,
    pub request_id: String,
    pub seq: i64,
    pub kind: String,
    pub payload: String,
}

#[derive(Clone, Debug)]
pub struct BrowserAuth {
    pub(crate) transport: Transport,
    pub session_id: i64,
    pub csrf_token: String,
}

#[derive(Clone, Debug)]
pub struct BearerAuth {
    pub token_id: String,
    pub effective_scope: std::collections::BTreeSet<crate::token::Capability>,
}

#[derive(Clone, Debug)]
pub enum AuthMethod {
    Browser(BrowserAuth),
    Bearer(BearerAuth),
}

#[derive(Clone, Debug)]
pub struct AuthContext {
    pub account_id: i64,
    pub username: String,
    pub method: AuthMethod,
}

impl AuthContext {
    pub(crate) fn browser(&self) -> Option<&BrowserAuth> {
        match &self.method {
            AuthMethod::Browser(browser) => Some(browser),
            AuthMethod::Bearer(_) => None,
        }
    }

    pub(crate) fn bearer(&self) -> Option<&BearerAuth> {
        match &self.method {
            AuthMethod::Bearer(bearer) => Some(bearer),
            AuthMethod::Browser(_) => None,
        }
    }

    fn control_authorization(
        &self,
        required: crate::token::Capability,
    ) -> Option<crate::db::BearerControlAuth<'_>> {
        self.control_authorizations(&[required])
    }

    fn control_authorizations(
        &self,
        capabilities: &[crate::token::Capability],
    ) -> Option<crate::db::BearerControlAuth<'_>> {
        self.bearer().map(|bearer| crate::db::BearerControlAuth {
            token_id: bearer.token_id.as_str(),
            capabilities: capabilities.to_vec(),
        })
    }
}

impl FromRef<AppState> for WebState {
    fn from_ref(state: &AppState) -> Self {
        state.web.clone()
    }
}

pub fn build_router(state: AppState) -> Router {
    router_for(state, Transport::Https)
}

fn router_for(state: AppState, transport: Transport) -> Router {
    Router::new()
        .route("/api/auth/login", post(login))
        .route("/api/auth/session", get(current_session))
        .route("/api/auth/logout", post(logout))
        .route("/api/github/ticket", post(ticket::preview))
        .route("/api/github/candidate", post(ticket::candidate::handle))
        .route("/api/github/binding", post(ticket::binding::handle))
        .route("/api/github/commit", post(ticket::check::handle))
        .route("/api/github/push", post(ticket::check::handle))
        .route("/api/github/handoff", post(ticket::check::handle))
        .route("/api/github/draft", post(ticket::check::handle))
        .route(
            "/api/github/publication",
            post(ticket::check::handle).layer(DefaultBodyLimit::max(14 * 1024 * 1024)),
        )
        .route("/api/github/review", post(ticket::check::handle))
        .route("/api/github/check", post(ticket::check::handle))
        .route(
            "/api/github/proof",
            post(ticket::proof::handle).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/tokens",
            get(list_external_tokens).post(create_external_token),
        )
        .route("/api/tokens/{id}/revoke", post(revoke_external_token))
        .route("/api/capabilities", get(list_capabilities))
        .route(
            "/api/device/flow",
            get(device_flow_details).post(create_device_flow),
        )
        .route("/api/device/flow/poll", post(poll_device_flow))
        .route("/api/device/flow/cancel", post(cancel_device_flow))
        .route("/api/device/flow/confirm", post(confirm_device_flow))
        .route("/api/pairing", get(list_pairing_invitations))
        .route("/api/pairing/invitations", post(create_pairing_invitation))
        .route(
            "/api/pairing/{id}/approve",
            post(approve_pairing_invitation),
        )
        .route("/api/pairing/{id}/reject", post(reject_pairing_invitation))
        .route("/api/environments", get(list_environments))
        .route("/api/environments/{id}/revoke", post(revoke_environment))
        .route(
            "/api/environments/{id}/schedulability",
            get(environment_schedulability),
        )
        .route(
            "/api/environments/{id}/instances",
            get(list_environment_instances),
        )
        .route(
            "/api/environments/{id}/target/check",
            post(check_target_directory),
        )
        .route("/api/bots", get(list_bots).post(create_bot))
        .route("/api/bots/{id}/sessions", get(list_bot_sessions))
        .route("/api/bots/{id}/memory/check", post(check_bot_memory))
        .route("/api/bots/{id}/memory", post(set_bot_memory))
        .route("/api/bots/{id}/reminder", post(set_bot_reminder))
        .route("/api/bots/{id}/disable", post(disable_bot))
        .route("/api/bots/{id}/enable", post(enable_bot))
        .route(
            "/api/bots/{id}",
            get(get_bot).patch(update_bot).delete(delete_bot),
        )
        .route(
            "/api/sessions",
            get(list_chat_sessions)
                .post(send_chat.layer(DefaultBodyLimit::max(SEND_CHAT_BODY_LIMIT))),
        )
        .route("/api/session-activity", get(session_activity::list))
        .route(
            "/api/sessions/{id}/pinned",
            post(set_session_pinned).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/sessions/{id}/archived",
            post(set_session_archived).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/sessions/{id}/title",
            post(set_session_title).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/sessions/{id}/interactions/{interaction_id}/check",
            post(session_activity::check).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/api/sessions/{id}", get(get_chat_session))
        .route("/api/requests/{id}", get(get_chat_request_state))
        .route("/api/sessions/{id}/events", get(get_chat_session_events))
        .route(
            "/api/sessions/{id}/delegations",
            get(crate::delegation::get_session_delegations_http),
        )
        .route("/api/sessions/{id}/files/tree", get(get_session_file_tree))
        .route("/api/sessions/{id}/files/read", get(get_session_file_read))
        .route("/api/sessions/{id}/git/status", get(get_session_git_status))
        .route("/api/sessions/{id}/git/diff", get(get_session_git_diff))
        .route(
            "/api/sessions/{id}/stop",
            post(stop_chat).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/sessions/{id}/interactions/{interaction_id}/reply",
            post(reply_chat_interaction).layer(DefaultBodyLimit::max(
                6 * clowder_protocol::MAX_INTERACTION_ANSWER_BYTES + 4096,
            )),
        )
        .route(
            "/api/delegations/target/resolve",
            post(
                crate::delegation::resolve_delegation_target_http
                    .layer(DefaultBodyLimit::max(MAX_DELEGATION_HTTP_BODY_BYTES + 4096)),
            ),
        )
        .route(
            "/api/delegations",
            post(
                crate::delegation::create_delegation_http
                    .layer(DefaultBodyLimit::max(MAX_DELEGATION_HTTP_BODY_BYTES + 4096)),
            ),
        )
        .route(
            "/api/delegations/lookup",
            post(crate::delegation::lookup_delegation_http),
        )
        .route(
            "/api/delegations/{id}/takeover",
            post(crate::delegation::takeover_delegation_http).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/delegations/{id}/cancel",
            post(crate::delegation::cancel_delegation_http).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/api/delegations/{id}/supplements",
            post(
                crate::delegation::enqueue_delegation_supplement_http
                    .layer(DefaultBodyLimit::disable()),
            ),
        )
        .route(
            "/api/delegations/{id}",
            get(crate::delegation::get_delegation_http),
        )
        .route(
            "/api/delegations/{id}/events",
            get(crate::delegation::get_delegation_events_http),
        )
        .route(
            "/api/delegations/{id}/tree",
            get(crate::delegation::get_delegation_tree_http),
        )
        .route("/api/daemon/pairing/claim", post(daemon_claim))
        .route("/api/daemon/pairing/status", post(daemon_status))
        .route("/api/daemon/pairing/complete", post(daemon_complete))
        .route("/api/daemon/ws", get(daemon_websocket))
        .route("/api/ws", get(websocket))
        .fallback(static_or_api_fallback)
        .layer(middleware::from_fn_with_state(state.clone(), api_guard))
        .layer(DefaultBodyLimit::max(LOGIN_BODY_LIMIT))
        .layer(middleware::from_fn(security_headers))
        .layer(Extension(transport))
        .with_state(state)
}

/// Check the listener policy before the default-deny API authentication guard.
async fn api_guard(
    State(state): State<AppState>,
    Extension(transport): Extension<Transport>,
    mut request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if let Transport::Lan { https_port, .. } = transport {
        if !transport.permits(&request) {
            return error_response(StatusCode::FORBIDDEN, "forbidden");
        }
        if path == "/api/lan-web" && request.method() == axum::http::Method::GET {
            return Json(json!({"http":true, "https_port":https_port})).into_response();
        }
        // Only browser routes are available over cleartext. Keep this check
        // ahead of daemon, device and bearer authentication.
        if let Some(api) = path.strip_prefix("/api/") {
            match api.split('/').next() {
                Some(
                    "auth" | "ws" | "environments" | "bots" | "sessions" | "requests"
                    | "session-activity" | "delegations",
                ) => {}
                Some("pairing") if transport.supports_pairing() => {}
                _ => return error_response(StatusCode::FORBIDDEN, "forbidden"),
            }
        }
    }
    let is_api = path == "/api" || path.starts_with("/api/");
    let is_daemon_api = path == "/api/daemon" || path.starts_with("/api/daemon/");
    if is_daemon_api {
        if path != "/api/daemon/ws" && request.headers().contains_key(header::AUTHORIZATION) {
            return error_response(StatusCode::FORBIDDEN, "forbidden");
        }
        return next.run(request).await;
    }
    let public_device = request.method() == axum::http::Method::POST
        && matches!(
            path,
            "/api/device/flow" | "/api/device/flow/poll" | "/api/device/flow/cancel"
        );
    if !is_api || path == "/api/auth/login" || public_device {
        return next.run(request).await;
    }
    if request.headers().contains_key(header::AUTHORIZATION) {
        let Some(peer) = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|connect_info| connect_info.0.ip())
        else {
            tracing::error!("external token peer address unavailable");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        };
        if let RateLimitDecision::Limited { retry_after_secs } =
            state.token_validation_limiter.try_acquire(peer)
        {
            return rate_limited(retry_after_secs);
        }
        if request.headers().contains_key(header::COOKIE) {
            return error_response(StatusCode::UNAUTHORIZED, "bearer_cookie_conflict");
        }
        let bearer = match bearer_from_headers(&state, request.headers()) {
            Ok(BearerLookupResult::Authenticated(context)) => context,
            Ok(BearerLookupResult::Unauthenticated) => {
                return error_response(StatusCode::UNAUTHORIZED, "unauthenticated");
            }
            Err(_) => {
                tracing::error!("external token lookup failed");
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
            }
        };
        let required = if request.method() == axum::http::Method::POST
            && request.uri().path() == "/api/delegations/target/resolve"
        {
            Some(crate::token::Capability::Delegation)
        } else {
            crate::token::required_capability(request.method().as_str(), request.uri().path())
        };
        let Some(required) = required else {
            return error_response(StatusCode::FORBIDDEN, "forbidden");
        };
        if !bearer.effective_scope.contains(&required) {
            return error_response(StatusCode::FORBIDDEN, "forbidden");
        }
        request.extensions_mut().insert(AuthContext {
            account_id: bearer.account_id,
            username: bearer.username,
            method: AuthMethod::Bearer(BearerAuth {
                token_id: bearer.token_id,
                effective_scope: bearer.effective_scope,
            }),
        });
        return next.run(request).await;
    }
    match session_from_headers(&state, request.headers(), transport) {
        Ok(Some(context)) => {
            request.extensions_mut().insert(context);
            next.run(request).await
        }
        Ok(None) => error_response(StatusCode::UNAUTHORIZED, "unauthenticated"),
        Err(_) => {
            tracing::error!("session lookup failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

struct BearerLookup {
    account_id: i64,
    username: String,
    token_id: String,
    effective_scope: std::collections::BTreeSet<crate::token::Capability>,
}

enum BearerLookupResult {
    Authenticated(BearerLookup),
    Unauthenticated,
}

fn bearer_from_headers(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<BearerLookupResult, StoreError> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return Ok(BearerLookupResult::Unauthenticated);
    };
    if values.next().is_some() {
        return Ok(BearerLookupResult::Unauthenticated);
    }
    let Ok(value) = value.to_str() else {
        return Ok(BearerLookupResult::Unauthenticated);
    };
    let Some((scheme, token)) = value.split_once(' ') else {
        return Ok(BearerLookupResult::Unauthenticated);
    };
    if !scheme.eq_ignore_ascii_case("bearer")
        || !(32..=256).contains(&token.len())
        || !token.starts_with("clw_token_")
    {
        return Ok(BearerLookupResult::Unauthenticated);
    }
    let token_hash = auth::hash_token(token);
    let Some(found) = state
        .store
        .find_external_token(&token_hash, auth::now_unix_secs())?
    else {
        return Ok(BearerLookupResult::Unauthenticated);
    };
    Ok(BearerLookupResult::Authenticated(BearerLookup {
        account_id: found.token.account_id,
        username: found.username,
        token_id: found.token.id,
        effective_scope: found.effective_scope,
    }))
}

fn session_from_headers(
    state: &AppState,
    headers: &HeaderMap,
    transport: Transport,
) -> Result<Option<AuthContext>, StoreError> {
    let Some(token) = cookie_value(headers, transport.session_name()) else {
        return Ok(None);
    };
    if token.len() < 32 || token.len() > 256 {
        return Ok(None);
    }
    let token_hash = transport.session_hash(token);
    let now = auth::now_unix_secs();
    let session = state.store.find_login_session(&token_hash, now)?;
    Ok(session.map(|session| auth_context_from(session, transport)))
}

fn auth_context_from(session: LoginSession, transport: Transport) -> AuthContext {
    AuthContext {
        account_id: session.account_id,
        username: session.username,
        method: AuthMethod::Browser(BrowserAuth {
            transport,
            session_id: session.id,
            csrf_token: session.csrf_token,
        }),
    }
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let prefix = format!("{name}=");
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|part| part.trim().strip_prefix(&prefix))
        .next()
}

#[derive(serde::Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

fn sqlite_extended_code(error: &StoreError) -> Option<i32> {
    match error {
        StoreError::Sqlite(error) => error
            .sqlite_error()
            .map(|failure| failure.extended_code.get()),
        _ => None,
    }
}

async fn login(
    trial: Option<Extension<Arc<ticket::Trial>>>,
    Extension(transport): Extension<Transport>,
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Json(StrictJson(payload)): Json<StrictJson<LoginRequest>>,
) -> Response {
    if !same_origin(transport, &headers, &uri) {
        return error_response(StatusCode::FORBIDDEN, "cross_origin");
    }

    let ip = peer.ip();
    if let RateLimitDecision::Limited { retry_after_secs } = state.limiter.try_acquire(ip) {
        tracing::warn!("login rate limited");
        return rate_limited(retry_after_secs);
    }

    if !is_valid_username(&payload.username) || payload.password.len() > MAX_PASSWORD_BYTES {
        consume_dummy_hash(&state).await;
        tracing::warn!("login failed");
        return error_response(StatusCode::UNAUTHORIZED, "invalid_credentials");
    }

    let account = match state.store.find_account(&payload.username) {
        Ok(account) => account,
        Err(error) => {
            tracing::error!(
                sqlite_extended_code = sqlite_extended_code(&error),
                "login account lookup failed"
            );
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    };

    let hash = account
        .as_ref()
        .map(|account| account.password_hash.clone())
        .unwrap_or_else(|| state.dummy_hash.as_ref().clone());
    let password = payload.password;
    let Ok(permit) = state.hash_semaphore.clone().try_acquire_owned() else {
        return rate_limited(1);
    };
    let verified = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        auth::verify_password(&password, &hash)
    })
    .await
    .unwrap_or(false);
    if !verified {
        tracing::warn!("login failed");
        return error_response(StatusCode::UNAUTHORIZED, "invalid_credentials");
    }

    let Some(account) = account else {
        tracing::warn!("login failed");
        return error_response(StatusCode::UNAUTHORIZED, "invalid_credentials");
    };
    state.limiter.reset(ip);

    let now = auth::now_unix_secs();
    let _ = state.store.purge_expired_login_sessions(now);
    let session_token = auth::generate_token();
    let token_hash = transport.session_hash(&session_token);
    let csrf_token = auth::generate_token();
    let ttl = i64::try_from(state.session_ttl_secs).unwrap_or(i64::MAX);
    let expires_at = now.saturating_add(ttl);
    if let Err(error) =
        state
            .store
            .create_login_session(account.id, &token_hash, &csrf_token, now, expires_at)
    {
        tracing::error!(
            sqlite_extended_code = sqlite_extended_code(&error),
            "login session creation failed"
        );
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
    }
    tracing::info!(account_id = account.id, "login succeeded");

    let mut response = Json(json!({
        "account": ticket::account(account.id, &account.username, trial),
        "csrf_token": csrf_token,
    }))
    .into_response();
    let headers = response.headers_mut();
    for cookie in transport.cookies(&session_token, &csrf_token, state.session_ttl_secs) {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            headers.append(header::SET_COOKIE, value);
        }
    }
    response
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceFlowCreateRequest {
    client_name: String,
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceCodeRequest {
    device_code: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceConfirmRequest {
    user_code: String,
    decision: String,
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

fn invalid_json<T>(payload: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    payload
        .map(|Json(value)| value)
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "invalid_request"))
}

fn parse_device_scope(
    scopes: Option<Vec<String>>,
) -> Result<std::collections::BTreeSet<crate::token::Capability>, &'static str> {
    let names = scopes.unwrap_or_else(|| vec!["read_targets".to_owned()]);
    if names.is_empty() || names.len() > crate::token::MAX_TOKEN_SCOPES {
        return Err("invalid_scope");
    }
    let mut result = std::collections::BTreeSet::new();
    for name in names {
        let Some(scope) = crate::token::Capability::implemented(&name) else {
            return Err("invalid_scope");
        };
        if !result.insert(scope) {
            return Err("invalid_scope");
        }
    }
    Ok(result)
}

fn device_code_hash(value: &str) -> Option<[u8; 32]> {
    if value.len() < 16
        || value.len() > 256
        || !value.starts_with("clw_device_")
        || value.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(auth::hash_token(value))
}

fn normalize_user_code(value: &str) -> Option<String> {
    let normalized = value.trim().to_ascii_uppercase();
    let bytes = normalized.as_bytes();
    if bytes.len() != 9 || bytes[4] != b'-' {
        return None;
    }
    if bytes[..4]
        .iter()
        .chain(bytes[5..].iter())
        .all(|byte| b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(byte))
    {
        Some(normalized)
    } else {
        None
    }
}

fn generate_user_code() -> String {
    let alphabet = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let mut output = String::with_capacity(9);
    for index in 0..8 {
        output.push(alphabet[(bytes[index] & 0x1f) as usize] as char);
        if index == 3 {
            output.push('-');
        }
    }
    output
}

fn device_rate_limit(limiter: &RateLimiter<IpAddr>, peer: IpAddr) -> Result<(), Response> {
    check_token_rate_limit(limiter, peer)
}

async fn create_device_flow(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    payload: Result<Json<DeviceFlowCreateRequest>, JsonRejection>,
) -> Response {
    if let Err(response) = device_rate_limit(&state.device_create_limiter, peer.ip()) {
        return response;
    }
    let Ok(payload) = invalid_json(payload) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if !crate::token::valid_token_name(&payload.client_name) {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_client");
    }
    let scope = match parse_device_scope(payload.scopes) {
        Ok(scope) => scope,
        Err(code) => return error_response(StatusCode::UNPROCESSABLE_ENTITY, code),
    };
    let now = auth::now_unix_secs();
    let expires_at = now.saturating_add(DEVICE_CODE_TTL_SECS);
    for _ in 0..3 {
        let code = format!("clw_device_{}", auth::generate_token());
        let user_code = generate_user_code();
        let hash = auth::hash_token(&code);
        match state.store.create_device_code(
            &hash,
            &user_code,
            &payload.client_name,
            &scope,
            now,
            expires_at,
        ) {
            Ok(()) => {
                return Json(json!({
                    "device_code": code,
                    "user_code": user_code,
                    "verification_uri": "/device/confirm",
                    "expires_at": expires_at,
                    "interval": 2,
                    "client_name": payload.client_name,
                    "scopes": scope.iter().map(|scope| scope.as_str()).collect::<Vec<_>>(),
                }))
                .into_response();
            }
            Err(crate::db::StoreError::DeviceCodeLimitReached) => {
                return rate_limited(DEVICE_RATE_WINDOW_SECS);
            }
            Err(crate::db::StoreError::Sqlite(rusqlite::Error::SqliteFailure(_, _))) => continue,
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        }
    }
    error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
}

async fn device_flow_details(State(state): State<AppState>, uri: Uri) -> Response {
    let Some(user_code) = uri
        .query()
        .and_then(|query| {
            query
                .split('&')
                .find_map(|part| part.strip_prefix("user_code="))
        })
        .and_then(normalize_user_code)
    else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_user_code");
    };
    match state.store.find_device_code_by_user_code(&user_code) {
        Ok(Some(details)) => {
            let status = if matches!(details.status.as_str(), "pending" | "approved")
                && details.expires_at <= auth::now_unix_secs()
            {
                "expired"
            } else {
                details.status.as_str()
            };
            Json(json!({
                "user_code": user_code,
                "client_name": details.client_name,
                "scopes": details.requested_scope.iter().map(|scope| scope.as_str()).collect::<Vec<_>>(),
                "expires_at": details.expires_at,
                "status": status,
            }))
            .into_response()
        }
        Ok(None) => error_response(StatusCode::NOT_FOUND, "device_code_not_found"),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

async fn poll_device_flow(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    payload: Result<Json<DeviceCodeRequest>, JsonRejection>,
) -> Response {
    if let Err(response) = device_rate_limit(&state.device_poll_limiter, peer.ip()) {
        return response;
    }
    let Ok(payload) = invalid_json(payload) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let Some(hash) = device_code_hash(&payload.device_code) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_device_code");
    };
    let _gate = state
        .device_flow_gate
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = auth::now_unix_secs();
    cleanup_device_secrets(&state, now);
    match state.store.poll_device_code(&hash, now) {
        Ok(crate::db::DevicePoll::Pending) => Json(json!({"status":"pending"})).into_response(),
        Ok(crate::db::DevicePoll::Authorized { token_id, .. }) => {
            let secret = state
                .device_secrets
                .lock()
                .ok()
                .and_then(|mut values| values.remove(&hash));
            let Some(secret) = secret else {
                return error_response(StatusCode::CONFLICT, "device_code_unavailable");
            };
            Json(json!({"status":"authorized", "token_id": token_id, "secret": secret.secret}))
                .into_response()
        }
        Ok(crate::db::DevicePoll::Rejected(status)) => {
            Json(json!({"status": status})).into_response()
        }
        Err(crate::db::StoreError::InvitationNotFound) => {
            error_response(StatusCode::NOT_FOUND, "device_code_not_found")
        }
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

async fn cancel_device_flow(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    payload: Result<Json<DeviceCodeRequest>, JsonRejection>,
) -> Response {
    if let Err(response) = device_rate_limit(&state.device_cancel_limiter, peer.ip()) {
        return response;
    }
    let Ok(payload) = invalid_json(payload) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let Some(hash) = device_code_hash(&payload.device_code) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_device_code");
    };
    let _gate = state
        .device_flow_gate
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match state.store.cancel_device_code(&hash, auth::now_unix_secs()) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(crate::db::StoreError::InvitationExpired) => {
            error_response(StatusCode::CONFLICT, "device_code_expired")
        }
        Err(crate::db::StoreError::InvitationUnavailable) => {
            error_response(StatusCode::CONFLICT, "device_code_unavailable")
        }
        Err(crate::db::StoreError::InvitationNotFound) => {
            error_response(StatusCode::NOT_FOUND, "device_code_not_found")
        }
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

async fn confirm_device_flow(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<DeviceConfirmRequest>, JsonRejection>,
) -> Response {
    if context.browser().is_none() {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    if let Err(response) = check_token_rate_limit(&state.token_create_limiter, context.account_id) {
        return response;
    }
    let Ok(payload) = invalid_json(payload) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let Some(user_code) = normalize_user_code(&payload.user_code) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_user_code");
    };
    let approve = match payload.decision.as_str() {
        "approve" | "approved" => true,
        "deny" | "denied" | "reject" => false,
        _ => return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_decision"),
    };
    let Some(details) = (match state.store.find_device_code_by_user_code(&user_code) {
        Ok(details) => details,
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }) else {
        return error_response(StatusCode::NOT_FOUND, "device_code_not_found");
    };
    let scope = match payload.scopes {
        Some(scopes) => match parse_device_scope(Some(scopes)) {
            Ok(scope) => scope,
            Err(code) => return error_response(StatusCode::UNPROCESSABLE_ENTITY, code),
        },
        None => details.requested_scope.clone(),
    };
    let _gate = state
        .device_flow_gate
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = auth::now_unix_secs();
    cleanup_device_secrets(&state, now);
    let Some(current) = (match state.store.find_device_code_by_user_code(&user_code) {
        Ok(details) => details,
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }) else {
        return error_response(StatusCode::NOT_FOUND, "device_code_not_found");
    };
    if current.status == "expired" {
        return error_response(StatusCode::CONFLICT, "device_code_expired");
    }
    if current.status != "pending" {
        return error_response(StatusCode::CONFLICT, "device_code_unavailable");
    }
    if current.expires_at <= now {
        let result = state
            .store
            .confirm_device_code(crate::db::DeviceConfirmation {
                code_hash: &current.code_hash,
                account_id: context.account_id,
                approve: false,
                token_id: None,
                token_hash: None,
                token_name: &current.client_name,
                scope: &scope,
                now,
            });
        return match result {
            Err(crate::db::StoreError::InvitationExpired) => {
                error_response(StatusCode::CONFLICT, "device_code_expired")
            }
            _ => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
    }
    let (token_id, token_hash) = if approve {
        let mut secrets = state
            .device_secrets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if secrets.len() >= DEVICE_SECRET_MAX_ENTRIES {
            return rate_limited(DEVICE_RATE_WINDOW_SECS);
        }
        let secret = crate::token::generate_token_secret();
        let hash = auth::hash_token(&secret);
        secrets.insert(
            current.code_hash,
            DeviceSecretEntry {
                secret: secret.clone(),
                expires_at: current.expires_at,
            },
        );
        (Some(crate::token::generate_token_id()), Some(hash))
    } else {
        (None, None)
    };
    let result = state
        .store
        .confirm_device_code(crate::db::DeviceConfirmation {
            code_hash: &current.code_hash,
            account_id: context.account_id,
            approve,
            token_id: token_id.as_deref(),
            token_hash: token_hash.as_ref(),
            token_name: &current.client_name,
            scope: &scope,
            now,
        });
    match result {
        Ok(status) => Json(json!({"status": status})).into_response(),
        Err(error) => {
            if token_hash.is_some()
                && let Ok(mut secrets) = state.device_secrets.lock()
            {
                secrets.remove(&current.code_hash);
            }
            match error {
                crate::db::StoreError::InvitationNotFound => {
                    error_response(StatusCode::NOT_FOUND, "device_code_not_found")
                }
                crate::db::StoreError::InvitationExpired => {
                    error_response(StatusCode::CONFLICT, "device_code_expired")
                }
                crate::db::StoreError::InvitationUnavailable => {
                    error_response(StatusCode::CONFLICT, "device_code_unavailable")
                }
                crate::db::StoreError::TokenScopeExceeded => {
                    error_response(StatusCode::FORBIDDEN, "forbidden")
                }
                crate::db::StoreError::TokenLimitReached => {
                    error_response(StatusCode::CONFLICT, "token_limit_reached")
                }
                _ => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
            }
        }
    }
}

async fn consume_dummy_hash(state: &AppState) {
    let Ok(permit) = state.hash_semaphore.clone().try_acquire_owned() else {
        return;
    };
    let hash = state.dummy_hash.as_ref().clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _ = auth::verify_password("dummy-password", &hash);
    })
    .await;
}

async fn current_session(
    Extension(context): Extension<AuthContext>,
    trial: Option<Extension<Arc<ticket::Trial>>>,
) -> Response {
    let Some(browser) = context.browser() else {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    };
    Json(json!({
        "account": ticket::account(context.account_id, &context.username, trial),
        "csrf_token": browser.csrf_token,
    }))
    .into_response()
}

async fn logout(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let Some(browser) = context.browser() else {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    };
    if !same_origin(browser.transport, &headers, &uri) {
        return error_response(StatusCode::FORBIDDEN, "cross_origin");
    }
    let provided = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), browser.csrf_token.as_bytes()) {
        return error_response(StatusCode::FORBIDDEN, "invalid_csrf");
    }
    if state
        .store
        .revoke_login_session(browser.session_id)
        .is_err()
    {
        tracing::error!("logout revoke failed");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
    }
    let _ = state.revocations.send(browser.session_id);
    tracing::info!(session_id = browser.session_id, "logout succeeded");

    let mut response = StatusCode::NO_CONTENT.into_response();
    for cookie in browser.transport.cookies("", "", 0) {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

pub(crate) fn require_browser_mutation(
    headers: &HeaderMap,
    uri: &Uri,
    context: &AuthContext,
) -> Result<(), Response> {
    let Some(browser) = context.browser() else {
        return Ok(());
    };
    if !same_origin(browser.transport, headers, uri) {
        return Err(error_response(StatusCode::FORBIDDEN, "cross_origin"));
    }
    let provided = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), browser.csrf_token.as_bytes()) {
        return Err(error_response(StatusCode::FORBIDDEN, "invalid_csrf"));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTokenPayload {
    name: String,
    scopes: TokenScopePayload,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum TokenScopePayload {
    All(String),
    Explicit(Vec<String>),
}

fn external_token_json(token: &crate::db::ExternalTokenRecord) -> serde_json::Value {
    json!({
        "id": token.id,
        "name": token.name,
        "scopes": token.creation_scope.iter().map(|scope| scope.as_str()).collect::<Vec<_>>(),
        "created_at": token.created_at,
        "expires_at": token.expires_at,
        "revoked_at": token.revoked_at,
    })
}

fn parse_token_scope_selection(
    payload: TokenScopePayload,
) -> Result<crate::token::ScopeSelection, Response> {
    match payload {
        TokenScopePayload::All(value) if value == "all" => Ok(crate::token::ScopeSelection::Full),
        TokenScopePayload::All(_) => Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_scope",
        )),
        TokenScopePayload::Explicit(names) => {
            if names.is_empty() || names.len() > crate::token::MAX_TOKEN_SCOPES {
                return Err(error_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_scope",
                ));
            }
            let mut scopes = std::collections::BTreeSet::new();
            for name in names {
                let Some(scope) = crate::token::Capability::implemented(&name) else {
                    return Err(error_response(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_scope",
                    ));
                };
                if !scopes.insert(scope) {
                    return Err(error_response(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_scope",
                    ));
                }
            }
            Ok(crate::token::ScopeSelection::Explicit(scopes))
        }
    }
}

fn token_store_error(err: StoreError) -> Response {
    match err {
        StoreError::TokenLimitReached => {
            error_response(StatusCode::CONFLICT, "token_limit_reached")
        }
        StoreError::TokenScopeExceeded => error_response(StatusCode::FORBIDDEN, "forbidden"),
        StoreError::TokenNotFound => error_response(StatusCode::UNAUTHORIZED, "unauthenticated"),
        StoreError::TokenAlreadyRevoked => error_response(StatusCode::CONFLICT, "token_revoked"),
        StoreError::TokenInvalidScope => {
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
        _ => {
            tracing::error!("external token storage failure");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

fn check_token_rate_limit<K: Copy + Eq + std::hash::Hash>(
    limiter: &RateLimiter<K>,
    key: K,
) -> Result<(), Response> {
    match limiter.try_acquire(key) {
        RateLimitDecision::Allowed => Ok(()),
        RateLimitDecision::Limited { retry_after_secs } => Err(rate_limited(retry_after_secs)),
    }
}

async fn list_capabilities() -> Response {
    let mut capabilities = crate::token::Capability::IMPLEMENTED
        .iter()
        .map(|capability| json!({"name": capability.as_str(), "implemented": true}))
        .collect::<Vec<_>>();
    capabilities.extend(
        crate::token::Capability::RESERVED
            .iter()
            .map(|name| json!({"name": name, "implemented": false})),
    );
    Json(json!({"capabilities": capabilities})).into_response()
}

async fn create_external_token(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<CreateTokenPayload>, JsonRejection>,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    if let Err(response) = check_token_rate_limit(&state.token_create_limiter, context.account_id) {
        return response;
    }
    let Ok(Json(payload)) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if !crate::token::valid_token_name(&payload.name) {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_name");
    }
    let selection = match parse_token_scope_selection(payload.scopes) {
        Ok(selection) => selection,
        Err(response) => return response,
    };
    let id = crate::token::generate_token_id();
    let secret = crate::token::generate_token_secret();
    let token_hash = auth::hash_token(&secret);
    match state
        .store
        .create_external_token(crate::db::NewExternalToken {
            id: &id,
            token_hash: &token_hash,
            account_id: context.account_id,
            name: &payload.name,
            selection: &selection,
            caller_token_id: context.bearer().map(|bearer| bearer.token_id.as_str()),
            now: auth::now_unix_secs(),
        }) {
        Ok(token) => (
            StatusCode::CREATED,
            Json(json!({"token": external_token_json(&token), "secret": secret})),
        )
            .into_response(),
        Err(err) => token_store_error(err),
    }
}

async fn list_external_tokens(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Response {
    match state.store.list_external_tokens(context.account_id) {
        Ok(tokens) => Json(json!({
            "tokens": tokens.iter().map(external_token_json).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(_) => {
            tracing::error!("external token listing failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn revoke_external_token(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    if let Err(response) = check_token_rate_limit(&state.token_revoke_limiter, context.account_id) {
        return response;
    }
    match state
        .store
        .revoke_external_token(&id, context.account_id, auth::now_unix_secs())
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(StoreError::TokenNotFound) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(err) => token_store_error(err),
    }
}

fn environment_status(record: &crate::db::DirectoryRecord, presence: &Presence) -> &'static str {
    match record.identity_status.as_deref() {
        Some("revoked") => "revoked",
        Some("active") if presence.is_online(&record.id) => "online",
        _ => "offline",
    }
}

fn environment_entry(
    record: &crate::db::DirectoryRecord,
    presence: &Presence,
) -> serde_json::Value {
    let status = environment_status(record, presence);
    json!({
        "id": record.id,
        "name": record.name,
        "device_name": record.device_name,
        "system_account": record.system_account,
        "status": status,
        "schedulable": status == "online",
        "connection_generation": presence.current_generation(&record.id),
    })
}

fn environment_entries(
    state: &AppState,
    account_id: i64,
) -> Result<Vec<serde_json::Value>, StoreError> {
    let records = state.store.list_directory_for_account(account_id)?;
    Ok(records
        .iter()
        .map(|record| environment_entry(record, &state.presence))
        .collect())
}

fn invitation_entries(
    state: &AppState,
    account_id: i64,
) -> Result<Vec<serde_json::Value>, StoreError> {
    let invitations = state
        .store
        .list_pairing_invitations_for_account(account_id, auth::now_unix_secs())?;
    Ok(invitations
        .into_iter()
        .map(|invitation| {
            json!({
                "id": invitation.id,
                "status": invitation.status.as_str(),
                "created_at": invitation.created_at,
                "expires_at": invitation.expires_at,
                "device_name": invitation.device_name,
                "system_account": invitation.system_account,
                "environment_id": invitation.environment_id,
            })
        })
        .collect())
}

fn directory_snapshot(
    state: &AppState,
    account_id: i64,
    pairing: bool,
) -> Result<serde_json::Value, StoreError> {
    Ok(json!({
        "type": "directory",
        "environments": environment_entries(state, account_id)?,
        "invitations": if pairing { invitation_entries(state, account_id)? } else { Vec::new() },
    }))
}

fn invitation_error(err: StoreError) -> Response {
    match err {
        StoreError::InvitationNotFound => error_response(StatusCode::NOT_FOUND, "not_found"),
        StoreError::InvitationExpired => error_response(StatusCode::CONFLICT, "invitation_expired"),
        StoreError::InvitationUnavailable => {
            error_response(StatusCode::CONFLICT, "invitation_unavailable")
        }
        StoreError::InvitationConsumed => {
            error_response(StatusCode::CONFLICT, "invitation_consumed")
        }
        _ => {
            tracing::error!("pairing storage failure");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn list_environments(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Response {
    match environment_entries(&state, context.account_id) {
        Ok(items) => Json(json!({ "environments": items })).into_response(),
        Err(_) => {
            tracing::error!("environment listing failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn list_pairing_invitations(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Response {
    match invitation_entries(&state, context.account_id) {
        Ok(items) => Json(json!({ "invitations": items })).into_response(),
        Err(_) => {
            tracing::error!("invitation listing failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn create_pairing_invitation(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let now = auth::now_unix_secs();
    let ttl = i64::try_from(state.pairing_ttl_secs).unwrap_or(i64::MAX);
    let expires_at = now.saturating_add(ttl);
    let id = pairing::generate_invitation_id();
    let code = pairing::generate_invitation_code();
    let token_hash = auth::hash_token(&code);
    if state
        .store
        .create_pairing_invitation(&id, &token_hash, context.account_id, now, expires_at)
        .is_err()
    {
        tracing::error!("invitation creation failed");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
    }
    state.presence.notify_changed();
    tracing::info!("pairing invitation created");
    (
        StatusCode::CREATED,
        Json(json!({
            "invitation": {
                "id": id,
                "status": "pending",
                "created_at": now,
                "expires_at": expires_at,
            },
            "code": code,
        })),
    )
        .into_response()
}

async fn approve_pairing_invitation(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    match state
        .store
        .approve_pairing_invitation(&id, auth::now_unix_secs())
    {
        Ok(()) => {
            state.presence.notify_changed();
            tracing::info!("pairing invitation approved");
            Json(json!({ "invitation": { "id": id, "status": "approved" } })).into_response()
        }
        Err(err) => invitation_error(err),
    }
}

async fn reject_pairing_invitation(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    match state
        .store
        .reject_pairing_invitation(&id, auth::now_unix_secs())
    {
        Ok(()) => {
            state.presence.notify_changed();
            tracing::info!("pairing invitation rejected");
            Json(json!({ "invitation": { "id": id, "status": "rejected" } })).into_response()
        }
        Err(err) => invitation_error(err),
    }
}

async fn revoke_environment(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let now = auth::now_unix_secs();
    match state.targets.revoke_with(&id, || {
        state
            .store
            .revoke_environment_for_account(&id, context.account_id, now)
    }) {
        Ok(()) => {
            tracing::info!("environment revoked");
            Json(json!({ "environment": { "id": id, "status": "revoked" } })).into_response()
        }
        Err(StoreError::EnvironmentNotFound) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => {
            tracing::error!("environment revocation failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn environment_schedulability(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match state
        .store
        .find_directory_for_account(&id, context.account_id)
    {
        Ok(Some(record)) => {
            let status = environment_status(&record, &state.presence);
            Json(json!({
                "environment_id": record.id,
                "status": status,
                "schedulable": status == "online",
            }))
            .into_response()
        }
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => {
            tracing::error!("environment schedulability lookup failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

#[derive(serde::Deserialize)]
struct TargetCheckRequest {
    instance_id: String,
    directory: String,
    connection_generation: u64,
}

#[derive(Clone, Copy)]
struct TargetProbeFailure {
    status: StatusCode,
    code: &'static str,
}

impl TargetProbeFailure {
    fn response(self, state: Option<&'static str>) -> Response {
        match state {
            Some(state) => chat_error_with_state(self.status, self.code, state),
            None => error_response(self.status, self.code),
        }
    }
}

fn target_error_failure(err: TargetError) -> TargetProbeFailure {
    match err {
        TargetError::Unavailable => TargetProbeFailure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "target_unavailable",
        },
        TargetError::Timeout => TargetProbeFailure {
            status: StatusCode::GATEWAY_TIMEOUT,
            code: "target_timeout",
        },
        TargetError::GenerationMismatch => TargetProbeFailure {
            status: StatusCode::CONFLICT,
            code: "target_generation_mismatch",
        },
        TargetError::Mismatch | TargetError::InvalidResponse => TargetProbeFailure {
            status: StatusCode::BAD_GATEWAY,
            code: "target_mismatch",
        },
        TargetError::ConcurrencyLimit => TargetProbeFailure {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "concurrency_limit_exceeded",
        },
    }
}

fn target_error_response(err: TargetError) -> Response {
    target_error_failure(err).response(None)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBotPayload {
    name: String,
    environment_id: String,
    instance_id: String,
    directory: String,
    connection_generation: u64,
    model: SendChatModel,
    #[serde(default)]
    prompt: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBotPayload {
    expected_version: u64,
    name: String,
    environment_id: String,
    instance_id: String,
    directory: String,
    connection_generation: u64,
    model: SendChatModel,
    #[serde(default)]
    prompt: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BotLifecyclePayload {
    expected_version: u64,
}

fn valid_bot_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= 128
        && !name.chars().any(char::is_control)
}

fn expected_bot_version(value: u64) -> Result<i64, Response> {
    if value == 0 {
        return Err(error_response(StatusCode::BAD_REQUEST, "invalid_bot"));
    }
    i64::try_from(value).map_err(|_| error_response(StatusCode::BAD_REQUEST, "invalid_bot"))
}

fn bot_store_error_kind(error: &StoreError) -> &'static str {
    match error {
        StoreError::AlreadyInitialized => "already_initialized",
        StoreError::Uninitialized => "uninitialized",
        StoreError::ExistingEmptyFile => "existing_empty_file",
        StoreError::UnsupportedSchema(_) => "unsupported_schema",
        StoreError::WalMode => "wal_mode",
        StoreError::ForeignObjects => "foreign_objects",
        StoreError::InvalidSchema => "invalid_schema",
        StoreError::UnsafePath(_) => "unsafe_path",
        StoreError::InvitationNotFound => "invitation_not_found",
        StoreError::InvitationUnavailable => "invitation_unavailable",
        StoreError::InvitationExpired => "invitation_expired",
        StoreError::InvitationConsumed => "invitation_consumed",
        StoreError::EnvironmentNotFound => "environment_not_found",
        StoreError::RequestConflict => "request_conflict",
        StoreError::TokenLimitReached => "token_limit_reached",
        StoreError::TokenScopeExceeded => "token_scope_exceeded",
        StoreError::TokenInvalidScope => "token_invalid_scope",
        StoreError::TokenNotFound => "token_not_found",
        StoreError::TokenAlreadyRevoked => "token_already_revoked",
        StoreError::IdempotencyConflict => "idempotency_conflict",
        StoreError::DeviceCodeLimitReached => "device_code_limit_reached",
        StoreError::BotNameTaken => "bot_name_taken",
        StoreError::BotNotFound => "bot_not_found",
        StoreError::BotVersionConflict => "bot_version_conflict",
        StoreError::BotSessionInvalid => "bot_session_invalid",
        StoreError::BotSessionConflict => "bot_session_conflict",
        StoreError::BotDisabled => "bot_disabled",
        StoreError::BotDeleted => "bot_deleted",
        StoreError::Sqlite(_) => "sqlite",
        StoreError::Io(_) => "io",
    }
}

fn bot_lifecycle_store_error(err: StoreError, account_id: i64, bot_id: &str) -> Response {
    match err {
        StoreError::BotNotFound => error_response(StatusCode::NOT_FOUND, "not_found"),
        StoreError::BotDeleted => error_response(StatusCode::CONFLICT, "bot_deleted"),
        StoreError::BotVersionConflict => {
            error_response(StatusCode::CONFLICT, "bot_version_conflict")
        }
        StoreError::BotDisabled => error_response(StatusCode::CONFLICT, "bot_disabled"),
        StoreError::BotNameTaken => error_response(StatusCode::CONFLICT, "name_taken"),
        StoreError::EnvironmentNotFound => error_response(StatusCode::NOT_FOUND, "not_found"),
        error @ (StoreError::TokenNotFound | StoreError::TokenScopeExceeded) => {
            token_store_error(error)
        }
        other => {
            tracing::error!(
                account_id,
                bot_id = %bot_id,
                error_kind = bot_store_error_kind(&other),
                "bot lifecycle operation failed"
            );
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

fn bot_envelope(bot: &crate::db::BotRecord, context: &AuthContext) -> Json<serde_json::Value> {
    Json(json!({"bot": bot_json(bot, context, auth::now_unix_secs())}))
}

fn bot_json(bot: &crate::db::BotRecord, context: &AuthContext, now: i64) -> serde_json::Value {
    let mut value = json!({
        "id": bot.id,
        "name": bot.name,
        "environment_id": bot.environment_id,
        "instance_id": bot.instance_id,
        "directory": bot.directory,
        "canonical_directory": bot.canonical_directory,
        "connection_generation": bot.connection_generation,
        "model": {"provider_id": bot.provider_id, "id": bot.model_id, "variant": bot.variant},
        "prompt": bot.prompt,
        "status": bot.status,
        "version": bot.version,
        "deleted_at": bot.deleted_at,
        "created_at": bot.created_at,
        "updated_at": bot.updated_at,
    });
    if context.browser().is_some() {
        value["memory_mode"] = json!(bot.memory.as_ref().map(|m| m.mode));
        value["reminder"] = json!(bot.reminder.map(|plan| {
            let next = if bot.status == "enabled" {
                plan.next_at(now)
            } else {
                None
            };
            json!({"hour":plan.minute_utc / 60, "minute":plan.minute_utc % 60,
                   "enabled":plan.enabled, "next_at":next})
        }));
    }
    value
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryCheck {
    expected_version: u64,
    connection_generation: u64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryChoice {
    expected_version: u64,
    connection_generation: u64,
    mode: clowder_protocol::BotMemoryMode,
}

async fn check_bot_memory(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<MemoryCheck>, JsonRejection>,
) -> Result<Json<serde_json::Value>, Response> {
    let input = browser_write_request(&context, &headers, &uri, payload)?;
    verify_bot_memory(&state, &context, &id, input, None).await
}

async fn set_bot_memory(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<MemoryChoice>, JsonRejection>,
) -> Result<Json<serde_json::Value>, Response> {
    let input = browser_write_request(&context, &headers, &uri, payload)?;
    verify_bot_memory(
        &state,
        &context,
        &id,
        MemoryCheck {
            expected_version: input.expected_version,
            connection_generation: input.connection_generation,
        },
        Some(input.mode),
    )
    .await
}

async fn verify_bot_memory(
    state: &AppState,
    context: &AuthContext,
    id: &str,
    input: MemoryCheck,
    mode: Option<clowder_protocol::BotMemoryMode>,
) -> Result<Json<serde_json::Value>, Response> {
    let expected = expected_bot_version(input.expected_version)?;
    let failure = |error| bot_lifecycle_store_error(error, context.account_id, id);
    let bot = state
        .store
        .find_bot_for_account(id, context.account_id)
        .map_err(failure)?
        .ok_or_else(|| failure(StoreError::BotNotFound))?;
    if bot.deleted_at.is_some() {
        return Err(failure(StoreError::BotDeleted));
    }
    if bot.version != expected {
        return Err(failure(StoreError::BotVersionConflict));
    }
    let unsupported = || error_response(StatusCode::UNPROCESSABLE_ENTITY, "capability_unsupported");
    // Re-check the target itself even when the saved proof has expired.
    let mut snapshot = BotSessionSnapshot::from_bot(&bot);
    snapshot.memory = None;
    let probe = probe_bot_chat_target(state, context, &snapshot, Some(input.connection_generation))
        .await
        .map_err(|e| e.response(None))?;
    let proof = probe.response.bot_memory_proof.ok_or_else(unsupported)?;
    let scope = snapshot.memory_scope(context.account_id);
    let binding = clowder_protocol::BotMemory {
        scope,
        proof,
        mode: mode.unwrap_or(clowder_protocol::BotMemoryMode::Off),
    };
    if !binding.is_valid() {
        return Err(unsupported());
    }
    state
        .targets
        .with_generation_current(&bot.environment_id, probe.generation, || {
            if mode.is_none() {
                let current = state
                    .store
                    .find_bot_for_account(id, context.account_id)
                    .map_err(failure)?
                    .ok_or_else(|| failure(StoreError::BotNotFound))?;
                if current.version != expected {
                    return Err(failure(StoreError::BotVersionConflict));
                }
                return Ok(Json(json!({"supported":true})));
            }
            let saved = state
                .store
                .set_bot_memory(
                    context.account_id,
                    id,
                    expected,
                    &binding,
                    auth::now_unix_secs(),
                )
                .map_err(failure)?;
            Ok(bot_envelope(&saved, context))
        })
        .ok_or_else(|| {
            target_connection_changed(state, context, &bot.environment_id).response(None)
        })?
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BotReminderPayload {
    hour: u16,
    minute: u16,
    enabled: bool,
    expected_version: u64,
}

async fn set_bot_reminder(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<BotReminderPayload>, JsonRejection>,
) -> Result<Json<serde_json::Value>, Response> {
    let plan = browser_write_request(&context, &headers, &uri, payload)?;
    if plan.hour >= 24 || plan.minute >= 60 {
        return Err(error_response(StatusCode::BAD_REQUEST, "invalid_reminder"));
    }
    let bot = state
        .store
        .set_bot_reminder(
            context.account_id,
            &id,
            expected_bot_version(plan.expected_version)?,
            plan.hour * 60 + plan.minute,
            plan.enabled,
            auth::now_unix_secs,
        )
        .map_err(|error| bot_lifecycle_store_error(error, context.account_id, &id))?;
    Ok(bot_envelope(&bot, &context))
}

async fn create_bot(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<CreateBotPayload>, JsonRejection>,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let Ok(Json(payload)) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_bot");
    };
    if !valid_bot_name(&payload.name) {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_name");
    }
    if !clowder_protocol::valid_bot_prompt(&payload.prompt) {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_prompt");
    }
    match state
        .store
        .find_bot_for_account_by_name(context.account_id, &payload.name)
    {
        Ok(Some(_)) => return error_response(StatusCode::CONFLICT, "name_taken"),
        Ok(None) => {}
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
    let (record, canonical, generation) = match probe_bot_target(
        &state,
        &context,
        &payload.environment_id,
        &payload.instance_id,
        &payload.directory,
        payload.connection_generation,
        &payload.model,
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let now = auth::now_unix_secs();
    let id = format!("bot_{}", &auth::generate_token()[..24]);
    let bot = crate::db::NewBot {
        id: &id,
        account_id: context.account_id,
        name: &payload.name,
        environment_id: &record.id,
        instance_id: &payload.instance_id,
        directory: &payload.directory,
        canonical_directory: &canonical,
        connection_generation: generation,
        provider_id: &payload.model.provider_id,
        model_id: &payload.model.id,
        variant: &payload.model.variant,
        prompt: &payload.prompt,
        authorization: context.control_authorization(crate::token::Capability::Bot),
        now,
    };
    match state.store.create_bot(bot) {
        Ok(bot) => (StatusCode::CREATED, bot_envelope(&bot, &context)).into_response(),
        Err(crate::db::StoreError::BotNameTaken) => {
            error_response(StatusCode::CONFLICT, "name_taken")
        }
        Err(crate::db::StoreError::EnvironmentNotFound) => {
            error_response(StatusCode::NOT_FOUND, "not_found")
        }
        Err(
            error @ (crate::db::StoreError::TokenNotFound
            | crate::db::StoreError::TokenScopeExceeded),
        ) => token_store_error(error),
        Err(_) => {
            tracing::error!("bot creation failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn list_bots(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Response {
    match state.store.list_bots_for_account(context.account_id) {
        Ok(bots) => {
            let now = auth::now_unix_secs();
            let bots: Vec<_> = bots
                .iter()
                .map(|bot| bot_json(bot, &context, now))
                .collect();
            Json(json!({"bots": bots})).into_response()
        }
        Err(_) => {
            tracing::error!(account_id = context.account_id, "bot listing failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn list_bot_sessions(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match state.store.find_bot_for_account(&id, context.account_id) {
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => {
            tracing::error!(account_id = context.account_id, bot_id = %id, "bot session owner lookup failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
        Ok(Some(_)) => session_directory(&state, &context, Some(&id)),
    }
}

async fn get_bot(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match state.store.find_bot_for_account(&id, context.account_id) {
        Ok(Some(bot)) => bot_envelope(&bot, &context).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => {
            tracing::error!(account_id = context.account_id, bot_id = %id, "bot lookup failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn update_bot(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<UpdateBotPayload>, JsonRejection>,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let Ok(Json(payload)) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_bot");
    };
    let expected_version = match expected_bot_version(payload.expected_version) {
        Ok(version) => version,
        Err(response) => return response,
    };
    if !valid_bot_name(&payload.name) {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_name");
    }
    if !clowder_protocol::valid_bot_prompt(&payload.prompt) {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_prompt");
    }
    let current = match state.store.find_bot_for_account(&id, context.account_id) {
        Ok(Some(bot)) => bot,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => {
            tracing::error!(account_id = context.account_id, bot_id = %id, "bot lookup failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    };
    if current.deleted_at.is_some() || current.status == "deleted" {
        return error_response(StatusCode::CONFLICT, "bot_deleted");
    }
    if current.version != expected_version {
        return error_response(StatusCode::CONFLICT, "bot_version_conflict");
    }
    match state
        .store
        .find_bot_for_account_by_name(context.account_id, &payload.name)
    {
        Ok(Some(existing)) if existing != id => {
            return error_response(StatusCode::CONFLICT, "name_taken");
        }
        Ok(_) => {}
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
    let (record, canonical, generation) = match probe_bot_target(
        &state,
        &context,
        &payload.environment_id,
        &payload.instance_id,
        &payload.directory,
        payload.connection_generation,
        &payload.model,
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let now = auth::now_unix_secs();
    let update = crate::db::UpdateBot {
        id: &id,
        account_id: context.account_id,
        expected_version,
        name: &payload.name,
        environment_id: &record.id,
        instance_id: &payload.instance_id,
        directory: &payload.directory,
        canonical_directory: &canonical,
        connection_generation: generation,
        provider_id: &payload.model.provider_id,
        model_id: &payload.model.id,
        variant: &payload.model.variant,
        prompt: &payload.prompt,
        authorization: context.control_authorization(crate::token::Capability::Bot),
        now,
    };
    match state.store.update_bot(update) {
        Ok(bot) => bot_envelope(&bot, &context).into_response(),
        Err(error) => bot_lifecycle_store_error(error, context.account_id, &id),
    }
}

async fn disable_bot(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<BotLifecyclePayload>, JsonRejection>,
) -> Response {
    change_bot_status(state, context, id, headers, uri, payload, false).await
}

async fn enable_bot(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<BotLifecyclePayload>, JsonRejection>,
) -> Response {
    change_bot_status(state, context, id, headers, uri, payload, true).await
}

async fn change_bot_status(
    state: AppState,
    context: AuthContext,
    id: String,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<BotLifecyclePayload>, JsonRejection>,
    enable: bool,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let Ok(Json(payload)) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_bot");
    };
    let expected_version = match expected_bot_version(payload.expected_version) {
        Ok(version) => version,
        Err(response) => return response,
    };
    let lifecycle = crate::db::BotLifecycle {
        id: &id,
        account_id: context.account_id,
        expected_version,
        authorization: context.control_authorization(crate::token::Capability::Bot),
        now: auth::now_unix_secs(),
    };
    match state.store.set_bot_status(lifecycle, enable) {
        Ok(bot) => bot_envelope(&bot, &context).into_response(),
        Err(error) => bot_lifecycle_store_error(error, context.account_id, &id),
    }
}

async fn delete_bot(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<BotLifecyclePayload>, JsonRejection>,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let Ok(Json(payload)) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_bot");
    };
    let expected_version = match expected_bot_version(payload.expected_version) {
        Ok(version) => version,
        Err(response) => return response,
    };
    let lifecycle = crate::db::BotLifecycle {
        id: &id,
        account_id: context.account_id,
        expected_version,
        authorization: context.control_authorization(crate::token::Capability::Bot),
        now: auth::now_unix_secs(),
    };
    match state.store.soft_delete_bot(lifecycle) {
        Ok(bot) => bot_envelope(&bot, &context).into_response(),
        Err(error) => bot_lifecycle_store_error(error, context.account_id, &id),
    }
}

async fn probe_bot_target(
    state: &AppState,
    context: &AuthContext,
    environment_id: &str,
    instance_id: &str,
    directory: &str,
    connection_generation: u64,
    model: &SendChatModel,
) -> Result<(crate::db::DirectoryRecord, String, u64), Response> {
    let input = TargetProbeInput {
        environment_id,
        instance_id,
        directory,
        connection_generation,
        bot_model: Some(model),
    };
    let result = probe_target_common(state, context, input)
        .await
        .map_err(|failure| failure.response(None))?;
    Ok((result.record, result.canonical_directory, result.generation))
}

struct TargetProbeInput<'a> {
    environment_id: &'a str,
    instance_id: &'a str,
    directory: &'a str,
    connection_generation: u64,
    bot_model: Option<&'a SendChatModel>,
}

struct TargetProbeResult {
    windows_direct_chat: bool,
    record: crate::db::DirectoryRecord,
    canonical_directory: String,
    generation: u64,
    response: TargetResponse,
}

fn target_response_failure(response: &TargetResponse) -> TargetProbeFailure {
    let code = classify_target_error(response.error.as_deref());
    let (status, body_code) = match code {
        "invalid_directory" => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_directory"),
        "instance_not_found" | "account_mismatch" => (StatusCode::NOT_FOUND, "instance_not_found"),
        "not_installed" => (StatusCode::CONFLICT, "tool_not_installed"),
        "tool_unavailable" => (StatusCode::CONFLICT, "tool_unavailable"),
        "login_unavailable" => (StatusCode::CONFLICT, "login_unavailable"),
        "execution_account_mismatch" => (StatusCode::CONFLICT, "execution_account_mismatch"),
        "execution_account_unavailable" => (StatusCode::CONFLICT, "execution_account_unavailable"),
        "rate_limited" => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
        "concurrency_limit_exceeded" => {
            (StatusCode::TOO_MANY_REQUESTS, "concurrency_limit_exceeded")
        }
        _ => (StatusCode::BAD_GATEWAY, "query_failed"),
    };
    TargetProbeFailure {
        status,
        code: body_code,
    }
}

async fn probe_target_common(
    state: &AppState,
    context: &AuthContext,
    input: TargetProbeInput<'_>,
) -> Result<TargetProbeResult, TargetProbeFailure> {
    if !is_valid_instance_id(input.instance_id) || input.connection_generation == 0 {
        return Err(TargetProbeFailure {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_target",
        });
    }
    if input.directory.trim().is_empty()
        || input.directory.chars().count() > 4096
        || input.directory.chars().any(char::is_control)
    {
        return Err(TargetProbeFailure {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code: "invalid_directory",
        });
    }
    if let Some(model) = input.bot_model
        && (!valid_model_label(&model.provider_id, 256)
            || !valid_model_label(&model.id, 256)
            || !valid_model_label(&model.variant, 128))
    {
        return Err(TargetProbeFailure {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_target",
        });
    }
    let record = target_environment(state, context, input.environment_id).map_err(|response| {
        TargetProbeFailure {
            status: response.status,
            code: response.code,
        }
    })?;
    let windows_direct_chat = state
        .targets
        .daemon_capabilities(&record.id, input.connection_generation)
        .map_err(target_error_failure)?
        .windows_direct_chat;
    if windows_direct_chat {
        if input.bot_model.is_some() {
            return Err(TargetProbeFailure {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                code: "capability_unsupported",
            });
        }
        if !clowder_protocol::is_windows_direct_chat_directory(input.directory) {
            return Err(TargetProbeFailure {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                code: "invalid_directory",
            });
        }
    }
    let (generation, response, capabilities_rejected) = match state
        .targets
        .check_directory(
            &record.id,
            input.instance_id,
            input.directory,
            input.connection_generation,
            &record.system_account,
        )
        .await
    {
        Ok(result) => result,
        Err(error) => {
            // Probe timeout / transport mismatch / invalid response clears the
            // Server-side instance and session cache fail-closed. Capacity
            // rejection must not flush healthy confirmed capabilities.
            if error != TargetError::ConcurrencyLimit {
                state.targets.clear_instance_capabilities_keeping_blocked(
                    &record.id,
                    input.connection_generation,
                    input.instance_id,
                );
            }
            return Err(target_error_failure(error));
        }
    };
    if let Err(error) = ensure_current_generation(&state.presence, &record.id, generation) {
        state.targets.clear_instance_capabilities_keeping_blocked(
            &record.id,
            generation,
            input.instance_id,
        );
        tracing::info!(
            environment_id = %record.id,
            request_id = %response.request_id,
            "discarding stale directory result generation"
        );
        return Err(target_error_failure(error));
    }
    if capabilities_rejected {
        // Capabilities were present but failed validation (regardless of
        // `response.ok`): fail the whole instance record closed instead of
        // preserving stale capabilities on `invalid_directory` or clearing
        // the `blocked` flag on other `!ok` responses.
        state
            .targets
            .set_instance_capabilities_blocked(&record.id, generation, input.instance_id);
    }
    if !response.ok {
        // An invalid directory with absent/valid capabilities says nothing
        // about instance capabilities; every other probe failure clears the
        // cached capabilities fail-closed (unless already blocked above).
        if !capabilities_rejected
            && !matches!(
                classify_target_error(response.error.as_deref()),
                "invalid_directory" | "concurrency_limit_exceeded"
            )
        {
            state.targets.clear_instance_capabilities_keeping_blocked(
                &record.id,
                generation,
                input.instance_id,
            );
        }
        let failure = target_response_failure(&response);
        tracing::info!(
            environment_id = %record.id,
            instance_id = %input.instance_id,
            error = failure.code,
            "target directory check rejected"
        );
        return Err(failure);
    }
    // Once an anomalous capability projection was detected, later catalog or
    // model errors must not clear the fail-closed `blocked` marker (which
    // would let a subsequent compat-only update restore the rejected
    // capabilities). Only a fresh, valid instance answer may unblock.
    let clear_or_keep_blocked =
        |record_id: &str, generation: u64, instance_id: &str, blocked: bool| {
            if blocked {
                state
                    .targets
                    .set_instance_capabilities_blocked(record_id, generation, instance_id);
            } else {
                state.targets.clear_instance_capabilities_keeping_blocked(
                    record_id,
                    generation,
                    instance_id,
                );
            }
        };
    let canonical_directory = match response.canonical_directory.clone() {
        Some(value)
            if windows_direct_chat && value == input.directory && !capabilities_rejected =>
        {
            value
        }
        Some(value) if !windows_direct_chat && valid_canonical_directory(&value) => value,
        Some(_) => {
            clear_or_keep_blocked(
                &record.id,
                generation,
                input.instance_id,
                capabilities_rejected,
            );
            tracing::warn!(
                environment_id = %record.id,
                request_id = %response.request_id,
                error = "canonical_directory_invalid",
                "canonical directory binding rejected"
            );
            return Err(TargetProbeFailure {
                status: StatusCode::BAD_GATEWAY,
                code: "target_mismatch",
            });
        }
        None => {
            clear_or_keep_blocked(
                &record.id,
                generation,
                input.instance_id,
                capabilities_rejected,
            );
            return Err(TargetProbeFailure {
                status: StatusCode::BAD_GATEWAY,
                code: "target_mismatch",
            });
        }
    };
    if let Err(code) = validate_model_catalog(&response) {
        clear_or_keep_blocked(
            &record.id,
            generation,
            input.instance_id,
            capabilities_rejected,
        );
        tracing::warn!(
            environment_id = %record.id,
            request_id = %response.request_id,
            error = code,
            "model catalog binding rejected"
        );
        return Err(TargetProbeFailure {
            status: StatusCode::BAD_GATEWAY,
            code: "target_mismatch",
        });
    }
    if let Some(model) = input.bot_model {
        let available = response
            .models
            .iter()
            .find(|item| item.provider_id == model.provider_id && item.id == model.id)
            .is_some_and(|item| {
                item.variants.is_empty() && model.variant == "default"
                    || !item.variants.is_empty()
                        && item
                            .variants
                            .iter()
                            .any(|variant| variant == &model.variant)
            });
        if !available {
            clear_or_keep_blocked(
                &record.id,
                generation,
                input.instance_id,
                capabilities_rejected,
            );
            return Err(TargetProbeFailure {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                code: "model_unavailable",
            });
        }
    }
    if windows_direct_chat {
        state
            .targets
            .confirm_windows_directory(&record.id, generation, &response)
            .map_err(target_error_failure)?;
    } else if capabilities_rejected {
        // Capabilities were present but failed validation: the whole frame is
        // fail-closed (blocked projection, empty compat, unknown interrupt).
        state
            .targets
            .set_instance_capabilities_blocked(&record.id, generation, input.instance_id);
    } else {
        state.targets.set_instance_capabilities(
            &record.id,
            generation,
            input.instance_id,
            response.interactions.clone(),
            response.supports_interrupt,
            response.capabilities.clone(),
        );
        state.targets.set_delegation_capability(
            &record.id,
            generation,
            input.instance_id,
            response.supports_delegation,
        );
    }
    Ok(TargetProbeResult {
        windows_direct_chat,
        record,
        canonical_directory,
        generation,
        response,
    })
}

fn ensure_current_generation(
    presence: &Presence,
    environment_id: &str,
    generation: u64,
) -> Result<(), TargetError> {
    if presence.current_generation(environment_id) == Some(generation) {
        Ok(())
    } else {
        Err(TargetError::Unavailable)
    }
}

fn target_environment(
    state: &AppState,
    context: &AuthContext,
    id: &str,
) -> Result<crate::db::DirectoryRecord, TargetProbeFailure> {
    let record = match state
        .store
        .find_directory_for_account(id, context.account_id)
    {
        Ok(Some(record)) => record,
        Ok(None) => {
            return Err(TargetProbeFailure {
                status: StatusCode::NOT_FOUND,
                code: "not_found",
            });
        }
        Err(_) => {
            tracing::error!("target environment lookup failed");
            return Err(TargetProbeFailure {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                code: "internal_error",
            });
        }
    };
    match record.identity_status.as_deref() {
        Some("active") => {}
        Some("revoked") => {
            return Err(TargetProbeFailure {
                status: StatusCode::CONFLICT,
                code: "environment_revoked",
            });
        }
        _ => {
            return Err(TargetProbeFailure {
                status: StatusCode::CONFLICT,
                code: "environment_unavailable",
            });
        }
    }
    if !state.presence.is_online(&record.id) {
        return Err(TargetProbeFailure {
            status: StatusCode::CONFLICT,
            code: "environment_offline",
        });
    }
    Ok(record)
}

pub(crate) fn validate_instance_list(
    response: &TargetResponse,
    expected_account: &str,
) -> Result<Vec<clowder_protocol::TargetInstanceView>, &'static str> {
    let mut seen = std::collections::HashSet::new();
    for item in &response.instances {
        // `(tool, tool_label)` must be one of the pairs in the shared protocol
        // table; the Daemon factory, this check and the Web all read one table.
        if !is_valid_instance_id(&item.id)
            || !seen.insert(item.id.as_str())
            || clowder_protocol::tool_label(&item.tool) != Some(item.tool_label.as_str())
            || item.system_account != expected_account
            || !matches!(
                item.status.as_str(),
                "available" | "not_installed" | "tool_unavailable"
            )
        {
            return Err("instance_catalog_invalid");
        }
    }
    Ok(response.instances.clone())
}

pub(crate) fn valid_canonical_directory(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= 4096
        && !value.chars().any(char::is_control)
        && std::path::Path::new(value).is_absolute()
}

fn valid_model_label(value: &str, max_chars: usize) -> bool {
    !value.is_empty()
        && value.trim() == value
        && value.chars().count() <= max_chars
        && !value.chars().any(char::is_control)
}

pub(crate) fn validate_model_catalog(response: &TargetResponse) -> Result<(), &'static str> {
    let mut seen = std::collections::HashSet::new();
    for model in &response.models {
        if !valid_model_label(&model.provider_id, 256)
            || !valid_model_label(&model.id, 256)
            || !valid_model_label(&model.name, 256)
            || !seen.insert((model.provider_id.as_str(), model.id.as_str()))
        {
            return Err("model_catalog_invalid");
        }
        let mut variants = std::collections::HashSet::new();
        for variant in &model.variants {
            if !valid_model_label(variant, 128) || !variants.insert(variant.as_str()) {
                return Err("model_catalog_invalid");
            }
        }
    }
    Ok(())
}

async fn list_environment_instances(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let record = match target_environment(&state, &context, &id) {
        Ok(record) => record,
        Err(failure) => return failure.response(None),
    };
    let (generation, response) = match state
        .targets
        .request_instances(&id, &record.system_account)
        .await
    {
        Ok(result) => result,
        Err(err) => return target_error_response(err),
    };
    if let Err(err) = ensure_current_generation(&state.presence, &record.id, generation) {
        tracing::info!(
            environment_id = %record.id,
            request_id = %response.request_id,
            "discarding stale instance listing generation"
        );
        return target_error_response(err);
    }
    if !response.ok {
        let code = classify_target_error(response.error.as_deref());
        tracing::warn!(
            environment_id = %record.id,
            error = code,
            "instance listing rejected"
        );
        match code {
            "execution_account_mismatch" | "execution_account_unavailable" => {
                return error_response(StatusCode::CONFLICT, code);
            }
            "concurrency_limit_exceeded" => {
                return error_response(StatusCode::TOO_MANY_REQUESTS, "concurrency_limit_exceeded");
            }
            _ => return error_response(StatusCode::BAD_GATEWAY, "target_query_failed"),
        }
    }
    let mut instances = match validate_instance_list(&response, &record.system_account) {
        Ok(instances) => instances,
        Err(code) => {
            tracing::warn!(
                environment_id = %record.id,
                error = code,
                "instance listing binding rejected"
            );
            return error_response(StatusCode::BAD_GATEWAY, "target_mismatch");
        }
    };
    let caps = match state.targets.daemon_capabilities(&record.id, generation) {
        Ok(caps) => caps,
        Err(err) => return target_error_response(err),
    };
    if caps.windows_direct_chat
        && (instances.len() > 1
            || instances
                .first()
                .is_some_and(|i| i.tool != clowder_protocol::TOOL_OPENCODE))
    {
        state
            .targets
            .reconcile_instance_tool_catalog(&record.id, generation, &[]);
        return target_error_response(TargetError::Mismatch);
    }
    for item in &mut instances {
        item.supports_bot_prompt &= caps.bot_prompt;
        item.supports_delegation &= !caps.windows_direct_chat;
    }
    // Remember and reconcile each instance's tool for this generation so
    // `list_instances` tool caches stay bound to the live generation and
    // removed/re-registered instances invalidate old directory snapshots.
    let catalog_entries: Vec<(String, String)> = instances
        .iter()
        .filter(|inst| !caps.windows_direct_chat || inst.status == "available")
        .map(|inst| (inst.id.clone(), inst.tool.clone()))
        .collect();
    state
        .targets
        .reconcile_instance_tool_catalog(&record.id, generation, &catalog_entries);
    Json(json!({
        "environment": {
            "id": record.id,
            "device_name": record.device_name,
            "system_account": record.system_account,
            "connection_generation": generation,
        },
        "instances": instances,
    }))
    .into_response()
}

async fn check_target_directory(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<StrictJson<TargetCheckRequest>>, JsonRejection>,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let Ok(Json(StrictJson(request))) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_target");
    };
    let instance_id = request.instance_id;
    let directory = request.directory;
    let expected_generation = request.connection_generation;
    let result = match probe_target_common(
        &state,
        &context,
        TargetProbeInput {
            environment_id: &id,
            instance_id: &instance_id,
            directory: &directory,
            connection_generation: expected_generation,
            bot_model: None,
        },
    )
    .await
    {
        Ok(result) => result,
        Err(failure) => return failure.response(None),
    };
    let record = result.record;
    let generation = result.generation;
    let canonical_directory = result.canonical_directory;
    let response = result.response;
    let target_capabilities =
        state
            .targets
            .target_capabilities_view(&record.id, generation, &instance_id);
    let mut target = json!({
        "environment_id": record.id,
        "instance_id": instance_id,
        "directory": directory,
        "canonical_directory": canonical_directory,
        "connection_generation": generation,
    });
    if result.windows_direct_chat {
        target["windows_direct_chat"] = json!(true);
    }
    Json(json!({
        "target": target,
        "models": response.models,
        "supports_bot_prompt": response.supports_bot_prompt,
        // Compat fields plus the nested tri-state projection; the projection is
        // all `blocked` when nothing is confirmed for this generation.
        "target_capabilities": target_capabilities,
    }))
    .into_response()
}

fn chat_session_json(session: &crate::db::ChatSessionRecord) -> serde_json::Value {
    json!({
        "id": session.id,
        "environment_id": session.environment_id,
        "device_name": session.device_name,
        "system_account": session.system_account,
        "instance_id": session.instance_id,
        "directory": session.directory,
        "canonical_directory": session.canonical_directory,
        "provider_id": session.provider_id,
        "model_id": session.model_id,
        "variant": session.variant,
        "created_at": session.created_at,
        "updated_at": session.updated_at,
        "first_message": session.first_message,
        "needs_verification": session.needs_verification,
        "verification_reason": session.verification_reason,
        "bot_id": session.bot_id,
        "bot_snapshot": session.bot_snapshot.as_deref().map(|value| {
            match serde_json::from_str::<BotSessionSnapshot>(value) {
                Ok(mut snapshot) => {
                    let mode = snapshot.memory.take().map(|memory| memory.mode);
                    let mut value = json!(snapshot);
                    if let Some(mode) = mode { value["memory_mode"]=json!(mode); }
                    value
                },
                Err(_) => {
                    tracing::error!(session_id = %session.id, "invalid bot session snapshot");
                    serde_json::Value::Null
                }
            }
        }),
    })
}

fn chat_session_json_for_context(
    session: &crate::db::ChatSessionRecord,
    context: &AuthContext,
) -> serde_json::Value {
    let mut value = chat_session_json(session);
    if context.bearer().is_some_and(|bearer| {
        !bearer
            .effective_scope
            .contains(&crate::token::Capability::Bot)
    }) && let Some(object) = value.as_object_mut()
    {
        object.remove("bot_id");
        object.remove("bot_snapshot");
    }
    value
}

fn chat_request_json_for_context(
    request: &crate::db::ChatRequestRecord,
    context: &AuthContext,
) -> serde_json::Value {
    // Fail closed: damaged or non-canonical stored references never project as
    // an empty array disguising a reference request as reference-free.
    let references = parse_chat_references_json(&request.references_json)
        .ok()
        .and_then(|references| serde_json::to_value(references).ok());
    let mut value = json!({
        "request_id": request.request_id,
        "session_id": request.session_id,
        "text": request.text,
        "state": request.state,
        "error": request.error,
        "created_at": request.created_at,
        "updated_at": request.updated_at,
    });
    if has_files_scope(context)
        && let Some(references) = references
        && let Some(object) = value.as_object_mut()
    {
        object.insert("references".to_owned(), references);
    }
    value
}

fn chat_interaction_json(interaction: &crate::db::ChatInteractionRecord) -> serde_json::Value {
    json!({
        "interaction_id": interaction.interaction_id,
        "request_id": interaction.request_id,
        "environment_id": interaction.environment_id,
        "connection_generation": interaction.connection_generation,
        "kind": interaction.kind,
        "item_id": interaction.item_id,
        "state": interaction.state,
        "spec": serde_json::from_str::<serde_json::Value>(&interaction.spec_json)
            .unwrap_or(serde_json::Value::Null),
        "decision": interaction.decision,
        "answer_summary": interaction.answer_summary,
        "outcome": interaction.outcome,
        "created_at": interaction.created_at,
        "updated_at": interaction.updated_at,
    })
}

pub(crate) fn broadcast_chat_record(
    state: &AppState,
    account_id: i64,
    event: crate::db::ChatEventRecord,
) {
    let _ = state.chat_events.send(ChatBroadcast {
        account_id,
        session_id: event.session_id,
        request_id: event.request_id,
        seq: event.seq,
        kind: event.kind,
        payload: event.payload,
    });
}

async fn list_chat_sessions(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
) -> Response {
    session_directory(&state, &context, None)
}

fn listed_session(
    session: &crate::db::ChatSessionRecord,
    context: &AuthContext,
    organization: Option<crate::db::SessionOrganization>,
) -> serde_json::Value {
    let mut value = chat_session_json_for_context(session, context);
    if context.browser().is_some()
        && let Some(org) = organization
    {
        value["organization"] = json!({
            "title": org.title, "pinned": org.pinned,
            "archived": org.archived, "revision": org.revision,
        });
    }
    value
}

// The browser inserts accepted sessions into its directory before the next list read.
// A failed preferences lookup must not turn an accepted chat into a failed one.
fn accepted_session(
    state: &AppState,
    session: &crate::db::ChatSessionRecord,
    context: &AuthContext,
) -> serde_json::Value {
    let org = context.browser().and_then(|_| {
        match state
            .store
            .session_organization(context.account_id, &session.id)
        {
            Ok(org) => org,
            Err(_) => {
                tracing::error!("session organization lookup failed");
                None
            }
        }
    });
    listed_session(session, context, org)
}

fn session_directory(state: &AppState, context: &AuthContext, bot_id: Option<&str>) -> Response {
    match state.store.session_directory(context.account_id, bot_id) {
        Ok(entries) => {
            let sessions: Vec<_> = entries
                .into_iter()
                .map(|entry| listed_session(&entry.session, context, entry.organization))
                .collect();
            Json(json!({"sessions":sessions})).into_response()
        }
        Err(_) => {
            if let Some(id) = bot_id {
                tracing::error!(account_id = context.account_id, bot_id = %id, "bot session listing failed");
            } else {
                tracing::error!("chat session listing failed");
            }
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionTitle {
    title: String,
    expected_revision: i64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionPin {
    pinned: bool,
    expected_revision: i64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionArchive {
    archived: bool,
    expected_revision: i64,
}

fn browser_write_request<T>(
    context: &AuthContext,
    headers: &HeaderMap,
    uri: &Uri,
    payload: Result<Json<T>, JsonRejection>,
) -> Result<T, Response> {
    if context.browser().is_none() {
        return Err(error_response(StatusCode::FORBIDDEN, "forbidden"));
    }
    require_browser_mutation(headers, uri, context)?;
    invalid_json(payload)
}

fn write_organization(
    state: &AppState,
    context: &AuthContext,
    id: &str,
    expected_revision: i64,
    change: crate::db::OrganizationChange<'_>,
) -> Result<i64, Response> {
    use crate::db::OrganizationWrite;
    match state
        .store
        .update_session_organization(context.account_id, id, expected_revision, change)
    {
        Ok(OrganizationWrite::Updated(revision)) => Ok(revision),
        Ok(OrganizationWrite::NotFound) => Err(error_response(StatusCode::NOT_FOUND, "not_found")),
        Ok(OrganizationWrite::NotEnded) => {
            Err(error_response(StatusCode::CONFLICT, "session_not_ended"))
        }
        Ok(OrganizationWrite::Conflict) => {
            Err(error_response(StatusCode::CONFLICT, "revision_conflict"))
        }
        Err(_) => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
        )),
    }
}

async fn set_session_pinned(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<SessionPin>, JsonRejection>,
) -> Result<Json<serde_json::Value>, Response> {
    let request = browser_write_request(&context, &headers, &uri, payload)?;
    let revision = write_organization(
        &state,
        &context,
        &id,
        request.expected_revision,
        crate::db::OrganizationChange::Pinned(request.pinned),
    )?;
    Ok(Json(json!({"pinned":request.pinned,"revision":revision})))
}

async fn set_session_archived(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<SessionArchive>, JsonRejection>,
) -> Result<Json<serde_json::Value>, Response> {
    let request = browser_write_request(&context, &headers, &uri, payload)?;
    let revision = write_organization(
        &state,
        &context,
        &id,
        request.expected_revision,
        crate::db::OrganizationChange::Archived(request.archived),
    )?;
    Ok(Json(
        json!({"archived":request.archived,"revision":revision}),
    ))
}

async fn set_session_title(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<SessionTitle>, JsonRejection>,
) -> Result<Json<serde_json::Value>, Response> {
    let request = browser_write_request(&context, &headers, &uri, payload)?;
    let title = request.title.trim();
    // Require visible content without stripping joiners from text or emoji.
    static VISIBLE: std::sync::LazyLock<regex_automata::dfa::regex::Regex> =
        std::sync::LazyLock::new(|| {
            regex_automata::dfa::regex::Regex::new(
                r"[^\p{Default_Ignorable_Code_Point}\p{Cf}\p{White_Space}\u{2800}]",
            )
            .expect("valid session title character class")
        });
    if request.title.chars().any(char::is_control)
        || title.chars().count() > 80
        || (!title.is_empty() && !VISIBLE.is_match(title))
    {
        return Err(error_response(StatusCode::BAD_REQUEST, "invalid_title"));
    }
    let title = (!title.is_empty()).then_some(title);
    let revision = write_organization(
        &state,
        &context,
        &id,
        request.expected_revision,
        crate::db::OrganizationChange::Title(title),
    )?;
    Ok(Json(json!({"title":title,"revision":revision})))
}

fn chat_events_json(events: Vec<crate::db::ChatEventRecord>) -> Vec<serde_json::Value> {
    events
        .into_iter()
        .map(|event| {
            json!({
                "request_id": event.request_id,
                "seq": event.seq,
                "kind": event.kind,
                "event": serde_json::from_str::<serde_json::Value>(&event.payload)
                    .unwrap_or(serde_json::Value::Null),
                "created_at": event.created_at,
            })
        })
        .collect()
}

fn chat_event_page_json(session_id: &str, page: &ChatEventPage) -> serde_json::Value {
    json!({
        "session_id": session_id,
        "events": chat_events_json(page.events.clone()),
        "latest_seq": page.latest_seq,
        "last_seq": page.last_seq,
        "has_more": page.has_more,
        "next_cursor": page.next_cursor,
    })
}

struct ChatEventsQuery {
    after_seq: Option<i64>,
    before_seq: Option<i64>,
    limit: usize,
}

/// Parse the cursor query without accepting ambiguous, duplicated or
/// out-of-range values. Cursor errors and limit errors stay distinct.
fn parse_chat_events_query(uri: &Uri) -> Result<ChatEventsQuery, &'static str> {
    let mut after_seq = None;
    let mut before_seq = None;
    let mut limit = None;
    if let Some(query) = uri.query()
        && !query.is_empty()
    {
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            match key {
                "after_seq" => {
                    if after_seq.is_some() {
                        return Err("invalid_cursor");
                    }
                    let parsed: i64 = value.parse().map_err(|_| "invalid_cursor")?;
                    if parsed < 0 {
                        return Err("invalid_cursor");
                    }
                    after_seq = Some(parsed);
                }
                "before_seq" => {
                    if before_seq.is_some() {
                        return Err("invalid_cursor");
                    }
                    let parsed: i64 = value.parse().map_err(|_| "invalid_cursor")?;
                    if parsed < 1 {
                        return Err("invalid_cursor");
                    }
                    before_seq = Some(parsed);
                }
                "limit" => {
                    if limit.is_some() {
                        return Err("invalid_limit");
                    }
                    let parsed: i64 = value.parse().map_err(|_| "invalid_limit")?;
                    if parsed < 1 || parsed > CHAT_EVENTS_MAX_LIMIT as i64 {
                        return Err("invalid_limit");
                    }
                    limit = Some(parsed as usize);
                }
                _ => return Err("invalid_query"),
            }
        }
    }
    if after_seq.is_some() && before_seq.is_some() {
        return Err("invalid_cursor");
    }
    Ok(ChatEventsQuery {
        after_seq,
        before_seq,
        limit: limit.unwrap_or(CHAT_EVENTS_DEFAULT_LIMIT),
    })
}

async fn get_chat_session_events(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Response {
    let query = match parse_chat_events_query(&uri) {
        Ok(query) => query,
        Err(code) => return error_response(StatusCode::BAD_REQUEST, code),
    };
    let cursor = match (query.after_seq, query.before_seq) {
        (Some(after_seq), None) => ChatEventCursor::After(after_seq),
        (None, Some(before_seq)) => ChatEventCursor::Before(before_seq),
        _ => ChatEventCursor::Latest,
    };
    match state
        .store
        .chat_session_event_page(&id, context.account_id, cursor, query.limit)
    {
        Ok(Some(page)) => Json(chat_event_page_json(&id, &page)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => {
            tracing::error!("chat session event page lookup failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

struct FileQuery {
    expected_generation: u64,
    path: String,
    depth: Option<usize>,
}

fn decode_query_component(raw: &str) -> Result<String, &'static str> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err("invalid_query");
                }
                let hi = (bytes[index + 1] as char)
                    .to_digit(16)
                    .ok_or("invalid_query")?;
                let lo = (bytes[index + 2] as char)
                    .to_digit(16)
                    .ok_or("invalid_query")?;
                out.push(((hi << 4) | lo) as u8);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "invalid_query")
}

/// Strictly parse query parameters for `/api/sessions/{id}/files/{tree,read}`.
/// Rejects unknown parameters (including any caller-supplied binding overrides
/// like `root`, `environment_id`, `instance_id`, or `system_account`),
/// duplicate keys, missing/zero `expected_generation`, or out-of-range `depth`.
fn parse_file_query(uri: &Uri, is_tree: bool) -> Result<FileQuery, (StatusCode, &'static str)> {
    let mut expected_generation: Option<u64> = None;
    let mut path: Option<String> = None;
    let mut depth: Option<usize> = None;
    if let Some(query) = uri.query()
        && !query.is_empty()
    {
        for pair in query.split('&') {
            if pair.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "invalid_query"));
            }
            let (raw_key, raw_value) = pair
                .split_once('=')
                .ok_or((StatusCode::BAD_REQUEST, "invalid_query"))?;
            match raw_key {
                "expected_generation" => {
                    if expected_generation.is_some() {
                        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
                    }
                    let parsed: u64 = raw_value
                        .parse()
                        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid_query"))?;
                    if parsed == 0 {
                        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
                    }
                    expected_generation = Some(parsed);
                }
                "path" => {
                    if path.is_some() {
                        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
                    }
                    let decoded = decode_query_component(raw_value)
                        .map_err(|code| (StatusCode::BAD_REQUEST, code))?;
                    path = Some(decoded);
                }
                "depth" if is_tree => {
                    if depth.is_some() {
                        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
                    }
                    let parsed: usize = raw_value
                        .parse()
                        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid_query"))?;
                    if !(1..=FILE_TREE_MAX_DEPTH).contains(&parsed) {
                        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
                    }
                    depth = Some(parsed);
                }
                _ => return Err((StatusCode::BAD_REQUEST, "invalid_query")),
            }
        }
    }
    let Some(expected_generation) = expected_generation else {
        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
    };
    let path = match path {
        Some(path) => path,
        None if is_tree => String::new(),
        None => return Err((StatusCode::BAD_REQUEST, "invalid_path")),
    };
    Ok(FileQuery {
        expected_generation,
        path,
        depth: if is_tree {
            Some(depth.unwrap_or(FILE_TREE_MAX_DEPTH))
        } else {
            None
        },
    })
}

fn file_daemon_error_status(code: &str) -> StatusCode {
    match code {
        "invalid_request" | "invalid_path" => StatusCode::BAD_REQUEST,
        "git_path_forbidden" | "symlink_not_allowed" | "permission_denied" => StatusCode::FORBIDDEN,
        "file_not_found" | "instance_not_found" => StatusCode::NOT_FOUND,
        "generation_mismatch"
        | "session_binding_mismatch"
        | "account_mismatch"
        | "execution_account_mismatch"
        | "execution_account_unavailable"
        | "environment_mismatch" => StatusCode::CONFLICT,
        "response_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
        "non_regular_file" | "not_a_directory" | "unreadable" | "invalid_directory" => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        "concurrency_limit_exceeded" => StatusCode::TOO_MANY_REQUESTS,
        "timeout" => StatusCode::GATEWAY_TIMEOUT,
        "unsupported_platform" => StatusCode::NOT_IMPLEMENTED,
        _ => StatusCode::BAD_GATEWAY,
    }
}

fn file_envelope_error_response(
    status: StatusCode,
    request_id: String,
    action: &'static str,
    binding: Option<FileSessionBinding>,
    path: String,
    error: &'static str,
) -> Response {
    (
        status,
        Json(FileEnvelope {
            request_id,
            action: action.to_owned(),
            ok: false,
            binding,
            path,
            complete: false,
            truncated: false,
            truncation_reason: None,
            content_kind: None,
            nodes: Vec::new(),
            content: None,
            size_bytes: None,
            digest: None,
            error: Some(error.to_owned()),
        }),
    )
        .into_response()
}

async fn get_session_file_tree(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Response {
    handle_session_file_request(state, context, id, uri, FILE_ACTION_TREE).await
}

async fn get_session_file_read(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Response {
    handle_session_file_request(state, context, id, uri, FILE_ACTION_READ).await
}

async fn handle_session_file_request(
    state: AppState,
    context: AuthContext,
    session_id: String,
    uri: Uri,
    action: &'static str,
) -> Response {
    let is_tree = action == FILE_ACTION_TREE;
    let request_id = format!("fil_{}", &auth::generate_token()[..24]);
    let query = match parse_file_query(&uri, is_tree) {
        Ok(query) => query,
        Err((status, code)) => {
            return file_envelope_error_response(
                status,
                request_id,
                action,
                None,
                String::new(),
                code,
            );
        }
    };
    let session = match state
        .store
        .find_chat_session_for_account(&session_id, context.account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => {
            return file_envelope_error_response(
                StatusCode::NOT_FOUND,
                request_id,
                action,
                None,
                query.path,
                "not_found",
            );
        }
        Err(_) => {
            tracing::error!("file request session lookup failed");
            return file_envelope_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                request_id,
                action,
                None,
                query.path,
                "internal_error",
            );
        }
    };
    let record = match state
        .store
        .find_directory_for_account(&session.environment_id, context.account_id)
    {
        Ok(Some(record)) => record,
        Ok(None) => {
            return file_envelope_error_response(
                StatusCode::NOT_FOUND,
                request_id,
                action,
                None,
                query.path,
                "not_found",
            );
        }
        Err(_) => {
            tracing::error!("file request environment lookup failed");
            return file_envelope_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                request_id,
                action,
                None,
                query.path,
                "internal_error",
            );
        }
    };
    let binding = FileSessionBinding {
        account: context.username.clone(),
        session_id: session.id.clone(),
        environment_id: session.environment_id.clone(),
        instance_id: session.instance_id.clone(),
        system_account: record.system_account.clone(),
        connection_generation: query.expected_generation,
        root: session.canonical_directory.clone(),
    };

    if let Err(code) = validate_relative_file_path(&query.path, is_tree) {
        let status = if code == "git_path_forbidden" {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::BAD_REQUEST
        };
        return file_envelope_error_response(
            status,
            request_id,
            action,
            Some(binding),
            query.path,
            code,
        );
    }

    match record.identity_status.as_deref() {
        Some("active") => {}
        Some("revoked") => {
            return file_envelope_error_response(
                StatusCode::CONFLICT,
                request_id,
                action,
                Some(binding),
                query.path,
                "environment_revoked",
            );
        }
        _ => {
            return file_envelope_error_response(
                StatusCode::CONFLICT,
                request_id,
                action,
                Some(binding),
                query.path,
                "environment_unavailable",
            );
        }
    }
    match state.presence.current_generation(&session.environment_id) {
        None => {
            return file_envelope_error_response(
                StatusCode::CONFLICT,
                request_id,
                action,
                Some(binding),
                query.path,
                "environment_offline",
            );
        }
        Some(current_generation) if current_generation != query.expected_generation => {
            return file_envelope_error_response(
                StatusCode::CONFLICT,
                request_id,
                action,
                Some(binding),
                query.path,
                "generation_mismatch",
            );
        }
        Some(_) => {}
    }

    if !valid_canonical_directory(&binding.root)
        || state
            .targets
            .daemon_capabilities(&session.environment_id, query.expected_generation)
            .is_ok_and(|caps| caps.windows_direct_chat)
    {
        return file_envelope_error_response(
            StatusCode::NOT_IMPLEMENTED,
            request_id,
            action,
            Some(binding),
            query.path,
            "unsupported_platform",
        );
    }
    let file_request = FileRequest {
        message_type: FILE_REQUEST_TYPE.to_owned(),
        request_id: request_id.clone(),
        session_id: session.id.clone(),
        environment_id: session.environment_id.clone(),
        instance_id: session.instance_id.clone(),
        expected_system_account: record.system_account.clone(),
        expected_generation: query.expected_generation,
        root: session.canonical_directory.clone(),
        action: action.to_owned(),
        path: query.path.clone(),
        max_depth: query.depth,
    };

    match state.targets.request_file(file_request).await {
        Ok((generation, response)) => {
            let mut confirmed_binding = binding;
            confirmed_binding.connection_generation = generation;
            let status = if response.ok {
                StatusCode::OK
            } else {
                file_daemon_error_status(response.error.as_deref().unwrap_or("target_mismatch"))
            };
            tracing::info!(
                request_id = %response.request_id,
                session_id = %response.session_id,
                environment_id = %response.environment_id,
                instance_id = %response.instance_id,
                action,
                ok = response.ok,
                error = response.error.as_deref().unwrap_or("none"),
                "file request completed"
            );
            (
                status,
                Json(FileEnvelope {
                    request_id: response.request_id,
                    action: response.action,
                    ok: response.ok,
                    binding: Some(confirmed_binding),
                    path: response.path,
                    complete: response.complete,
                    truncated: response.truncated,
                    truncation_reason: response.truncation_reason,
                    content_kind: response.content_kind,
                    nodes: response.nodes,
                    content: response.content,
                    size_bytes: response.size_bytes,
                    digest: response.digest,
                    error: response.error,
                }),
            )
                .into_response()
        }
        Err(TargetError::GenerationMismatch) => file_envelope_error_response(
            StatusCode::CONFLICT,
            request_id,
            action,
            Some(binding),
            query.path,
            "generation_mismatch",
        ),
        Err(TargetError::ConcurrencyLimit) => file_envelope_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            request_id,
            action,
            Some(binding),
            query.path,
            "concurrency_limit_exceeded",
        ),
        Err(TargetError::Timeout) => file_envelope_error_response(
            StatusCode::GATEWAY_TIMEOUT,
            request_id,
            action,
            Some(binding),
            query.path,
            "timeout",
        ),
        Err(TargetError::Unavailable) => file_envelope_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            request_id,
            action,
            Some(binding),
            query.path,
            "target_unavailable",
        ),
        Err(TargetError::Mismatch | TargetError::InvalidResponse) => file_envelope_error_response(
            StatusCode::BAD_GATEWAY,
            request_id,
            action,
            Some(binding),
            query.path,
            "target_mismatch",
        ),
    }
}

struct GitQuery {
    expected_generation: u64,
    path: String,
    scope: Option<GitDiffScope>,
}

fn parse_git_query(uri: &Uri, is_diff: bool) -> Result<GitQuery, (StatusCode, &'static str)> {
    let mut expected_generation: Option<u64> = None;
    let mut path: Option<String> = None;
    let mut scope: Option<GitDiffScope> = None;
    if let Some(query) = uri.query()
        && !query.is_empty()
    {
        for pair in query.split('&') {
            if pair.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "invalid_query"));
            }
            let (raw_key, raw_value) = pair
                .split_once('=')
                .ok_or((StatusCode::BAD_REQUEST, "invalid_query"))?;
            match raw_key {
                "expected_generation" => {
                    if expected_generation.is_some() {
                        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
                    }
                    let parsed: u64 = raw_value
                        .parse()
                        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid_query"))?;
                    if parsed == 0 {
                        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
                    }
                    expected_generation = Some(parsed);
                }
                "path" if is_diff => {
                    if path.is_some() {
                        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
                    }
                    let decoded = decode_query_component(raw_value)
                        .map_err(|code| (StatusCode::BAD_REQUEST, code))?;
                    path = Some(decoded);
                }
                "scope" if is_diff => {
                    if scope.is_some() {
                        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
                    }
                    let parsed = match raw_value {
                        "staged" => GitDiffScope::Staged,
                        "unstaged" => GitDiffScope::Unstaged,
                        _ => return Err((StatusCode::BAD_REQUEST, "invalid_query")),
                    };
                    scope = Some(parsed);
                }
                _ => return Err((StatusCode::BAD_REQUEST, "invalid_query")),
            }
        }
    }
    let Some(expected_generation) = expected_generation else {
        return Err((StatusCode::BAD_REQUEST, "invalid_query"));
    };
    Ok(GitQuery {
        expected_generation,
        path: if is_diff {
            path.unwrap_or_default()
        } else {
            String::new()
        },
        scope: if is_diff {
            Some(scope.unwrap_or(GitDiffScope::Unstaged))
        } else {
            None
        },
    })
}

fn git_daemon_error_status(code: &str) -> StatusCode {
    match code {
        "not_a_git_repository" | "invalid_git_metadata" | "git_failed" => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        "git_metadata_outside_root" | "git_config_forbidden" => StatusCode::FORBIDDEN,
        "git_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        other => file_daemon_error_status(other),
    }
}

fn git_envelope_error_response(
    status: StatusCode,
    request_id: String,
    action: &'static str,
    binding: Option<FileSessionBinding>,
    path: String,
    scope: Option<GitDiffScope>,
    error: &'static str,
) -> Response {
    (
        status,
        Json(GitEnvelope {
            request_id,
            action: action.to_owned(),
            ok: false,
            binding,
            path,
            complete: false,
            truncated: false,
            truncation_reason: None,
            content_kind: None,
            repo: None,
            diff_scope: scope,
            baseline: None,
            status_entries: Vec::new(),
            content: None,
            size_bytes: None,
            digest: None,
            binary: false,
            submodule: false,
            renamed: false,
            error: Some(error.to_owned()),
        }),
    )
        .into_response()
}

async fn get_session_git_status(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Response {
    handle_session_git_request(state, context, id, uri, GIT_ACTION_STATUS).await
}

async fn get_session_git_diff(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Response {
    handle_session_git_request(state, context, id, uri, GIT_ACTION_DIFF).await
}

async fn handle_session_git_request(
    state: AppState,
    context: AuthContext,
    session_id: String,
    uri: Uri,
    action: &'static str,
) -> Response {
    let is_diff = action == GIT_ACTION_DIFF;
    let request_id = format!("git_{}", &auth::generate_token()[..24]);
    let query = match parse_git_query(&uri, is_diff) {
        Ok(query) => query,
        Err((status, code)) => {
            return git_envelope_error_response(
                status,
                request_id,
                action,
                None,
                String::new(),
                None,
                code,
            );
        }
    };
    let session = match state
        .store
        .find_chat_session_for_account(&session_id, context.account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => {
            return git_envelope_error_response(
                StatusCode::NOT_FOUND,
                request_id,
                action,
                None,
                query.path,
                query.scope,
                "not_found",
            );
        }
        Err(_) => {
            tracing::error!("git request session lookup failed");
            return git_envelope_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                request_id,
                action,
                None,
                query.path,
                query.scope,
                "internal_error",
            );
        }
    };
    let record = match state
        .store
        .find_directory_for_account(&session.environment_id, context.account_id)
    {
        Ok(Some(record)) => record,
        Ok(None) => {
            return git_envelope_error_response(
                StatusCode::NOT_FOUND,
                request_id,
                action,
                None,
                query.path,
                query.scope,
                "not_found",
            );
        }
        Err(_) => {
            tracing::error!("git request environment lookup failed");
            return git_envelope_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                request_id,
                action,
                None,
                query.path,
                query.scope,
                "internal_error",
            );
        }
    };
    let binding = FileSessionBinding {
        account: context.username.clone(),
        session_id: session.id.clone(),
        environment_id: session.environment_id.clone(),
        instance_id: session.instance_id.clone(),
        system_account: record.system_account.clone(),
        connection_generation: query.expected_generation,
        root: session.canonical_directory.clone(),
    };

    if is_diff && let Err(code) = validate_relative_file_path(&query.path, true) {
        let status = if code == "git_path_forbidden" {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::BAD_REQUEST
        };
        return git_envelope_error_response(
            status,
            request_id,
            action,
            Some(binding),
            query.path,
            query.scope,
            code,
        );
    }

    match record.identity_status.as_deref() {
        Some("active") => {}
        Some("revoked") => {
            return git_envelope_error_response(
                StatusCode::CONFLICT,
                request_id,
                action,
                Some(binding),
                query.path,
                query.scope,
                "environment_revoked",
            );
        }
        _ => {
            return git_envelope_error_response(
                StatusCode::CONFLICT,
                request_id,
                action,
                Some(binding),
                query.path,
                query.scope,
                "environment_unavailable",
            );
        }
    }
    match state.presence.current_generation(&session.environment_id) {
        None => {
            return git_envelope_error_response(
                StatusCode::CONFLICT,
                request_id,
                action,
                Some(binding),
                query.path,
                query.scope,
                "environment_offline",
            );
        }
        Some(current_generation) if current_generation != query.expected_generation => {
            return git_envelope_error_response(
                StatusCode::CONFLICT,
                request_id,
                action,
                Some(binding),
                query.path,
                query.scope,
                "generation_mismatch",
            );
        }
        Some(_) => {}
    }

    if !valid_canonical_directory(&binding.root)
        || state
            .targets
            .daemon_capabilities(&session.environment_id, query.expected_generation)
            .is_ok_and(|caps| caps.windows_direct_chat)
    {
        return git_envelope_error_response(
            StatusCode::NOT_IMPLEMENTED,
            request_id,
            action,
            Some(binding),
            query.path,
            query.scope,
            "unsupported_platform",
        );
    }
    let git_request = GitRequest {
        message_type: GIT_REQUEST_TYPE.to_owned(),
        request_id: request_id.clone(),
        session_id: session.id.clone(),
        environment_id: session.environment_id.clone(),
        instance_id: session.instance_id.clone(),
        expected_system_account: record.system_account.clone(),
        expected_generation: query.expected_generation,
        root: session.canonical_directory.clone(),
        action: action.to_owned(),
        path: query.path.clone(),
        scope: query.scope,
    };

    match state.targets.request_git(git_request).await {
        Ok((generation, response)) => {
            let mut confirmed_binding = binding;
            confirmed_binding.connection_generation = generation;
            let status = if response.ok {
                StatusCode::OK
            } else {
                git_daemon_error_status(response.error.as_deref().unwrap_or("target_mismatch"))
            };
            tracing::info!(
                request_id = %response.request_id,
                session_id = %response.session_id,
                environment_id = %response.environment_id,
                instance_id = %response.instance_id,
                action,
                ok = response.ok,
                error = response.error.as_deref().unwrap_or("none"),
                "git request completed"
            );
            (
                status,
                Json(GitEnvelope {
                    request_id: response.request_id,
                    action: response.action,
                    ok: response.ok,
                    binding: Some(confirmed_binding),
                    path: response.path,
                    complete: response.complete,
                    truncated: response.truncated,
                    truncation_reason: response.truncation_reason,
                    content_kind: response.content_kind,
                    repo: response.repo,
                    diff_scope: response.scope,
                    baseline: response.baseline,
                    status_entries: response.status_entries,
                    content: response.content,
                    size_bytes: response.size_bytes,
                    digest: response.digest,
                    binary: response.binary,
                    submodule: response.submodule,
                    renamed: response.renamed,
                    error: response.error,
                }),
            )
                .into_response()
        }
        Err(TargetError::GenerationMismatch) => git_envelope_error_response(
            StatusCode::CONFLICT,
            request_id,
            action,
            Some(binding),
            query.path,
            query.scope,
            "generation_mismatch",
        ),
        Err(TargetError::ConcurrencyLimit) => git_envelope_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            request_id,
            action,
            Some(binding),
            query.path,
            query.scope,
            "concurrency_limit_exceeded",
        ),
        Err(TargetError::Timeout) => git_envelope_error_response(
            StatusCode::GATEWAY_TIMEOUT,
            request_id,
            action,
            Some(binding),
            query.path,
            query.scope,
            "timeout",
        ),
        Err(TargetError::Unavailable) => git_envelope_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            request_id,
            action,
            Some(binding),
            query.path,
            query.scope,
            "target_unavailable",
        ),
        Err(TargetError::Mismatch | TargetError::InvalidResponse) => git_envelope_error_response(
            StatusCode::BAD_GATEWAY,
            request_id,
            action,
            Some(binding),
            query.path,
            query.scope,
            "target_mismatch",
        ),
    }
}

async fn get_chat_session(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let detail = match state.store.chat_session_detail(&id, context.account_id) {
        Ok(Some(detail)) => detail,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => {
            tracing::error!("chat session lookup failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    };
    let events = chat_events_json(detail.events);
    let generation = state
        .presence
        .current_generation(&detail.session.environment_id);
    let (capabilities, supports_interrupt, interrupt_capability, projection) = generation
        .map(|generation| {
            let view = state.targets.session_capabilities_view(
                &detail.session.environment_id,
                generation,
                &detail.session.instance_id,
                Some(&detail.session.id),
            );
            let has_record = state.targets.has_instance_capabilities(
                &detail.session.environment_id,
                generation,
                &detail.session.instance_id,
            );
            (
                view.interactions,
                view.supports_interrupt,
                view.interrupt_capability,
                has_record.then_some(view.capabilities),
            )
        })
        .unwrap_or((Vec::new(), false, "unknown", None));
    let mut body = json!({
        "session": chat_session_json_for_context(&detail.session, &context),
        "requests": detail.requests.iter().map(|request| chat_request_json_for_context(request, &context)).collect::<Vec<_>>(),
        "events": events,
        "interactions": detail.interactions.iter().map(chat_interaction_json).collect::<Vec<_>>(),
        "latest_seq": detail.latest_seq,
        "last_seq": detail.last_seq,
        "has_more": detail.event_has_more,
        "next_cursor": detail.next_cursor,
        "pending_interaction_count": detail.pending_interaction_count,
        "active_request_id": detail.active_request_id,
        "stop_pending": detail.stop_pending,
        "needs_verification": detail.needs_verification,
        "verification_reason": detail.verification_reason,
        "continuation_available": detail.continuation_available,
        "continuation_unavailable_reason": detail.continuation_unavailable_reason,
        // Compat fields unchanged; the nested projection is `null` until an
        // instance-level record exists for the current generation.
        "target_capabilities": {
            "interactions": capabilities,
            "supports_interrupt": supports_interrupt,
            "interrupt_capability": interrupt_capability,
            "capabilities": projection,
        },
    });
    if context.bearer().is_none() {
        body["is_delegation_child"] = json!(detail.is_delegation_child);
        if let Some(initial) = detail.initial_delegation {
            body["initial_delegation"] = initial;
        }
        if !state.targets.permits_delegation_parent(&detail.session) {
            body["delegation_dispatch_allowed"] = json!(false);
        }
    }
    Json(body).into_response()
}

/// Read-only authoritative request state used by recovery clients. This route
/// never dispatches, retries, approves, or changes the request state.
async fn get_chat_request_state(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let (request, session) = match state
        .store
        .chat_request_state_for_account(&id, context.account_id)
    {
        Ok(Some(state)) => state,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    Json(json!({
        "request": chat_request_json_for_context(&request, &context),
        "session_id": session.id,
        "environment_id": request.environment_id,
        "connection_generation": state.presence.current_generation(&request.environment_id),
        "needs_verification": session.needs_verification,
        "verification_reason": session.verification_reason,
        "continuation_available": session.continuation_unavailable_reason.is_none(),
        "continuation_unavailable_reason": session.continuation_unavailable_reason,
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StopChatPayload {
    connection_generation: u64,
}

fn record_stop_failure(
    state: &AppState,
    account_id: i64,
    session_id: &str,
    request_id: &str,
    error: &'static str,
) {
    match state.store.fail_chat_stop(
        session_id,
        request_id,
        account_id,
        error,
        auth::now_unix_secs(),
    ) {
        Ok(Some(event)) => broadcast_chat_record(state, account_id, event),
        Ok(None) => {}
        Err(_) => tracing::error!(
            session_id = %session_id,
            request_id = %request_id,
            error,
            "chat stop failure persistence failed"
        ),
    }
}

async fn stop_chat(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<StopChatPayload>, JsonRejection>,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let expected_epoch = match crate::delegation::parse_optional_controller_epoch(&headers) {
        Ok(epoch) => epoch,
        Err(response) => return response,
    };
    let Ok(Json(payload)) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if payload.connection_generation == 0 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let session = match state
        .store
        .find_chat_session_for_account(&id, context.account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => {
            tracing::error!("chat stop session lookup failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    };
    let (controller_kind, controller_id, bearer_token_id) =
        crate::delegation::controller_from_auth_context(&context);
    let controller_expectation = crate::delegation_db::ControllerExpectation {
        identity: crate::delegation_db::ControllerIdentity {
            kind: controller_kind,
            id: &controller_id,
        },
        expected_epoch,
        bearer_token_id,
    };
    if let Err(error) = state.store.check_session_controller_access(
        &session.id,
        context.account_id,
        Some(controller_expectation),
        auth::now_unix_secs(),
    ) {
        return crate::delegation::delegation_db_error_response(error);
    }
    let record = match chat_environment_error(&state, &context, &session.environment_id) {
        Ok(record) => record,
        Err((status, code)) => return chat_error_with_state(status, code, "failed"),
    };
    if state.presence.current_generation(&session.environment_id)
        != Some(payload.connection_generation)
    {
        return chat_error_with_state(StatusCode::CONFLICT, "target_generation_mismatch", "failed");
    }
    if !state.targets.supports_interrupt_for_session(
        &session.environment_id,
        payload.connection_generation,
        &session.instance_id,
        Some(&session.id),
    ) {
        return chat_error_with_state(
            StatusCode::UNPROCESSABLE_ENTITY,
            "interrupt_unsupported",
            "failed",
        );
    }
    let active = match state
        .store
        .active_chat_request_for_account(&session.id, context.account_id)
    {
        Ok(Some(active)) => active,
        Ok(None) => return chat_error_with_state(StatusCode::CONFLICT, "no_active_turn", "failed"),
        Err(_) => {
            tracing::error!("chat stop active request lookup failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    };
    match state.store.begin_chat_stop_with_controller(
        &session.id,
        &active.request_id,
        context.account_id,
        context.control_authorization(crate::token::Capability::ControlStop),
        auth::now_unix_secs(),
        Some(controller_expectation),
    ) {
        Ok(crate::db::BeginChatStopResult::Created(event)) => {
            broadcast_chat_record(&state, context.account_id, event);
        }
        Ok(crate::db::BeginChatStopResult::AlreadyPending) => {
            return (
                StatusCode::ACCEPTED,
                Json(json!({"state": "stop_requested", "request_id": active.request_id})),
            )
                .into_response();
        }
        Ok(crate::db::BeginChatStopResult::NoActiveTurn) => {
            return chat_error_with_state(StatusCode::CONFLICT, "no_active_turn", "failed");
        }
        Err(crate::db::ControlWriteError::Delegation(error)) => {
            return crate::delegation::delegation_db_error_response(error);
        }
        Err(crate::db::ControlWriteError::Store(
            err @ (StoreError::TokenNotFound | StoreError::TokenScopeExceeded),
        )) => {
            return token_store_error(err);
        }
        Err(_) => {
            tracing::error!("chat stop marker persistence failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    }
    let stop = ChatStop {
        message_type: CHAT_STOP_TYPE.to_owned(),
        request_id: active.request_id.clone(),
        session_id: session.id.clone(),
        environment_id: session.environment_id.clone(),
        connection_generation: payload.connection_generation,
        expected_system_account: record.system_account.clone(),
    };
    let result = state
        .targets
        .stop_chat(payload.connection_generation, &record.system_account, stop)
        .await;
    match result {
        Ok(ack) => match ack.outcome {
            StopOutcome::Accepted => {
                tracing::info!(
                    session_id = %session.id,
                    request_id = %active.request_id,
                    environment_id = %session.environment_id,
                    "chat stop acknowledged"
                );
                (
                    StatusCode::ACCEPTED,
                    Json(json!({"state": "stop_requested", "request_id": active.request_id})),
                )
                    .into_response()
            }
            StopOutcome::NotActive => {
                record_stop_failure(
                    &state,
                    context.account_id,
                    &session.id,
                    &active.request_id,
                    "not_active",
                );
                chat_error_with_state(StatusCode::CONFLICT, "not_active", "failed")
            }
            StopOutcome::Unauthorized => {
                record_stop_failure(
                    &state,
                    context.account_id,
                    &session.id,
                    &active.request_id,
                    "unauthorized",
                );
                chat_error_with_state(StatusCode::CONFLICT, "unauthorized", "failed")
            }
            StopOutcome::Conflict => {
                record_stop_failure(
                    &state,
                    context.account_id,
                    &session.id,
                    &active.request_id,
                    "conflict",
                );
                chat_error_with_state(StatusCode::CONFLICT, "conflict", "failed")
            }
            StopOutcome::Failed => {
                record_stop_failure(
                    &state,
                    context.account_id,
                    &session.id,
                    &active.request_id,
                    "stop_failed",
                );
                chat_error_with_state(StatusCode::BAD_GATEWAY, "stop_failed", "failed")
            }
        },
        Err(TargetError::Timeout) => {
            // The frame may have reached the Daemon; keep the persisted stop
            // marker waiting for an authoritative terminal instead of faking
            // either failure or interruption.
            (
                StatusCode::ACCEPTED,
                Json(json!({"state": "stop_requested", "request_id": active.request_id})),
            )
                .into_response()
        }
        Err(TargetError::GenerationMismatch) => {
            record_stop_failure(
                &state,
                context.account_id,
                &session.id,
                &active.request_id,
                "target_generation_mismatch",
            );
            chat_error_with_state(StatusCode::CONFLICT, "target_generation_mismatch", "failed")
        }
        Err(TargetError::Unavailable) | Err(TargetError::ConcurrencyLimit) => {
            record_stop_failure(
                &state,
                context.account_id,
                &session.id,
                &active.request_id,
                "target_unavailable",
            );
            chat_error_with_state(
                StatusCode::SERVICE_UNAVAILABLE,
                "target_unavailable",
                "failed",
            )
        }
        Err(TargetError::Mismatch | TargetError::InvalidResponse) => {
            record_stop_failure(
                &state,
                context.account_id,
                &session.id,
                &active.request_id,
                "target_mismatch",
            );
            chat_error_with_state(StatusCode::BAD_GATEWAY, "target_mismatch", "failed")
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct InteractionReplyPayload {
    decision: String,
    #[serde(default)]
    answer: Option<StrictValue>,
    #[serde(default)]
    message: Option<String>,
}

fn interaction_error(status: StatusCode, code: &'static str, state: &str) -> Response {
    (status, Json(json!({ "error": code, "state": state }))).into_response()
}

fn truncate_answer_summary(mut value: String) -> String {
    while value.len() > clowder_protocol::MAX_INTERACTION_ANSWER_SUMMARY_BYTES {
        value.pop();
    }
    value
}

fn validate_question_decision(
    spec: &ChatEventData,
    decision: InteractionDecision,
    answer: Option<&std::collections::BTreeMap<String, InteractionAnswerValue>>,
) -> Result<Option<String>, &'static str> {
    let ChatEventData::Question {
        fields,
        cancellable,
        unsupported,
        ..
    } = spec
    else {
        return Err("interaction_mismatch");
    };
    if decision == InteractionDecision::Cancel {
        return if *cancellable {
            Ok(None)
        } else {
            Err("not_cancellable")
        };
    }
    if *unsupported {
        return Err("unsupported");
    }
    let answer = answer.ok_or("invalid_answer")?;
    let mut summaries = Vec::new();
    for (key, value) in answer {
        let field = fields
            .iter()
            .find(|field| &field.key == key)
            .ok_or("invalid_answer")?;
        match (field.kind.as_str(), value) {
            ("string", InteractionAnswerValue::Text(text)) => {
                let option = field.options.iter().find(|option| option.value == *text);
                if option.is_none() && !field.custom {
                    return Err("invalid_answer");
                }
                summaries.push(option.map_or_else(
                    || format!("已提交自定义回答（{} 字符）", text.chars().count()),
                    |option| option.label.clone(),
                ));
            }
            ("multiselect", InteractionAnswerValue::Options(options)) => {
                for selected in options {
                    let option = field
                        .options
                        .iter()
                        .find(|option| option.value == *selected)
                        .ok_or("invalid_answer")?;
                    summaries.push(option.label.clone());
                }
            }
            _ => return Err("invalid_answer"),
        }
    }
    for field in fields {
        let value = answer.get(&field.key);
        let present = match value {
            Some(InteractionAnswerValue::Text(text)) => !text.is_empty(),
            Some(InteractionAnswerValue::Options(options)) => !options.is_empty(),
            None => false,
        };
        if field.required && !present {
            return Err("missing_required_answer");
        }
    }
    Ok(Some(truncate_answer_summary(summaries.join(", "))))
}

async fn reply_chat_interaction(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    AxumPath((session_id, interaction_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<InteractionReplyPayload>, JsonRejection>,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let expected_epoch = match crate::delegation::parse_optional_controller_epoch(&headers) {
        Ok(epoch) => epoch,
        Err(response) => return response,
    };
    let Ok(Json(payload)) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let session = match state
        .store
        .find_chat_session_for_account(&session_id, context.account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    let (controller_kind, controller_id, bearer_token_id) =
        crate::delegation::controller_from_auth_context(&context);
    let controller_expectation = crate::delegation_db::ControllerExpectation {
        identity: crate::delegation_db::ControllerIdentity {
            kind: controller_kind,
            id: &controller_id,
        },
        expected_epoch,
        bearer_token_id,
    };
    if let Err(error) = state.store.check_session_controller_access(
        &session.id,
        context.account_id,
        Some(controller_expectation),
        auth::now_unix_secs(),
    ) {
        return crate::delegation::delegation_db_error_response(error);
    }
    let Ok(decision) = serde_json::from_value::<InteractionDecision>(json!(payload.decision))
    else {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_decision");
    };
    let answer =
        match payload.answer.map(StrictValue::into_inner).map(
            serde_json::from_value::<std::collections::BTreeMap<String, InteractionAnswerValue>>,
        ) {
            Some(Ok(answer)) => Some(answer),
            Some(Err(_)) => {
                return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_answer");
            }
            None => None,
        };
    let interaction = match state.store.find_chat_interaction_for_account(
        &session_id,
        &interaction_id,
        context.account_id,
    ) {
        Ok(Some(interaction)) => interaction,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    if interaction.state != "pending" {
        return (
            StatusCode::CONFLICT,
            Json(json!({"state": interaction.state, "outcome": interaction.outcome})),
        )
            .into_response();
    }
    let kind = match interaction.kind.as_str() {
        "permission" => InteractionKind::Permission,
        "question" => InteractionKind::Question,
        _ => return error_response(StatusCode::NOT_FOUND, "not_found"),
    };
    let mut reply = ChatInteractionReply {
        message_type: clowder_protocol::CHAT_INTERACTION_REPLY_TYPE.to_owned(),
        interaction_id: interaction.interaction_id.clone(),
        request_id: interaction.request_id.clone(),
        session_id: interaction.session_id.clone(),
        environment_id: interaction.environment_id.clone(),
        expected_system_account: String::new(),
        kind,
        decision,
        answer: answer.clone(),
        message: payload.message.clone(),
    };
    if !valid_chat_opaque(
        &interaction.interaction_id,
        clowder_protocol::MAX_INTERACTION_ID_CHARS,
    ) {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    }
    let environment = match chat_environment_error(&state, &context, &interaction.environment_id) {
        Ok(environment) => environment,
        Err((status, code)) => {
            return interaction_error(status, code, &interaction.state);
        }
    };
    reply.expected_system_account = environment.system_account;
    if state
        .presence
        .current_generation(&interaction.environment_id)
        != Some(interaction.connection_generation)
    {
        return interaction_error(
            StatusCode::CONFLICT,
            "target_generation_mismatch",
            &interaction.state,
        );
    }
    let instance_id = session.instance_id;
    if !state.targets.supports_interaction_for_session(
        &interaction.environment_id,
        interaction.connection_generation,
        &instance_id,
        Some(&session_id),
        kind,
    ) {
        return interaction_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported",
            &interaction.state,
        );
    }
    let spec = match serde_json::from_str::<ChatEventData>(&interaction.spec_json) {
        Ok(spec) => spec,
        Err(_) => {
            return interaction_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_interaction",
                &interaction.state,
            );
        }
    };
    let answer_summary = match (kind, &spec) {
        (InteractionKind::Permission, ChatEventData::Permission { .. }) => None,
        (InteractionKind::Question, ChatEventData::Question { .. }) => {
            if !matches!(
                decision,
                InteractionDecision::Reply | InteractionDecision::Cancel
            ) {
                return interaction_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_decision",
                    &interaction.state,
                );
            }
            match validate_question_decision(&spec, decision, answer.as_ref()) {
                Ok(summary) => summary,
                Err(code) => {
                    return interaction_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        code,
                        &interaction.state,
                    );
                }
            }
        }
        _ => {
            return interaction_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "interaction_mismatch",
                &interaction.state,
            );
        }
    };
    // Protocol validation also enforces kind/decision compatibility, bounded
    // messages and answer sizes before any state is claimed.
    if !validate_interaction_reply(&reply) {
        return interaction_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_decision",
            &interaction.state,
        );
    }
    // A permission reject message is only valid when the effective session
    // capability explicitly supports it. Refuse before claiming the
    // interaction so an unsupported capability never consumes or permanently
    // settles the pending upstream approval.
    if kind == InteractionKind::Permission
        && decision == InteractionDecision::Reject
        && reply.message.is_some()
        && state
            .targets
            .capability_projection(
                &interaction.environment_id,
                interaction.connection_generation,
                &instance_id,
                Some(&session_id),
            )
            .supports_permission_reject_message
            .state
            != clowder_protocol::CapabilityState::Supported
    {
        return interaction_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported",
            &interaction.state,
        );
    }
    #[cfg(test)]
    crate::delegation::run_async_redeem_hook_for_test(
        &state.delegation_handles,
        &state.targets,
        crate::delegation::TestRedeemHookPoint::BeforeGenerationGate,
    )
    .await;
    let claimed = match state.targets.with_generation_current(
        &interaction.environment_id,
        interaction.connection_generation,
        || {
            let result = state.store.claim_chat_interaction_with_controller(
                &interaction,
                context.account_id,
                decision.as_str(),
                answer_summary.as_deref(),
                context.control_authorization(crate::token::Capability::ControlInteractions),
                auth::now_unix_secs(),
                Some(controller_expectation),
            );
            if let Ok(crate::db::ClaimInteractionResult::Claimed(_, event)) = &result {
                broadcast_chat_record(&state, context.account_id, event.clone());
            }
            result
        },
    ) {
        Some(Ok(result)) => result,
        Some(Err(crate::db::ControlWriteError::Delegation(error))) => {
            return crate::delegation::delegation_db_error_response(error);
        }
        Some(Err(crate::db::ControlWriteError::Store(
            err @ (StoreError::TokenNotFound | StoreError::TokenScopeExceeded),
        ))) => {
            return token_store_error(err);
        }
        Some(Err(crate::db::ControlWriteError::Store(_))) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
        None => {
            return interaction_error(
                StatusCode::CONFLICT,
                "target_generation_mismatch",
                &interaction.state,
            );
        }
    };
    let crate::db::ClaimInteractionResult::Claimed(interaction, _event) = claimed else {
        return match claimed {
            crate::db::ClaimInteractionResult::Conflict(current) => (
                StatusCode::CONFLICT,
                Json(json!({"state": current.state, "outcome": current.outcome})),
            )
                .into_response(),
            crate::db::ClaimInteractionResult::NotFound => {
                error_response(StatusCode::NOT_FOUND, "not_found")
            }
            crate::db::ClaimInteractionResult::Claimed(_, _) => unreachable!(),
        };
    };
    tokio::spawn(dispatch_interaction_reply(
        state.clone(),
        context.account_id,
        interaction,
        reply,
    ));
    (StatusCode::ACCEPTED, Json(json!({ "state": "claimed" }))).into_response()
}

async fn dispatch_interaction_reply(
    state: AppState,
    account_id: i64,
    interaction: crate::db::ChatInteractionRecord,
    reply: ChatInteractionReply,
) {
    match state.store.find_chat_interaction_for_account(
        &interaction.session_id,
        &interaction.interaction_id,
        account_id,
    ) {
        Ok(Some(current)) if current.state == "claimed" => {}
        Ok(_) => return,
        Err(_) => {
            settle_interaction_uncertain(&state, account_id, &interaction, "failed");
            return;
        }
    }
    let system_account = match state
        .store
        .find_directory_for_account(&interaction.environment_id, account_id)
    {
        Ok(Some(record)) => record.system_account,
        _ => {
            settle_interaction_uncertain(&state, account_id, &interaction, "failed");
            return;
        }
    };
    let result = state
        .targets
        .reply_interaction(interaction.connection_generation, &system_account, reply)
        .await;
    let now = auth::now_unix_secs();
    let (new_state, outcome) = match result {
        Ok(ack) => match ack.outcome {
            InteractionOutcome::Applied => ("applied", "applied"),
            InteractionOutcome::NotPending => ("not_pending", "not_pending"),
            InteractionOutcome::Expired => ("expired", "expired"),
            InteractionOutcome::Unsupported => ("failed", "unsupported"),
            InteractionOutcome::Unauthorized => ("failed", "unauthorized"),
            InteractionOutcome::Conflict => ("failed", "conflict"),
            InteractionOutcome::Failed => ("failed", "failed"),
        },
        Err(TargetError::Timeout) => ("uncertain", "timeout"),
        Err(_) => ("uncertain", "failed"),
    };
    match state
        .store
        .settle_chat_interaction(&interaction, account_id, new_state, outcome, now)
    {
        Ok(Some((_interaction, event))) => broadcast_chat_record(&state, account_id, event),
        Ok(None) => {}
        Err(_) => tracing::error!(
            interaction_id = %interaction.interaction_id,
            "interaction settlement persistence failed"
        ),
    }
}

fn settle_interaction_uncertain(
    state: &AppState,
    account_id: i64,
    interaction: &crate::db::ChatInteractionRecord,
    outcome: &str,
) {
    match state.store.settle_chat_interaction(
        interaction,
        account_id,
        "uncertain",
        outcome,
        auth::now_unix_secs(),
    ) {
        Ok(Some((_interaction, event))) => broadcast_chat_record(state, account_id, event),
        Ok(None) => {}
        Err(_) => tracing::error!(
            interaction_id = %interaction.interaction_id,
            "interaction uncertain settlement persistence failed"
        ),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SendChatModel {
    provider_id: String,
    id: String,
    variant: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct BotSessionSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory: Option<clowder_protocol::BotMemory>,
    bot_id: String,
    version: i64,
    environment_id: String,
    instance_id: String,
    directory: String,
    canonical_directory: String,
    connection_generation: u64,
    provider_id: String,
    model_id: String,
    variant: String,
    prompt: String,
}

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChatReferenceHttp {
    pub(crate) kind: clowder_protocol::ReferenceKind,
    pub(crate) path: String,
    pub(crate) digest: String,
    pub(crate) binding: FileSessionBindingHttp,
    pub(crate) diff_scope: Option<GitDiffScope>,
    pub(crate) baseline: Option<String>,
}

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileSessionBindingHttp {
    pub(crate) account: String,
    pub(crate) session_id: String,
    pub(crate) environment_id: String,
    pub(crate) instance_id: String,
    pub(crate) system_account: String,
    pub(crate) connection_generation: u64,
    pub(crate) root: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SendChatPayload {
    request_id: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    environment_id: Option<String>,
    #[serde(default)]
    instance_id: Option<String>,
    #[serde(default)]
    directory: Option<String>,
    #[serde(default)]
    canonical_directory: Option<String>,
    #[serde(default)]
    connection_generation: Option<u64>,
    #[serde(default)]
    model: Option<SendChatModel>,
    #[serde(default)]
    bot_id: Option<String>,
    #[serde(default)]
    choice: Option<String>,
    text: String,
    #[serde(default)]
    references: Vec<ChatReferenceHttp>,
}

fn parse_http_chat_references(
    references: Vec<ChatReferenceHttp>,
) -> Result<(Vec<ChatReference>, String), &'static str> {
    let references = references
        .into_iter()
        .map(|reference| ChatReference {
            kind: reference.kind,
            path: reference.path,
            digest: reference.digest,
            binding: FileSessionBinding {
                account: reference.binding.account,
                session_id: reference.binding.session_id,
                environment_id: reference.binding.environment_id,
                instance_id: reference.binding.instance_id,
                system_account: reference.binding.system_account,
                connection_generation: reference.binding.connection_generation,
                root: reference.binding.root,
            },
            diff_scope: reference.diff_scope,
            baseline: reference.baseline,
        })
        .collect::<Vec<_>>();
    canonical_chat_references(&references)
}

pub(crate) fn has_files_scope(context: &AuthContext) -> bool {
    context.bearer().is_none_or(|bearer| {
        bearer
            .effective_scope
            .contains(&crate::token::Capability::Files)
    })
}

fn references_are_nonempty(references_json: &str) -> bool {
    references_json != "[]"
}

fn new_chat_attempt_id() -> String {
    format!("att_{}", &auth::generate_token()[..24])
}

impl BotSessionSnapshot {
    fn needs_capability_check(&self) -> bool {
        !self.prompt.is_empty() || self.memory.is_some()
    }

    fn from_bot(bot: &crate::db::BotRecord) -> Self {
        Self {
            memory: bot.memory.clone(),
            bot_id: bot.id.clone(),
            version: bot.version,
            environment_id: bot.environment_id.clone(),
            instance_id: bot.instance_id.clone(),
            directory: bot.directory.clone(),
            canonical_directory: bot.canonical_directory.clone(),
            connection_generation: bot.connection_generation,
            provider_id: bot.provider_id.clone(),
            model_id: bot.model_id.clone(),
            variant: bot.variant.clone(),
            prompt: bot.prompt.clone(),
        }
    }

    fn memory_scope(&self, account_id: i64) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(account_id.to_be_bytes());
        for part in [&self.bot_id, &self.environment_id, &self.instance_id] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }
}

fn bot_session_snapshot(
    session: &crate::db::ChatSessionRecord,
) -> Result<Option<BotSessionSnapshot>, &'static str> {
    let Some(snapshot) = session.bot_snapshot.as_deref() else {
        return session
            .bot_id
            .is_none()
            .then_some(None)
            .ok_or("invalid_bot_snapshot");
    };
    let snapshot = serde_json::from_str::<BotSessionSnapshot>(snapshot).map_err(|_| {
        tracing::error!(session_id = %session.id, "invalid bot session snapshot");
        "invalid_bot_snapshot"
    })?;
    if snapshot.connection_generation == 0
        || snapshot.version < 1
        || session.bot_id.as_deref() != Some(snapshot.bot_id.as_str())
        || session.environment_id != snapshot.environment_id
        || session.instance_id != snapshot.instance_id
        || session.directory != snapshot.directory
        || session.canonical_directory != snapshot.canonical_directory
        || session.provider_id != snapshot.provider_id
        || session.model_id != snapshot.model_id
        || session.variant != snapshot.variant
    {
        tracing::error!(session_id = %session.id, "invalid bot session snapshot binding");
        return Err("invalid_bot_snapshot");
    }
    Ok(Some(snapshot))
}

fn target_connection_changed(
    state: &AppState,
    context: &AuthContext,
    environment_id: &str,
) -> TargetProbeFailure {
    match target_environment(state, context, environment_id) {
        Err(failure) => failure,
        Ok(_) => target_error_failure(TargetError::GenerationMismatch),
    }
}

async fn probe_bot_chat_target(
    state: &AppState,
    context: &AuthContext,
    snapshot: &BotSessionSnapshot,
    explicit_generation: Option<u64>,
) -> Result<TargetProbeResult, TargetProbeFailure> {
    let generation = state
        .presence
        .current_generation(&snapshot.environment_id)
        .ok_or_else(|| target_connection_changed(state, context, &snapshot.environment_id))?;
    if explicit_generation.is_some_and(|value| value != generation) {
        return Err(target_error_failure(TargetError::GenerationMismatch));
    }
    if !clowder_protocol::valid_bot_prompt(&snapshot.prompt) {
        return Err(TargetProbeFailure {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_request",
        });
    }
    let unsupported = TargetProbeFailure {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        code: "capability_unsupported",
    };
    if snapshot.needs_capability_check() {
        let caps = state
            .targets
            .daemon_capabilities(&snapshot.environment_id, generation)
            .map_err(|_| target_connection_changed(state, context, &snapshot.environment_id))?;
        if (!snapshot.prompt.is_empty() && !caps.bot_prompt)
            || (snapshot.memory.is_some() && !caps.bot_memory)
        {
            return Err(unsupported);
        }
    }
    let model = SendChatModel {
        provider_id: snapshot.provider_id.clone(),
        id: snapshot.model_id.clone(),
        variant: snapshot.variant.clone(),
    };
    let probe = probe_target_common(
        state,
        context,
        TargetProbeInput {
            environment_id: &snapshot.environment_id,
            instance_id: &snapshot.instance_id,
            directory: &snapshot.directory,
            connection_generation: generation,
            bot_model: Some(&model),
        },
    )
    .await;
    if !state
        .targets
        .is_generation_current(&snapshot.environment_id, generation)
    {
        return Err(target_connection_changed(
            state,
            context,
            &snapshot.environment_id,
        ));
    }
    let probe = probe?;
    if probe.canonical_directory != snapshot.canonical_directory {
        return Err(target_error_failure(TargetError::Mismatch));
    }
    if snapshot.memory.as_ref().is_some_and(|memory| {
        !memory.is_valid()
            || memory.scope != snapshot.memory_scope(context.account_id)
            || probe.response.bot_memory_proof.as_ref() != Some(&memory.proof)
    }) {
        return Err(unsupported);
    }
    if !snapshot.prompt.is_empty() && !probe.response.supports_bot_prompt {
        return Err(unsupported);
    }
    Ok(probe)
}

fn valid_chat_request_id(value: &str) -> bool {
    (16..=128).contains(&value.len())
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

fn chat_error_with_state(status: StatusCode, code: &'static str, state: &str) -> Response {
    (status, Json(json!({ "error": code, "state": state }))).into_response()
}

fn bot_submission_error_with_state(
    bot: &crate::db::BotRecord,
    state: &'static str,
) -> Option<Response> {
    if bot.deleted_at.is_some() || bot.status == "deleted" {
        Some(chat_error_with_state(
            StatusCode::CONFLICT,
            "bot_deleted",
            state,
        ))
    } else if bot.status != "enabled" {
        Some(chat_error_with_state(
            StatusCode::CONFLICT,
            "bot_disabled",
            state,
        ))
    } else {
        None
    }
}

fn bot_submission_error(bot: &crate::db::BotRecord) -> Option<Response> {
    bot_submission_error_with_state(bot, "failed")
}

fn chat_control_authorization<'a>(
    context: &'a AuthContext,
    bot_id: Option<&str>,
    has_references: bool,
) -> Option<crate::db::BearerControlAuth<'a>> {
    let mut capabilities = vec![crate::token::Capability::WriteSessions];
    if bot_id.is_some() {
        capabilities.push(crate::token::Capability::Bot);
    }
    if has_references {
        capabilities.push(crate::token::Capability::Files);
    }
    context.control_authorizations(&capabilities)
}

fn chat_daemon_error_response(code: &'static str, state: &'static str) -> Response {
    chat_error_with_state(chat_daemon_error_status(code), code, state)
}

fn chat_daemon_error_status(code: &str) -> StatusCode {
    match code {
        "capability_unsupported" | "invalid_directory" => StatusCode::UNPROCESSABLE_ENTITY,
        "instance_not_found" | "account_mismatch" => StatusCode::NOT_FOUND,
        "rate_limited" => StatusCode::TOO_MANY_REQUESTS,
        "invalid_request" => StatusCode::BAD_REQUEST,
        "environment_mismatch"
        | "execution_account_mismatch"
        | "execution_account_unavailable"
        | "login_unavailable"
        | "tool_unavailable"
        | "request_conflict"
        | "request_in_progress"
        | "session_mapping_missing"
        | "session_mismatch"
        | "session_binding_changed"
        | "session_not_owned" => StatusCode::CONFLICT,
        _ => StatusCode::BAD_GATEWAY,
    }
}

struct ChatTargetBinding<'a> {
    session_id: &'a str,
    environment_id: &'a str,
    instance_id: &'a str,
    directory: &'a str,
    canonical_directory: &'a str,
    provider_id: &'a str,
    model_id: &'a str,
    variant: &'a str,
}

fn payload_matches_binding(payload: &SendChatPayload, binding: &ChatTargetBinding<'_>) -> bool {
    if payload
        .session_id
        .as_deref()
        .is_some_and(|id| id != binding.session_id)
    {
        return false;
    }
    if payload
        .environment_id
        .as_deref()
        .is_some_and(|value| value != binding.environment_id)
    {
        return false;
    }
    if payload
        .instance_id
        .as_deref()
        .is_some_and(|value| value != binding.instance_id)
    {
        return false;
    }
    if payload
        .directory
        .as_deref()
        .is_some_and(|value| value != binding.directory)
    {
        return false;
    }
    if payload
        .canonical_directory
        .as_deref()
        .is_some_and(|value| value != binding.canonical_directory)
    {
        return false;
    }
    if let Some(model) = payload.model.as_ref()
        && (model.provider_id != binding.provider_id
            || model.id != binding.model_id
            || model.variant != binding.variant)
    {
        return false;
    }
    true
}

fn chat_payload_matches_request(
    payload: &SendChatPayload,
    references_json: &str,
    existing: &crate::db::ChatRequestRecord,
    existing_bot_id: Option<&str>,
) -> bool {
    let bot_matches = match (payload.bot_id.as_deref(), existing_bot_id) {
        (Some(requested), Some(existing)) => requested == existing,
        (Some(_), None) => false,
        (None, None) => true,
        (None, Some(_)) => payload.session_id.as_deref() == Some(existing.session_id.as_str()),
    };
    payload.text == existing.text
        && references_json == existing.references_json
        && bot_matches
        && payload_matches_binding(
            payload,
            &ChatTargetBinding {
                session_id: &existing.session_id,
                environment_id: &existing.environment_id,
                instance_id: &existing.instance_id,
                directory: &existing.directory,
                canonical_directory: &existing.canonical_directory,
                provider_id: &existing.provider_id,
                model_id: &existing.model_id,
                variant: &existing.variant,
            },
        )
}

fn chat_payload_fingerprint(payload: &SendChatPayload, references_json: &str) -> String {
    let references = serde_json::from_str::<serde_json::Value>(references_json)
        .unwrap_or_else(|_| serde_json::Value::Array(Vec::new()));
    let canonical = serde_json::json!({
        "session_id": payload.session_id,
        "environment_id": payload.environment_id,
        "instance_id": payload.instance_id,
        "directory": payload.directory,
        "canonical_directory": payload.canonical_directory,
        "connection_generation": payload.connection_generation,
        "model": payload.model.as_ref().map(|model| serde_json::json!({
            "provider_id": model.provider_id,
            "id": model.id,
            "variant": model.variant,
        })),
        "bot_id": payload.bot_id,
        "choice": payload.choice,
        "text": payload.text,
        "references": references,
    });
    let digest = auth::hash_token(&canonical.to_string());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn chat_environment_error(
    state: &AppState,
    context: &AuthContext,
    id: &str,
) -> Result<crate::db::DirectoryRecord, (StatusCode, &'static str)> {
    let record = match state
        .store
        .find_directory_for_account(id, context.account_id)
    {
        Ok(Some(record)) => record,
        Ok(None) => return Err((StatusCode::NOT_FOUND, "not_found")),
        Err(_) => {
            tracing::error!("chat environment lookup failed");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal_error"));
        }
    };
    match record.identity_status.as_deref() {
        Some("active") => {}
        Some("revoked") => return Err((StatusCode::CONFLICT, "environment_revoked")),
        _ => return Err((StatusCode::CONFLICT, "environment_unavailable")),
    }
    if !state.presence.is_online(&record.id) {
        return Err((StatusCode::CONFLICT, "environment_offline"));
    }
    Ok(record)
}

async fn respond_existing_chat(
    state: &AppState,
    context: &AuthContext,
    existing: crate::db::ChatRequestRecord,
) -> Response {
    match existing.state.as_str() {
        "accepted" => {
            let session = match state
                .store
                .find_chat_session_for_account(&existing.session_id, context.account_id)
            {
                Ok(Some(session)) => session,
                Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
                Err(_) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                }
            };
            (
                StatusCode::ACCEPTED,
                Json(json!({
                    "session": accepted_session(state, &session, context),
                    "request": chat_request_json_for_context(&existing, context),
                })),
            )
                .into_response()
        }
        "failed" => {
            let code = classify_chat_error(existing.error.as_deref());
            chat_daemon_error_response(code, "failed")
        }
        "submitting" => {
            chat_error_with_state(StatusCode::CONFLICT, "request_in_flight", "submitting")
        }
        _ => chat_error_with_state(StatusCode::CONFLICT, "request_uncertain", "uncertain"),
    }
}

async fn respond_idempotent_chat(
    state: &AppState,
    context: &AuthContext,
    existing: crate::db::ChatRequestRecord,
) -> Response {
    match existing.state.as_str() {
        "accepted" => respond_existing_chat(state, context, existing).await,
        "failed" => {
            let code = classify_chat_error(existing.error.as_deref());
            (
                chat_daemon_error_status(code),
                Json(json!({
                    "request": chat_request_json_for_context(&existing, context),
                    "error": code,
                    "state": "failed",
                })),
            )
                .into_response()
        }
        "submitting" => (
            StatusCode::CONFLICT,
            Json(json!({
                "request": chat_request_json_for_context(&existing, context),
                "error": "request_in_flight",
                "state": "submitting",
            })),
        )
            .into_response(),
        _ => (
            StatusCode::CONFLICT,
            Json(json!({
                "request": chat_request_json_for_context(&existing, context),
                "error": "request_uncertain",
                "state": "uncertain",
            })),
        )
            .into_response(),
    }
}

async fn respond_submitting_chat(
    state: &AppState,
    context: &AuthContext,
    existing: crate::db::ChatRequestRecord,
    connection_generation: Option<u64>,
    expected_epoch: Option<i64>,
) -> Response {
    let (controller_kind, controller_id, bearer_token_id) =
        crate::delegation::controller_from_auth_context(context);
    let controller_expectation = crate::delegation_db::ControllerExpectation {
        identity: crate::delegation_db::ControllerIdentity {
            kind: controller_kind,
            id: &controller_id,
        },
        expected_epoch,
        bearer_token_id,
    };
    if references_are_nonempty(&existing.references_json) && !has_files_scope(context) {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    let existing_session = match state
        .store
        .find_chat_session_for_account(&existing.session_id, context.account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    if let Err(error) = state.store.check_session_controller_access(
        &existing_session.id,
        context.account_id,
        Some(controller_expectation),
        auth::now_unix_secs(),
    ) {
        return crate::delegation::delegation_db_error_response(error);
    }
    if state.chat_attempts.is_active(&existing.attempt_id) {
        return respond_existing_chat(state, context, existing).await;
    }
    if let Some(bot_id) = existing_session.bot_id.as_deref() {
        let bot = match state.store.find_bot_for_account(bot_id, context.account_id) {
            Ok(Some(bot)) => bot,
            Ok(None) => return chat_error_with_state(StatusCode::NOT_FOUND, "not_found", "failed"),
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        if let Some(response) = bot_submission_error_with_state(&bot, "uncertain") {
            return response;
        }
    }
    let now = auth::now_unix_secs();
    match state.store.recover_stale_chat_request_with_controller(
        &existing.session_id,
        &existing.request_id,
        context.account_id,
        &existing.attempt_id,
        chat_control_authorization(
            context,
            existing_session.bot_id.as_deref(),
            references_are_nonempty(&existing.references_json),
        ),
        now,
        Some(controller_expectation),
    ) {
        Ok(_) => {
            let current =
                match read_chat_request_or_error(state, context, &existing.request_id).await {
                    Ok(current) => current,
                    Err(response) => return response,
                };
            if current.state == "uncertain" && current.attempt_id == existing.attempt_id {
                return resubmit_uncertain_chat(
                    state,
                    context,
                    existing,
                    connection_generation,
                    expected_epoch,
                )
                .await;
            }
            respond_existing_chat(state, context, current).await
        }
        Err(crate::db::ControlWriteError::Delegation(error)) => {
            crate::delegation::delegation_db_error_response(error)
        }
        Err(crate::db::ControlWriteError::Store(
            err @ (StoreError::TokenNotFound | StoreError::TokenScopeExceeded),
        )) => token_store_error(err),
        Err(crate::db::ControlWriteError::Store(StoreError::BotDeleted)) => {
            chat_error_with_state(StatusCode::CONFLICT, "bot_deleted", "uncertain")
        }
        Err(crate::db::ControlWriteError::Store(StoreError::BotDisabled)) => {
            chat_error_with_state(StatusCode::CONFLICT, "bot_disabled", "uncertain")
        }
        Err(_) => {
            tracing::error!(
                request_id = %existing.request_id,
                error = "request_settlement_failed",
                "stale submitting recovery failed"
            );
            chat_error_with_state(
                StatusCode::INTERNAL_SERVER_ERROR,
                "request_settlement_failed",
                "uncertain",
            )
        }
    }
}

fn chat_start_error(error: crate::db::ControlWriteError) -> Response {
    let error = match error {
        crate::db::ControlWriteError::Delegation(error) => {
            return crate::delegation::delegation_db_error_response(error);
        }
        crate::db::ControlWriteError::Store(error) => error,
    };
    match error {
        StoreError::IdempotencyConflict => {
            chat_error_with_state(StatusCode::CONFLICT, "idempotency_conflict", "failed")
        }
        StoreError::RequestConflict => {
            chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed")
        }
        StoreError::TokenNotFound | StoreError::TokenScopeExceeded => token_store_error(error),
        StoreError::BotDeleted => {
            chat_error_with_state(StatusCode::CONFLICT, "bot_deleted", "failed")
        }
        StoreError::BotDisabled => {
            chat_error_with_state(StatusCode::CONFLICT, "bot_disabled", "failed")
        }
        StoreError::BotSessionConflict => {
            chat_error_with_state(StatusCode::CONFLICT, "bot_version_conflict", "failed")
        }
        StoreError::BotSessionInvalid => {
            chat_error_with_state(StatusCode::CONFLICT, "bot_session_invalid", "failed")
        }
        StoreError::EnvironmentNotFound => {
            chat_error_with_state(StatusCode::CONFLICT, "environment_unavailable", "failed")
        }
        _ => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

// A concurrent submit may finish while this caller waits for the Daemon.
// Both successful and failed probes must respect that result without using
// the probe as authorization to retry an earlier Bot attempt.
struct ChatReplay<'a> {
    state: &'a AppState,
    context: &'a AuthContext,
    payload: &'a SendChatPayload,
    references_json: &'a str,
    idempotency: Option<(&'a str, &'a str)>,
    controller: crate::delegation_db::ControllerExpectation<'a>,
}

impl ChatReplay<'_> {
    async fn probe_failed(&self, bot_id: Option<&str>, failure: Response) -> Response {
        let Some(bot_id) = bot_id else {
            return failure;
        };
        match self.state.store.find_concurrent_chat(
            self.context.account_id,
            &self.payload.request_id,
            chat_control_authorization(
                self.context,
                Some(bot_id),
                references_are_nonempty(self.references_json),
            ),
            self.idempotency,
            self.controller,
        ) {
            Ok(None) => failure,
            Ok(Some(hit)) => self.respond(hit, None).await,
            Err(error) => chat_start_error(error),
        }
    }

    async fn respond(
        &self,
        hit: crate::db::StartChatRequestResult,
        generation: Option<u64>,
    ) -> Response {
        use crate::db::StartChatRequestResult;
        let (request, mapped) = match hit {
            StartChatRequestResult::IdempotencyHit(request) => (request, true),
            StartChatRequestResult::RequestIdHit(request) => (request, false),
            StartChatRequestResult::Created(_) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
            }
        };
        let state = self.state;
        let context = self.context;
        let bot_id = match state
            .store
            .find_chat_session_for_account(&request.session_id, context.account_id)
        {
            Ok(Some(session)) => session.bot_id,
            Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        let has_references = references_are_nonempty(&request.references_json);
        if (has_references || references_are_nonempty(self.references_json))
            && !has_files_scope(context)
        {
            return error_response(StatusCode::FORBIDDEN, "forbidden");
        }
        if bot_id.is_some()
            && context.bearer().is_some_and(|bearer| {
                !bearer
                    .effective_scope
                    .contains(&crate::token::Capability::Bot)
            })
        {
            return error_response(StatusCode::FORBIDDEN, "forbidden");
        }
        if !chat_payload_matches_request(
            self.payload,
            self.references_json,
            &request,
            bot_id.as_deref(),
        ) {
            return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed");
        }
        if let Some((key, fingerprint)) = self.idempotency {
            if !mapped
                && let Err(error) = state.store.bind_chat_idempotency_with_controller(
                    &request.session_id,
                    context.account_id,
                    key,
                    fingerprint,
                    &request.request_id,
                    auth::now_unix_secs(),
                    chat_control_authorization(context, bot_id.as_deref(), has_references),
                    Some(self.controller),
                )
            {
                return chat_start_error(error);
            }
            return respond_idempotent_chat(state, context, request).await;
        }
        if bot_id.is_none() && generation.is_some() {
            if request.state == "uncertain" {
                return resubmit_uncertain_chat(
                    state,
                    context,
                    request,
                    generation,
                    self.controller.expected_epoch,
                )
                .await;
            }
            if request.state == "submitting" {
                return respond_submitting_chat(
                    state,
                    context,
                    request,
                    generation,
                    self.controller.expected_epoch,
                )
                .await;
            }
        }
        respond_existing_chat(state, context, request).await
    }
}

fn chat_directory_failure(
    error: TargetError,
    state: &AppState,
    context: &AuthContext,
    session: &crate::db::ChatSessionRecord,
) -> TargetProbeFailure {
    if error == TargetError::ConcurrencyLimit {
        TargetProbeFailure {
            status: StatusCode::CONFLICT,
            code: "invalid_state_transition",
        }
    } else if error == TargetError::Mismatch {
        TargetProbeFailure {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code: "invalid_directory",
        }
    } else {
        target_connection_changed(state, context, &session.environment_id)
    }
}

async fn check_chat_dispatch(
    state: &AppState,
    context: &AuthContext,
    session: &crate::db::ChatSessionRecord,
    generation: u64,
    canonical_references: &[clowder_protocol::ChatReference],
) -> Result<(), Response> {
    let env_record = match chat_environment_error(state, context, &session.environment_id) {
        Ok(record) => record,
        Err((status, code)) => return Err(chat_error_with_state(status, code, "failed")),
    };
    if state.presence.current_generation(&session.environment_id) != Some(generation) {
        return Err(chat_error_with_state(
            StatusCode::CONFLICT,
            "target_generation_mismatch",
            "failed",
        ));
    }
    if !canonical_references.is_empty() {
        match state
            .targets
            .supports_chat_references(&session.environment_id, generation)
        {
            Ok(true) => {}
            Ok(false) => {
                return Err(chat_error_with_state(
                    StatusCode::CONFLICT,
                    "tool_unavailable",
                    "failed",
                ));
            }
            Err(TargetError::GenerationMismatch) => {
                return Err(chat_error_with_state(
                    StatusCode::CONFLICT,
                    "target_generation_mismatch",
                    "failed",
                ));
            }
            Err(TargetError::Unavailable) => {
                return Err(chat_error_with_state(
                    StatusCode::CONFLICT,
                    "environment_offline",
                    "failed",
                ));
            }
            Err(_) => {
                return Err(chat_error_with_state(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "target_unavailable",
                    "failed",
                ));
            }
        }
        if let Err(error) = crate::chat_references::verify_new_references(
            state,
            context,
            session,
            &env_record,
            generation,
            canonical_references,
        )
        .await
        {
            return Err(chat_daemon_error_response(error.code(), "failed"));
        }
    }
    Ok(())
}

async fn send_chat(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<SendChatPayload>, JsonRejection>,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let expected_epoch = match crate::delegation::parse_optional_controller_epoch(&headers) {
        Ok(epoch) => epoch,
        Err(response) => return response,
    };
    let (controller_kind, controller_id, bearer_token_id) =
        crate::delegation::controller_from_auth_context(&context);
    let controller_expectation = crate::delegation_db::ControllerExpectation {
        identity: crate::delegation_db::ControllerIdentity {
            kind: controller_kind,
            id: &controller_id,
        },
        expected_epoch,
        bearer_token_id,
    };
    let payload = match payload {
        Ok(Json(payload)) => payload,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return error_response(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
        }
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    if payload.bot_id.is_some()
        && context.bearer().is_some_and(|bearer| {
            !bearer
                .effective_scope
                .contains(&crate::token::Capability::Bot)
        })
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    let raw_has_references = !payload.references.is_empty();
    if raw_has_references && !has_files_scope(&context) {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    let (canonical_references, references_json) =
        match parse_http_chat_references(payload.references.clone()) {
            Ok(parsed) => parsed,
            Err("request_conflict") => {
                return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed");
            }
            Err(_) => {
                return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_request", "failed");
            }
        };
    let payload_has_references = !canonical_references.is_empty();
    let idempotency_key = match parse_idempotency_key(&headers) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let fingerprint = idempotency_key
        .as_deref()
        .map(|_| chat_payload_fingerprint(&payload, &references_json));
    if let (Some(key), Some(fingerprint)) = (idempotency_key.as_deref(), fingerprint.as_deref()) {
        let mapped = match state
            .store
            .find_chat_idempotency_for_account(context.account_id, key)
        {
            Ok(mapped) => mapped,
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        if let Some((stored_fingerprint, mapped_request_id)) = mapped {
            let existing = match state
                .store
                .find_chat_request_for_account(&mapped_request_id, context.account_id)
            {
                Ok(Some(existing)) => existing,
                Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
                Err(_) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                }
            };
            let existing_session = match state
                .store
                .find_chat_session_for_account(&existing.session_id, context.account_id)
            {
                Ok(Some(session)) => session,
                Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
                Err(_) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                }
            };
            if existing_session.bot_id.is_some()
                && context.bearer().is_some_and(|bearer| {
                    !bearer
                        .effective_scope
                        .contains(&crate::token::Capability::Bot)
                })
            {
                return error_response(StatusCode::FORBIDDEN, "forbidden");
            }
            if (references_are_nonempty(&existing.references_json) || payload_has_references)
                && !has_files_scope(&context)
            {
                return error_response(StatusCode::FORBIDDEN, "forbidden");
            }
            if let Err(error) = state.store.check_session_controller_access(
                &existing_session.id,
                context.account_id,
                Some(controller_expectation),
                auth::now_unix_secs(),
            ) {
                return crate::delegation::delegation_db_error_response(error);
            }
            if stored_fingerprint != fingerprint {
                return chat_error_with_state(
                    StatusCode::CONFLICT,
                    "idempotency_conflict",
                    "failed",
                );
            }
            return respond_idempotent_chat(&state, &context, existing).await;
        }
    }
    let request_id = payload.request_id.clone();
    if !valid_chat_request_id(&request_id) {
        return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_request", "failed");
    }
    if !valid_chat_text(&payload.text) {
        return chat_error_with_state(StatusCode::UNPROCESSABLE_ENTITY, "invalid_text", "failed");
    }
    let now = auth::now_unix_secs();
    if let Some(existing) = match state
        .store
        .find_chat_request_for_account(&request_id, context.account_id)
    {
        Ok(existing) => existing,
        Err(_) => {
            tracing::error!("chat request lookup failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    } {
        let existing_session = match state
            .store
            .find_chat_session_for_account(&existing.session_id, context.account_id)
        {
            Ok(Some(session)) => session,
            Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        if existing_session.bot_id.is_some()
            && context.bearer().is_some_and(|bearer| {
                !bearer
                    .effective_scope
                    .contains(&crate::token::Capability::Bot)
            })
        {
            return error_response(StatusCode::FORBIDDEN, "forbidden");
        }
        if (references_are_nonempty(&existing.references_json) || payload_has_references)
            && !has_files_scope(&context)
        {
            return error_response(StatusCode::FORBIDDEN, "forbidden");
        }
        if let Err(error) = state.store.check_session_controller_access(
            &existing_session.id,
            context.account_id,
            Some(controller_expectation),
            now,
        ) {
            return crate::delegation::delegation_db_error_response(error);
        }
        if !chat_payload_matches_request(
            &payload,
            &references_json,
            &existing,
            existing_session.bot_id.as_deref(),
        ) {
            return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed");
        }
        if idempotency_key.is_some() {
            let Some(fingerprint) = fingerprint.as_deref() else {
                return chat_error_with_state(
                    StatusCode::BAD_REQUEST,
                    "invalid_idempotency_key",
                    "failed",
                );
            };
            if let Err(error) = state.store.bind_chat_idempotency_with_controller(
                &existing_session.id,
                context.account_id,
                idempotency_key.as_deref().unwrap_or_default(),
                fingerprint,
                &existing.request_id,
                now,
                chat_control_authorization(
                    &context,
                    existing_session.bot_id.as_deref(),
                    references_are_nonempty(&existing.references_json),
                ),
                Some(controller_expectation),
            ) {
                return match error {
                    crate::db::ControlWriteError::Delegation(error) => {
                        crate::delegation::delegation_db_error_response(error)
                    }
                    crate::db::ControlWriteError::Store(StoreError::IdempotencyConflict) => {
                        chat_error_with_state(
                            StatusCode::CONFLICT,
                            "idempotency_conflict",
                            "failed",
                        )
                    }
                    crate::db::ControlWriteError::Store(StoreError::RequestConflict) => {
                        chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed")
                    }
                    crate::db::ControlWriteError::Store(
                        StoreError::TokenNotFound | StoreError::TokenScopeExceeded,
                    ) => token_store_error(match error {
                        crate::db::ControlWriteError::Store(error) => error,
                        _ => unreachable!(),
                    }),
                    _ => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
                };
            }
            return respond_idempotent_chat(&state, &context, existing).await;
        }
        if existing.state == "uncertain" {
            return resubmit_uncertain_chat(
                &state,
                &context,
                existing,
                payload.connection_generation,
                expected_epoch,
            )
            .await;
        }
        if existing.state == "submitting" {
            return respond_submitting_chat(
                &state,
                &context,
                existing,
                payload.connection_generation,
                expected_epoch,
            )
            .await;
        }
        return respond_existing_chat(&state, &context, existing).await;
    }

    let replay = ChatReplay {
        state: &state,
        context: &context,
        payload: &payload,
        references_json: &references_json,
        idempotency: idempotency_key.as_deref().zip(fingerprint.as_deref()),
        controller: controller_expectation,
    };
    let (session, create_session) = if let Some(bot_id) = payload.bot_id.as_deref() {
        let Some(choice) = payload.choice.as_deref() else {
            return chat_error_with_state(StatusCode::BAD_REQUEST, "choice_required", "failed");
        };
        if !matches!(choice, "recent_session" | "new_session") {
            return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_choice", "failed");
        }
        let bot = match state.store.find_bot_for_account(bot_id, context.account_id) {
            Ok(Some(bot)) => bot,
            Ok(None) => return chat_error_with_state(StatusCode::NOT_FOUND, "not_found", "failed"),
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        if let Some(response) = bot_submission_error(&bot) {
            return response;
        }
        if choice == "recent_session" {
            let (session_id, selected_from_visible_list) = if let Some(session_id) =
                payload.session_id.as_deref()
            {
                (session_id.to_owned(), false)
            } else {
                let sessions = match state
                    .store
                    .list_bot_sessions_for_account(bot_id, context.account_id)
                {
                    Ok(sessions) => sessions,
                    Err(_) => {
                        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                    }
                };
                match sessions.as_slice() {
                    [session] => (session.id.clone(), true),
                    [] if payload_has_references => {
                        return chat_error_with_state(
                            StatusCode::CONFLICT,
                            "request_conflict",
                            "failed",
                        );
                    }
                    [] => {
                        return chat_error_with_state(StatusCode::CONFLICT, "no_session", "failed");
                    }
                    _ => {
                        return chat_error_with_state(
                            StatusCode::CONFLICT,
                            "choice_required",
                            "failed",
                        );
                    }
                }
            };
            let session = match state
                .store
                .find_chat_session_for_account(&session_id, context.account_id)
            {
                Ok(Some(session)) if session.bot_id.as_deref() == Some(bot_id) => session,
                Ok(Some(_)) => {
                    return chat_error_with_state(
                        StatusCode::CONFLICT,
                        "request_conflict",
                        "failed",
                    );
                }
                Ok(None) => {
                    return chat_error_with_state(StatusCode::NOT_FOUND, "not_found", "failed");
                }
                Err(_) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                }
            };
            if !selected_from_visible_list
                && !match state
                    .store
                    .list_bot_sessions_for_account(bot_id, context.account_id)
                {
                    Ok(sessions) => sessions.iter().any(|candidate| candidate.id == session.id),
                    Err(_) => {
                        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                    }
                }
            {
                if payload_has_references {
                    return chat_error_with_state(
                        StatusCode::CONFLICT,
                        "request_conflict",
                        "failed",
                    );
                }
                return chat_error_with_state(StatusCode::CONFLICT, "no_session", "failed");
            }
            if !payload_matches_binding(
                &payload,
                &ChatTargetBinding {
                    session_id: &session.id,
                    environment_id: &session.environment_id,
                    instance_id: &session.instance_id,
                    directory: &session.directory,
                    canonical_directory: &session.canonical_directory,
                    provider_id: &session.provider_id,
                    model_id: &session.model_id,
                    variant: &session.variant,
                },
            ) {
                return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed");
            }
            if payload_has_references
                && !effective_session_exists(&state, &session, context.account_id)
            {
                return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed");
            }
            (session, false)
        } else {
            if payload.session_id.is_some() {
                return chat_error_with_state(StatusCode::CONFLICT, "choice_conflict", "failed");
            }
            if payload.environment_id.is_some()
                || payload.instance_id.is_some()
                || payload.directory.is_some()
                || payload.canonical_directory.is_some()
                || payload.connection_generation.is_some()
                || payload.model.is_some()
            {
                return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_request", "failed");
            }
            if payload_has_references {
                return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed");
            }
            let mut snapshot = BotSessionSnapshot::from_bot(&bot);
            let probe = match probe_bot_chat_target(&state, &context, &snapshot, None).await {
                Ok(probe) => probe,
                Err(failure) => {
                    return replay
                        .probe_failed(Some(bot_id), failure.response(Some("failed")))
                        .await;
                }
            };
            snapshot.connection_generation = probe.generation;
            let snapshot = match serde_json::to_string(&snapshot) {
                Ok(snapshot) => snapshot,
                Err(_) => {
                    tracing::error!(bot_id = %bot.id, "bot session snapshot serialization failed");
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                }
            };
            let session_id = format!("ses_{}", &auth::generate_token()[..24]);
            (
                crate::db::ChatSessionRecord {
                    id: session_id,
                    account_id: context.account_id,
                    environment_id: probe.record.id.clone(),
                    instance_id: bot.instance_id,
                    directory: bot.directory,
                    canonical_directory: probe.canonical_directory,
                    provider_id: bot.provider_id,
                    model_id: bot.model_id,
                    variant: bot.variant,
                    created_at: now,
                    updated_at: now,
                    device_name: probe.record.device_name,
                    system_account: probe.record.system_account,
                    first_message: None,
                    needs_verification: false,
                    verification_reason: None,
                    continuation_unavailable_reason: None,
                    bot_id: Some(bot_id.to_owned()),
                    bot_snapshot: Some(snapshot),
                },
                true,
            )
        }
    } else if payload.choice.is_some() {
        return chat_error_with_state(StatusCode::BAD_REQUEST, "choice_requires_bot", "failed");
    } else if let Some(session_id) = payload.session_id.as_deref() {
        let session = match state
            .store
            .find_chat_session_for_account(session_id, context.account_id)
        {
            Ok(Some(session)) => session,
            Ok(None) => {
                return chat_error_with_state(StatusCode::NOT_FOUND, "not_found", "failed");
            }
            Err(_) => {
                tracing::error!("chat session lookup failed");
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
            }
        };
        if let Some(bot_id) = session.bot_id.as_deref() {
            if context.bearer().is_some_and(|bearer| {
                !bearer
                    .effective_scope
                    .contains(&crate::token::Capability::Bot)
            }) {
                return error_response(StatusCode::FORBIDDEN, "forbidden");
            }
            let bot = match state.store.find_bot_for_account(bot_id, context.account_id) {
                Ok(Some(bot)) => bot,
                Ok(None) => {
                    return chat_error_with_state(StatusCode::NOT_FOUND, "not_found", "failed");
                }
                Err(_) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
                }
            };
            if let Some(response) = bot_submission_error(&bot) {
                return response;
            }
        }
        if !payload_matches_binding(
            &payload,
            &ChatTargetBinding {
                session_id: &session.id,
                environment_id: &session.environment_id,
                instance_id: &session.instance_id,
                directory: &session.directory,
                canonical_directory: &session.canonical_directory,
                provider_id: &session.provider_id,
                model_id: &session.model_id,
                variant: &session.variant,
            },
        ) {
            return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed");
        }
        if payload_has_references && !effective_session_exists(&state, &session, context.account_id)
        {
            return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed");
        }
        (session, false)
    } else {
        let (
            Some(environment_id),
            Some(instance_id),
            Some(directory),
            Some(canonical),
            Some(model),
        ) = (
            payload.environment_id.clone(),
            payload.instance_id.clone(),
            payload.directory.clone(),
            payload.canonical_directory.clone(),
            payload.model.as_ref(),
        )
        else {
            return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_target", "failed");
        };
        if !is_valid_instance_id(&instance_id)
            || !valid_chat_directory(&directory)
            || !valid_chat_directory(&canonical)
            || !valid_model_label(&model.provider_id, 256)
            || !valid_model_label(&model.id, 256)
            || !valid_model_label(&model.variant, 128)
        {
            return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_target", "failed");
        }
        if payload_has_references {
            return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "failed");
        }
        let record = match chat_environment_error(&state, &context, &environment_id) {
            Ok(record) => record,
            Err((status, code)) => return chat_error_with_state(status, code, "failed"),
        };
        let windows = payload.connection_generation.is_some_and(|generation| {
            state
                .targets
                .daemon_capabilities(&record.id, generation)
                .is_ok_and(|caps| caps.windows_direct_chat)
        });
        let valid = if windows {
            clowder_protocol::is_windows_direct_chat_directory(&canonical)
        } else {
            valid_canonical_directory(&canonical)
        };
        if !valid {
            return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_target", "failed");
        }
        let session_id = format!("ses_{}", &auth::generate_token()[..24]);
        (
            crate::db::ChatSessionRecord {
                id: session_id,
                account_id: context.account_id,
                environment_id: record.id,
                instance_id,
                directory,
                canonical_directory: canonical,
                provider_id: model.provider_id.clone(),
                model_id: model.id.clone(),
                variant: model.variant.clone(),
                created_at: now,
                updated_at: now,
                device_name: record.device_name,
                system_account: record.system_account,
                first_message: None,
                needs_verification: false,
                verification_reason: None,
                continuation_unavailable_reason: None,
                bot_id: None,
                bot_snapshot: None,
            },
            true,
        )
    };

    if let Err(error) = state.store.check_session_controller_access(
        &session.id,
        context.account_id,
        Some(controller_expectation),
        auth::now_unix_secs(),
    ) {
        return crate::delegation::delegation_db_error_response(error);
    }
    let Ok(snapshot) = bot_session_snapshot(&session) else {
        return chat_error_with_state(StatusCode::CONFLICT, "bot_session_invalid", "failed");
    };
    let generation = match snapshot.as_ref() {
        Some(snapshot) if !create_session => {
            match probe_bot_chat_target(&state, &context, snapshot, payload.connection_generation)
                .await
            {
                Ok(probe) => probe.generation,
                Err(failure) => {
                    return replay
                        .probe_failed(session.bot_id.as_deref(), failure.response(Some("failed")))
                        .await;
                }
            }
        }
        Some(snapshot) => snapshot.connection_generation,
        None => match payload.connection_generation.filter(|value| *value > 0) {
            Some(value) => value,
            None => {
                return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_target", "failed");
            }
        },
    };
    if let Err(failure) = check_chat_dispatch(
        &state,
        &context,
        &session,
        generation,
        &canonical_references,
    )
    .await
    {
        return replay
            .probe_failed(session.bot_id.as_deref(), failure)
            .await;
    }
    let attempt_id = new_chat_attempt_id();
    // Register before the row becomes visible so a concurrent retry can never
    // mistake a freshly inserted submitting request for a dead attempt.
    state.chat_attempts.register(&attempt_id);
    // Record the Bot attempt after probing. Authorization uses the transaction time.
    let now = if session.bot_id.is_some() {
        auth::now_unix_secs()
    } else {
        now
    };
    let request = crate::db::ChatRequestRecord {
        request_id: request_id.clone(),
        session_id: session.id.clone(),
        account_id: context.account_id,
        environment_id: session.environment_id.clone(),
        instance_id: session.instance_id.clone(),
        directory: session.directory.clone(),
        canonical_directory: session.canonical_directory.clone(),
        provider_id: session.provider_id.clone(),
        model_id: session.model_id.clone(),
        variant: session.variant.clone(),
        text: payload.text.clone(),
        references_json: references_json.clone(),
        state: "submitting".to_owned(),
        error: None,
        attempt_id: attempt_id.clone(),
        created_at: now,
        updated_at: now,
    };
    let start = || {
        state.store.start_chat_request_with_controller(
            &session,
            &request,
            create_session,
            chat_control_authorization(&context, session.bot_id.as_deref(), payload_has_references),
            idempotency_key.as_deref().zip(fingerprint.as_deref()),
            Some(controller_expectation),
        )
    };
    let result = match state
        .targets
        .with_chat_directory(&session, generation, start)
    {
        Ok(result) => result,
        Err(error) => {
            state.chat_attempts.finish(&attempt_id);
            let failure = chat_directory_failure(error, &state, &context, &session);
            return replay
                .probe_failed(session.bot_id.as_deref(), failure.response(Some("failed")))
                .await;
        }
    };
    let start_result = match result {
        Ok(result) => result,
        Err(error) => {
            state.chat_attempts.finish(&attempt_id);
            return chat_start_error(error);
        }
    };
    match start_result {
        crate::db::StartChatRequestResult::Created(request) => {
            dispatch_chat_request(&state, &context, &request, generation, false, snapshot).await
        }
        hit => {
            state.chat_attempts.finish(&attempt_id);
            replay.respond(hit, Some(generation)).await
        }
    }
}

fn effective_session_exists(
    state: &AppState,
    session: &crate::db::ChatSessionRecord,
    account_id: i64,
) -> bool {
    matches!(
        state
            .store
            .chat_session_has_effective_request(&session.id, account_id),
        Ok(true)
    )
}

async fn resubmit_uncertain_chat(
    state: &AppState,
    context: &AuthContext,
    existing: crate::db::ChatRequestRecord,
    connection_generation: Option<u64>,
    expected_epoch: Option<i64>,
) -> Response {
    let (controller_kind, controller_id, bearer_token_id) =
        crate::delegation::controller_from_auth_context(context);
    let controller_expectation = crate::delegation_db::ControllerExpectation {
        identity: crate::delegation_db::ControllerIdentity {
            kind: controller_kind,
            id: &controller_id,
        },
        expected_epoch,
        bearer_token_id,
    };
    if references_are_nonempty(&existing.references_json) && !has_files_scope(context) {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    let session = match state
        .store
        .find_chat_session_for_account(&existing.session_id, context.account_id)
    {
        Ok(Some(session)) => session,
        Ok(None) => {
            return chat_error_with_state(StatusCode::NOT_FOUND, "not_found", "uncertain");
        }
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    if let Err(error) = state.store.check_session_controller_access(
        &session.id,
        context.account_id,
        Some(controller_expectation),
        auth::now_unix_secs(),
    ) {
        return crate::delegation::delegation_db_error_response(error);
    }
    if let Some(bot_id) = session.bot_id.as_deref() {
        let bot = match state.store.find_bot_for_account(bot_id, context.account_id) {
            Ok(Some(bot)) => bot,
            Ok(None) => {
                return chat_error_with_state(StatusCode::NOT_FOUND, "not_found", "uncertain");
            }
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        if let Some(response) = bot_submission_error_with_state(&bot, "uncertain") {
            return response;
        }
    }
    let Ok(snapshot) = bot_session_snapshot(&session) else {
        return chat_error_with_state(StatusCode::CONFLICT, "bot_session_invalid", "uncertain");
    };
    let Some(generation) = connection_generation
        .or_else(|| snapshot.as_ref().map(|s| s.connection_generation))
        .filter(|g| *g > 0)
    else {
        return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_target", "uncertain");
    };
    if let Err((status, code)) = chat_environment_error(state, context, &session.environment_id) {
        return chat_error_with_state(status, code, "uncertain");
    }
    if state.presence.current_generation(&session.environment_id) != Some(generation) {
        return chat_error_with_state(
            StatusCode::CONFLICT,
            "target_generation_mismatch",
            "uncertain",
        );
    }
    let mut probe_failure = match snapshot.as_ref().filter(|s| s.needs_capability_check()) {
        Some(snapshot) => probe_bot_chat_target(state, context, snapshot, Some(generation))
            .await
            .err(),
        None => None,
    };
    let now = auth::now_unix_secs();
    let attempt_id = new_chat_attempt_id();
    // Register before claiming so a concurrent retry observing the new
    // submitting row always sees this attempt as active.
    state.chat_attempts.register(&attempt_id);
    let check_retry = |attempt| {
        state.store.claim_chat_retry_with_controller(
            &session,
            &existing,
            context.account_id,
            attempt,
            chat_control_authorization(
                context,
                session.bot_id.as_deref(),
                references_are_nonempty(&existing.references_json),
            ),
            now,
            Some(controller_expectation),
        )
    };
    let result = if probe_failure.is_some() {
        check_retry(None)
    } else {
        state
            .targets
            .with_chat_directory(&session, generation, || check_retry(Some(&attempt_id)))
            .unwrap_or_else(|error| {
                probe_failure = Some(chat_directory_failure(error, state, context, &session));
                check_retry(None)
            })
    };
    let claimed = match result {
        Err(crate::db::ControlWriteError::Store(StoreError::RequestConflict)) => {
            state.chat_attempts.finish(&attempt_id);
            return chat_error_with_state(StatusCode::CONFLICT, "request_conflict", "uncertain");
        }
        Err(crate::db::ControlWriteError::Store(
            StoreError::BotSessionInvalid | StoreError::EnvironmentNotFound,
        )) => {
            state.chat_attempts.finish(&attempt_id);
            return chat_error_with_state(StatusCode::CONFLICT, "bot_session_invalid", "uncertain");
        }
        Ok(Some((claimed, row))) => (claimed, row),
        Ok(None) => {
            state.chat_attempts.finish(&attempt_id);
            return error_response(StatusCode::NOT_FOUND, "not_found");
        }
        Err(crate::db::ControlWriteError::Store(
            err @ (StoreError::TokenNotFound | StoreError::TokenScopeExceeded),
        )) => {
            state.chat_attempts.finish(&attempt_id);
            return token_store_error(err);
        }
        Err(crate::db::ControlWriteError::Store(StoreError::BotDeleted)) => {
            state.chat_attempts.finish(&attempt_id);
            return chat_error_with_state(StatusCode::CONFLICT, "bot_deleted", "uncertain");
        }
        Err(crate::db::ControlWriteError::Store(StoreError::BotDisabled)) => {
            state.chat_attempts.finish(&attempt_id);
            return chat_error_with_state(StatusCode::CONFLICT, "bot_disabled", "uncertain");
        }
        Err(crate::db::ControlWriteError::Delegation(error)) => {
            state.chat_attempts.finish(&attempt_id);
            return crate::delegation::delegation_db_error_response(error);
        }
        Err(_) => {
            state.chat_attempts.finish(&attempt_id);
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    };
    let (claimed, row) = claimed;
    if !claimed {
        state.chat_attempts.finish(&attempt_id);
        if let Some(failure) = probe_failure
            && row.state == "uncertain"
            && row.attempt_id == existing.attempt_id
        {
            return failure.response(Some("uncertain"));
        }
        return respond_existing_chat(state, context, row).await;
    }
    dispatch_chat_request(state, context, &row, generation, true, snapshot).await
}

fn parse_idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Response> {
    let mut values = headers.get_all("idempotency-key").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(chat_error_with_state(
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
            "failed",
        ));
    }
    let value = value.to_str().map_err(|_| {
        chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_idempotency_key", "failed")
    })?;
    if value.trim() != value
        || value.is_empty()
        || value.chars().count() > 200
        || value.chars().any(char::is_control)
    {
        return Err(chat_error_with_state(
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
            "failed",
        ));
    }
    Ok(Some(value.to_owned()))
}

#[cfg(test)]
mod idempotency_header_tests {
    use super::*;

    #[test]
    fn parser_rejects_duplicates_non_utf8_whitespace_and_controls() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse_idempotency_key(&headers).unwrap(), None);
        headers.append("idempotency-key", HeaderValue::from_static("one"));
        headers.append("idempotency-key", HeaderValue::from_static("two"));
        assert!(parse_idempotency_key(&headers).is_err());
        for value in ["", "  ", " leading", "trailing "] {
            let mut headers = HeaderMap::new();
            headers.insert("idempotency-key", HeaderValue::from_str(value).unwrap());
            assert!(parse_idempotency_key(&headers).is_err());
        }
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", HeaderValue::from_bytes(&[0xff]).unwrap());
        assert!(parse_idempotency_key(&headers).is_err());
    }
}

async fn read_chat_request_or_error(
    state: &AppState,
    context: &AuthContext,
    request_id: &str,
) -> Result<crate::db::ChatRequestRecord, Response> {
    match state
        .store
        .find_chat_request_for_account(request_id, context.account_id)
    {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(error_response(StatusCode::NOT_FOUND, "not_found")),
        Err(_) => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
        )),
    }
}

struct ChatDispatchGuard {
    store: Arc<Store>,
    attempts: Arc<ChatAttemptTracker>,
    request_id: String,
    account_id: i64,
    attempt_id: String,
    armed: bool,
}

impl ChatDispatchGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ChatDispatchGuard {
    fn drop(&mut self) {
        if !self.armed {
            self.attempts.finish(&self.attempt_id);
            return;
        }
        let now = auth::now_unix_secs();
        match self.store.mark_chat_request_uncertain(
            &self.request_id,
            self.account_id,
            &self.attempt_id,
            "request_cancelled",
            now,
        ) {
            Ok(true) => tracing::info!(
                request_id = %self.request_id,
                "chat request waiter cancelled; request marked uncertain"
            ),
            Ok(false) => {}
            Err(_) => tracing::error!(
                request_id = %self.request_id,
                error = "request_settlement_failed",
                "chat request cancellation settlement failed"
            ),
        }
        self.attempts.finish(&self.attempt_id);
    }
}

async fn dispatch_chat_request(
    state: &AppState,
    context: &AuthContext,
    request: &crate::db::ChatRequestRecord,
    generation: u64,
    replayed_retry: bool,
    snapshot: Option<BotSessionSnapshot>,
) -> Response {
    state.chat_attempts.register(&request.attempt_id);
    let mut guard = ChatDispatchGuard {
        store: Arc::clone(&state.store),
        attempts: Arc::clone(&state.chat_attempts),
        request_id: request.request_id.clone(),
        account_id: context.account_id,
        attempt_id: request.attempt_id.clone(),
        armed: true,
    };
    let response = dispatch_chat_request_inner(
        state,
        context,
        request,
        generation,
        replayed_retry,
        snapshot,
    )
    .await;
    let left_current_submitting = match state
        .store
        .find_chat_request_for_account(&request.request_id, context.account_id)
    {
        Ok(Some(row)) => row.state != "submitting" || row.attempt_id != request.attempt_id,
        Ok(None) => true,
        Err(_) => false,
    };
    if left_current_submitting {
        guard.disarm();
        drop(guard);
        return response;
    }
    // Every abnormal early return from the inner dispatch must still leave the
    // request in a verifiable state bound to this dispatch attempt.
    let now = auth::now_unix_secs();
    match state.store.mark_chat_request_uncertain(
        &request.request_id,
        context.account_id,
        &request.attempt_id,
        "request_settlement_failed",
        now,
    ) {
        Ok(true) => {
            guard.disarm();
            drop(guard);
            tracing::error!(
                request_id = %request.request_id,
                error = "request_settlement_failed",
                "chat request returned before state settlement; marked uncertain"
            );
            chat_error_with_state(
                StatusCode::INTERNAL_SERVER_ERROR,
                "request_settlement_failed",
                "uncertain",
            )
        }
        Ok(false) => match state
            .store
            .find_chat_request_for_account(&request.request_id, context.account_id)
        {
            Ok(Some(row)) if row.state != "submitting" || row.attempt_id != request.attempt_id => {
                guard.disarm();
                drop(guard);
                respond_existing_chat(state, context, row).await
            }
            _ => {
                tracing::error!(
                    request_id = %request.request_id,
                    error = "request_settlement_failed",
                    "chat request settlement condition did not match"
                );
                drop(guard);
                chat_error_with_state(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "request_settlement_failed",
                    "uncertain",
                )
            }
        },
        Err(_) => {
            tracing::error!(
                request_id = %request.request_id,
                error = "request_settlement_failed",
                "chat request uncertain settlement failed"
            );
            drop(guard);
            chat_error_with_state(
                StatusCode::INTERNAL_SERVER_ERROR,
                "request_settlement_failed",
                "uncertain",
            )
        }
    }
}

async fn dispatch_chat_request_inner(
    state: &AppState,
    context: &AuthContext,
    request: &crate::db::ChatRequestRecord,
    generation: u64,
    replayed_retry: bool,
    snapshot: Option<BotSessionSnapshot>,
) -> Response {
    let record = match state
        .store
        .find_directory_for_account(&request.environment_id, context.account_id)
    {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    let allow_create_session = match state
        .store
        .is_first_chat_request(&request.session_id, &request.request_id)
    {
        Ok(value) => value,
        Err(_) => {
            let now = auth::now_unix_secs();
            let _ = state.store.mark_chat_request_uncertain(
                &request.request_id,
                context.account_id,
                &request.attempt_id,
                "request_unverified",
                now,
            );
            return chat_error_with_state(
                StatusCode::SERVICE_UNAVAILABLE,
                "request_unverified",
                "uncertain",
            );
        }
    };
    let references = match parse_chat_references_json(&request.references_json) {
        Ok(references) => references,
        Err(_) => {
            let now = auth::now_unix_secs();
            let _ = state.store.fail_chat_request(
                &request.request_id,
                context.account_id,
                &request.attempt_id,
                "invalid_request",
                now,
            );
            return chat_error_with_state(StatusCode::BAD_REQUEST, "invalid_request", "failed");
        }
    };
    if !references.is_empty() {
        match state
            .targets
            .supports_chat_references(&request.environment_id, generation)
        {
            Ok(true) => {}
            Ok(false) => {
                let now = auth::now_unix_secs();
                if replayed_retry {
                    // A retry may already have executed on the Daemon before its
                    // ACK was lost; if the current online connection is an old
                    // Daemon without the capability, keep it uncertain instead
                    // of permanently marking a possibly executed turn failed.
                    let _ = state.store.mark_chat_request_uncertain(
                        &request.request_id,
                        context.account_id,
                        &request.attempt_id,
                        "tool_unavailable",
                        now,
                    );
                    return chat_error_with_state(
                        StatusCode::CONFLICT,
                        "tool_unavailable",
                        "uncertain",
                    );
                }
                let _ = state.store.fail_chat_request(
                    &request.request_id,
                    context.account_id,
                    &request.attempt_id,
                    "tool_unavailable",
                    now,
                );
                return chat_error_with_state(StatusCode::CONFLICT, "tool_unavailable", "failed");
            }
            Err(TargetError::GenerationMismatch) => {
                let now = auth::now_unix_secs();
                let _ = state.store.mark_chat_request_uncertain(
                    &request.request_id,
                    context.account_id,
                    &request.attempt_id,
                    "target_generation_mismatch",
                    now,
                );
                return match read_chat_request_or_error(state, context, &request.request_id).await {
                    Ok(current) if current.state != "uncertain" => {
                        respond_existing_chat(state, context, current).await
                    }
                    _ => chat_error_with_state(
                        StatusCode::CONFLICT,
                        "target_generation_mismatch",
                        "uncertain",
                    ),
                };
            }
            Err(_) => {
                let now = auth::now_unix_secs();
                let _ = state.store.mark_chat_request_uncertain(
                    &request.request_id,
                    context.account_id,
                    &request.attempt_id,
                    "target_unavailable",
                    now,
                );
                return match read_chat_request_or_error(state, context, &request.request_id).await {
                    Ok(current) if current.state != "uncertain" => {
                        respond_existing_chat(state, context, current).await
                    }
                    _ => chat_error_with_state(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "target_unavailable",
                        "uncertain",
                    ),
                };
            }
        }
    }
    let mut snapshot = snapshot;
    let submit = ChatSubmit {
        bot_memory: snapshot.as_mut().and_then(|s| s.memory.take()),
        delegation_generation: None,
        bot_prompt: snapshot.map(|s| s.prompt).filter(|p| !p.is_empty()),
        message_type: CHAT_SUBMIT_TYPE.to_owned(),
        request_id: request.request_id.clone(),
        session_id: request.session_id.clone(),
        environment_id: request.environment_id.clone(),
        instance_id: request.instance_id.clone(),
        directory: request.canonical_directory.clone(),
        expected_system_account: None,
        allow_create_session,
        provider_id: request.provider_id.clone(),
        model_id: request.model_id.clone(),
        variant: request.variant.clone(),
        text: request.text.clone(),
        references,
    };
    let result = state
        .targets
        .submit_chat(
            &request.environment_id,
            generation,
            &record.system_account,
            submit,
        )
        .await;
    let now = auth::now_unix_secs();
    match result {
        Ok((_generation, ack)) if ack.ok => {
            if ack.session_id != request.session_id {
                tracing::warn!(
                    request_id = %request.request_id,
                    environment_id = %request.environment_id,
                    "chat ack binding rejected"
                );
                let _ = state.store.mark_chat_request_uncertain(
                    &request.request_id,
                    context.account_id,
                    &request.attempt_id,
                    "target_mismatch",
                    now,
                );
                return chat_error_with_state(
                    StatusCode::BAD_GATEWAY,
                    "target_mismatch",
                    "uncertain",
                );
            }
            match state.store.accept_chat_request(
                &request.request_id,
                context.account_id,
                &request.attempt_id,
                now,
            ) {
                Ok(true) => {
                    tracing::info!(
                        request_id = %request.request_id,
                        session_id = %request.session_id,
                        environment_id = %request.environment_id,
                        instance_id = %request.instance_id,
                        "chat request accepted"
                    );
                    match state
                        .store
                        .find_chat_session_for_account(&request.session_id, context.account_id)
                    {
                        Ok(Some(updated)) => (
                            StatusCode::ACCEPTED,
                            Json(json!({
                                "session": accepted_session(state, &updated, context),
                                "request": chat_request_json_for_context(&crate::db::ChatRequestRecord {
                                    state: "accepted".to_owned(),
                                    error: None,
                                    updated_at: now,
                                    ..request.clone()
                                }, context),
                            })),
                        )
                            .into_response(),
                        _ => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
                    }
                }
                Ok(false) => {
                    match read_chat_request_or_error(state, context, &request.request_id).await {
                        Ok(current) => respond_existing_chat(state, context, current).await,
                        Err(response) => response,
                    }
                }
                Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
            }
        }
        Ok((_generation, ack)) => {
            let code = classify_chat_error(ack.error.as_deref());
            if matches!(code, "request_in_progress" | "request_unverified")
                || (replayed_retry && code == "capability_unsupported")
            {
                let _ = state.store.mark_chat_request_uncertain(
                    &request.request_id,
                    context.account_id,
                    &request.attempt_id,
                    code,
                    now,
                );
                return match read_chat_request_or_error(state, context, &request.request_id).await {
                    Ok(current) if current.state != "uncertain" => {
                        respond_existing_chat(state, context, current).await
                    }
                    _ if code == "capability_unsupported" => {
                        chat_daemon_error_response(code, "uncertain")
                    }
                    _ => chat_error_with_state(StatusCode::SERVICE_UNAVAILABLE, code, "uncertain"),
                };
            }
            match state.store.fail_chat_request(
                &request.request_id,
                context.account_id,
                &request.attempt_id,
                code,
                now,
            ) {
                Ok(true) => {
                    if !allow_create_session
                        && matches!(code, "session_mapping_missing" | "session_binding_changed")
                    {
                        let _ = state.store.mark_session_continuation_unavailable(
                            &request.session_id,
                            code,
                            now,
                        );
                    }
                    tracing::info!(
                        request_id = %request.request_id,
                        session_id = %request.session_id,
                        environment_id = %request.environment_id,
                        instance_id = %request.instance_id,
                        error = code,
                        "chat request rejected"
                    );
                    chat_daemon_error_response(code, "failed")
                }
                Ok(false) => {
                    match read_chat_request_or_error(state, context, &request.request_id).await {
                        Ok(current) => respond_existing_chat(state, context, current).await,
                        Err(response) => response,
                    }
                }
                Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
            }
        }
        Err(TargetError::GenerationMismatch) => {
            let _ = state.store.mark_chat_request_uncertain(
                &request.request_id,
                context.account_id,
                &request.attempt_id,
                "target_generation_mismatch",
                now,
            );
            match read_chat_request_or_error(state, context, &request.request_id).await {
                Ok(current) if current.state != "uncertain" => {
                    respond_existing_chat(state, context, current).await
                }
                _ => chat_error_with_state(
                    StatusCode::CONFLICT,
                    "target_generation_mismatch",
                    "uncertain",
                ),
            }
        }
        Err(TargetError::Timeout) => {
            let _ = state.store.mark_chat_request_uncertain(
                &request.request_id,
                context.account_id,
                &request.attempt_id,
                "request_timeout",
                now,
            );
            match read_chat_request_or_error(state, context, &request.request_id).await {
                Ok(current) if current.state != "uncertain" => {
                    respond_existing_chat(state, context, current).await
                }
                _ => chat_error_with_state(
                    StatusCode::GATEWAY_TIMEOUT,
                    "request_timeout",
                    "uncertain",
                ),
            }
        }
        Err(TargetError::Mismatch | TargetError::InvalidResponse) => {
            let _ = state.store.mark_chat_request_uncertain(
                &request.request_id,
                context.account_id,
                &request.attempt_id,
                "target_mismatch",
                now,
            );
            match read_chat_request_or_error(state, context, &request.request_id).await {
                Ok(current) if current.state != "uncertain" => {
                    respond_existing_chat(state, context, current).await
                }
                _ => chat_error_with_state(StatusCode::BAD_GATEWAY, "target_mismatch", "uncertain"),
            }
        }
        Err(TargetError::Unavailable | TargetError::ConcurrencyLimit) => {
            let _ = state.store.mark_chat_request_uncertain(
                &request.request_id,
                context.account_id,
                &request.attempt_id,
                "target_unavailable",
                now,
            );
            match read_chat_request_or_error(state, context, &request.request_id).await {
                Ok(current) if current.state != "uncertain" => {
                    respond_existing_chat(state, context, current).await
                }
                _ => chat_error_with_state(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "target_unavailable",
                    "uncertain",
                ),
            }
        }
    }
}

async fn daemon_claim(
    State(state): State<AppState>,
    payload: Result<Json<StrictJson<clowder_protocol::DaemonClaimRequest>>, JsonRejection>,
) -> Response {
    let Ok(Json(StrictJson(request))) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if !pairing::is_valid_device_name(&request.device_name)
        || !pairing::is_valid_system_account(&request.system_account)
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_candidate");
    }
    let token_hash = auth::hash_token(&request.invite);
    let claim_credential = pairing::generate_credential();
    let claim_token_hash = auth::hash_token(&claim_credential);
    match state.store.claim_pairing_invitation(
        &token_hash,
        &claim_token_hash,
        &request.device_name,
        &request.system_account,
        auth::now_unix_secs(),
    ) {
        Ok(()) => {
            state.presence.notify_changed();
            tracing::info!("pairing candidate claimed");
            Json(json!({
                "status": "claimed",
                "claim_credential": claim_credential,
            }))
            .into_response()
        }
        Err(StoreError::InvitationNotFound) => {
            error_response(StatusCode::NOT_FOUND, "invitation_unavailable")
        }
        Err(StoreError::InvitationExpired) => {
            error_response(StatusCode::CONFLICT, "invitation_expired")
        }
        Err(StoreError::InvitationUnavailable) => {
            error_response(StatusCode::CONFLICT, "invitation_unavailable")
        }
        Err(_) => {
            tracing::error!("pairing claim failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn daemon_status(
    State(state): State<AppState>,
    payload: Result<Json<StrictJson<clowder_protocol::DaemonClaimAuthRequest>>, JsonRejection>,
) -> Response {
    let Ok(Json(StrictJson(request))) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if !(32..=256).contains(&request.claim_credential.len()) {
        return error_response(StatusCode::NOT_FOUND, "claim_unavailable");
    }
    let claim_token_hash = auth::hash_token(&request.claim_credential);
    match state
        .store
        .pairing_status_by_claim(&claim_token_hash, auth::now_unix_secs())
    {
        Ok(Some(status)) => Json(json!({ "status": status.as_str() })).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "claim_unavailable"),
        Err(_) => {
            tracing::error!("pairing status lookup failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn daemon_complete(
    State(state): State<AppState>,
    payload: Result<Json<StrictJson<clowder_protocol::DaemonClaimAuthRequest>>, JsonRejection>,
) -> Response {
    let Ok(Json(StrictJson(request))) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if !(32..=256).contains(&request.claim_credential.len()) {
        return error_response(StatusCode::NOT_FOUND, "claim_unavailable");
    }
    let claim_token_hash = auth::hash_token(&request.claim_credential);
    let environment_id = pairing::generate_environment_id();
    let credential = pairing::generate_credential();
    let credential_hash = auth::hash_token(&credential);
    match state.store.complete_pairing_invitation(
        &claim_token_hash,
        &environment_id,
        &credential_hash,
        auth::now_unix_secs(),
    ) {
        Ok(completed) => {
            state.presence.notify_changed();
            tracing::info!("pairing completed");
            Json(json!({
                "environment_id": completed.environment_id,
                "credential": credential,
                "device_name": completed.device_name,
                "system_account": completed.system_account,
            }))
            .into_response()
        }
        Err(StoreError::InvitationNotFound) => {
            error_response(StatusCode::NOT_FOUND, "claim_unavailable")
        }
        Err(StoreError::InvitationExpired) => {
            error_response(StatusCode::CONFLICT, "invitation_expired")
        }
        Err(StoreError::InvitationConsumed) => {
            error_response(StatusCode::CONFLICT, "invitation_consumed")
        }
        Err(StoreError::InvitationUnavailable) => {
            error_response(StatusCode::CONFLICT, "invitation_unavailable")
        }
        Err(_) => {
            tracing::error!("pairing completion failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if !value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        return None;
    }
    let token = value.get(7..)?.trim();
    if token.is_empty() || token.len() > 256 {
        return None;
    }
    Some(token)
}

fn daemon_supports(headers: &HeaderMap, capability: &str) -> bool {
    headers
        .get_all(DAEMON_CAPABILITIES_HEADER)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|token| token == capability)
}

#[derive(Clone, Copy)]
struct HttpsOnly;

async fn daemon_websocket(
    https_only: Option<Extension<HttpsOnly>>,
    State(state): State<AppState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(credential) = bearer_token(&headers) else {
        return error_response(StatusCode::UNAUTHORIZED, "invalid_credential");
    };
    if credential.len() < 32 {
        return error_response(StatusCode::UNAUTHORIZED, "invalid_credential");
    }
    let credential_hash = auth::hash_token(credential);
    let identity = match state.store.find_daemon_by_credential(&credential_hash) {
        Ok(Some(identity)) if identity.status == "active" => identity,
        Ok(_) => return error_response(StatusCode::UNAUTHORIZED, "invalid_credential"),
        Err(_) => {
            tracing::error!("daemon credential lookup failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    };
    let environment_id = identity.environment_id;
    let system_account = identity.system_account;
    let daemon_capabilities = if daemon_supports(
        &headers,
        clowder_protocol::DAEMON_CAPABILITY_WINDOWS_DIRECT_CHAT,
    ) {
        crate::targets::DaemonCapabilities {
            windows_direct_chat: true,
            ..Default::default()
        }
    } else {
        crate::targets::DaemonCapabilities {
            windows_direct_chat: false,
            review_delivery: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::REVIEW_DELIVERY)
                && daemon_supports(&headers, clowder_protocol::WORKTREE_CAPABILITY)
                && !daemon_supports(&headers, clowder_protocol::REVIEW_CAPABILITY)
                && !daemon_supports(&headers, clowder_protocol::DEVELOPMENT_CAPABILITY),
            review_receipt: daemon_supports(&headers, clowder_protocol::REVIEW_RECEIPT),
            review_lookup: daemon_supports(&headers, clowder_protocol::REVIEW_LOOKUP),
            review: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::REVIEW_CAPABILITY)
                && !daemon_supports(&headers, clowder_protocol::TASK_WORKTREE)
                && !daemon_supports(&headers, clowder_protocol::WORKTREE_CAPABILITY)
                && !daemon_supports(&headers, clowder_protocol::DEVELOPMENT_CAPABILITY),
            release: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::WORKTREE_RELEASE),
            creation: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::TASK_WORKTREE)
                && !daemon_supports(&headers, clowder_protocol::REVIEW_CAPABILITY)
                && !daemon_supports(&headers, clowder_protocol::WORKTREE_CAPABILITY)
                && !daemon_supports(&headers, clowder_protocol::DEVELOPMENT_CAPABILITY),
            patch: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::PATCH_CAPABILITY),
            development: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::DEVELOPMENT_CAPABILITY)
                && !daemon_supports(&headers, clowder_protocol::WORKTREE_CAPABILITY),
            candidate_commit: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::CANDIDATE_COMMIT),
            candidate_push: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::CANDIDATE_PUSH),
            project_check: daemon_supports(&headers, clowder_protocol::PROJECT_CHECK),
            resource_sample: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::RESOURCE_SAMPLE)
                && (daemon_supports(&headers, clowder_protocol::PROJECT_CHECK)
                    || daemon_supports(&headers, clowder_protocol::CANDIDATE_PUSH)),
            project_lookup: daemon_supports(&headers, clowder_protocol::PROJECT_LOOKUP),
            worktree_inspection: daemon_supports(&headers, clowder_protocol::WORKTREE_CAPABILITY),
            candidate_diff: https_only.is_some()
                && daemon_supports(&headers, clowder_protocol::CANDIDATE_DIFF_CAPABILITY),
            delegation_supplement: daemon_supports(
                &headers,
                clowder_protocol::DAEMON_CAPABILITY_DELEGATION_SUPPLEMENT,
            ),
            chat_references: daemon_supports(&headers, DAEMON_CAPABILITY_CHAT_REFERENCES),
            bot_memory: daemon_supports(&headers, clowder_protocol::DAEMON_CAPABILITY_BOT_MEMORY),
            bot_prompt: daemon_supports(&headers, clowder_protocol::DAEMON_CAPABILITY_BOT_PROMPT),
            delegation_receipts: daemon_supports(&headers, clowder_protocol::DELEGATION_RECEIPT),
            delegation_interactions: https_only.is_some()
                && daemon_supports(
                    &headers,
                    clowder_protocol::DAEMON_CAPABILITY_DELEGATION_INTERACTIONS,
                ),
        }
    };
    upgrade
        .max_message_size(DAEMON_WS_MAX_MESSAGE_BYTES)
        .max_frame_size(DAEMON_WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| {
            handle_daemon_socket(
                socket,
                state,
                environment_id,
                system_account,
                daemon_capabilities,
            )
        })
}

enum OutboundDelivery {
    Sent,
    Invalidated,
    StaleRequest,
    SendFailed,
    /// The whole outbound delivery future (including waiting for the
    /// generation gate or invalidation signal) exceeded its bounded deadline
    /// and is conservatively treated as a transport failure that terminates
    /// the connection.
    DeliveryTimedOut,
    /// The send future was already polled at least once (a frame may be in the
    /// WebSocket encoder buffer). The connection must be terminated and never
    /// reused for further socket operations.
    Aborted,
}

/// Shared delivery path for both target queries and chat submits on the same
/// Daemon WebSocket. Before a write starts, waiter cancellation or request
/// removal may discard the queued frame. Once the send future has been polled,
/// the connection owns it until completion; only generation invalidation or a
/// real transport failure can abort it. Browser/HTTP waiter cancellation never
/// terminates the shared connection.
async fn deliver_shared_outbound<F, E, A>(
    broker: &TargetBroker,
    cancelled: Option<&mut tokio::sync::watch::Receiver<bool>>,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    is_active: A,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
    A: Fn(&TargetBroker) -> bool,
{
    tokio::pin!(send);
    let mut invalidated_signal = invalidated.clone();
    let invalidated_changed = invalidated_signal.changed();
    tokio::pin!(invalidated_changed);
    let mut send_started = false;
    std::future::poll_fn(|cx| {
        broker.with_generation_gate(|| {
            if *invalidated.borrow() {
                return Poll::Ready(if send_started {
                    OutboundDelivery::Aborted
                } else {
                    OutboundDelivery::Invalidated
                });
            }
            if !send_started {
                if cancelled
                    .as_ref()
                    .is_some_and(|receiver| *receiver.borrow())
                {
                    return Poll::Ready(OutboundDelivery::StaleRequest);
                }
                if !is_active(broker) {
                    return Poll::Ready(OutboundDelivery::StaleRequest);
                }
            }
            send_started = true;
            match send.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => Poll::Ready(OutboundDelivery::Sent),
                Poll::Ready(Err(_)) => Poll::Ready(OutboundDelivery::SendFailed),
                Poll::Pending => {
                    if invalidated_changed.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(OutboundDelivery::Aborted);
                    }
                    Poll::Pending
                }
            }
        })
    })
    .await
}

async fn deliver_target_outbound<F, E>(
    broker: &TargetBroker,
    environment_id: &str,
    generation: u64,
    item: &mut TargetOutbound,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
{
    let request_id = item.request_id.clone();
    let mut cancelled = item.cancelled.clone();
    deliver_shared_outbound(
        broker,
        Some(&mut cancelled),
        invalidated,
        move |broker| {
            let active = broker.is_active_locked(environment_id, generation, &request_id);
            if active {
                broker.mark_target_dispatched_locked(environment_id, generation, &request_id);
            }
            active
        },
        send,
    )
    .await
}

async fn deliver_target_cancel_outbound<F, E>(
    broker: &TargetBroker,
    environment_id: &str,
    generation: u64,
    item: &TargetCancelOutbound,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
{
    let cancel_generation = item.generation;
    deliver_shared_outbound(
        broker,
        None,
        invalidated,
        move |broker| {
            cancel_generation == generation
                && broker.is_generation_current_locked(environment_id, generation)
        },
        send,
    )
    .await
}

async fn deliver_chat_outbound<F, E>(
    broker: &TargetBroker,
    environment_id: &str,
    generation: u64,
    item: &mut ChatOutbound,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
{
    let request_id = item.request_id.clone();
    let mut cancelled = item.cancelled.clone();
    deliver_shared_outbound(
        broker,
        Some(&mut cancelled),
        invalidated,
        move |broker| broker.is_chat_active_locked(environment_id, generation, &request_id),
        send,
    )
    .await
}

async fn deliver_interaction_outbound<F, E>(
    broker: &TargetBroker,
    environment_id: &str,
    generation: u64,
    item: &mut InteractionOutbound,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
{
    let interaction_id = item.wait_key();
    let mut cancelled = item.cancelled.clone();
    deliver_shared_outbound(
        broker,
        Some(&mut cancelled),
        invalidated,
        move |broker| {
            broker.is_interaction_active_locked(environment_id, generation, &interaction_id)
        },
        send,
    )
    .await
}

async fn deliver_file_outbound<F, E>(
    broker: &TargetBroker,
    environment_id: &str,
    generation: u64,
    item: &mut FileOutbound,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
{
    let request_id = item.request_id.clone();
    let mut cancelled = item.cancelled.clone();
    deliver_shared_outbound(
        broker,
        Some(&mut cancelled),
        invalidated,
        move |broker| broker.is_file_active_locked(environment_id, generation, &request_id),
        send,
    )
    .await
}

async fn deliver_git_outbound<F, E>(
    broker: &TargetBroker,
    environment_id: &str,
    generation: u64,
    item: &mut GitOutbound,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
{
    let request_id = item.request_id.clone();
    let mut cancelled = item.cancelled.clone();
    deliver_shared_outbound(
        broker,
        Some(&mut cancelled),
        invalidated,
        move |broker| broker.is_git_active_locked(environment_id, generation, &request_id),
        send,
    )
    .await
}

async fn deliver_delegation_submit_outbound<F, E>(
    broker: &TargetBroker,
    environment_id: &str,
    generation: u64,
    item: &mut DelegationSubmitOutbound,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
{
    let child_request_id = item.child_request_id.clone();
    let mut cancelled = item.cancelled.clone();
    deliver_shared_outbound(
        broker,
        Some(&mut cancelled),
        invalidated,
        move |broker| {
            broker.is_delegation_submit_active_locked(environment_id, generation, &child_request_id)
        },
        send,
    )
    .await
}

async fn deliver_delegation_cancel_outbound<F, E>(
    broker: &TargetBroker,
    environment_id: &str,
    generation: u64,
    item: &mut DelegationCancelOutbound,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
{
    let wait_key = item.wait_key();
    let mut cancelled = item.cancelled.clone();
    deliver_shared_outbound(
        broker,
        Some(&mut cancelled),
        invalidated,
        move |broker| {
            broker.is_delegation_cancel_active_locked(environment_id, generation, &wait_key)
        },
        send,
    )
    .await
}

async fn deliver_stop_outbound<F, E>(
    broker: &TargetBroker,
    environment_id: &str,
    generation: u64,
    invalidated: &mut tokio::sync::watch::Receiver<bool>,
    send: F,
) -> OutboundDelivery
where
    F: Future<Output = Result<(), E>>,
{
    // Once the Server persisted stop_requested, the queued stop frame belongs
    // to the connection write loop; only generation replacement/revocation or
    // a real transport failure may discard it. HTTP waiter cancellation only
    // stops waiting for chat_stop_ack, so there is no cancellation signal.
    deliver_shared_outbound(
        broker,
        None,
        invalidated,
        move |broker| broker.is_stop_active_locked(environment_id, generation),
        send,
    )
    .await
}

async fn deliver_outbound_with_timeout<F>(deadline: Duration, future: F) -> OutboundDelivery
where
    F: Future<Output = OutboundDelivery>,
{
    match tokio::time::timeout(deadline, future).await {
        Ok(delivery) => delivery,
        Err(_) => OutboundDelivery::DeliveryTimedOut,
    }
}

fn valid_chat_opaque(value: &str, max_chars: usize) -> bool {
    !value.is_empty() && value.chars().count() <= max_chars && !value.chars().any(char::is_control)
}

fn valid_chat_text(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_CHAT_TEXT_BYTES && !value.contains('\0')
}

fn valid_chat_directory(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= 4096
        && !value.chars().any(char::is_control)
}

pub(crate) fn classify_chat_error(raw: Option<&str>) -> &'static str {
    match raw {
        Some("invalid_directory") => "invalid_directory",
        Some("instance_not_found") => "instance_not_found",
        Some("account_mismatch") => "account_mismatch",
        Some("environment_mismatch") => "environment_mismatch",
        Some("execution_account_mismatch") => "execution_account_mismatch",
        Some("execution_account_unavailable") => "execution_account_unavailable",
        Some("login_unavailable") => "login_unavailable",
        Some("rate_limited") => "rate_limited",
        Some("tool_unavailable") => "tool_unavailable",
        Some("capability_unsupported") => "capability_unsupported",
        Some("request_conflict") => "request_conflict",
        Some("request_in_progress") => "request_in_progress",
        Some("request_unverified") => "request_unverified",
        Some("session_mapping_missing") => "session_mapping_missing",
        Some("session_mismatch") => "session_mismatch",
        Some("session_binding_changed") => "session_binding_changed",
        Some("session_not_owned") => "session_not_owned",
        Some("invalid_request") => "invalid_request",
        Some("query_failed") => "query_failed",
        _ => "query_failed",
    }
}

fn classify_terminal_error(raw: Option<&str>) -> Option<&'static str> {
    let value = raw?;
    Some(match value {
        "auth" => "auth",
        "rate_limited" => "rate_limited",
        "quota_exhausted" => "quota_exhausted",
        "provider" => "provider",
        "invalid_request" => "invalid_request",
        "aborted" => "aborted",
        "permission_rejected" => "permission_rejected",
        "tool" => "tool",
        "http" => "http",
        "stream_closed" => "stream_closed",
        "stream_error" => "stream_error",
        "timeout" => "timeout",
        "submit_failed" => "submit_failed",
        "session_binding_changed" => "session_binding_changed",
        "session_not_owned" => "session_not_owned",
        "session_mapping_missing" => "session_mapping_missing",
        "session_mismatch" => "session_mismatch",
        "invalid_directory" => "invalid_directory",
        "instance_not_found" => "instance_not_found",
        "account_mismatch" => "account_mismatch",
        "environment_mismatch" => "environment_mismatch",
        "execution_account_mismatch" => "execution_account_mismatch",
        "execution_account_unavailable" => "execution_account_unavailable",
        "login_unavailable" => "login_unavailable",
        "tool_unavailable" => "tool_unavailable",
        "request_conflict" => "request_conflict",
        "request_in_progress" => "request_in_progress",
        "request_unverified" => "request_unverified",
        "request_settlement_failed" => "request_settlement_failed",
        "needs_verification" => "needs_verification",
        "query_failed" => "query_failed",
        "user" => "user",
        "shutdown" => "shutdown",
        "superseded" => "superseded",
        "inactivity" => "inactivity",
        "unknown" => "unknown",
        _ => "unknown",
    })
}

fn sanitize_permission_action(raw: &str) -> String {
    match raw {
        "read" | "write" | "edit" | "patch" | "delete" | "command" | "webfetch" => raw.to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn valid_chat_event(data: &ChatEventData) -> bool {
    match data {
        ChatEventData::Status { status } => status == "running",
        ChatEventData::Delta { message_id, delta }
        | ChatEventData::Text {
            message_id,
            text: delta,
        } => {
            valid_chat_opaque(message_id, MAX_CHAT_ID_CHARS)
                && delta.len() <= MAX_CHAT_EVENT_TEXT_BYTES
        }
        ChatEventData::Tool {
            message_id,
            tool_call_id,
            name,
            state,
        } => {
            valid_chat_opaque(message_id, MAX_CHAT_ID_CHARS)
                && valid_chat_opaque(tool_call_id, MAX_CHAT_ID_CHARS)
                && name
                    .as_deref()
                    .is_none_or(|v| valid_chat_opaque(v, MAX_CHAT_ID_CHARS))
                && matches!(
                    state.as_str(),
                    "pending" | "called" | "succeeded" | "failed"
                )
        }
        ChatEventData::Permission {
            permission_id,
            action,
            resources,
            message,
            source_tool,
            working_directory,
            options,
        } => {
            let legacy = resources.is_empty()
                && message.is_none()
                && source_tool.is_none()
                && working_directory.is_empty()
                && options.is_empty();
            valid_chat_opaque(permission_id, MAX_CHAT_ID_CHARS)
                && action == &sanitize_permission_action(action)
                && (legacy || validate_interaction_event(data))
        }
        ChatEventData::Question { form_id, .. } => {
            valid_chat_opaque(form_id, MAX_CHAT_ID_CHARS) && validate_interaction_event(data)
        }
        ChatEventData::InteractionClaimed { .. }
        | ChatEventData::InteractionResolved { .. }
        | ChatEventData::StopRequested
        | ChatEventData::StopFailed { .. } => false,
        ChatEventData::Terminal { status, error } => {
            let error_valid = error
                .as_deref()
                .is_none_or(|value| classify_terminal_error(Some(value)) == Some(value));
            if !error_valid {
                return false;
            }
            match status.as_str() {
                "succeeded" => error.is_none(),
                "failed" | "interrupted" | "incomplete" => true,
                _ => false,
            }
        }
    }
}

fn normalized_chat_event(data: ChatEventData) -> ChatEventData {
    match data {
        ChatEventData::Terminal { status, error } => ChatEventData::Terminal {
            status,
            error: error.and_then(|value| classify_terminal_error(Some(&value)).map(str::to_owned)),
        },
        other => other,
    }
}

fn new_chat_interaction(
    frame: &ChatEventFrame,
    generation: u64,
) -> Option<crate::db::NewChatInteraction> {
    let (kind, item_id) = match &frame.event {
        ChatEventData::Permission {
            permission_id,
            resources,
            working_directory,
            options,
            ..
        } if !(resources.is_empty() && working_directory.is_empty() && options.is_empty()) => {
            ("permission", permission_id)
        }
        ChatEventData::Question { form_id, .. } => ("question", form_id),
        _ => return None,
    };
    Some(crate::db::NewChatInteraction {
        session_id: frame.session_id.clone(),
        interaction_id: format!("{kind}:{item_id}"),
        request_id: frame.request_id.clone(),
        environment_id: frame.environment_id.clone(),
        connection_generation: generation,
        kind: kind.to_owned(),
        item_id: item_id.clone(),
        spec_json: serde_json::to_string(&frame.event).ok()?,
    })
}

fn chat_event_kind(event: &ChatEventData) -> &'static str {
    match event {
        ChatEventData::Status { .. } => "status",
        ChatEventData::Delta { .. } => "delta",
        ChatEventData::Text { .. } => "text",
        ChatEventData::Tool { .. } => "tool",
        ChatEventData::Permission { .. } => "permission",
        ChatEventData::Question { .. } => "question",
        ChatEventData::InteractionClaimed { .. } => "interaction_claimed",
        ChatEventData::InteractionResolved { .. } => "interaction_resolved",
        ChatEventData::StopRequested => "stop_requested",
        ChatEventData::StopFailed { .. } => "stop_failed",
        ChatEventData::Terminal { .. } => "terminal",
    }
}

struct PersistedChatEventOutcome {
    ack: Option<(u64, Option<String>)>,
    supplement_followup: Option<crate::delegation_db::SupplementConvergenceOutcome>,
}

fn persist_daemon_chat_event_locked(
    state: &AppState,
    connection_environment_id: &str,
    generation: u64,
    frame: &ChatEventFrame,
    verified_request_id: Option<&str>,
) -> Option<PersistedChatEventOutcome> {
    let target = match state
        .store
        .chat_event_target(&frame.session_id, &frame.request_id)
    {
        Ok(Some(target)) => target,
        Ok(None) => {
            tracing::warn!(
                request_id = %frame.request_id,
                "chat event rejected: request binding mismatch"
            );
            return None;
        }
        Err(_) => {
            tracing::error!("chat event ownership lookup failed");
            return None;
        }
    };
    let (account_id, environment_id, request_state) = target;
    if environment_id != connection_environment_id {
        tracing::warn!(
            request_id = %frame.request_id,
            "chat event rejected: persisted environment mismatch"
        );
        return None;
    }
    if request_state == "failed" {
        tracing::warn!(
            request_id = %frame.request_id,
            "chat event rejected: request already failed"
        );
        return None;
    }
    let interaction = new_chat_interaction(frame, generation);
    let expire_interactions = matches!(frame.event, ChatEventData::Terminal { .. });
    let is_succeeded_terminal = matches!(
        &frame.event,
        ChatEventData::Terminal { status, .. } if status == "succeeded"
    );
    let payload = match serde_json::to_string(&frame.event) {
        Ok(payload) => payload,
        Err(_) => return None,
    };
    let daemon_seq = match frame.daemon_seq {
        Some(seq) => match i64::try_from(seq) {
            Ok(value) if value > 0 => Some(value),
            _ => return None,
        },
        None => None,
    };
    let now = auth::now_unix_secs();
    let new_event = crate::db::NewChatEvent {
        session_id: frame.session_id.clone(),
        request_id: frame.request_id.clone(),
        daemon_seq,
        event_id: frame.event_id.clone(),
        kind: chat_event_kind(&frame.event).to_owned(),
        payload,
        interaction,
        expire_interactions,
        now,
    };
    let outcome = match verified_request_id {
        Some(request_id) => state
            .store
            .append_verified_chat_event(new_event, request_id),
        None => state.store.append_chat_event(new_event),
    };
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(StoreError::EnvironmentNotFound) => {
            tracing::warn!(
                request_id = %frame.request_id,
                "chat event rejected: request state no longer accepts events"
            );
            return None;
        }
        Err(_) => {
            tracing::error!("chat event persistence failed");
            return None;
        }
    };
    match outcome {
        AppendChatEventResult::Inserted {
            records,
            max_daemon_seq: _,
        } => {
            for event in records {
                broadcast_chat_record(state, account_id, event);
            }
            if let ChatEventData::Terminal { ref status, .. } = frame.event {
                let _ = state.store.converge_current_turn_cancels_on_chat_terminal(
                    &frame.session_id,
                    &frame.request_id,
                    status,
                    now,
                );
            }
            let supplement_followup = state
                .store
                .converge_uncertain_supplement_on_chat_event(
                    connection_environment_id,
                    &frame.session_id,
                    &frame.request_id,
                    false,
                    is_succeeded_terminal,
                    now,
                )
                .ok()
                .flatten();
            if let Some(ref conv) = supplement_followup
                && conv.converged_to_materialized
            {
                let _ = state.delegation_updates.send(conv.delegation_id.clone());
            }
            // Confirm only this event. A persisted maximum is a replay cursor,
            // never a destructive ACK watermark.
            Some(PersistedChatEventOutcome {
                ack: frame.daemon_seq.map(|seq| (seq, frame.event_id.clone())),
                supplement_followup,
            })
        }
        AppendChatEventResult::Duplicate { max_daemon_seq: _ } => {
            // Strictly-bound Duplicate terminal convergence closes the crash window
            // where `chat_events` committed before `queued_supplements` converged.
            let supplement_followup = if is_succeeded_terminal {
                let conv = state
                    .store
                    .converge_uncertain_supplement_on_chat_event(
                        connection_environment_id,
                        &frame.session_id,
                        &frame.request_id,
                        true,
                        true,
                        now,
                    )
                    .ok()
                    .flatten();
                if let Some(ref c) = conv
                    && c.converged_to_materialized
                {
                    let _ = state.delegation_updates.send(c.delegation_id.clone());
                }
                conv
            } else {
                None
            };
            // Idempotent replay confirms only the replayed event itself.
            Some(PersistedChatEventOutcome {
                ack: frame.daemon_seq.map(|seq| (seq, frame.event_id.clone())),
                supplement_followup,
            })
        }
    }
}

fn send_chat_event_ack(
    control: &tokio::sync::mpsc::UnboundedSender<DaemonSocketControl>,
    environment_id: &str,
    generation: u64,
    session_id: &str,
    through_daemon_seq: u64,
    event_id: Option<String>,
) {
    if through_daemon_seq == 0 {
        return;
    }
    let ack = ChatEventAck {
        message_type: CHAT_EVENT_ACK_TYPE.to_owned(),
        environment_id: environment_id.to_owned(),
        connection_generation: generation,
        session_id: session_id.to_owned(),
        event_id,
        through_daemon_seq,
    };
    if let Ok(serialized) = serde_json::to_string(&ack) {
        let _ = control.send(DaemonSocketControl::Send(Message::Text(serialized.into())));
    }
}

fn handle_chat_event(
    state: &AppState,
    connection_environment_id: &str,
    generation: u64,
    mut frame: ChatEventFrame,
) -> Option<(u64, Option<String>)> {
    if !valid_chat_request_id(&frame.request_id)
        || !valid_chat_opaque(&frame.session_id, MAX_CHAT_ID_CHARS)
    {
        tracing::warn!("chat event rejected: invalid binding identifiers");
        return None;
    }
    match (&frame.event_id, frame.daemon_seq) {
        (None, None) => {}
        (Some(event_id), Some(daemon_seq))
            if is_valid_daemon_event_identity(&frame.request_id, event_id, daemon_seq) => {}
        _ => {
            tracing::warn!(
                request_id = %frame.request_id,
                "chat event rejected: invalid daemon event identity"
            );
            return None;
        }
    }
    if !valid_chat_event(&frame.event) {
        tracing::warn!(
            request_id = %frame.request_id,
            "chat event rejected by whitelist"
        );
        return None;
    }
    frame.event = normalized_chat_event(frame.event);
    if frame.environment_id != connection_environment_id {
        tracing::warn!(
            request_id = %frame.request_id,
            "chat event rejected: connection environment mismatch"
        );
        return None;
    }
    // Final Presence/Broker generation check, persisted request/session
    // validation, event append and broadcast all happen inside one shared
    // generation-gate critical section. Lock order is generation gate -> store.
    let accepted =
        state
            .targets
            .with_generation_current(connection_environment_id, generation, || {
                persist_daemon_chat_event_locked(
                    state,
                    connection_environment_id,
                    generation,
                    &frame,
                    None,
                )
            });
    match accepted {
        Some(Some(persisted)) => {
            // T2: spawn strictly AFTER DB transaction committed & generation_gate released.
            if let Some(followup) = persisted.supplement_followup
                && followup.should_schedule_followup
            {
                if followup.target_connection_generation == generation && !followup.recovery_blocked
                {
                    crate::delegation::spawn_supplement_materialization(
                        state.clone(),
                        followup.delegation_id,
                    );
                } else {
                    crate::delegation::record_pending_recovery_materialization(
                        &state.store,
                        &followup.delegation_id,
                    );
                }
            }
            persisted.ack
        }
        Some(None) => None,
        None => {
            tracing::warn!(
                request_id = %frame.request_id,
                "chat event rejected: connection generation inactive"
            );
            None
        }
    }
}

fn handle_chat_sync_batch(
    state: &AppState,
    connection_environment_id: &str,
    connection_system_account: &str,
    generation: u64,
    batch: ChatSyncBatch,
) -> Vec<(String, u64, Option<String>)> {
    if !validate_chat_sync_batch(&batch)
        || batch.environment_id != connection_environment_id
        || batch.connection_generation != generation
        || batch.expected_system_account != connection_system_account
    {
        tracing::warn!(
            environment_id = %connection_environment_id,
            "chat sync batch rejected: invalid binding or payload"
        );
        return Vec::new();
    }
    let verified_request_id = batch.verified_request_id.clone();
    let Some((acks, followups)) =
        state
            .targets
            .with_generation_current(connection_environment_id, generation, || {
                let mut ack_by_session: Vec<(String, u64, Option<String>)> = Vec::new();
                let mut failed_sessions: HashSet<String> = HashSet::new();
                let mut followup_by_delegation: HashMap<
                    String,
                    crate::delegation_db::SupplementConvergenceOutcome,
                > = HashMap::new();
                for item in batch.events {
                    if failed_sessions.contains(&item.session_id) {
                        continue;
                    }
                    if !valid_chat_event(&item.event) {
                        failed_sessions.insert(item.session_id);
                        continue;
                    }
                    let frame = ChatEventFrame {
                        message_type: CHAT_EVENT_TYPE.to_owned(),
                        request_id: item.request_id,
                        environment_id: connection_environment_id.to_owned(),
                        session_id: item.session_id.clone(),
                        event_id: Some(item.event_id),
                        daemon_seq: Some(item.daemon_seq),
                        event: normalized_chat_event(item.event),
                    };
                    match persist_daemon_chat_event_locked(
                        state,
                        connection_environment_id,
                        generation,
                        &frame,
                        verified_request_id.as_deref(),
                    ) {
                        Some(persisted) => {
                            if let Some((seq, event_id)) = persisted.ack {
                                ack_by_session.push((item.session_id, seq, event_id));
                                if let Some(followup) = persisted.supplement_followup {
                                    followup_by_delegation
                                        .entry(followup.delegation_id.clone())
                                        .and_modify(|existing| {
                                            if followup.should_schedule_followup {
                                                if !existing.should_schedule_followup {
                                                    existing.recovery_blocked =
                                                        followup.recovery_blocked;
                                                    existing.target_connection_generation =
                                                        followup.target_connection_generation;
                                                } else {
                                                    existing.recovery_blocked &=
                                                        followup.recovery_blocked;
                                                    existing.target_connection_generation =
                                                        existing.target_connection_generation.max(
                                                            followup.target_connection_generation,
                                                        );
                                                }
                                                existing.should_schedule_followup = true;
                                            }
                                            existing.converged_to_materialized |=
                                                followup.converged_to_materialized;
                                        })
                                        .or_insert(followup);
                                }
                            } else {
                                failed_sessions.insert(item.session_id);
                            }
                        }
                        None => {
                            failed_sessions.insert(item.session_id);
                        }
                    }
                }
                (ack_by_session, followup_by_delegation)
            })
    else {
        tracing::warn!(
            environment_id = %connection_environment_id,
            "chat sync batch rejected: connection generation inactive"
        );
        return Vec::new();
    };
    // T3: spawn or defer strictly AFTER all sync DB transactions committed & generation_gate released.
    for (_, followup) in followups {
        if !followup.should_schedule_followup {
            continue;
        }
        if followup.target_connection_generation == generation && !followup.recovery_blocked {
            crate::delegation::spawn_supplement_materialization(
                state.clone(),
                followup.delegation_id,
            );
        } else {
            crate::delegation::record_pending_recovery_materialization(
                &state.store,
                &followup.delegation_id,
            );
        }
    }
    acks
}

// Protocol v1 defaults an omitted supports_interrupt to false. Read only
// field presence alongside the typed frame so an explicit false remains
// authoritative without changing shared decoding or validation.
#[derive(serde::Deserialize)]
struct SyncInterruptDeclarations {
    sessions: Vec<SyncInterruptDeclaration>,
}

#[derive(serde::Deserialize)]
struct SyncInterruptDeclaration {
    supports_interrupt: Option<bool>,
}

fn handle_chat_sync_done(
    state: &AppState,
    connection_environment_id: &str,
    connection_system_account: &str,
    generation: u64,
    done: ChatSyncDone,
    declarations: SyncInterruptDeclarations,
) -> Vec<(i64, String, bool)> {
    let mut pending = Vec::new();
    if !validate_chat_sync_done(&done)
        || done.sessions.len() != declarations.sessions.len()
        || done.environment_id != connection_environment_id
        || done.connection_generation != generation
        || done.expected_system_account != connection_system_account
    {
        tracing::warn!(
            environment_id = %connection_environment_id,
            "chat sync done rejected: invalid binding or payload"
        );
        return pending;
    }
    let now = auth::now_unix_secs();
    let Some((capabilities_updates, reconciled_delegations)) =
        state
            .targets
            .with_generation_current(connection_environment_id, generation, || {
                let mut updates: Vec<SyncCapabilityUpdate> = Vec::new();
                let mut reconciled_delegations: Vec<String> = Vec::new();
                for (status, declaration) in done.sessions.into_iter().zip(declarations.sessions) {
                    let needs_verification =
                        matches!(status.state, ChatSyncSessionState::NeedsVerification)
                            && !matches!(
                                status.reason.as_deref(),
                                Some("session_mapping_missing" | "session_binding_changed")
                            );
                    match state.store.apply_sync_session_status(
                        connection_environment_id,
                        generation,
                        &status.session_id,
                        needs_verification,
                        status.reason.as_deref(),
                        status.unverified_request_id.as_deref(),
                        &status.active_interactions,
                        now,
                    ) {
                        Ok(Some(applied)) => {
                            let mut valid_synced = false;
                            let update = match status.state {
                                ChatSyncSessionState::NeedsVerification => {
                                    SyncCapabilityUpdate::Session {
                                        instance_id: applied.instance_id.clone(),
                                        session_id: status.session_id.clone(),
                                        update: SessionCapabilityUpdate::Blocked,
                                    }
                                }
                                ChatSyncSessionState::Synced => match status.capabilities.clone()
                                {
                                    Some(projection) => {
                                        let update = if validate_target_capability_projection(
                                            &projection,
                                            &applied.instance_id,
                                            generation,
                                        ) {
                                            valid_synced = true;
                                            SessionCapabilityUpdate::Scoped {
                                                interactions: status.interactions.clone(),
                                                supports_interrupt: status.supports_interrupt,
                                                projection: Some(projection),
                                            }
                                        } else {
                                            tracing::warn!(
                                                environment_id = %connection_environment_id,
                                                "chat sync capability projection rejected: fail-closed session"
                                            );
                                            SessionCapabilityUpdate::Blocked
                                        };
                                        SyncCapabilityUpdate::Session {
                                            instance_id: applied.instance_id.clone(),
                                            session_id: status.session_id.clone(),
                                            update,
                                        }
                                    }
                                    None => {
                                        valid_synced = true;
                                        SyncCapabilityUpdate::LegacyInstanceCompat {
                                            instance_id: applied.instance_id.clone(),
                                            interactions: status.interactions.clone(),
                                            supports_interrupt: declaration.supports_interrupt,
                                        }
                                    }
                                },
                            };
                            // A session projection narrows an instance answer. It
                            // cannot replace an absent directory check.
                            let needs_probe = applied.rebound_pending
                                && valid_synced
                                && (status.capabilities.is_some() || status.interactions.is_empty());
                            pending.push((applied.account_id, status.session_id.clone(), needs_probe));
                            if valid_synced
                                && let Ok(Some(delegation_id)) = state
                                    .store
                                    .reconcile_succeeded_delegation_generation_on_chat_sync(
                                        connection_environment_id,
                                        connection_system_account,
                                        generation,
                                        &status.session_id,
                                        now,
                                    )
                            {
                                reconciled_delegations.push(delegation_id);
                            }
                            updates.push(update);
                            for event in applied.events {
                                broadcast_chat_record(state, applied.account_id, event);
                            }
                        }
                        Ok(None) => {
                            tracing::warn!(
                                environment_id = %connection_environment_id,
                                "chat sync done ignored unknown or cross-environment session"
                            );
                        }
                        Err(_) => {
                            tracing::error!(
                                environment_id = %connection_environment_id,
                                "chat sync done persistence failed"
                            );
                        }
                    }
                }
                (updates, reconciled_delegations)
            })
    else {
        tracing::warn!(
            environment_id = %connection_environment_id,
            "chat sync done rejected: connection generation inactive"
        );
        return pending;
    };
    for update in capabilities_updates {
        match update {
            SyncCapabilityUpdate::LegacyInstanceCompat {
                instance_id,
                interactions,
                supports_interrupt,
            } => {
                state.targets.set_capabilities(
                    connection_environment_id,
                    generation,
                    &instance_id,
                    interactions,
                    supports_interrupt,
                );
            }
            SyncCapabilityUpdate::Session {
                instance_id,
                session_id,
                update,
            } => {
                state.targets.set_session_capabilities(
                    connection_environment_id,
                    generation,
                    &instance_id,
                    &session_id,
                    update,
                );
            }
        }
    }
    // T3/T4 cross-generation release: strictly after generation_gate released &
    // capabilities applied, pop any pending delegation once and spawn materialization.
    let mut seen_reconciled = HashSet::new();
    for delegation_id in reconciled_delegations {
        if !seen_reconciled.insert(delegation_id.clone()) {
            continue;
        }
        if crate::delegation::take_pending_recovery_materialization(&state.store, &delegation_id) {
            crate::delegation::spawn_supplement_materialization(state.clone(), delegation_id);
        }
    }
    pending
}

/// One applied sync session's capability refresh. Compatibility fields update
/// the instance record; the Daemon-reported projection is stored at the
/// session layer so it only narrows that session.
enum SyncCapabilityUpdate {
    /// Legacy sync refreshes compat fields. An absent interrupt declaration
    /// clears stale support without asserting that the instance rejects it.
    LegacyInstanceCompat {
        instance_id: String,
        interactions: Vec<String>,
        supports_interrupt: Option<bool>,
    },
    /// Current Daemon or `NeedsVerification`: update scoped to one session.
    Session {
        instance_id: String,
        session_id: String,
        update: SessionCapabilityUpdate,
    },
}

pub(crate) enum DaemonSocketControl {
    Send(Message),
    Close { code: u16, reason: &'static str },
    Disconnected,
}

async fn send_daemon_message<S>(sink: &mut S, message: Message, write_timeout: Duration) -> bool
where
    S: Sink<Message> + Unpin,
{
    matches!(
        tokio::time::timeout(write_timeout, sink.send(message)).await,
        Ok(Ok(()))
    )
}

async fn close_daemon_socket<S>(
    sink: &mut S,
    code: u16,
    reason: &'static str,
    write_timeout: Duration,
) where
    S: Sink<Message> + Unpin,
{
    let _ = tokio::time::timeout(
        write_timeout,
        sink.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }))),
    )
    .await;
}

async fn check_daemon_identity<S>(
    sink: &mut S,
    state: &AppState,
    environment_id: &str,
    generation: u64,
    write_timeout: Duration,
) -> bool
where
    S: Sink<Message> + Unpin,
{
    // Revocation commits before removing the generation. Read presence first so
    // a concurrent revoke cannot pair an old active status with a missing generation.
    let current = state.presence.current_generation(environment_id) == Some(generation);
    let (code, reason) = match state.store.environment_identity_status(environment_id) {
        Ok(Some(status)) if status == "active" => {
            if current {
                return true;
            }
            (4409, "connection_replaced")
        }
        Ok(_) => (4403, "environment_revoked"),
        Err(_) => {
            tracing::error!("daemon identity check failed");
            (1011, "internal_error")
        }
    };
    close_daemon_socket(sink, code, reason, write_timeout).await;
    false
}

async fn send_resolve_result<S>(
    sink: &mut S,
    state: &AppState,
    environment_id: &str,
    generation: u64,
    message: Message,
    write_timeout: Duration,
) -> bool
where
    S: Sink<Message> + Unpin,
{
    if state.presence.current_generation(environment_id) != Some(generation) {
        // A queued result can win select! ahead of the revocation or replacement
        // event. Close here, without sending the stale result or awaiting another event.
        check_daemon_identity(sink, state, environment_id, generation, write_timeout).await;
        return false;
    }
    send_daemon_message(sink, message, write_timeout).await
}

struct DaemonReaderPending {
    target: crate::targets::PendingResponses,
    chat: crate::targets::ChatPendingResponses,
    interaction: crate::targets::InteractionPendingResponses,
    stop: crate::targets::StopPendingResponses,
    file: crate::targets::FilePendingResponses,
    git: crate::targets::GitPendingResponses,
    delegation_submit: crate::targets::DelegationSubmitPendingResponses,
    delegation_cancel: crate::targets::DelegationCancelPendingResponses,
    recovery: session_activity::PendingRecovery,
    delegation_sync_round: Option<crate::delegation::DelegationSyncRound>,
    resolve_outbound: crate::delegation::ResolveOutboundSender,
}

fn raw_delegation_sync_frame_matches(
    raw: &serde_json::Value,
    environment_id: &str,
    generation: u64,
) -> bool {
    raw.get("environment_id").and_then(|value| value.as_str()) == Some(environment_id)
        && raw
            .get("connection_generation")
            .and_then(|value| value.as_u64())
            == Some(generation)
}

/// Reads and processes Daemon frames independently from the write loop. This
/// keeps ACKs, responses and execution events flowing even while an outbound
/// WSS write is blocked on transport backpressure.
async fn run_daemon_reader<St>(
    mut stream: St,
    state: AppState,
    environment_id: String,
    system_account: String,
    generation: u64,
    pending: DaemonReaderPending,
    control: tokio::sync::mpsc::UnboundedSender<DaemonSocketControl>,
) where
    St: Stream<Item = Result<Message, axum::Error>> + Unpin + Send + 'static,
{
    let DaemonReaderPending {
        target: target_pending,
        chat: chat_pending,
        interaction: interaction_pending,
        stop: stop_pending,
        file: file_pending,
        git: git_pending,
        delegation_submit: delegation_submit_pending,
        delegation_cancel: delegation_cancel_pending,
        mut recovery,
        mut delegation_sync_round,
        resolve_outbound,
    } = pending;
    let windows_direct_chat = state
        .targets
        .daemon_capabilities(&environment_id, generation)
        .is_ok_and(|caps| caps.windows_direct_chat);
    let resolve_limiter = crate::delegation::ResolveLimiterConnectionGuard::new();
    loop {
        let idle = tokio::time::sleep(WS_LIVENESS_TIMEOUT);
        tokio::pin!(idle);
        let delegation_deadline = delegation_sync_round
            .as_ref()
            .and_then(|round| round.deadline());
        tokio::select! {
            // A delayed reader must drain frames that are already ready before
            // treating the idle deadline as a liveness failure.
            biased;
            _ = async {
                match delegation_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            }, if delegation_deadline.is_some() => {
                if delegation_sync_round
                    .as_ref()
                    .is_some_and(|round| round.is_timed_out_at(tokio::time::Instant::now()))
                {
                    crate::delegation::handle_delegation_sync_timeout(
                        &state,
                        &environment_id,
                        generation,
                        &mut delegation_sync_round,
                    );
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if text.trim() == "ping" {
                            let pong = Message::Text(json!({"type":"pong"}).to_string().into());
                            if control.send(DaemonSocketControl::Send(pong)).is_err() {
                                break;
                            }
                            continue;
                        }
                        // Reject ambiguous frames before any typed dispatch or fallback.
                        let Ok(raw) = serde_json::from_str::<StrictValue>(text.as_str()) else {
                            tracing::warn!("invalid daemon JSON frame ignored");
                            continue;
                        };
                        let raw = raw.into_inner();
                        let frame_type = raw.get("type").and_then(|v| v.as_str());
                        if frame_type == Some(TARGET_RESPONSE_TYPE) {
                            if let Ok(wire) = parse_target_response_value(raw) {
                                state.targets.complete_wire(&target_pending, wire);
                            }
                        } else if let Ok(ack) = serde_json::from_str::<ChatAck>(text.as_str())
                            && ack.message_type == CHAT_ACK_TYPE
                        {
                            state.targets.complete_chat(&chat_pending, ack);
                        } else if let Ok(ack) = serde_json::from_str::<ChatInteractionAck>(text.as_str())
                            && ack.message_type == CHAT_INTERACTION_ACK_TYPE
                        {
                            state.targets.complete_interaction(&interaction_pending, ack);
                        } else if let Ok(ack) = serde_json::from_str::<ChatStopAck>(text.as_str())
                            && ack.message_type == CHAT_STOP_ACK_TYPE
                        {
                            crate::delegation::handle_chat_stop_ack(
                                &state,
                                &environment_id,
                                &system_account,
                                generation,
                                &stop_pending,
                                ack,
                            ).await;
                        } else if let Ok(response) =
                            serde_json::from_str::<FileResponse>(text.as_str())
                            && response.message_type == FILE_RESPONSE_TYPE
                        {
                            state.targets.complete_file(&file_pending, response);
                        } else if let Ok(response) =
                            serde_json::from_str::<GitResponse>(text.as_str())
                            && response.message_type == GIT_RESPONSE_TYPE
                        {
                            state.targets.complete_git(&git_pending, response);
                        } else if frame_type==Some("commit_reply")
                            && let Ok(clowder_protocol::CommitFrame::CommitReply(reply))=serde_json::from_str(text.as_str())
                        {
                            state.targets.complete_commit(&git_pending,reply);
                        } else if frame_type==Some("push_reply")
                            && let Ok(clowder_protocol::PushFrame::PushReply(reply))=serde_json::from_str(text.as_str())
                        {
                            state.targets.complete_push(&git_pending,reply);
                        } else if frame_type==Some("project_receipt")
                            && let Ok(clowder_protocol::WorktreeFrame::ProjectReceipt(receipt))=serde_json::from_str(text.as_str())
                        {
                            state.targets.complete_project_check(&git_pending,receipt);
                        } else if frame_type == Some("delivery_reply")
                            && let Ok(StrictJson(clowder_protocol::DeliveryFrame::DeliveryReply(reply))) = serde_json::from_str::<StrictJson<clowder_protocol::DeliveryFrame>>(text.as_str()) {
                            state.targets.complete_delivery(&git_pending, reply);
                        } else if frame_type==Some("review_reply")
                            && let Ok(StrictJson(clowder_protocol::ReviewFrame::ReviewReply(reply)))=serde_json::from_str::<StrictJson<clowder_protocol::ReviewFrame>>(text.as_str()){
                            state.targets.complete_review(&git_pending,reply);
                        } else if frame_type==Some("task_worktree_reply")
                            && let Ok(StrictJson(clowder_protocol::WorktreeFrame::TaskWorktreeReply(reply)))=serde_json::from_str::<StrictJson<clowder_protocol::WorktreeFrame>>(text.as_str()){
                            state.targets.complete_creation(&git_pending,reply);
                        } else if frame_type==Some("release_worktree_reply")
                            && let Ok(StrictJson(clowder_protocol::WorktreeFrame::ReleaseWorktreeReply(reply)))=serde_json::from_str::<StrictJson<clowder_protocol::WorktreeFrame>>(text.as_str()){
                            state.targets.complete_release(&git_pending,reply);
                        } else if frame_type==Some("patch_reply")
                            && let Ok(StrictJson(clowder_protocol::WorktreeFrame::PatchReply(reply)))=serde_json::from_str::<StrictJson<clowder_protocol::WorktreeFrame>>(text.as_str()){
                            state.targets.complete_patch(&git_pending,reply);
                        } else if frame_type==Some("development_inspection")
                            && let Ok(clowder_protocol::WorktreeFrame::DevelopmentInspection(response))=serde_json::from_str(text.as_str())
                        {
                            state.targets.complete_development(&git_pending,response);
                        } else if frame_type==Some("resource_sample")
                            && let Ok(StrictJson(clowder_protocol::WorktreeFrame::ResourceSample(reply)))=serde_json::from_str::<StrictJson<clowder_protocol::WorktreeFrame>>(text.as_str())
                        {
                            state.targets.complete_sample(&git_pending,reply);
                        } else if frame_type==Some("worktree_inspection")
                            && let Ok(clowder_protocol::WorktreeFrame::WorktreeInspection(response))=serde_json::from_str(text.as_str())
                        {
                            state.targets.complete_inspection(&git_pending,response);
                        } else if frame_type==Some("candidate_comparison")
                            && let Ok(clowder_protocol::CandidateFrame::CandidateComparison(response))=serde_json::from_str(text.as_str())
                        {
                            state.targets.complete_candidate(&git_pending,response);
                        } else if let Ok(frame) = serde_json::from_str::<ChatEventFrame>(text.as_str())
                            && frame.message_type == CHAT_EVENT_TYPE
                        {
                            let session_id = frame.session_id.clone();
                            if let Some((through_seq, event_id)) =
                                handle_chat_event(&state, &environment_id, generation, frame)
                            {
                                send_chat_event_ack(
                                    &control,
                                    &environment_id,
                                    generation,
                                    &session_id,
                                    through_seq,
                                    event_id,
                                );
                            }
                        } else if let Ok(batch) = serde_json::from_str::<ChatSyncBatch>(text.as_str())
                            && batch.message_type == CHAT_SYNC_BATCH_TYPE
                        {
                            for (session_id, through_seq, event_id) in handle_chat_sync_batch(
                                &state,
                                &environment_id,
                                &system_account,
                                generation,
                                batch,
                            ) {
                                send_chat_event_ack(
                                    &control,
                                    &environment_id,
                                    generation,
                                    &session_id,
                                    through_seq,
                                    event_id,
                                );
                            }
                        } else if let Ok(done) = serde_json::from_str::<ChatSyncDone>(text.as_str())
                            && done.message_type == CHAT_SYNC_DONE_TYPE
                            && let Ok(declarations) = serde_json::from_str::<SyncInterruptDeclarations>(text.as_str())
                        {
                            let rebound = handle_chat_sync_done(
                                &state,
                                &environment_id,
                                &system_account,
                                generation,
                                done,
                                declarations,
                            );
                            recovery.confirm(&state, &environment_id, &system_account, generation, rebound);
                        } else if let Some(frame_type) = frame_type
                            && is_delegation_frame_type(frame_type)
                        {
                            match frame_type {
                                DELEGATION_CALL_TYPE => {
                                    if let Ok(call) = serde_json::from_str::<DelegationCall>(text.as_str()) {
                                        if call.action == clowder_protocol::DelegationCallAction::ResolveDelegation
                                            && resolve_outbound.is_closed()
                                        {
                                            continue;
                                        }
                                        tokio::spawn(crate::delegation::handle_delegation_call_with_limiter(
                                            state.clone(),
                                            environment_id.clone(),
                                            system_account.clone(),
                                            generation,
                                            call,
                                            control.clone(),
                                            crate::delegation::ResolveConnectionContext {
                                                limiter: resolve_limiter.limiter(),
                                                outbound: resolve_outbound.clone(),
                                            },
                                        ));
                                    } else {
                                        tracing::warn!(
                                            environment_id = %environment_id,
                                            "delegation_call rejected: strict schema violation"
                                        );
                                    }
                                }
                                DELEGATION_TARGET_RESOLVE_TYPE => {
                                    if let Ok(req) = serde_json::from_str::<DelegationTargetResolve>(text.as_str()) {
                                        tokio::spawn(crate::delegation::handle_delegation_target_resolve(
                                            state.clone(),
                                            environment_id.clone(),
                                            system_account.clone(),
                                            generation,
                                            req,
                                            control.clone(),
                                        ));
                                    } else {
                                        tracing::warn!(
                                            environment_id = %environment_id,
                                            "delegation_target_resolve rejected: strict schema violation"
                                        );
                                    }
                                }
                                _ if windows_direct_chat => continue,
                                DELEGATION_SUBMIT_ACK_TYPE => {
                                    if let Ok(ack) = serde_json::from_str::<DelegationSubmitAck>(text.as_str()) {
                                        if let Some(settled) = state.targets.route_delegation_submit_ack(&delegation_submit_pending, ack) {
                                            // Only wait for the synchronous database transition, never the child result.
                                            let _ = settled.await;
                                        }
                                    } else {
                                        tracing::warn!(
                                            environment_id = %environment_id,
                                            "delegation_submit_ack rejected: strict schema violation"
                                        );
                                    }
                                }
                                DELEGATION_EVENT_TYPE => {
                                    if let Ok(frame) = serde_json::from_str::<DelegationEventFrame>(text.as_str()) {
                                        if let Some(ack) = crate::delegation::handle_delegation_event(
                                            &state,
                                            &environment_id,
                                            generation,
                                            frame,
                                        ) {
                                            crate::delegation::send_delegation_event_ack(
                                                &control, ack,
                                            );
                                        }
                                    } else {
                                        tracing::warn!(
                                            environment_id = %environment_id,
                                            "delegation_event rejected: strict schema violation"
                                        );
                                    }
                                }
                                DELEGATION_SYNC_BATCH_TYPE => {
                                    if let Ok(batch) = serde_json::from_str::<DelegationSyncBatch>(text.as_str()) {
                                        let acks = crate::delegation::handle_delegation_sync_batch(
                                            &state,
                                            &environment_id,
                                            &system_account,
                                            generation,
                                            &mut delegation_sync_round,
                                            &batch,
                                        );
                                        for ack in acks {
                                            crate::delegation::send_delegation_event_ack(
                                                &control, ack,
                                            );
                                        }
                                    } else {
                                        if raw_delegation_sync_frame_matches(
                                            &raw,
                                            &environment_id,
                                            generation,
                                        )
                                            && let Some(round) = delegation_sync_round.as_mut()
                                        {
                                            round.invalidate();
                                        }
                                        tracing::warn!(
                                            environment_id = %environment_id,
                                            "delegation_sync_batch rejected: strict schema violation"
                                        );
                                    }
                                }
                                DELEGATION_SYNC_DONE_TYPE => {
                                    if let Ok(done) = serde_json::from_str::<DelegationSyncDone>(text.as_str()) {
                                        crate::delegation::handle_delegation_sync_done(
                                            &state,
                                            &environment_id,
                                            &system_account,
                                            generation,
                                            &mut delegation_sync_round,
                                            done,
                                        );
                                    } else {
                                        if raw_delegation_sync_frame_matches(
                                            &raw,
                                            &environment_id,
                                            generation,
                                        )
                                            && let Some(round) = delegation_sync_round.as_mut()
                                        {
                                            round.invalidate();
                                        }
                                        tracing::warn!(
                                            environment_id = %environment_id,
                                            "delegation_sync_done rejected: strict schema violation"
                                        );
                                    }
                                }
                                DELEGATION_CANCEL_ACK_TYPE => {
                                    if let Ok(ack) = serde_json::from_str::<DelegationCancelAck>(text.as_str()) {
                                        crate::delegation::handle_delegation_cancel_ack(
                                            &state,
                                            &environment_id,
                                            generation,
                                            &delegation_cancel_pending,
                                            ack,
                                        );
                                    } else {
                                        tracing::warn!(
                                            environment_id = %environment_id,
                                            "delegation_cancel_ack rejected: strict schema violation"
                                        );
                                    }
                                }
                                _ => {
                                    tracing::warn!(
                                        environment_id = %environment_id,
                                        frame_type,
                                        "unexpected server-originated delegation frame ignored"
                                    );
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if control
                            .send(DaemonSocketControl::Send(Message::Pong(payload)))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        let _ = control.send(DaemonSocketControl::Disconnected);
                        break;
                    }
                }
            }
            _ = &mut idle => {
                let _ = control.send(DaemonSocketControl::Close {
                    code: 4408,
                    reason: "liveness_timeout",
                });
                break;
            }
        }
    }
}

struct DaemonConnectionWiring {
    state: AppState,
    environment_id: String,
    system_account: String,
    generation: u64,
    target_outbound: tokio::sync::mpsc::Receiver<TargetOutbound>,
    target_cancel_outbound: tokio::sync::mpsc::Receiver<TargetCancelOutbound>,
    target_pending: crate::targets::PendingResponses,
    chat_outbound: tokio::sync::mpsc::UnboundedReceiver<ChatOutbound>,
    chat_pending: crate::targets::ChatPendingResponses,
    interaction_outbound: tokio::sync::mpsc::UnboundedReceiver<InteractionOutbound>,
    interaction_pending: crate::targets::InteractionPendingResponses,
    stop_outbound: tokio::sync::mpsc::UnboundedReceiver<StopOutbound>,
    stop_pending: crate::targets::StopPendingResponses,
    file_outbound: tokio::sync::mpsc::UnboundedReceiver<FileOutbound>,
    file_pending: crate::targets::FilePendingResponses,
    git_outbound: tokio::sync::mpsc::UnboundedReceiver<GitOutbound>,
    git_pending: crate::targets::GitPendingResponses,
    delegation_submit_outbound: tokio::sync::mpsc::UnboundedReceiver<DelegationSubmitOutbound>,
    delegation_submit_pending: crate::targets::DelegationSubmitPendingResponses,
    delegation_cancel_outbound: tokio::sync::mpsc::UnboundedReceiver<DelegationCancelOutbound>,
    delegation_cancel_pending: crate::targets::DelegationCancelPendingResponses,
    target_invalidated: tokio::sync::watch::Receiver<bool>,
    write_timeout: Duration,
    recovery: session_activity::PendingRecovery,
    delegation_sync_round: Option<crate::delegation::DelegationSyncRound>,
}

enum TargetWriteItem {
    Cancel(Option<TargetCancelOutbound>),
    Request(Option<TargetOutbound>),
    BothClosed,
}

/// Select the next target write with cancellation priority: ready cancel
/// frames are always drained before target requests, and the biased inner
/// select keeps that ordering even when both channels become ready together.
async fn next_target_write(
    cancel_rx: &mut tokio::sync::mpsc::Receiver<TargetCancelOutbound>,
    cancel_closed: bool,
    target_rx: &mut tokio::sync::mpsc::Receiver<TargetOutbound>,
    target_closed: bool,
) -> TargetWriteItem {
    if !cancel_closed {
        match cancel_rx.try_recv() {
            Ok(item) => return TargetWriteItem::Cancel(Some(item)),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                return TargetWriteItem::Cancel(None);
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
        }
    }
    if !target_closed {
        match target_rx.try_recv() {
            Ok(item) => return TargetWriteItem::Request(Some(item)),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                return TargetWriteItem::Request(None);
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
        }
    }
    if cancel_closed && target_closed {
        return TargetWriteItem::BothClosed;
    }
    tokio::select! {
        biased;
        item = cancel_rx.recv(), if !cancel_closed => TargetWriteItem::Cancel(item),
        item = target_rx.recv(), if !target_closed => TargetWriteItem::Request(item),
    }
}

async fn run_daemon_connection<S, St>(mut sink: S, stream: St, wiring: DaemonConnectionWiring)
where
    S: Sink<Message> + Unpin,
    St: Stream<Item = Result<Message, axum::Error>> + Unpin + Send + 'static,
{
    let DaemonConnectionWiring {
        state,
        environment_id,
        system_account,
        generation,
        mut target_outbound,
        mut target_cancel_outbound,
        target_pending,
        mut chat_outbound,
        chat_pending,
        mut interaction_outbound,
        interaction_pending,
        mut stop_outbound,
        stop_pending,
        mut file_outbound,
        file_pending,
        mut git_outbound,
        git_pending,
        mut delegation_submit_outbound,
        delegation_submit_pending,
        mut delegation_cancel_outbound,
        delegation_cancel_pending,
        mut target_invalidated,
        write_timeout,
        recovery,
        delegation_sync_round,
    } = wiring;
    let mut events = state.presence.subscribe();
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
    let (resolve_outbound_tx, mut resolve_outbound_rx) =
        crate::delegation::resolve_outbound_channel(control_tx.clone());
    let reader_handle = tokio::spawn(run_daemon_reader(
        stream,
        state.clone(),
        environment_id.clone(),
        system_account,
        generation,
        DaemonReaderPending {
            target: target_pending,
            chat: chat_pending,
            interaction: interaction_pending,
            stop: stop_pending,
            file: file_pending,
            git: git_pending,
            delegation_submit: delegation_submit_pending,
            delegation_cancel: delegation_cancel_pending,
            recovery,
            delegation_sync_round,
            resolve_outbound: resolve_outbound_tx,
        },
        control_tx,
    ));

    let mut poll = tokio::time::interval(WS_SESSION_POLL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + WS_HEARTBEAT_INTERVAL,
        WS_HEARTBEAT_INTERVAL,
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut target_outbound_closed = false;
    let mut target_cancel_outbound_closed = false;
    let mut chat_outbound_closed = false;
    let mut interaction_outbound_closed = false;
    let mut stop_outbound_closed = false;
    let mut file_outbound_closed = false;
    let mut git_outbound_closed = false;
    let mut delegation_submit_outbound_closed = false;
    let mut delegation_cancel_outbound_closed = false;
    let mut resolve_outbound_closed = false;
    loop {
        if resolve_outbound_rx.is_overflowed() {
            close_daemon_socket(
                &mut sink,
                crate::delegation::RESOLVE_QUEUE_FULL_CLOSE_CODE,
                crate::delegation::RESOLVE_QUEUE_FULL_CLOSE_REASON,
                write_timeout,
            )
            .await;
            break;
        }
        tokio::select! {
            event = events.recv() => {
                match event {
                    Ok(EnvironmentEvent::Revoked(id)) if id == environment_id => {
                        close_daemon_socket(&mut sink, 4403, "environment_revoked", write_timeout).await;
                        break;
                    }
                    Ok(EnvironmentEvent::Replaced { environment_id: id, generation: replaced })
                        if id == environment_id && replaced == generation =>
                    {
                        close_daemon_socket(&mut sink, 4409, "connection_replaced", write_timeout).await;
                        break;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !check_daemon_identity(
                            &mut sink, &state, &environment_id, generation, write_timeout,
                        ).await {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = poll.tick() => {
                if !check_daemon_identity(
                    &mut sink, &state, &environment_id, generation, write_timeout,
                ).await {
                    break;
                }
            }
            _ = heartbeat.tick() => {
                if !send_daemon_message(
                    &mut sink,
                    Message::Text("ping".to_owned().into()),
                    write_timeout,
                )
                .await
                {
                    break;
                }
            }
            control = control_rx.recv() => {
                match control {
                    Some(DaemonSocketControl::Send(message)) => {
                        if !send_daemon_message(&mut sink, message, write_timeout).await {
                            break;
                        }
                    }
                    Some(DaemonSocketControl::Close { code, reason }) => {
                        close_daemon_socket(&mut sink, code, reason, write_timeout).await;
                        break;
                    }
                    Some(DaemonSocketControl::Disconnected) | None => break,
                }
            }
            resolve_msg = resolve_outbound_rx.recv(), if !resolve_outbound_closed => {
                if resolve_outbound_rx.is_overflowed() {
                    close_daemon_socket(
                        &mut sink,
                        crate::delegation::RESOLVE_QUEUE_FULL_CLOSE_CODE,
                        crate::delegation::RESOLVE_QUEUE_FULL_CLOSE_REASON,
                        write_timeout,
                    )
                    .await;
                    break;
                }
                match resolve_msg {
                    Some(message) => {
                        if !send_resolve_result(
                            &mut sink, &state, &environment_id, generation, message, write_timeout,
                        ).await {
                            break;
                        }
                    }
                    None => resolve_outbound_closed = true,
                }
            }
            outgoing = next_target_write(
                &mut target_cancel_outbound,
                target_cancel_outbound_closed,
                &mut target_outbound,
                target_outbound_closed,
            ), if !target_outbound_closed || !target_cancel_outbound_closed => {
                match outgoing {
                    TargetWriteItem::Cancel(Some(item)) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_outbound_with_timeout(
                            write_timeout,
                            deliver_target_cancel_outbound(
                                &state.targets,
                                &environment_id,
                                generation,
                                &item,
                                &mut target_invalidated,
                                sink.send(payload),
                            ),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent | OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::Invalidated => target_cancel_outbound_closed = true,
                            OutboundDelivery::DeliveryTimedOut => {
                                tracing::warn!(
                                    request_id = %item.request_id,
                                    environment_id,
                                    connection_generation = generation,
                                    "target cancel outbound delivery deadline exceeded; closing connection"
                                );
                                break;
                            }
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    TargetWriteItem::Cancel(None) => target_cancel_outbound_closed = true,
                    TargetWriteItem::Request(Some(mut item)) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_outbound_with_timeout(
                            write_timeout,
                            deliver_target_outbound(
                                &state.targets,
                                &environment_id,
                                generation,
                                &mut item,
                                &mut target_invalidated,
                                sink.send(payload),
                            ),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent => {}
                            OutboundDelivery::Invalidated => target_outbound_closed = true,
                            OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::DeliveryTimedOut => {
                                tracing::warn!(
                                    request_id = %item.request_id,
                                    environment_id,
                                    "target outbound delivery deadline exceeded; closing connection"
                                );
                                break;
                            }
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    TargetWriteItem::Request(None) => target_outbound_closed = true,
                    TargetWriteItem::BothClosed => {
                        target_outbound_closed = true;
                        target_cancel_outbound_closed = true;
                    }
                }
            }
            outgoing = chat_outbound.recv(), if !chat_outbound_closed => {
                match outgoing {
                    Some(mut item) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_outbound_with_timeout(
                            write_timeout,
                            deliver_chat_outbound(
                                &state.targets,
                                &environment_id,
                                generation,
                                &mut item,
                                &mut target_invalidated,
                                sink.send(payload),
                            ),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent => {}
                            OutboundDelivery::Invalidated => chat_outbound_closed = true,
                            OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::DeliveryTimedOut => {
                                tracing::warn!(
                                    request_id = %item.request_id,
                                    environment_id,
                                    "chat outbound delivery deadline exceeded; closing connection"
                                );
                                break;
                            }
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    None => chat_outbound_closed = true,
                }
            }
            outgoing = interaction_outbound.recv(), if !interaction_outbound_closed => {
                match outgoing {
                    Some(mut item) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_outbound_with_timeout(
                            write_timeout,
                            deliver_interaction_outbound(
                                &state.targets,
                                &environment_id,
                                generation,
                                &mut item,
                                &mut target_invalidated,
                                sink.send(payload),
                            ),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent => {}
                            OutboundDelivery::Invalidated => interaction_outbound_closed = true,
                            OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::DeliveryTimedOut => {
                                tracing::warn!(
                                    request_id = %item.request_id,
                                    environment_id,
                                    "interaction outbound delivery deadline exceeded; closing connection"
                                );
                                break;
                            }
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    None => interaction_outbound_closed = true,
                }
            }
            outgoing = stop_outbound.recv(), if !stop_outbound_closed => {
                match outgoing {
                    Some(item) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_outbound_with_timeout(
                            write_timeout,
                            deliver_stop_outbound(
                                &state.targets,
                                &environment_id,
                                generation,
                                &mut target_invalidated,
                                sink.send(payload),
                            ),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent => {}
                            OutboundDelivery::Invalidated => stop_outbound_closed = true,
                            OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::DeliveryTimedOut => {
                                tracing::warn!(
                                    request_id = %item.request_id,
                                    environment_id,
                                    "stop outbound delivery deadline exceeded; closing connection"
                                );
                                break;
                            }
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    None => stop_outbound_closed = true,
                }
            }
            outgoing = file_outbound.recv(), if !file_outbound_closed => {
                match outgoing {
                    Some(mut item) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_outbound_with_timeout(
                            write_timeout,
                            deliver_file_outbound(
                                &state.targets,
                                &environment_id,
                                generation,
                                &mut item,
                                &mut target_invalidated,
                                sink.send(payload),
                            ),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent => {}
                            OutboundDelivery::Invalidated => file_outbound_closed = true,
                            OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::DeliveryTimedOut => {
                                tracing::warn!(
                                    request_id = %item.request_id,
                                    environment_id,
                                    "file outbound delivery deadline exceeded; closing connection"
                                );
                                break;
                            }
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    None => file_outbound_closed = true,
                }
            }
            outgoing = git_outbound.recv(), if !git_outbound_closed => {
                match outgoing {
                    Some(mut item) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_outbound_with_timeout(
                            write_timeout,
                            deliver_git_outbound(
                                &state.targets,
                                &environment_id,
                                generation,
                                &mut item,
                                &mut target_invalidated,
                                sink.send(payload),
                            ),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent => {}
                            OutboundDelivery::Invalidated => git_outbound_closed = true,
                            OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::DeliveryTimedOut => {
                                tracing::warn!(
                                    request_id = %item.request_id,
                                    environment_id,
                                    "git outbound delivery deadline exceeded; closing connection"
                                );
                                break;
                            }
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    None => git_outbound_closed = true,
                }
            }
            outgoing = delegation_submit_outbound.recv(), if !delegation_submit_outbound_closed => {
                match outgoing {
                    Some(mut item) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_outbound_with_timeout(
                            write_timeout,
                            deliver_delegation_submit_outbound(
                                &state.targets,
                                &environment_id,
                                generation,
                                &mut item,
                                &mut target_invalidated,
                                sink.send(payload),
                            ),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent => {}
                            OutboundDelivery::Invalidated => delegation_submit_outbound_closed = true,
                            OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::DeliveryTimedOut => {
                                tracing::warn!(
                                    delegation_id = %item.delegation_id,
                                    environment_id,
                                    "delegation submit outbound delivery deadline exceeded; closing connection"
                                );
                                break;
                            }
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    None => delegation_submit_outbound_closed = true,
                }
            }
            outgoing = delegation_cancel_outbound.recv(), if !delegation_cancel_outbound_closed => {
                match outgoing {
                    Some(mut item) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_outbound_with_timeout(
                            write_timeout,
                            deliver_delegation_cancel_outbound(
                                &state.targets,
                                &environment_id,
                                generation,
                                &mut item,
                                &mut target_invalidated,
                                sink.send(payload),
                            ),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent => {}
                            OutboundDelivery::Invalidated => delegation_cancel_outbound_closed = true,
                            OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::DeliveryTimedOut => {
                                tracing::warn!(
                                    delegation_id = %item.delegation_id,
                                    environment_id,
                                    "delegation cancel outbound delivery deadline exceeded; closing connection"
                                );
                                break;
                            }
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    None => delegation_cancel_outbound_closed = true,
                }
            }
        }
    }
    reader_handle.abort();
    let _ = reader_handle.await;
    // Converge still-current non-terminal delegations of this connection
    // generation without replay. The SQL includes target_connection_generation
    // so a late 4409 teardown cannot touch rows already taken over by G+1.
    match state.store.converge_delegations_on_connection_teardown(
        &environment_id,
        generation,
        auth::now_unix_secs(),
    ) {
        Ok(count) if count > 0 => {
            tracing::info!(
                environment_id,
                connection_generation = generation,
                converged_delegations = count,
                reason = "target_disconnected",
                "delegation connection teardown converged non-terminal states"
            );
        }
        Ok(_) => {}
        Err(_) => {
            tracing::warn!(
                environment_id,
                connection_generation = generation,
                "delegation connection teardown convergence failed"
            );
        }
    }
    state
        .targets
        .release_connection(&environment_id, generation);
}

async fn handle_daemon_socket(
    mut socket: WebSocket,
    state: AppState,
    environment_id: String,
    system_account: String,
    daemon_capabilities: crate::targets::DaemonCapabilities,
) {
    // Check before and after registration. Until the connection loop subscribes
    // to presence events, broker invalidation also covers racing revocations.
    match state.store.environment_identity_status(&environment_id) {
        Ok(Some(status)) if status == "active" => {}
        Ok(_) => {
            close_environment_revoked(&mut socket).await;
            return;
        }
        Err(_) => {
            tracing::error!("daemon identity check failed");
            close_internal(&mut socket).await;
            return;
        }
    }
    let Some(connection) = state
        .targets
        .connect_with_capabilities(&environment_id, daemon_capabilities)
    else {
        close_connection_replaced(&mut socket).await;
        return;
    };
    let generation = connection.generation;
    let target_outbound = connection.outbound;
    let target_cancel_outbound = connection.target_cancel_outbound;
    let target_pending = connection.pending;
    let chat_outbound = connection.chat_outbound;
    let chat_pending = connection.chat_pending;
    let interaction_outbound = connection.interaction_outbound;
    let interaction_pending = connection.interaction_pending;
    let stop_outbound = connection.stop_outbound;
    let stop_pending = connection.stop_pending;
    let file_outbound = connection.file_outbound;
    let file_pending = connection.file_pending;
    let git_outbound = connection.git_outbound;
    let git_pending = connection.git_pending;
    let delegation_submit_outbound = connection.delegation_submit_outbound;
    let delegation_submit_pending = connection.delegation_submit_pending;
    let delegation_cancel_outbound = connection.delegation_cancel_outbound;
    let delegation_cancel_pending = connection.delegation_cancel_pending;
    let target_invalidated = connection.invalidated;
    // A revocation racing with registration must not leave a live broker entry.
    match state.store.environment_identity_status(&environment_id) {
        Ok(Some(status)) if status == "active" => {}
        Ok(_) => {
            state
                .targets
                .release_connection(&environment_id, generation);
            close_environment_revoked(&mut socket).await;
            return;
        }
        Err(_) => {
            state
                .targets
                .release_connection(&environment_id, generation);
            tracing::error!("daemon identity check failed");
            close_internal(&mut socket).await;
            return;
        }
    }
    let sync_cursors = match state.store.sync_cursors_for_environment(&environment_id) {
        Ok(cursors) => cursors,
        Err(_) => {
            state
                .targets
                .release_connection(&environment_id, generation);
            tracing::error!("daemon sync cursor lookup failed");
            close_internal(&mut socket).await;
            return;
        }
    };
    // Delegation cursors never influence daemon_ready.sync_required; only chat
    // sync_cursors decide that flag to avoid blocking ordinary chat outbound.
    let delegation_cursors = match state
        .store
        .delegation_sync_expected_cursors(&environment_id)
    {
        Ok(_) if daemon_capabilities.windows_direct_chat => Vec::new(),
        Ok(cursors) => cursors,
        Err(_) => {
            state
                .targets
                .release_connection(&environment_id, generation);
            tracing::error!("daemon delegation sync cursor lookup failed");
            close_internal(&mut socket).await;
            return;
        }
    };
    let ready_payload = if sync_cursors.is_empty() {
        json!({
            "type": "daemon_ready",
            "protocol": PROTOCOL_VERSION,
            "environment_id": environment_id,
            "connection_generation": generation,
        })
    } else {
        json!({
            "type": "daemon_ready",
            "protocol": PROTOCOL_VERSION,
            "environment_id": environment_id,
            "connection_generation": generation,
            "sync_required": true,
        })
    };
    if send_json(&mut socket, ready_payload).await.is_err() {
        state
            .targets
            .release_connection(&environment_id, generation);
        return;
    }
    let chunk_count = sync_cursors.len().div_ceil(MAX_CHAT_SYNC_SESSIONS) as u32;
    let sync_round_id = format!("sync-{}", generation);
    for (chunk_index, chunk) in sync_cursors.chunks(MAX_CHAT_SYNC_SESSIONS).enumerate() {
        let sync_request = ChatSyncRequest {
            message_type: CHAT_SYNC_REQUEST_TYPE.to_owned(),
            environment_id: environment_id.clone(),
            connection_generation: generation,
            expected_system_account: system_account.clone(),
            sync_round_id: Some(sync_round_id.clone()),
            chunk_index: Some(chunk_index as u32),
            chunk_count: Some(chunk_count),
            final_chunk: Some(chunk_index as u32 + 1 == chunk_count),
            sessions: chunk
                .iter()
                .map(|cursor| ChatSyncSessionCursor {
                    session_id: cursor.session_id.clone(),
                    last_daemon_seq: cursor.last_daemon_seq,
                    active_request_id: cursor.active_request_id.clone(),
                    unverified_request_id: cursor.unverified_request_id.clone(),
                    has_accepted_request: cursor.has_accepted_request,
                })
                .collect(),
        };
        let Ok(payload) = serde_json::to_value(&sync_request) else {
            state
                .targets
                .release_connection(&environment_id, generation);
            return;
        };
        if send_json(&mut socket, payload).await.is_err() {
            state
                .targets
                .release_connection(&environment_id, generation);
            return;
        }
    }
    let mut delegation_sync_round = crate::delegation::DelegationSyncRound::new(
        environment_id.clone(),
        generation,
        delegation_cursors,
        crate::delegation::delegation_sync_wait_timeout(),
    );
    if let Some(round) = delegation_sync_round.as_mut() {
        round.receipts = daemon_capabilities.delegation_receipts;
        for request in round.requests(&system_account) {
            let Ok(payload) = serde_json::to_value(&request) else {
                state
                    .targets
                    .release_connection(&environment_id, generation);
                close_internal(&mut socket).await;
                return;
            };
            if send_json(&mut socket, payload).await.is_err() {
                state
                    .targets
                    .release_connection(&environment_id, generation);
                return;
            }
        }
        if let Some(round) = delegation_sync_round.as_mut() {
            round.mark_final_request_sent();
        }
    }

    let (sink, stream) = socket.split();
    run_daemon_connection(
        sink,
        stream,
        DaemonConnectionWiring {
            state,
            environment_id,
            system_account,
            generation,
            target_outbound,
            target_cancel_outbound,
            target_pending,
            chat_outbound,
            chat_pending,
            interaction_outbound,
            interaction_pending,
            stop_outbound,
            stop_pending,
            file_outbound,
            file_pending,
            git_outbound,
            git_pending,
            delegation_submit_outbound,
            delegation_submit_pending,
            delegation_cancel_outbound,
            delegation_cancel_pending,
            target_invalidated,
            write_timeout: WS_OUTBOUND_WRITE_TIMEOUT,
            recovery: session_activity::PendingRecovery::new(sync_cursors),
            delegation_sync_round,
        },
    )
    .await;
}

async fn websocket(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(browser) = context.browser() else {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    };
    let session_id = browser.session_id;
    if !same_origin(browser.transport, &headers, &uri) {
        return error_response(StatusCode::FORBIDDEN, "cross_origin");
    }
    let now = auth::now_unix_secs();
    match state.store.is_login_session_valid(session_id, now) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::UNAUTHORIZED, "unauthenticated"),
        Err(_) => {
            tracing::error!("websocket session check failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    }
    let account_id = context.account_id;
    let pairing = browser.transport.supports_pairing();
    upgrade
        .max_message_size(WS_MAX_MESSAGE_BYTES)
        .max_frame_size(WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state, account_id, session_id, pairing))
}

async fn handle_socket(
    mut socket: WebSocket,
    state: AppState,
    account_id: i64,
    session_id: i64,
    pairing: bool,
) {
    let mut revocations = state.revocations.subscribe();
    let mut environment_events = state.presence.subscribe();
    let mut chat_events = state.chat_events.subscribe();

    // Re-check after subscribing so a logout between middleware and upgrade cannot slip through.
    if !handle_session_check(&mut socket, check_session(&state, session_id)).await {
        return;
    }
    if send_json(&mut socket, json!({ "type": "ready" }))
        .await
        .is_err()
    {
        return;
    }
    match directory_snapshot(&state, account_id, pairing) {
        Ok(snapshot) => {
            if send_json(&mut socket, snapshot).await.is_err() {
                return;
            }
        }
        Err(_) => {
            tracing::error!("directory snapshot failed");
            close_internal(&mut socket).await;
            return;
        }
    }

    let mut poll = tokio::time::interval(WS_SESSION_POLL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            event = revocations.recv() => {
                match event {
                    Ok(revoked_session_id) if revoked_session_id == session_id => {
                        close_revoked(&mut socket).await;
                        return;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !handle_session_check(
                            &mut socket,
                            check_session(&state, session_id),
                        )
                        .await
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let _ = handle_session_check(
                            &mut socket,
                            check_session(&state, session_id),
                        )
                        .await;
                        return;
                    }
                }
            }
            event = environment_events.recv() => {
                match event {
                    Ok(EnvironmentEvent::Changed)
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        match directory_snapshot(&state, account_id, pairing) {
                            Ok(snapshot) => {
                                if send_json(&mut socket, snapshot).await.is_err() {
                                    return;
                                }
                            }
                            Err(_) => {
                                tracing::error!("directory snapshot failed");
                                close_internal(&mut socket).await;
                                return;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
            event = chat_events.recv() => {
                match event {
                    Ok(message) if message.account_id == account_id => {
                        if send_json(
                            &mut socket,
                            json!({
                                "type": "chat_event",
                                "session_id": message.session_id,
                                "request_id": message.request_id,
                                "seq": message.seq,
                                "event": serde_json::from_str::<serde_json::Value>(&message.payload)
                                    .unwrap_or(serde_json::Value::Null),
                            }),
                        )
                        .await
                        .is_err()
                        {
                            return;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if send_json(&mut socket, json!({ "type": "chat_resync" }))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
            _ = poll.tick() => {
                if !handle_session_check(&mut socket, check_session(&state, session_id))
                    .await
                {
                    return;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) if text.trim() == "ping" => {
                        if send_json(&mut socket, json!({ "type": "pong" })).await.is_err() {
                            return;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

enum SessionCheck {
    Valid,
    Invalid,
    StorageError,
}

fn check_session(state: &AppState, session_id: i64) -> SessionCheck {
    match state
        .store
        .is_login_session_valid(session_id, auth::now_unix_secs())
    {
        Ok(true) => SessionCheck::Valid,
        Ok(false) => SessionCheck::Invalid,
        Err(_) => {
            tracing::error!("websocket session check failed");
            SessionCheck::StorageError
        }
    }
}

/// Returns true only when the session remains valid and the socket may continue.
async fn handle_session_check(socket: &mut WebSocket, check: SessionCheck) -> bool {
    match check {
        SessionCheck::Valid => true,
        SessionCheck::Invalid => {
            close_revoked(socket).await;
            false
        }
        SessionCheck::StorageError => {
            close_internal(socket).await;
            false
        }
    }
}

async fn send_json(socket: &mut WebSocket, value: serde_json::Value) -> Result<(), axum::Error> {
    socket.send(Message::Text(value.to_string().into())).await
}

async fn close_revoked(socket: &mut WebSocket) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 4401,
            reason: "session_revoked".into(),
        })))
        .await;
}

async fn close_environment_revoked(socket: &mut WebSocket) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 4403,
            reason: "environment_revoked".into(),
        })))
        .await;
}

async fn close_connection_replaced(socket: &mut WebSocket) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 4409,
            reason: "connection_replaced".into(),
        })))
        .await;
}

async fn close_internal(socket: &mut WebSocket) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 1011,
            reason: "internal_error".into(),
        })))
        .await;
}

/// Reject cross-site state changes and WebSocket handshakes.
///
/// Match Origin to the listener protocol, including the default port convention.
fn same_origin(transport: Transport, headers: &HeaderMap, uri: &Uri) -> bool {
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        && !site.eq_ignore_ascii_case("same-origin")
    {
        return false;
    }
    let Some(host) = request_host(headers, uri) else {
        return false;
    };
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
    else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let origin = origin.to_ascii_lowercase();
    let (scheme, default_port) = match transport {
        Transport::Https => ("https", ":443"),
        Transport::Lan { .. } => ("http", ":80"),
    };
    if origin == format!("{scheme}://{host}") {
        return true;
    }
    if let Some(host_without_default_port) = host.strip_suffix(default_port)
        && origin == format!("{scheme}://{host_without_default_port}")
    {
        return true;
    }
    false
}

/// Resolve the request authority from HTTP/1.1 Host or HTTP/2 `:authority`.
///
/// Browsers using HTTP/2 do not send a Host header, so the URI authority must be
/// accepted as well. If both are present they must agree.
fn request_host<'a>(headers: &'a HeaderMap, uri: &'a Uri) -> Option<&'a str> {
    let header_host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|host| is_valid_host(host));
    let authority = uri
        .authority()
        .map(|authority| authority.as_str().trim())
        .filter(|host| is_valid_host(host));
    match (header_host, authority) {
        (Some(header), Some(authority)) if !header.eq_ignore_ascii_case(authority) => None,
        (Some(header), _) => Some(header),
        (None, Some(authority)) => Some(authority),
        (None, None) => None,
    }
}

fn is_valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.contains('@')
        && host
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ".-:[]".contains(ch))
}

pub(crate) fn error_response(status: StatusCode, code: &'static str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

fn rate_limited(retry_after_secs: u64) -> Response {
    let mut response = error_response(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts");
    if let Ok(value) = HeaderValue::from_str(&retry_after_secs.max(1).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

async fn static_or_api_fallback(
    State(web_state): State<WebState>,
    request: Request<axum::body::Body>,
) -> Response {
    if request.uri().path() == "/api" || request.uri().path().starts_with("/api/") {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    }
    web::serve_static(State(web_state), request).await
}

async fn security_headers(
    Extension(transport): Extension<Transport>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let is_api = request.uri().path().starts_with("/api");
    let host = request_host(request.headers(), request.uri()).map(ToOwned::to_owned);
    let ws = if matches!(transport, Transport::Https) {
        "wss"
    } else {
        "ws"
    };
    let connect_src = match host {
        Some(host) => format!("connect-src 'self' {ws}://{host}"),
        None => "connect-src 'self'".to_owned(),
    };
    let csp = format!(
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; {connect_src}; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"
    );

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&csp)
            .unwrap_or_else(|_| HeaderValue::from_static("default-src 'self'")),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if matches!(transport, Transport::Https) {
        headers.insert(
            HeaderName::from_static("strict-transport-security"),
            HeaderValue::from_static("max-age=31536000"),
        );
    }
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    if is_api {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// Reject private data or HTTPS keys that resolve inside the public Web root
/// before any database or listener side effect. Paths are checked both through
/// their canonical target and through their addressed parent so symlink aliases
/// and SQLite sidecar locations are covered.
fn ensure_private_paths_outside_web_root(config: &ServeConfig) -> Result<(), CliError> {
    let web_root = std::fs::canonicalize(&config.web_dir).map_err(|err| {
        CliError::usage(format!(
            "无法解析 Web 构建目录 {}：{err}。请确认 --web-dir 或 CLOWDER_WEB_DIR 指向存在的目录。",
            config.web_dir.display()
        ))
    })?;

    if private_path_within(&web_root, &config.database) {
        return Err(CliError::usage(format!(
            "拒绝启动：SQLite 数据库 {} 位于 Web 静态根目录 {} 内（含符号链接别名或相邻 -wal/-shm/-journal 文件）。静态目录中的文件会通过 Web 公开提供；请将数据库及其附带文件移出该目录，或改用不重叠的 --database 与 --web-dir 路径后重试。",
            config.database.display(),
            config.web_dir.display()
        )));
    }
    if let Some(https) = &config.https
        && https.key.exists()
        && private_path_within(&web_root, &https.key)
    {
        return Err(CliError::usage(format!(
            "拒绝启动：HTTPS 私钥 {} 位于 Web 静态根目录 {} 内（或通过符号链接别名位于其中）。静态目录中的文件会通过 Web 公开提供；请将私钥移出该目录，或改用不重叠的 --key 与 --web-dir 路径后重试。",
            https.key.display(),
            config.web_dir.display()
        )));
    }
    Ok(())
}

fn private_path_within(web_root: &Path, path: &Path) -> bool {
    let mut candidates = vec![path.to_path_buf()];
    for suffix in ["-wal", "-shm", "-journal"] {
        candidates.push(append_suffix(path, suffix));
    }
    if let Ok(canonical) = std::fs::canonicalize(path) {
        candidates.push(canonical.clone());
        for suffix in ["-wal", "-shm", "-journal"] {
            candidates.push(append_suffix(&canonical, suffix));
        }
    }
    candidates
        .iter()
        .any(|candidate| path_alias_within(web_root, candidate))
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn path_alias_within(web_root: &Path, path: &Path) -> bool {
    if let Ok(canonical) = std::fs::canonicalize(path)
        && canonical.starts_with(web_root)
    {
        return true;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return false,
        }
    };
    let Some(name) = absolute.file_name() else {
        return false;
    };
    let parent = absolute.parent().unwrap_or_else(|| Path::new("/"));
    match std::fs::canonicalize(parent) {
        Ok(parent_canon) => parent_canon.join(name).starts_with(web_root),
        Err(_) => false,
    }
}

fn bind_listener(
    addr: SocketAddr,
    scheme: &str,
) -> Result<(std::net::TcpListener, SocketAddr), CliError> {
    let listener = std::net::TcpListener::bind(addr).map_err(|err| {
        CliError::runtime(format!(
            "无法监听 {scheme}://{addr}：{err}。请检查 --bind/--port/--https-port 或 CLOWDER_BIND/CLOWDER_PORT，并确认端口未被占用。"
        ))
    })?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| CliError::runtime(format!("无法读取监听地址：{err}")))?;
    Ok((listener, local_addr))
}

pub async fn run(config: ServeConfig) -> Result<(), CliError> {
    if !config.web_dir.join("index.html").is_file() {
        return Err(CliError::usage(format!(
            "Web 构建目录 {} 缺少 index.html。请先在仓库根目录运行 npm run build，或用 --web-dir 或 CLOWDER_WEB_DIR 指向正确的构建目录。",
            config.web_dir.display()
        )));
    }

    ensure_private_paths_outside_web_root(&config)?;

    // Reserve every listener before startup recovery can mutate the database.
    let https = if let Some(https) = &config.https {
        let tls = tls::load_tls_config(&https.cert, &https.key)
            .await
            .map_err(|ConfigError(message)| CliError::usage(message))?;
        let (listener, addr) = bind_listener(SocketAddr::new(config.bind, https.port), "https")?;
        let server = axum_server::from_tcp_rustls(listener, tls)
            .map_err(|err| CliError::runtime(format!("无法启动 HTTPS 服务：{err}")))?;
        Some((server, addr))
    } else {
        None
    };
    let http = if let Some(port) = config.http_port {
        let (listener, addr) = bind_listener(SocketAddr::new(config.bind, port), "http")?;
        let server = axum_server::from_tcp(listener)
            .map_err(|err| CliError::runtime(format!("无法启动 HTTP 服务：{err}")))?;
        Some((server, addr))
    } else {
        None
    };

    let store = Store::open_initialized(&config.database).map_err(|err| match err {
        StoreError::Uninitialized => CliError::usage(format!(
            "数据库尚未初始化：{}。请先在本机运行 clowder-server init。",
            config.database.display()
        )),
        StoreError::UnsupportedSchema(found) => CliError::usage(
            crate::db::unsupported_schema_message(&config.database, found),
        ),
        StoreError::WalMode => {
            CliError::usage(crate::db::wal_unsupported_message(&config.database))
        }
        StoreError::ForeignObjects => {
            CliError::usage(crate::db::foreign_objects_message(&config.database))
        }
        StoreError::InvalidSchema => {
            CliError::usage(crate::db::invalid_schema_message(&config.database))
        }
        StoreError::UnsafePath(reason) => {
            CliError::usage(crate::db::unsafe_path_message(&config.database, &reason))
        }
        other => CliError::runtime(format!(
            "无法打开数据库 {}：{other}",
            config.database.display()
        )),
    })?;
    let trial = if config.ticket_trial {
        if http.is_some() || https.is_none() {
            return Err(CliError::usage("选票试用仅允许独立 HTTPS 服务。"));
        }
        Some(ticket::Trial::start(&store)?)
    } else {
        None
    };
    store
        .expire_device_codes(auth::now_unix_secs())
        .map_err(|err| CliError::runtime(format!("启动清理 device flow 状态失败：{err}")))?;
    let recovery = store
        .recover_on_startup(auth::now_unix_secs())
        .map_err(|err| CliError::runtime(format!("启动恢复数据库状态失败：{err}")))?;
    let delegation_recovery_outcome = store
        .recover_delegations_on_startup_with_followup(auth::now_unix_secs())
        .map_err(|err| CliError::runtime(format!("启动恢复委派状态失败：{err}")))?;
    let delegation_recovery = delegation_recovery_outcome.report;
    let recovered_followup_ids = delegation_recovery_outcome.delivered_with_queued_supplements;
    if recovery.converged_requests > 0
        || recovery.converged_interactions > 0
        || delegation_recovery.converged_submitting > 0
        || delegation_recovery.converged_running_waiting > 0
        || delegation_recovery.converged_delivering_to_uncertain > 0
        || delegation_recovery.converged_delivering_to_delivered > 0
        || delegation_recovery.converged_dispatching_supplements > 0
        || delegation_recovery.retried_uncertain_deliveries > 0
        || delegation_recovery.retained_failed_deliveries > 0
    {
        tracing::info!(
            converged_requests = recovery.converged_requests,
            converged_interactions = recovery.converged_interactions,
            converged_delegation_submitting = delegation_recovery.converged_submitting,
            converged_delegation_running_waiting = delegation_recovery.converged_running_waiting,
            converged_delegation_delivering_uncertain =
                delegation_recovery.converged_delivering_to_uncertain,
            converged_delegation_delivering_delivered =
                delegation_recovery.converged_delivering_to_delivered,
            converged_dispatching_supplements =
                delegation_recovery.converged_dispatching_supplements,
            retried_delegation_uncertain_deliveries =
                delegation_recovery.retried_uncertain_deliveries,
            retained_delegation_failed_deliveries = delegation_recovery.retained_failed_deliveries,
            "converged stale requests, interactions and delegations on server startup"
        );
    }
    let dummy_hash = tokio::task::spawn_blocking(|| {
        auth::hash_password(&auth::generate_token()).expect("Argon2id dummy hash")
    })
    .await
    .map_err(|err| CliError::runtime(format!("无法初始化密码校验：{err}")))?;

    let persisted_generation_floor = store
        .max_target_connection_generation()
        .map_err(|err| CliError::runtime(format!("启动读取连接代次下界失败：{err}")))?;
    let presence = Arc::new(
        Presence::with_initial_floor(persisted_generation_floor)
            .map_err(|err| CliError::runtime(format!("启动初始化连接代次失败：{err}")))?,
    );

    let (revocations, _) = broadcast::channel(64);
    let (chat_events, _) = broadcast::channel(256);
    let (delegation_updates, _) = broadcast::channel(256);
    let state = AppState {
        web: WebState {
            web_dir: Arc::new(config.web_dir.clone()),
        },
        store: Arc::new(store),
        session_ttl_secs: config.session_ttl.as_secs(),
        pairing_ttl_secs: config.pairing_ttl.as_secs(),
        limiter: Arc::new(LoginRateLimiter::new(
            RATE_LIMIT_ATTEMPTS,
            Duration::from_secs(RATE_LIMIT_WINDOW_SECS),
            RATE_LIMIT_MAX_ENTRIES,
        )),
        token_create_limiter: Arc::new(RateLimiter::new(
            crate::token::TOKEN_CREATE_LIMIT,
            Duration::from_secs(crate::token::TOKEN_RATE_LIMIT_WINDOW_SECS),
            crate::token::TOKEN_RATE_LIMIT_MAX_ENTRIES,
        )),
        token_revoke_limiter: Arc::new(RateLimiter::new(
            crate::token::TOKEN_REVOKE_LIMIT,
            Duration::from_secs(crate::token::TOKEN_RATE_LIMIT_WINDOW_SECS),
            crate::token::TOKEN_RATE_LIMIT_MAX_ENTRIES,
        )),
        token_validation_limiter: Arc::new(RateLimiter::new(
            crate::token::TOKEN_VALIDATION_LIMIT,
            Duration::from_secs(crate::token::TOKEN_RATE_LIMIT_WINDOW_SECS),
            crate::token::TOKEN_RATE_LIMIT_MAX_ENTRIES,
        )),
        device_create_limiter: Arc::new(RateLimiter::new(
            DEVICE_CREATE_LIMIT,
            Duration::from_secs(DEVICE_RATE_WINDOW_SECS),
            DEVICE_RATE_MAX_ENTRIES,
        )),
        device_poll_limiter: Arc::new(RateLimiter::new(
            DEVICE_POLL_LIMIT,
            Duration::from_secs(DEVICE_RATE_WINDOW_SECS),
            DEVICE_RATE_MAX_ENTRIES,
        )),
        device_cancel_limiter: Arc::new(RateLimiter::new(
            DEVICE_CANCEL_LIMIT,
            Duration::from_secs(DEVICE_RATE_WINDOW_SECS),
            DEVICE_RATE_MAX_ENTRIES,
        )),
        device_secrets: Arc::new(Mutex::new(HashMap::new())),
        device_flow_gate: Arc::new(Mutex::new(())),
        dummy_hash: Arc::new(dummy_hash),
        hash_semaphore: Arc::new(Semaphore::new(4)),
        revocations,
        presence: Arc::clone(&presence),
        targets: Arc::new(TargetBroker::new(presence)),
        chat_events,
        delegation_updates,
        delegation_handles: Arc::new(crate::delegation::DelegationHandleManager::new()),
        chat_stop_handoffs: Arc::new(crate::delegation::ChatStopTimeoutHandoffs::new()),
        chat_attempts: Arc::new(ChatAttemptTracker::default()),
    };
    let cleanup_handles = Arc::clone(&state.delegation_handles);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(
            crate::delegation::DELEGATION_HANDLE_CLEANUP_INTERVAL_SECS,
        ));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            cleanup_handles.cleanup_now();
        }
    });
    crate::delegation::schedule_recovered_delivery_materializations(&state, recovered_followup_ids);
    let control = axum_server::Control::new();
    let shutdown = control.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            shutdown.graceful_shutdown(Some(Duration::from_secs(5)));
        }
    });

    let https_port = https.as_ref().map(|(_, addr)| addr.port());
    let https_only = http.is_none();
    let serve_http = async {
        if let Some((server, addr)) = http {
            let app = router_for(state.clone(), Transport::Lan { addr, https_port });
            tracing::warn!(
                "HTTP 明文入口已启用，密码、会话、配对邀请与数据可能被同网人员读取或修改。请限制防火墙和路由，勿向公网开放。"
            );
            tracing::info!("listening on http://{addr}");
            server
                .handle(Handle::with_control(control.clone()))
                .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .map_err(|err| CliError::runtime(format!("HTTP 服务异常退出：{err}")))?;
        }
        Ok::<_, CliError>(())
    };
    let serve_https = async {
        if let Some((server, addr)) = https {
            let mut app = build_router(state.clone());
            if https_only {
                app = app.layer(Extension(HttpsOnly));
            }
            if let Some(trial) = trial {
                app = app.layer(Extension(trial));
            }
            tracing::info!("listening on https://{addr}");
            server
                .handle(Handle::with_control(control.clone()))
                .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .map_err(|err| CliError::runtime(format!("HTTPS 服务异常退出：{err}")))?;
        }
        Ok::<_, CliError>(())
    };
    tokio::try_join!(serve_http, serve_https)?;
    Ok(())
}

#[cfg(test)]
mod target_dispatch_tests {
    use super::*;
    use crate::targets::TargetError;
    use clowder_protocol::{TARGET_ACTION_LIST_INSTANCES, TARGET_REQUEST_TYPE};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};

    fn setup() -> (Arc<Presence>, Arc<TargetBroker>) {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        (presence, broker)
    }

    fn response_for(request_id: &str, environment_id: &str, action: &str) -> TargetResponse {
        TargetResponse {
            bot_memory_proof: None,
            supports_bot_prompt: false,
            message_type: TARGET_RESPONSE_TYPE.into(),
            request_id: request_id.into(),
            environment_id: environment_id.into(),
            action: action.into(),
            ok: true,
            instances: Vec::new(),
            instance_id: None,
            directory: None,
            canonical_directory: None,
            models: Vec::new(),
            interactions: Vec::new(),
            supports_interrupt: false,
            supports_delegation: false,
            capabilities: None,
            error: None,
        }
    }

    #[tokio::test]
    async fn replacement_discards_buffered_outbound_request_without_sending() {
        let (_presence, broker) = setup();
        let mut old = broker.connect("env_dispatch").expect("old connection");
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_dispatch", "expected")
                .await
        });
        let mut queued = old.outbound.recv().await.expect("queued request");
        assert_eq!(queued.generation, old.generation);

        let _new = broker
            .connect("env_dispatch")
            .expect("newer connection replaces old");
        let waiter_result = waiter.await.unwrap();
        assert_eq!(waiter_result.unwrap_err(), TargetError::Unavailable);
        assert!(!broker.is_active("env_dispatch", old.generation, &queued.request_id));

        let (send_started, mut send_started_rx) = tokio::sync::oneshot::channel();
        let delivery = deliver_target_outbound(
            &broker,
            "env_dispatch",
            old.generation,
            &mut queued,
            &mut old.invalidated,
            async move {
                let _ = send_started.send(());
                Ok::<(), axum::Error>(())
            },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::Invalidated));
        assert!(send_started_rx.try_recv().is_err(), "old send must not run");
    }

    #[tokio::test]
    async fn current_request_sends_and_release_cancels_waiter() {
        let (_presence, broker) = setup();
        let mut connection = broker.connect("env_current").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_current", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        assert!(broker.is_active("env_current", generation, &queued.request_id));
        let delivery = deliver_target_outbound(
            &broker,
            "env_current",
            generation,
            &mut queued,
            &mut connection.invalidated,
            async { Ok::<(), axum::Error>(()) },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::Sent));
        broker.release_connection("env_current", generation);
        assert_eq!(waiter.await.unwrap().unwrap_err(), TargetError::Unavailable);
    }

    #[tokio::test]
    async fn cancelled_request_guard_removes_pending_and_blocks_send() {
        let (_presence, broker) = setup();
        let mut connection = broker.connect("env_cancel").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_cancel", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        assert!(broker.is_active("env_cancel", generation, &queued.request_id));
        waiter.abort();
        let _ = waiter.await;
        assert!(
            !broker.is_active("env_cancel", generation, &queued.request_id),
            "cancelled request must be removed from pending"
        );
        let (send_started, mut send_started_rx) = tokio::sync::oneshot::channel();
        let delivery = deliver_target_outbound(
            &broker,
            "env_cancel",
            generation,
            &mut queued,
            &mut connection.invalidated,
            async move {
                let _ = send_started.send(());
                Ok::<(), axum::Error>(())
            },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::StaleRequest));
        assert!(
            send_started_rx.try_recv().is_err(),
            "cancelled send must not run"
        );
    }

    #[tokio::test]
    async fn timed_out_request_cleans_pending_and_maps_to_504() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::with_timeout(
            Duration::from_millis(30),
            Arc::clone(&presence),
        ));
        let mut connection = broker.connect("env_timeout").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_timeout", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        assert_eq!(waiter.await.unwrap().unwrap_err(), TargetError::Timeout);
        assert!(!broker.is_active("env_timeout", generation, &queued.request_id));
        let delivery = tokio::time::timeout(
            Duration::from_secs(1),
            deliver_target_outbound(
                &broker,
                "env_timeout",
                generation,
                &mut queued,
                &mut connection.invalidated,
                async { std::future::pending::<Result<(), axum::Error>>().await },
            ),
        )
        .await
        .expect("timed out request must not send");
        assert!(matches!(delivery, OutboundDelivery::StaleRequest));

        let response = target_error_response(TargetError::Timeout);
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], serde_json::json!("target_timeout"));
    }

    #[tokio::test]
    async fn revocation_interrupts_inflight_send_and_blocks_buffered_requests() {
        let (_presence, broker) = setup();
        let mut connection = broker.connect("env_revoke").expect("connection");
        let generation = connection.generation;
        let broker_one = Arc::clone(&broker);
        let waiter_one =
            tokio::spawn(
                async move { broker_one.request_instances("env_revoke", "expected").await },
            );
        let mut item_one = connection.outbound.recv().await.expect("first queued");
        let broker_two = Arc::clone(&broker);
        let waiter_two =
            tokio::spawn(
                async move { broker_two.request_instances("env_revoke", "expected").await },
            );
        let mut item_two = connection.outbound.recv().await.expect("second queued");

        let (send_started, started_rx) = tokio::sync::oneshot::channel();
        let send_broker = Arc::clone(&broker);
        let mut send_invalidated = connection.invalidated.clone();
        let send_task = tokio::spawn(async move {
            deliver_target_outbound(
                &send_broker,
                "env_revoke",
                generation,
                &mut item_one,
                &mut send_invalidated,
                async move {
                    let _ = send_started.send(());
                    std::future::pending::<Result<(), axum::Error>>().await
                },
            )
            .await
        });
        started_rx.await.expect("send future started");
        broker.revoke_environment("env_revoke");
        let delivery = tokio::time::timeout(Duration::from_secs(1), send_task)
            .await
            .expect("revocation must interrupt send")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Aborted));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), waiter_one)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err(),
            TargetError::Unavailable
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), waiter_two)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err(),
            TargetError::Unavailable
        );
        let (second_send_started, mut second_rx) = tokio::sync::oneshot::channel();
        let delivery_two = deliver_target_outbound(
            &broker,
            "env_revoke",
            generation,
            &mut item_two,
            &mut connection.invalidated,
            async move {
                let _ = second_send_started.send(());
                Ok::<(), axum::Error>(())
            },
        )
        .await;
        assert!(matches!(delivery_two, OutboundDelivery::Invalidated));
        assert!(
            second_rx.try_recv().is_err(),
            "buffered request must not send"
        );
    }

    #[tokio::test]
    async fn cancelling_waiter_after_started_send_keeps_write_until_completion() {
        let (_presence, broker) = setup();
        let mut connection = broker.connect("env_cancel_send").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_cancel_send", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let send_broker = Arc::clone(&broker);
        let mut invalidated = connection.invalidated.clone();
        let send_task = tokio::spawn(async move {
            deliver_target_outbound(
                &send_broker,
                "env_cancel_send",
                generation,
                &mut queued,
                &mut invalidated,
                async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok::<(), axum::Error>(())
                },
            )
            .await
        });
        started_rx.await.expect("send future started");
        waiter.abort();
        let _ = waiter.await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !send_task.is_finished(),
            "started target send must stay owned by the connection after HTTP waiter cancellation"
        );
        assert!(broker.is_generation_current("env_cancel_send", generation));
        release_tx.send(()).unwrap();
        let delivery = tokio::time::timeout(Duration::from_secs(1), send_task)
            .await
            .expect("started send must complete after transport resumes")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Sent));
        assert!(broker.is_generation_current("env_cancel_send", generation));
    }

    #[tokio::test]
    async fn old_response_generation_is_rejected_when_presence_advanced_first() {
        let (presence, broker) = setup();
        let mut connection = broker.connect("env_race").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_race", "expected")
                .await
        });
        let queued = connection.outbound.recv().await.expect("queued request");

        // Presence advances to the replacement connection before the broker entry is replaced.
        let replacement = presence.register("env_race");
        assert_ne!(replacement, generation);
        let completed = broker.complete(
            &connection.pending,
            response_for(&queued.request_id, "env_race", TARGET_ACTION_LIST_INSTANCES),
        );
        assert!(completed);
        let err = waiter.await.unwrap().expect_err("stale response must fail");
        assert_eq!(err, TargetError::Unavailable);
        let http = target_error_response(err);
        assert_eq!(http.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn presence_advanced_before_broker_blocks_new_g1_enqueue() {
        let (presence, broker) = setup();
        let mut connection = broker.connect("env_advance").expect("connection");
        let generation = connection.generation;
        let replacement = presence.register("env_advance");
        assert_ne!(replacement, generation);

        let err = broker
            .check_directory("env_advance", "work", "/work", generation, "expected")
            .await
            .expect_err("stale G1 request must not enqueue");
        assert_eq!(err, TargetError::GenerationMismatch);
        assert!(
            connection.outbound.try_recv().is_err(),
            "stale request must not be queued for the old broker entry"
        );
        assert_eq!(target_error_response(err).status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn presence_advanced_before_broker_blocks_buffered_g1_send() {
        let (presence, broker) = setup();
        let mut connection = broker.connect("env_buffered").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_buffered", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        let replacement = presence.register("env_buffered");
        assert_ne!(replacement, generation);

        let (send_started, mut send_started_rx) = tokio::sync::oneshot::channel();
        let delivery = deliver_target_outbound(
            &broker,
            "env_buffered",
            generation,
            &mut queued,
            &mut connection.invalidated,
            async move {
                let _ = send_started.send(());
                Ok::<(), axum::Error>(())
            },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::StaleRequest));
        assert!(
            send_started_rx.try_recv().is_err(),
            "buffered G1 send must not execute after presence advanced"
        );
        waiter.abort();
        let _ = waiter.await;
    }

    struct ReleasableSend {
        polls: Arc<std::sync::atomic::AtomicUsize>,
        first_poll: Option<tokio::sync::oneshot::Sender<()>>,
        ready: Arc<std::sync::atomic::AtomicBool>,
        waker: Arc<Mutex<Option<std::task::Waker>>>,
    }

    impl Future for ReleasableSend {
        type Output = Result<(), axum::Error>;

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<Self::Output> {
            let count = self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if count == 1
                && let Some(tx) = self.first_poll.take()
            {
                let _ = tx.send(());
            }
            if self.ready.load(std::sync::atomic::Ordering::SeqCst) {
                return Poll::Ready(Ok(()));
            }
            *self.waker.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    struct ControlledSend {
        polls: Arc<std::sync::atomic::AtomicUsize>,
        first_poll: Option<tokio::sync::oneshot::Sender<()>>,
        waker: Arc<Mutex<Option<std::task::Waker>>>,
    }

    impl Future for ControlledSend {
        type Output = Result<(), axum::Error>;

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<Self::Output> {
            let count = self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if count == 1
                && let Some(tx) = self.first_poll.take()
            {
                let _ = tx.send(());
            }
            *self.waker.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn pending_send_does_not_poll_again_after_generation_replacement() {
        let (_presence, broker) = setup();
        let mut connection = broker.connect("env_pending").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_pending", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let waker = Arc::new(Mutex::new(None));
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let send = ControlledSend {
            polls: Arc::clone(&polls),
            first_poll: Some(first_tx),
            waker: Arc::clone(&waker),
        };
        let send_broker = Arc::clone(&broker);
        let mut invalidated = connection.invalidated.clone();
        let deliver_task = tokio::spawn(async move {
            deliver_target_outbound(
                &send_broker,
                "env_pending",
                generation,
                &mut queued,
                &mut invalidated,
                send,
            )
            .await
        });
        first_rx.await.expect("first send poll");
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Replace the generation while the send future is Pending, then wake it.
        let _new = broker
            .connect("env_pending")
            .expect("replacement connection");
        if let Some(waker) = waker.lock().unwrap().take() {
            waker.wake();
        }
        let delivery = tokio::time::timeout(Duration::from_secs(1), deliver_task)
            .await
            .expect("send must resolve after invalidation")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Aborted));
        assert_eq!(
            polls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "send future must not be polled again after the generation changes"
        );
        assert_eq!(waiter.await.unwrap().unwrap_err(), TargetError::Unavailable);
    }

    #[tokio::test]
    async fn generation_change_after_enqueue_prevents_first_send_poll() {
        let (presence, broker) = setup();
        let mut connection = broker.connect("env_no_first_poll").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_no_first_poll", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");

        // The replacement is arranged before the send future can first execute.
        let replacement = presence.register("env_no_first_poll");
        assert_ne!(replacement, generation);
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (first_tx, mut first_rx) = tokio::sync::oneshot::channel();
        let delivery = deliver_target_outbound(
            &broker,
            "env_no_first_poll",
            generation,
            &mut queued,
            &mut connection.invalidated,
            ControlledSend {
                polls: Arc::clone(&polls),
                first_poll: Some(first_tx),
                waker: Arc::new(Mutex::new(None)),
            },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::StaleRequest));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(first_rx.try_recv().is_err());
        waiter.abort();
        let _ = waiter.await;
    }

    #[tokio::test]
    async fn cancellation_after_active_check_before_first_send_never_polls() {
        let (_presence, broker) = setup();
        let mut connection = broker
            .connect("env_cancel_before_poll")
            .expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_cancel_before_poll", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        // Active check has passed, but the send future has not been polled yet.
        assert!(broker.is_active("env_cancel_before_poll", generation, &queued.request_id));
        waiter.abort();
        let _ = waiter.await;
        assert!(!broker.is_active("env_cancel_before_poll", generation, &queued.request_id));

        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (first_tx, mut first_rx) = tokio::sync::oneshot::channel();
        let delivery = deliver_target_outbound(
            &broker,
            "env_cancel_before_poll",
            generation,
            &mut queued,
            &mut connection.invalidated,
            ControlledSend {
                polls: Arc::clone(&polls),
                first_poll: Some(first_tx),
                waker: Arc::new(Mutex::new(None)),
            },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::StaleRequest));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(first_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn cancellation_after_first_pending_poll_does_not_abort_started_send() {
        let (_presence, broker) = setup();
        let mut connection = broker
            .connect("env_cancel_after_pending")
            .expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_cancel_after_pending", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let waker = Arc::new(Mutex::new(None));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let polls_for_send = Arc::clone(&polls);
        let waker_for_send = Arc::clone(&waker);
        let ready_for_send = Arc::clone(&ready);
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let send_broker = Arc::clone(&broker);
        let mut invalidated = connection.invalidated.clone();
        let deliver_task = tokio::spawn(async move {
            deliver_target_outbound(
                &send_broker,
                "env_cancel_after_pending",
                generation,
                &mut queued,
                &mut invalidated,
                ReleasableSend {
                    polls: polls_for_send,
                    first_poll: Some(first_tx),
                    ready: ready_for_send,
                    waker: waker_for_send,
                },
            )
            .await
        });
        first_rx.await.expect("first send poll");
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        waiter.abort();
        let _ = waiter.await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !deliver_task.is_finished(),
            "waiter cancellation must not abort an already-started send"
        );
        ready.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(waker) = waker.lock().unwrap().take() {
            waker.wake();
        }
        let delivery = tokio::time::timeout(Duration::from_secs(1), deliver_task)
            .await
            .expect("released started send must complete")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Sent));
        assert!(polls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn check_directory_requires_matching_generation_without_enqueueing() {
        let (_presence, broker) = setup();
        let mut connection = broker.connect("env_gen").expect("connection");
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .check_directory("env_gen", "work", "/work", 999, "expected")
                .await
        });
        assert_eq!(
            waiter.await.unwrap().unwrap_err(),
            TargetError::GenerationMismatch
        );
        assert!(
            connection.outbound.try_recv().is_err(),
            "mismatched generation must not be enqueued"
        );
        assert_eq!(
            target_error_response(TargetError::GenerationMismatch).status(),
            StatusCode::CONFLICT
        );
    }
    struct BlockingControlledSend {
        polls: Arc<std::sync::atomic::AtomicUsize>,
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: Arc<std::sync::atomic::AtomicBool>,
        complete: Arc<std::sync::atomic::AtomicBool>,
        waker: Arc<Mutex<Option<std::task::Waker>>>,
    }

    impl Future for BlockingControlledSend {
        type Output = Result<(), ()>;

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<Self::Output> {
            let count = self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if count == 1
                && let Some(tx) = self.entered.take()
            {
                let _ = tx.send(());
            }
            // Hold the synchronous generation gate while spinning to simulate a paused poll.
            while !self.release.load(std::sync::atomic::Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            if self.complete.load(std::sync::atomic::Ordering::SeqCst) {
                return Poll::Ready(Ok(()));
            }
            *self.waker.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    struct ReleaseGuard(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancellation_cleanup_waits_for_gate_and_does_not_abort_started_send() {
        let (_presence, broker) = setup();
        let mut connection = broker.connect("env_paused_send").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_paused_send", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let complete = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _release_guard = ReleaseGuard(Arc::clone(&release));
        let waker = Arc::new(Mutex::new(None));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let send_broker = Arc::clone(&broker);
        let mut invalidated = connection.invalidated.clone();
        let polls_for_send = Arc::clone(&polls);
        let release_for_send = Arc::clone(&release);
        let complete_for_send = Arc::clone(&complete);
        let waker_for_send = Arc::clone(&waker);
        let deliver_task = tokio::spawn(async move {
            deliver_target_outbound(
                &send_broker,
                "env_paused_send",
                generation,
                &mut queued,
                &mut invalidated,
                BlockingControlledSend {
                    polls: polls_for_send,
                    entered: Some(entered_tx),
                    release: release_for_send,
                    complete: complete_for_send,
                    waker: waker_for_send,
                },
            )
            .await
        });
        entered_rx.await.expect("send poll entered");
        waiter.abort();
        let finished_during_pause = tokio::time::timeout(Duration::from_millis(100), async {
            while !waiter.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = waiter.await;
        assert!(
            !finished_during_pause,
            "cancellation cleanup must wait for the generation gate held by send poll"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !deliver_task.is_finished(),
            "cancellation cleanup must not abort a started send"
        );
        complete.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(waker) = waker.lock().unwrap().take() {
            waker.wake();
        }
        let delivery = tokio::time::timeout(Duration::from_secs(2), deliver_task)
            .await
            .expect("paused send must complete after transport resumes")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Sent));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    struct GatedIo {
        inner: tokio::io::DuplexStream,
        allow_write: Arc<std::sync::atomic::AtomicBool>,
        waker: Arc<Mutex<Option<std::task::Waker>>>,
    }

    impl GatedIo {
        fn new(
            inner: tokio::io::DuplexStream,
            allow_write: Arc<std::sync::atomic::AtomicBool>,
            waker: Arc<Mutex<Option<std::task::Waker>>>,
        ) -> Self {
            Self {
                inner,
                allow_write,
                waker,
            }
        }
    }

    impl tokio::io::AsyncRead for GatedIo {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for GatedIo {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if !self.allow_write.load(std::sync::atomic::Ordering::SeqCst) {
                *self.waker.lock().unwrap() = Some(cx.waker().clone());
                return Poll::Pending;
            }
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            if !self.allow_write.load(std::sync::atomic::Ordering::SeqCst) {
                *self.waker.lock().unwrap() = Some(cx.waker().clone());
                return Poll::Pending;
            }
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    struct SignallingWsSend<F> {
        inner: std::pin::Pin<Box<F>>,
        signal: Option<tokio::sync::oneshot::Sender<()>>,
        polls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl<F> Future for SignallingWsSend<F>
    where
        F: Future<Output = Result<(), ()>>,
    {
        type Output = Result<(), ()>;

        fn poll(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> Poll<Self::Output> {
            let this = self.get_mut();
            let count = this.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let result = this.inner.as_mut().poll(cx);
            if count == 1
                && let Some(tx) = this.signal.take()
            {
                let _ = tx.send(());
            }
            result
        }
    }

    #[derive(Clone, Copy)]
    enum SendAbortScenario {
        Replace,
        Revoke,
    }

    #[derive(Clone, Copy)]
    enum WaiterGiveupScenario {
        RequestCancel,
        Timeout,
    }

    async fn assert_no_old_frame(
        client: &mut tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
    ) {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message as WsMessage;
        loop {
            match tokio::time::timeout(Duration::from_millis(500), client.next()).await {
                Ok(Some(Ok(WsMessage::Text(text)))) => {
                    panic!("unsent old frame leaked to peer: {text}")
                }
                Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => return,
                Ok(Some(Ok(_))) => continue,
                Err(_) => return,
            }
        }
    }

    async fn new_valid_send_arrives(broker: &Arc<TargetBroker>, environment_id: &str) -> String {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;
        let mut connection = broker.connect(environment_id).expect("fresh connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(broker);
        let environment_owned = environment_id.to_owned();
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances(&environment_owned, "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let mut server_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            server_io,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        let mut client_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            client_io,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let payload = queued.payload.clone();
        let mut invalidated = connection.invalidated.clone();
        let delivery = deliver_target_outbound(
            broker,
            environment_id,
            generation,
            &mut queued,
            &mut invalidated,
            async move {
                server_ws
                    .send(WsMessage::Text(payload.into()))
                    .await
                    .map_err(|_| ())
            },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::Sent));
        let frame = tokio::time::timeout(Duration::from_secs(1), client_ws.next())
            .await
            .expect("valid frame timeout")
            .expect("frame")
            .expect("ws frame");
        let WsMessage::Text(text) = frame else {
            panic!("expected text frame, got {frame:?}");
        };
        waiter.abort();
        let _ = waiter.await;
        drop(connection);
        broker.release_connection(environment_id, generation);
        text.to_string()
    }

    async fn run_abort_scenario(scenario: SendAbortScenario) {
        use tokio_tungstenite::tungstenite::Message as WsMessage;
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let environment_id = match scenario {
            SendAbortScenario::Replace => "env_abort_replace",
            SendAbortScenario::Revoke => "env_abort_revoke",
        };
        let mut connection = broker.connect(environment_id).expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances(environment_id, "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        let payload = queued.payload.clone();
        let allow_write = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate_waker = Arc::new(Mutex::new(None));
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server_io = GatedIo::new(server_io, Arc::clone(&allow_write), Arc::clone(&gate_waker));
        let client_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            client_io,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let mut server_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            server_io,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let send_broker = Arc::clone(&broker);
        let mut invalidated = connection.invalidated.clone();
        let polls_for_send = Arc::clone(&polls);
        let deliver_task = tokio::spawn(async move {
            let send = async move {
                server_ws
                    .send(WsMessage::Text(payload.into()))
                    .await
                    .map_err(|_| ())
            };
            let wrapped = SignallingWsSend {
                inner: Box::pin(send),
                signal: Some(first_tx),
                polls: polls_for_send,
            };
            deliver_target_outbound(
                &send_broker,
                environment_id,
                generation,
                &mut queued,
                &mut invalidated,
                wrapped,
            )
            .await
        });
        first_rx
            .await
            .expect("first send poll pending with frame buffered");
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let mut client_ws = client_ws;
        // No bytes reached the peer while transport writes are gated.
        let early = tokio::time::timeout(Duration::from_millis(30), client_ws.next()).await;
        assert!(early.is_err(), "gated transport must not deliver bytes yet");

        match scenario {
            SendAbortScenario::Replace => {
                let _new = broker
                    .connect(environment_id)
                    .expect("replacement connection");
            }
            SendAbortScenario::Revoke => {
                broker.revoke_environment(environment_id);
            }
        }
        let waiter_result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("invalidation must cancel waiter")
            .unwrap();
        assert_eq!(waiter_result.unwrap_err(), TargetError::Unavailable);
        let delivery = tokio::time::timeout(Duration::from_secs(2), deliver_task)
            .await
            .expect("buffered send must abort")
            .unwrap();
        assert!(
            matches!(delivery, OutboundDelivery::Aborted),
            "invalidation scenario must abort connection"
        );
        // Resume transport writes; because the socket was dropped, the old buffered frame
        // must never appear at the peer and no further socket operation was issued.
        allow_write.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(waker) = gate_waker.lock().unwrap().take() {
            waker.wake();
        }
        assert_no_old_frame(&mut client_ws).await;

        // A subsequent valid request succeeds over a fresh, effective connection.
        let fresh_env = format!("{environment_id}_fresh");
        let valid_payload = new_valid_send_arrives(&broker, &fresh_env).await;
        assert!(valid_payload.contains(TARGET_REQUEST_TYPE));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn buffered_utf8_frame_is_not_flushed_after_invalidation_scenarios() {
        for scenario in [SendAbortScenario::Replace, SendAbortScenario::Revoke] {
            run_abort_scenario(scenario).await;
        }
    }

    async fn run_waiter_giveup_scenario(scenario: WaiterGiveupScenario) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;
        let presence = Arc::new(Presence::new());
        let broker = if matches!(scenario, WaiterGiveupScenario::Timeout) {
            Arc::new(TargetBroker::with_timeout(
                Duration::from_millis(50),
                Arc::clone(&presence),
            ))
        } else {
            Arc::new(TargetBroker::new(Arc::clone(&presence)))
        };
        let environment_id = match scenario {
            WaiterGiveupScenario::RequestCancel => "env_giveup_cancel",
            WaiterGiveupScenario::Timeout => "env_giveup_timeout",
        };
        let mut connection = broker.connect(environment_id).expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances(environment_id, "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        let payload = queued.payload.clone();
        let allow_write = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate_waker = Arc::new(Mutex::new(None));
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server_io = GatedIo::new(server_io, Arc::clone(&allow_write), Arc::clone(&gate_waker));
        let mut client_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            client_io,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let mut server_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            server_io,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let send_broker = Arc::clone(&broker);
        let mut invalidated = connection.invalidated.clone();
        let deliver_task = tokio::spawn(async move {
            let send = async move {
                server_ws
                    .send(WsMessage::Text(payload.into()))
                    .await
                    .map_err(|_| ())
            };
            deliver_target_outbound(
                &send_broker,
                environment_id,
                generation,
                &mut queued,
                &mut invalidated,
                async move {
                    let _ = first_tx.send(());
                    send.await
                },
            )
            .await
        });
        first_rx.await.expect("send poll entered");
        match scenario {
            WaiterGiveupScenario::RequestCancel => {
                waiter.abort();
                let _ = waiter.await;
            }
            WaiterGiveupScenario::Timeout => {
                assert_eq!(waiter.await.unwrap().unwrap_err(), TargetError::Timeout);
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !deliver_task.is_finished(),
            "HTTP waiter giving up must not abort an already-started target send"
        );
        assert!(broker.is_generation_current(environment_id, generation));
        allow_write.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(waker) = gate_waker.lock().unwrap().take() {
            waker.wake();
        }
        let delivery = tokio::time::timeout(Duration::from_secs(2), deliver_task)
            .await
            .expect("started send must complete when transport resumes")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Sent));
        let frame = tokio::time::timeout(Duration::from_secs(1), client_ws.next())
            .await
            .expect("delivered frame timeout")
            .expect("delivered frame")
            .expect("ws frame");
        let WsMessage::Text(text) = frame else {
            panic!("expected text frame, got {frame:?}");
        };
        assert!(text.contains(TARGET_REQUEST_TYPE));
        assert!(broker.is_generation_current(environment_id, generation));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn buffered_frame_survives_waiter_cancel_and_timeout_until_transport_resumes() {
        for scenario in [
            WaiterGiveupScenario::RequestCancel,
            WaiterGiveupScenario::Timeout,
        ] {
            run_waiter_giveup_scenario(scenario).await;
        }
    }

    #[tokio::test]
    async fn outbound_delivery_deadline_reports_transport_failure() {
        let delivery = deliver_outbound_with_timeout(Duration::from_millis(30), async {
            std::future::pending::<OutboundDelivery>().await
        })
        .await;
        assert!(matches!(delivery, OutboundDelivery::DeliveryTimedOut));
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn database_revoke_success_and_broker_cleanup_share_generation_gate() {
        let (_presence, broker) = setup();
        let mut connection = broker.connect("env_db_revoke").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_db_revoke", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");

        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _release_guard = ReleaseGuard(Arc::clone(&release));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let revoke_broker = Arc::clone(&broker);
        let release_for_revoke = Arc::clone(&release);
        let revoke_task = tokio::spawn(async move {
            revoke_broker.revoke_with("env_db_revoke", || {
                // Simulated synchronous DB revoke succeeded; pause before broker cleanup.
                let _ = entered_tx.send(());
                while !release_for_revoke.load(std::sync::atomic::Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
                Ok::<(), &'static str>(())
            })
        });
        entered_rx
            .await
            .expect("database revoke paused after success");

        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (first_tx, mut first_rx) = tokio::sync::oneshot::channel();
        let send_broker = Arc::clone(&broker);
        let mut invalidated = connection.invalidated.clone();
        let polls_for_send = Arc::clone(&polls);
        let deliver_task = tokio::spawn(async move {
            deliver_target_outbound(
                &send_broker,
                "env_db_revoke",
                generation,
                &mut queued,
                &mut invalidated,
                ControlledSend {
                    polls: polls_for_send,
                    first_poll: Some(first_tx),
                    waker: Arc::new(Mutex::new(None)),
                },
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            polls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "queued send must not perform its first poll while revoke holds the gate"
        );
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(revoke_task.await.unwrap(), Ok(()));
        let delivery = tokio::time::timeout(Duration::from_secs(1), deliver_task)
            .await
            .expect("stale send must resolve after revoke")
            .unwrap();
        assert!(matches!(
            delivery,
            OutboundDelivery::Invalidated | OutboundDelivery::StaleRequest
        ));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(first_rx.try_recv().is_err());
        assert_eq!(waiter.await.unwrap().unwrap_err(), TargetError::Unavailable);
    }

    #[tokio::test]
    async fn failed_database_revoke_preserves_active_connection_and_send() {
        let (_presence, broker) = setup();
        let mut connection = broker.connect("env_db_fail").expect("connection");
        let generation = connection.generation;
        let request_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            request_broker
                .request_instances("env_db_fail", "expected")
                .await
        });
        let mut queued = connection.outbound.recv().await.expect("queued request");
        let result = broker.revoke_with("env_db_fail", || Err::<(), &'static str>("db failure"));
        assert_eq!(result, Err("db failure"));
        assert!(broker.is_active("env_db_fail", generation, &queued.request_id));
        let delivery = deliver_target_outbound(
            &broker,
            "env_db_fail",
            generation,
            &mut queued,
            &mut connection.invalidated,
            async { Ok::<(), ()>(()) },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::Sent));
        assert!(!waiter.is_finished());
        waiter.abort();
        let _ = waiter.await;
        broker.release_connection("env_db_fail", generation);
    }
}

#[cfg(test)]
mod chat_dispatch_guard_tests {
    use super::*;
    use crate::db::{ChatRequestRecord, ChatSessionRecord};

    fn setup() -> (tempfile::TempDir, Arc<Store>, String, ChatSessionRecord) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("guard.db");
        let (store, _) = Store::open_for_init(&path).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        let store = Arc::new(store);
        let session = ChatSessionRecord {
            id: "clw_guard".into(),
            account_id: 1,
            environment_id: "env_guard".into(),
            instance_id: "opencode-work".into(),
            directory: "/tmp/work".into(),
            canonical_directory: "/tmp/work".into(),
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            created_at: 1,
            updated_at: 1,
            device_name: "laptop".into(),
            system_account: "alice".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        let request_id = "req_guard_0000000001".to_owned();
        let request = ChatRequestRecord {
            request_id: request_id.clone(),
            session_id: session.id.clone(),
            account_id: 1,
            environment_id: session.environment_id.clone(),
            instance_id: session.instance_id.clone(),
            directory: session.directory.clone(),
            canonical_directory: session.canonical_directory.clone(),
            provider_id: session.provider_id.clone(),
            model_id: session.model_id.clone(),
            variant: session.variant.clone(),
            text: "guard test".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_old".into(),
            created_at: 1,
            updated_at: 1,

            references_json: "[]".to_owned(),
        };
        let result = store
            .start_chat_request(&session, &request, true, None, None)
            .unwrap();
        assert!(matches!(
            result,
            crate::db::StartChatRequestResult::Created(_)
        ));
        (dir, store, request_id, session)
    }

    #[test]
    fn stale_guard_cannot_overwrite_new_retry_attempt_and_disarmed_guard_is_inert() {
        let (_dir, store, request_id, session) = setup();
        assert!(
            store
                .mark_chat_request_uncertain(&request_id, 1, "att_old", "request_timeout", 10)
                .unwrap()
        );
        let (claimed, row) = store
            .claim_chat_retry(&request_id, 1, "att_new", None, 11)
            .unwrap()
            .unwrap();
        assert!(claimed);
        assert_eq!(row.attempt_id, "att_new");
        // Force the old dispatch guard to drop after the retry claimed execution.
        {
            let _old_guard = ChatDispatchGuard {
                store: Arc::clone(&store),
                attempts: Arc::new(ChatAttemptTracker::default()),
                request_id: request_id.clone(),
                account_id: 1,
                attempt_id: "att_old".into(),
                armed: true,
            };
        }
        let current = store
            .find_chat_request_for_account(&request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "submitting");
        assert_eq!(current.attempt_id, "att_new");
        assert_eq!(current.error, None);
        // The new attempt's definite failure still commits.
        assert!(
            store
                .fail_chat_request(&request_id, 1, "att_new", "invalid_directory", 12)
                .unwrap()
        );
        let current = store
            .find_chat_request_for_account(&request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "failed");
        assert_eq!(current.error.as_deref(), Some("invalid_directory"));

        // A normally completed guard is disarmed and leaves submitting intact
        // for the next attempt's accepted transition.
        let next_request_id = "req_guard_0000000002";
        let next = ChatRequestRecord {
            request_id: next_request_id.into(),
            session_id: session.id.clone(),
            account_id: 1,
            environment_id: session.environment_id.clone(),
            instance_id: session.instance_id.clone(),
            directory: session.directory.clone(),
            canonical_directory: session.canonical_directory.clone(),
            provider_id: session.provider_id.clone(),
            model_id: session.model_id.clone(),
            variant: session.variant.clone(),
            text: "disarm test".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_disarm".into(),
            created_at: 13,
            updated_at: 13,

            references_json: "[]".to_owned(),
        };
        let result = store
            .start_chat_request(&session, &next, false, None, None)
            .unwrap();
        assert!(matches!(
            result,
            crate::db::StartChatRequestResult::Created(_)
        ));
        {
            let mut guard = ChatDispatchGuard {
                store: Arc::clone(&store),
                attempts: Arc::new(ChatAttemptTracker::default()),
                request_id: next_request_id.into(),
                account_id: 1,
                attempt_id: "att_disarm".into(),
                armed: true,
            };
            guard.disarm();
        }
        let current = store
            .find_chat_request_for_account(next_request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "submitting");
        assert!(
            store
                .accept_chat_request(next_request_id, 1, "att_disarm", 14)
                .unwrap()
        );
        let current = store
            .find_chat_request_for_account(next_request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "accepted");
    }
}

#[cfg(test)]
mod chat_outbound_cancel_tests {
    use super::*;
    use crate::presence::Presence;
    use crate::targets::TargetConnection;
    use clowder_protocol::CHAT_SUBMIT_TYPE;

    fn chat_submit(request_id: &str, session_id: &str) -> ChatSubmit {
        ChatSubmit {
            delegation_generation: None,
            bot_memory: None,
            bot_prompt: None,
            message_type: CHAT_SUBMIT_TYPE.into(),
            request_id: request_id.into(),
            session_id: session_id.into(),
            environment_id: "env_cancel".into(),
            instance_id: "opencode-work".into(),
            directory: "/tmp/work".into(),
            expected_system_account: None,
            allow_create_session: false,
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            text: "hello".into(),

            references: Vec::new(),
        }
    }

    #[tokio::test]
    async fn cancelled_waiter_after_send_started_keeps_connection_and_other_requests_alive() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let connection = broker.connect("env_cancel").expect("connection");
        let generation = connection.generation;
        let TargetConnection {
            mut chat_outbound,
            chat_pending,
            mut invalidated,
            ..
        } = connection;

        // Request B reaches the WSS write future and stays Pending.
        let b_broker = Arc::clone(&broker);
        let b_waiter = tokio::spawn(async move {
            b_broker
                .submit_chat(
                    "env_cancel",
                    generation,
                    "alice",
                    chat_submit("req_cancel_b_000001", "clw_b"),
                )
                .await
        });
        let mut queued_b = chat_outbound.recv().await.expect("queued B");
        let (polled_tx, polled_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let deliver_broker = Arc::clone(&broker);
        let send_task = tokio::spawn(async move {
            deliver_chat_outbound(
                &deliver_broker,
                "env_cancel",
                generation,
                &mut queued_b,
                &mut invalidated,
                async move {
                    let _ = polled_tx.send(());
                    let _ = release_rx.await;
                    Ok::<(), axum::Error>(())
                },
            )
            .await
        });
        polled_rx.await.expect("send started");
        // Cancel B's HTTP waiter while the send future is Pending.
        b_waiter.abort();
        let _ = b_waiter.await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !send_task.is_finished(),
            "started chat send must stay owned by connection loop, not abort on waiter cancel"
        );
        assert!(broker.is_generation_current("env_cancel", generation));

        // Other session A can still enqueue and complete its ACK on this connection.
        let a_broker = Arc::clone(&broker);
        let a_waiter = tokio::spawn(async move {
            a_broker
                .submit_chat(
                    "env_cancel",
                    generation,
                    "alice",
                    chat_submit("req_active_a_000001", "clw_a"),
                )
                .await
        });
        let _queued_a = chat_outbound.recv().await.expect("queued A");
        assert!(broker.complete_chat(
            &chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: "req_active_a_000001".into(),
                environment_id: "env_cancel".into(),
                session_id: "clw_a".into(),
                ok: true,
                error: None,
                interactions: Vec::new(),
                supports_interrupt: false,
                capabilities: None,
            }
        ));
        let a_result = a_waiter.await.unwrap().expect("A ack on same connection");
        assert!(a_result.1.ok);

        release_tx.send(()).unwrap();
        let delivery = send_task.await.unwrap();
        assert!(matches!(delivery, OutboundDelivery::Sent));
        assert!(broker.is_generation_current("env_cancel", generation));
    }

    #[tokio::test]
    async fn generation_invalidation_still_aborts_started_chat_send() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let connection = broker.connect("env_revoke_send").expect("connection");
        let generation = connection.generation;
        let TargetConnection {
            mut chat_outbound,
            mut invalidated,
            ..
        } = connection;
        let w_broker = Arc::clone(&broker);
        let waiter = tokio::spawn(async move {
            w_broker
                .submit_chat(
                    "env_revoke_send",
                    generation,
                    "alice",
                    chat_submit("req_revoke_send_01", "clw_r"),
                )
                .await
        });
        let mut queued = chat_outbound.recv().await.expect("queued");
        let (polled_tx, polled_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let deliver_broker = Arc::clone(&broker);
        let send_task = tokio::spawn(async move {
            deliver_chat_outbound(
                &deliver_broker,
                "env_revoke_send",
                generation,
                &mut queued,
                &mut invalidated,
                async move {
                    let _ = polled_tx.send(());
                    let _ = release_rx.await;
                    Ok::<(), axum::Error>(())
                },
            )
            .await
        });
        polled_rx.await.expect("send started");
        broker.revoke_environment("env_revoke_send");
        let delivery = tokio::time::timeout(Duration::from_secs(2), send_task)
            .await
            .expect("abort timeout")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Aborted));
        let _ = release_tx.send(());
        let _ = waiter.await;
    }
}

#[cfg(test)]
mod daemon_connection_tests {
    use super::*;
    use crate::db::{
        ChatInteractionRecord, ChatRequestRecord, ChatSessionRecord, ClaimInteractionResult,
        NewChatEvent,
    };
    use crate::limiter::LoginRateLimiter;
    use clowder_protocol::{CHAT_EVENT_TYPE, TARGET_REQUEST_TYPE};
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};
    use tokio::sync::mpsc;

    fn describe_message(message: &Message) -> String {
        match message {
            Message::Text(text) => text.to_string(),
            Message::Close(_) => "close".to_owned(),
            Message::Ping(_) => "ping".to_owned(),
            Message::Pong(_) => "pong".to_owned(),
            Message::Binary(_) => "binary".to_owned(),
        }
    }

    struct SinkState {
        block_flush: bool,
        pending: Option<String>,
        sent: Vec<String>,
        close_frames: Vec<(u16, String)>,
        started: Option<tokio::sync::oneshot::Sender<()>>,
        waker: Option<Waker>,
    }

    struct ControlledSink {
        state: Arc<Mutex<SinkState>>,
    }

    impl Sink<Message> for ControlledSink {
        type Error = axum::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            let mut st = self.state.lock().unwrap();
            if let Message::Close(Some(cf)) = &item {
                st.close_frames.push((cf.code, cf.reason.to_string()));
            }
            st.pending = Some(describe_message(&item));
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            let mut state = self.state.lock().unwrap();
            if state.block_flush {
                if let Some(started) = state.started.take() {
                    let _ = started.send(());
                }
                state.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            if let Some(pending) = state.pending.take() {
                state.sent.push(pending);
            }
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.poll_flush(cx)
        }
    }

    struct TestStream {
        rx: mpsc::UnboundedReceiver<Result<Message, axum::Error>>,
    }

    impl Stream for TestStream {
        type Item = Result<Message, axum::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx)
        }
    }

    struct ConnectionFixture {
        _dir: tempfile::TempDir,
        state: AppState,
        presence: Arc<Presence>,
        targets: Arc<TargetBroker>,
        connection: crate::targets::TargetConnection,
        environment_id: String,
        generation: u64,
        session_id: String,
        request_id: String,
    }

    fn supplement_capabilities(supported: bool) -> crate::targets::DaemonCapabilities {
        crate::targets::DaemonCapabilities {
            delegation_supplement: supported,
            ..Default::default()
        }
    }

    fn connection_fixture() -> ConnectionFixture {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connection.db");
        let (store, _) = Store::open_for_init(&path).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        let store = Arc::new(store);
        let environment_id = "env_bp".to_owned();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO environments (id, name, created_at) VALUES (?1, ?2, 1)",
                rusqlite::params![&environment_id, "laptop"],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO environment_identities
                    (environment_id, device_name, system_account, status, created_at)
                 VALUES (?1, 'laptop', 'alice', 'active', 1)",
                rusqlite::params![&environment_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pairing_invitations
                    (id, token_hash, created_by_account_id, created_at, expires_at,
                     status, environment_id)
                 VALUES ('pair_bp', x'00', 1, 1, 100, 'consumed', ?1)",
                rusqlite::params![&environment_id],
            )
            .unwrap();
        }
        let session_id = "clw_ses_bp".to_owned();
        let request_id = "req_bp_seed_000001".to_owned();
        let session = ChatSessionRecord {
            id: session_id.clone(),
            account_id: 1,
            environment_id: environment_id.clone(),
            instance_id: "opencode-work".into(),
            directory: "/tmp/work".into(),
            canonical_directory: "/tmp/work".into(),
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            created_at: 1,
            updated_at: 1,
            device_name: "laptop".into(),
            system_account: "alice".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        let request = ChatRequestRecord {
            request_id: request_id.clone(),
            session_id: session_id.clone(),
            account_id: 1,
            environment_id: environment_id.clone(),
            instance_id: "opencode-work".into(),
            directory: "/tmp/work".into(),
            canonical_directory: "/tmp/work".into(),
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            text: "运行中的聊天".into(),
            state: "submitting".into(),
            error: None,
            attempt_id: "att_bp_seed".into(),
            created_at: 1,
            updated_at: 1,

            references_json: "[]".to_owned(),
        };
        let result = store
            .start_chat_request(&session, &request, true, None, None)
            .unwrap();
        assert!(matches!(
            result,
            crate::db::StartChatRequestResult::Created(_)
        ));
        assert!(
            store
                .accept_chat_request(&request_id, 1, "att_bp_seed", 2)
                .unwrap()
        );
        let presence = Arc::new(Presence::new());
        let targets = Arc::new(TargetBroker::new(Arc::clone(&presence)));
        let connection = targets
            .connect_with_capabilities(&environment_id, supplement_capabilities(true))
            .expect("connection");
        let generation = connection.generation;
        let (revocations, _) = broadcast::channel(8);
        let (chat_events, _) = broadcast::channel(8);
        let (delegation_updates, _) = broadcast::channel(8);
        let state = AppState {
            web: crate::web::WebState {
                web_dir: Arc::new(dir.path().to_path_buf()),
            },
            store,
            session_ttl_secs: 60,
            pairing_ttl_secs: 60,
            limiter: Arc::new(LoginRateLimiter::new(5, Duration::from_secs(60), 16)),
            token_create_limiter: Arc::new(RateLimiter::new(16, Duration::from_secs(60), 16)),
            token_revoke_limiter: Arc::new(RateLimiter::new(32, Duration::from_secs(60), 16)),
            token_validation_limiter: Arc::new(RateLimiter::new(120, Duration::from_secs(60), 16)),
            device_create_limiter: Arc::new(RateLimiter::new(30, Duration::from_secs(60), 16)),
            device_poll_limiter: Arc::new(RateLimiter::new(120, Duration::from_secs(60), 16)),
            device_cancel_limiter: Arc::new(RateLimiter::new(30, Duration::from_secs(60), 16)),
            device_secrets: Arc::new(Mutex::new(HashMap::new())),
            device_flow_gate: Arc::new(Mutex::new(())),
            dummy_hash: Arc::new("dummy".into()),
            hash_semaphore: Arc::new(Semaphore::new(1)),
            revocations,
            presence: Arc::clone(&presence),
            targets: Arc::clone(&targets),
            chat_events,
            delegation_updates,
            delegation_handles: Arc::new(crate::delegation::DelegationHandleManager::new()),
            chat_stop_handoffs: Arc::new(crate::delegation::ChatStopTimeoutHandoffs::new()),
            chat_attempts: Arc::new(ChatAttemptTracker::default()),
        };
        ConnectionFixture {
            _dir: dir,
            state,
            presence,
            targets,
            connection,
            environment_id,
            generation,
            session_id,
            request_id,
        }
    }

    fn seed_permission(
        fixture: &ConnectionFixture,
        generation: u64,
        item_id: &str,
    ) -> ChatInteractionRecord {
        let event = serde_json::from_value::<ChatEventData>(json!({
            "kind":"permission",
            "permission_id":item_id,
            "action":"write",
            "resources":[{
                "raw":"allowed.txt",
                "resolved":"/tmp/work/allowed.txt",
                "outside_workspace":false
            }],
            "message":"Write the requested file",
            "source_tool":"call_1",
            "working_directory":"/tmp/work",
            "options":["once","reject"]
        }))
        .unwrap();
        let frame = ChatEventFrame {
            message_type: CHAT_EVENT_TYPE.to_owned(),
            request_id: fixture.request_id.clone(),
            environment_id: fixture.environment_id.clone(),
            session_id: fixture.session_id.clone(),
            event_id: None,
            daemon_seq: None,
            event: event.clone(),
        };
        let interaction = new_chat_interaction(&frame, generation).unwrap();
        let interaction_id = interaction.interaction_id.clone();
        fixture
            .state
            .store
            .append_chat_event(NewChatEvent {
                session_id: fixture.session_id.clone(),
                request_id: fixture.request_id.clone(),
                daemon_seq: None,
                event_id: None,
                kind: "permission".into(),
                payload: serde_json::to_string(&event).unwrap(),
                interaction: Some(interaction),
                expire_interactions: false,
                now: 10,
            })
            .unwrap();
        fixture
            .state
            .store
            .find_chat_interaction_for_account(&fixture.session_id, &interaction_id, 1)
            .unwrap()
            .unwrap()
    }

    fn bearer_control_context(
        fixture: &ConnectionFixture,
        capability: crate::token::Capability,
    ) -> (String, AuthContext) {
        let token_id = "tok_control_revocation";
        let secret = "clw_token_control_revocation_test_00000000000000000000";
        let now = auth::now_unix_secs();
        fixture
            .state
            .store
            .create_external_token(crate::db::NewExternalToken {
                id: token_id,
                token_hash: &auth::hash_token(secret),
                account_id: 1,
                name: "control race",
                selection: &crate::token::ScopeSelection::Explicit(
                    [capability].into_iter().collect(),
                ),
                caller_token_id: None,
                now,
            })
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {secret}")).unwrap(),
        );
        let BearerLookupResult::Authenticated(authenticated) =
            bearer_from_headers(&fixture.state, &headers).unwrap()
        else {
            panic!("control token must pass the entry authorization check")
        };
        (
            token_id.to_owned(),
            AuthContext {
                account_id: authenticated.account_id,
                username: authenticated.username,
                method: AuthMethod::Bearer(BearerAuth {
                    token_id: authenticated.token_id,
                    effective_scope: authenticated.effective_scope,
                }),
            },
        )
    }

    fn browser_context() -> AuthContext {
        AuthContext {
            account_id: 1,
            username: "alice".into(),
            method: AuthMethod::Browser(BrowserAuth {
                transport: Transport::Https,
                session_id: 1,
                csrf_token: "csrf".into(),
            }),
        }
    }

    async fn revoke_control_bearer(state: AppState, token_id: String) {
        let mut headers = HeaderMap::new();
        headers.insert("origin", HeaderValue::from_static("https://test.local"));
        headers.insert("x-csrf-token", HeaderValue::from_static("csrf"));
        let uri: Uri = format!("https://test.local/api/tokens/{token_id}/revoke")
            .parse()
            .unwrap();
        let response = revoke_external_token(
            State(state),
            Extension(browser_context()),
            AxumPath(token_id),
            headers,
            uri,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    fn pause_control_before_write(
        store: &Store,
    ) -> (Arc<std::sync::Barrier>, Arc<std::sync::Barrier>) {
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let hook_entered = Arc::clone(&entered);
        let hook_release = Arc::clone(&release);
        store.set_control_authorization_hook(Some(Arc::new(move || {
            hook_entered.wait();
            hook_release.wait();
        })));
        (entered, release)
    }

    async fn arrive_at_control_barrier(barrier: Arc<std::sync::Barrier>) {
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || barrier.wait()),
        )
        .await
        .expect("control barrier timeout")
        .unwrap();
    }

    fn spawn_control(
        future: impl Future<Output = Response> + Send + 'static,
    ) -> tokio::task::JoinHandle<Response> {
        tokio::task::spawn_blocking(move || tokio::runtime::Handle::current().block_on(future))
    }

    #[tokio::test]
    async fn revoke_winning_before_stop_write_returns_401_without_state_or_outbound() {
        let mut fixture = connection_fixture();
        fixture.targets.set_interrupt_capability(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            true,
        );
        let (token_id, context) =
            bearer_control_context(&fixture, crate::token::Capability::ControlStop);
        let (entered, release) = pause_control_before_write(&fixture.state.store);
        let state = fixture.state.clone();
        let session_id = fixture.session_id.clone();
        let generation = fixture.generation;
        let mut control = spawn_control(stop_chat(
            State(state),
            Extension(context),
            AxumPath(session_id.clone()),
            HeaderMap::new(),
            format!("https://test.local/api/sessions/{session_id}/stop")
                .parse()
                .unwrap(),
            Ok(Json(StopChatPayload {
                connection_generation: generation,
            })),
        ));
        arrive_at_control_barrier(entered).await;
        revoke_control_bearer(fixture.state.clone(), token_id).await;
        arrive_at_control_barrier(release).await;

        let response = tokio::select! {
            response = &mut control => response.unwrap(),
            _outbound = fixture.connection.stop_outbound.recv() => {
                assert!(fixture.targets.complete_stop(
                    &fixture.connection.stop_pending,
                    ChatStopAck {
                        message_type: CHAT_STOP_ACK_TYPE.into(),
                        request_id: fixture.request_id.clone(),
                        session_id: fixture.session_id.clone(),
                        environment_id: fixture.environment_id.clone(),
                        connection_generation: generation,
                        expected_system_account: "alice".into(),
                        ok: true,
                        outcome: StopOutcome::Accepted,
                    },
                ));
                control.await.unwrap()
            }
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(fixture.connection.stop_outbound.try_recv().is_err());
        let current = fixture
            .state
            .store
            .find_chat_request_for_account(&fixture.request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "accepted");
        let detail = fixture
            .state
            .store
            .chat_session_detail(&fixture.session_id, 1)
            .unwrap()
            .unwrap();
        assert!(!detail.stop_pending);
        assert!(
            detail
                .events
                .iter()
                .all(|event| event.kind != "stop_requested")
        );
    }

    #[tokio::test]
    async fn revoke_winning_before_interaction_claim_returns_401_without_state_or_outbound() {
        let mut fixture = connection_fixture();
        fixture.targets.set_interaction_capabilities(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            vec!["permission".into()],
        );
        let pending = seed_permission(&fixture, fixture.generation, "per_token_revoke");
        let (token_id, context) =
            bearer_control_context(&fixture, crate::token::Capability::ControlInteractions);
        let (entered, release) = pause_control_before_write(&fixture.state.store);
        let state = fixture.state.clone();
        let session_id = fixture.session_id.clone();
        let interaction_id = pending.interaction_id.clone();
        let control = spawn_control(reply_chat_interaction(
            State(state),
            Extension(context),
            AxumPath((session_id.clone(), interaction_id.clone())),
            HeaderMap::new(),
            format!(
                "https://test.local/api/sessions/{session_id}/interactions/{interaction_id}/reply"
            )
            .parse()
            .unwrap(),
            Ok(Json(InteractionReplyPayload {
                decision: "once".into(),
                answer: None,
                message: None,
            })),
        ));
        arrive_at_control_barrier(entered).await;
        revoke_control_bearer(fixture.state.clone(), token_id).await;
        arrive_at_control_barrier(release).await;

        let response = tokio::time::timeout(Duration::from_secs(2), control)
            .await
            .expect("revoked interaction reply must finish")
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(fixture.connection.interaction_outbound.try_recv().is_err());
        let current = fixture
            .state
            .store
            .find_chat_interaction_for_account(&fixture.session_id, &interaction_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "pending");
        assert_eq!(current.decision, None);
        let request = fixture
            .state
            .store
            .find_chat_request_for_account(&fixture.request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(request.state, "accepted");
    }

    #[tokio::test]
    async fn revoke_winning_before_chat_insert_returns_401_without_state_or_outbound() {
        let mut fixture = connection_fixture();
        let (token_id, context) =
            bearer_control_context(&fixture, crate::token::Capability::WriteSessions);
        let (entered, release) = pause_control_before_write(&fixture.state.store);
        let state = fixture.state.clone();
        let session_id = fixture.session_id.clone();
        let request_id = "req_revoked_control_0001".to_owned();
        let payload = SendChatPayload {
            request_id: request_id.clone(),
            session_id: Some(session_id.clone()),
            environment_id: None,
            instance_id: None,
            directory: None,
            canonical_directory: None,
            connection_generation: Some(fixture.generation),
            model: None,
            bot_id: None,
            choice: None,
            text: "must not dispatch after revoke".into(),

            references: Vec::new(),
        };
        let mut control = spawn_control(send_chat(
            State(state),
            Extension(context),
            HeaderMap::new(),
            "https://test.local/api/sessions".parse().unwrap(),
            Ok(Json(payload)),
        ));
        arrive_at_control_barrier(entered).await;
        revoke_control_bearer(fixture.state.clone(), token_id).await;
        arrive_at_control_barrier(release).await;

        let response = tokio::select! {
            response = &mut control => response.unwrap(),
            _outbound = fixture.connection.chat_outbound.recv() => {
                assert!(fixture.targets.complete_chat(
                    &fixture.connection.chat_pending,
                    ChatAck {
                        message_type: CHAT_ACK_TYPE.into(),
                        request_id: request_id.clone(),
                        environment_id: fixture.environment_id.clone(),
                        session_id: session_id.clone(),
                        ok: true,
                        error: None,
                        interactions: Vec::new(),
                        supports_interrupt: true,
                        capabilities: None,
                    },
                ));
                control.await.unwrap()
            }
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(fixture.connection.chat_outbound.try_recv().is_err());
        assert!(
            fixture
                .state
                .store
                .find_chat_request_for_account(&request_id, 1)
                .unwrap()
                .is_none()
        );
        let accepted = fixture
            .state
            .store
            .find_chat_request_for_account(&fixture.request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(accepted.state, "accepted");
    }

    #[test]
    fn windows_direct_chat_sync_cannot_enable_interactions_or_stop() {
        let f = connection_fixture();
        let env = &f.environment_id;
        let connection = f
            .targets
            .connect_with_capabilities(
                env,
                crate::targets::DaemonCapabilities {
                    windows_direct_chat: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let generation = connection.generation;
        let frame = json!({
            "type": "chat_sync_done", "environment_id": env,
            "connection_generation": generation, "expected_system_account":"alice",
            "sessions":[{"session_id":f.session_id, "state":"synced", "interactions":["permission"], "supports_interrupt":true}]
        });
        let synced = handle_chat_sync_done(
            &f.state,
            env,
            "alice",
            generation,
            serde_json::from_value(frame.clone()).unwrap(),
            serde_json::from_value(frame).unwrap(),
        );
        assert_eq!(synced.len(), 1);
        let view = f.targets.session_capabilities_view(
            env,
            generation,
            "opencode-work",
            Some(&f.session_id),
        );
        assert!(view.interactions.is_empty());
        assert!(view.unconfirmed.is_empty());
        assert!(!view.supports_interrupt);
    }

    #[tokio::test]
    async fn windows_direct_chat_uses_only_the_current_confirmed_directory() {
        let f = connection_fixture();
        let env = &f.environment_id;
        let instance = "opencode-work";
        let path = r"C:\测试 工作\repo";
        let windows = crate::targets::DaemonCapabilities {
            windows_direct_chat: true,
            ..Default::default()
        };
        let mut connection = f.targets.connect_with_capabilities(env, windows).unwrap();
        let generation = connection.generation;
        f.targets.reconcile_instance_tool_catalog(
            env,
            generation,
            &[(instance.into(), "opencode".into())],
        );
        let probe = || {
            check_target_directory(
                State(f.state.clone()),
                Extension(browser_context()),
                AxumPath(env.clone()),
                browser_mutation_headers(None),
                "https://test.local/api/environments/env_bp/target/check"
                    .parse()
                    .unwrap(),
                Ok(Json(StrictJson(TargetCheckRequest {
                    instance_id: instance.into(),
                    directory: path.into(),
                    connection_generation: generation,
                }))),
            )
        };
        let answer = |request: crate::targets::TargetOutbound, canonical: &str| {
            let mut value: serde_json::Value = serde_json::from_str(&request.payload).unwrap();
            assert_eq!(value["directory"], path);
            value["type"] = json!("target_response");
            value["ok"] = json!(true);
            value["interactions"] = json!(["permission"]);
            value["supports_interrupt"] = json!(true);
            value["canonical_directory"] = json!(canonical);
            serde_json::from_value(value).unwrap()
        };
        let check = probe();
        tokio::pin!(check);
        let req = tokio::select! {
            result = &mut check => panic!("unexpected {}",result.status()),
            request = connection.outbound.recv() => request.unwrap(),
        };
        assert!(f.targets.complete(&connection.pending, answer(req, path)));
        let (status, body) = read_response_json(check.await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["target"]["windows_direct_chat"], true);
        assert_eq!(body["target"]["canonical_directory"], path);
        assert_eq!(body["target_capabilities"]["interactions"], json!([]));
        assert_eq!(body["target_capabilities"]["supports_interrupt"], false);

        let send = |body| {
            send_chat(
                State(f.state.clone()),
                Extension(browser_context()),
                browser_mutation_headers(None),
                "https://test.local/api/sessions".parse().unwrap(),
                Ok(Json(serde_json::from_value(body).unwrap())),
            )
        };
        let first = |dir: &str| {
            json!({
                "request_id":"req_windows_first_0001","environment_id":env,"instance_id":instance,
                "directory":dir,"canonical_directory":dir,"connection_generation":generation,
                "model":{"provider_id":"p","id":"m","variant":"default"},"text":"first",
            })
        };
        let mut session = serde_json::Value::Null;
        let follow = |id: &serde_json::Value, current| {
            json!({
                "request_id":"req_windows_next_0002","session_id":id,"connection_generation":current,"text":"continue",
            })
        };
        for create in [true, false] {
            let pending = send(if create {
                first(path)
            } else {
                follow(&session, generation)
            });
            tokio::pin!(pending);
            let submit: serde_json::Value = tokio::select! {
                response = &mut pending => panic!("unexpected {:?}",read_response_json(response).await),
                frame = connection.chat_outbound.recv() => serde_json::from_str(&frame.unwrap().payload).unwrap(),
            };
            assert_eq!(submit["directory"], path);
            assert_eq!(submit["allow_create_session"], create);
            if create {
                session = submit["session_id"].clone();
            }
            assert_eq!(submit["session_id"], session);
            let ack = json!({"type":"chat_ack","ok":true,"request_id":submit["request_id"],"environment_id":env,"session_id":session,"interactions":["permission"],"supports_interrupt":true});
            assert!(f.targets.complete_chat(
                &connection.chat_pending,
                serde_json::from_value(ack).unwrap()
            ));
            assert_eq!(pending.await.status(), StatusCode::ACCEPTED);
            let view =
                f.targets
                    .session_capabilities_view(env, generation, instance, session.as_str());
            assert!(view.interactions.is_empty());
            assert!(view.unconfirmed.is_empty());
            assert!(!view.supports_interrupt);
            assert!(!f.targets.supports_interrupt(env, generation, instance));
            assert!(
                f.targets
                    .interaction_capabilities(env, generation, instance)
                    .is_empty()
            );
        }
        let rejected = |mut body: serde_json::Value| {
            body["request_id"] = json!("req_windows_denied_0003");
            send(body)
        };
        assert_eq!(
            rejected(first(r"C:\elsewhere")).await.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let check = probe();
        tokio::pin!(check);
        let req = tokio::select! {
            result = &mut check => panic!("unexpected {}",result.status()),
            request = connection.outbound.recv() => request.unwrap(),
        };
        assert!(
            f.targets
                .complete(&connection.pending, answer(req, r"C:\other"))
        );
        assert_eq!(check.await.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            rejected(follow(&session, generation)).await.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(connection.chat_outbound.try_recv().is_err());
        // The response is buffered, but the waiter has not resumed yet.
        let late = probe();
        tokio::pin!(late);
        let req = tokio::select! {
            result = &mut late => panic!("unexpected {}",result.status()),
            request = connection.outbound.recv() => request.unwrap(),
        };
        assert!(f.targets.complete(&connection.pending, answer(req, path)));
        let replacement = f.targets.connect_with_capabilities(env, windows).unwrap();
        assert_eq!(late.await.status(), StatusCode::SERVICE_UNAVAILABLE);
        for (mut next, unprobed_status) in
            std::iter::once((replacement, StatusCode::UNPROCESSABLE_ENTITY)).chain(
                std::iter::once_with(|| (f.targets.connect(env).unwrap(), StatusCode::BAD_REQUEST)),
            )
        {
            assert_eq!(
                rejected(follow(&session, generation)).await.status(),
                StatusCode::CONFLICT
            );
            assert_eq!(
                rejected(follow(&session, next.generation)).await.status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
            let mut unprobed = first(path);
            unprobed["connection_generation"] = json!(next.generation);
            let status = rejected(unprobed).await.status();
            assert_eq!(status, unprobed_status);
            assert!(next.chat_outbound.try_recv().is_err());
        }
    }

    fn seed_bot_session_fixture(
        fixture: &ConnectionFixture,
        request_state: &str,
        attempt_id: &str,
        error: Option<&str>,
    ) {
        let bot_id = "bot_race";
        let snapshot = json!({
            "bot_id": bot_id,
            "version": 1,
            "environment_id": fixture.environment_id,
            "instance_id": "opencode-work",
            "directory": "/tmp/work",
            "canonical_directory": "/tmp/work",
            "connection_generation": fixture.generation,
            "provider_id": "litellm",
            "model_id": "glm--glm-5.4",
            "variant": "default",
            "prompt": "race prompt",
        });
        let conn = rusqlite::Connection::open(fixture._dir.path().join("connection.db")).unwrap();
        conn.execute(
            "INSERT INTO bots
                (id, account_id, name, environment_id, instance_id, directory,
                 canonical_directory, connection_generation, provider_id, model_id,
                 variant, prompt, status, version, deleted_at, created_at, updated_at)
             VALUES (?1, 1, 'race', ?2, 'opencode-work', '/tmp/work', '/tmp/work',
                     ?3, 'litellm', 'glm--glm-5.4', 'default', 'race prompt',
                     'enabled', 1, NULL, 1, 1)",
            rusqlite::params![
                bot_id,
                fixture.environment_id,
                i64::try_from(fixture.generation).unwrap()
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE chat_sessions SET bot_id = ?1, bot_snapshot = ?2 WHERE id = ?3",
            rusqlite::params![bot_id, snapshot.to_string(), fixture.session_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE chat_requests SET state = ?1, attempt_id = ?2, error = ?3
             WHERE request_id = ?4",
            rusqlite::params![request_state, attempt_id, error, fixture.request_id],
        )
        .unwrap();
    }

    fn update_bot_race_lifecycle(fixture: &ConnectionFixture, status: &str) {
        let conn = rusqlite::Connection::open(fixture._dir.path().join("connection.db")).unwrap();
        match status {
            "disabled" => {
                conn.execute(
                    "UPDATE bots SET status = 'disabled' WHERE id = 'bot_race'",
                    [],
                )
                .unwrap();
            }
            "deleted" => {
                conn.execute(
                    "UPDATE bots SET status = 'deleted', deleted_at = 1 WHERE id = 'bot_race'",
                    [],
                )
                .unwrap();
            }
            other => panic!("unexpected bot lifecycle status: {other}"),
        }
    }

    async fn assert_bot_race_uncertain(response: Response, expected_error: &str) {
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({"error": expected_error, "state": "uncertain"}));
    }

    #[tokio::test]
    async fn bot_lifecycle_race_during_stale_recovery_returns_uncertain_without_state_change() {
        for (status, error) in [("disabled", "bot_disabled"), ("deleted", "bot_deleted")] {
            let mut fixture = connection_fixture();
            seed_bot_session_fixture(&fixture, "submitting", "att_stale", None);
            let existing = fixture
                .state
                .store
                .find_chat_request_for_account(&fixture.request_id, 1)
                .unwrap()
                .unwrap();
            let (entered, release) = pause_control_before_write(&fixture.state.store);
            let state = fixture.state.clone();
            let generation = fixture.generation;
            let control = spawn_control(async move {
                respond_submitting_chat(
                    &state,
                    &browser_context(),
                    existing,
                    Some(generation),
                    None,
                )
                .await
            });
            arrive_at_control_barrier(entered).await;
            update_bot_race_lifecycle(&fixture, status);
            arrive_at_control_barrier(release).await;

            let response = control.await.unwrap();
            assert_bot_race_uncertain(response, error).await;
            assert!(fixture.connection.chat_outbound.try_recv().is_err());
            let current = fixture
                .state
                .store
                .find_chat_request_for_account(&fixture.request_id, 1)
                .unwrap()
                .unwrap();
            assert_eq!(current.state, "submitting");
            assert_eq!(current.attempt_id, "att_stale");
            assert_eq!(current.error, None);
        }
    }

    #[tokio::test]
    async fn bot_lifecycle_race_during_retry_claim_returns_uncertain_without_state_change() {
        for (status, error) in [("disabled", "bot_disabled"), ("deleted", "bot_deleted")] {
            let mut fixture = connection_fixture();
            fixture.connection = fixture
                .targets
                .connect_with_capabilities(
                    &fixture.environment_id,
                    crate::targets::DaemonCapabilities {
                        bot_prompt: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            fixture.generation = fixture.connection.generation;
            seed_bot_session_fixture(
                &fixture,
                "uncertain",
                "att_uncertain_before",
                Some("request_cancelled"),
            );
            let existing = fixture
                .state
                .store
                .find_chat_request_for_account(&fixture.request_id, 1)
                .unwrap()
                .unwrap();
            let (entered, release) = pause_control_before_write(&fixture.state.store);
            let state = fixture.state.clone();
            let generation = fixture.generation;
            let control = spawn_control(async move {
                resubmit_uncertain_chat(
                    &state,
                    &browser_context(),
                    existing,
                    Some(generation),
                    None,
                )
                .await
            });
            let probe = fixture.connection.outbound.recv().await.unwrap();
            let response = serde_json::from_value(json!({
                "type":"target_response","request_id":probe.request_id,"environment_id":fixture.environment_id,
                "action":"check_directory","ok":true,"supports_bot_prompt":true,
                "instance_id":"opencode-work","directory":"/tmp/work","canonical_directory":"/tmp/work",
                "models":[{"provider_id":"litellm","id":"glm--glm-5.4","name":"GLM","variants":["default"],"tools":true}]
            })).unwrap();
            assert!(
                fixture
                    .targets
                    .complete(&fixture.connection.pending, response)
            );
            arrive_at_control_barrier(entered).await;
            update_bot_race_lifecycle(&fixture, status);
            arrive_at_control_barrier(release).await;

            let response = control.await.unwrap();
            assert_bot_race_uncertain(response, error).await;
            assert!(fixture.connection.chat_outbound.try_recv().is_err());
            let current = fixture
                .state
                .store
                .find_chat_request_for_account(&fixture.request_id, 1)
                .unwrap()
                .unwrap();
            assert_eq!(current.state, "uncertain");
            assert_eq!(current.attempt_id, "att_uncertain_before");
            assert_eq!(current.error.as_deref(), Some("request_cancelled"));
        }
    }

    fn controlled_sink(
        block_flush: bool,
    ) -> (
        ControlledSink,
        Arc<Mutex<SinkState>>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let state = Arc::new(Mutex::new(SinkState {
            block_flush,
            pending: None,
            sent: Vec::new(),
            close_frames: Vec::new(),
            started: Some(started_tx),
            waker: None,
        }));
        (
            ControlledSink {
                state: Arc::clone(&state),
            },
            state,
            started_rx,
        )
    }

    #[test]
    fn interaction_claim_holds_generation_gate_until_cas_commit() {
        let fixture = connection_fixture();
        let pending = seed_permission(&fixture, fixture.generation, "per_gate");
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let worker_targets = Arc::clone(&fixture.targets);
        let worker_store = Arc::clone(&fixture.state.store);
        let worker_pending = pending.clone();
        let worker_entered = Arc::clone(&entered);
        let worker_release = Arc::clone(&release);
        let environment_id = fixture.environment_id.clone();
        let generation = fixture.generation;
        let worker = std::thread::spawn(move || {
            worker_targets.with_generation_current(&environment_id, generation, || {
                worker_entered.wait();
                worker_release.wait();
                matches!(
                    worker_store.claim_chat_interaction(&worker_pending, 1, "once", None, None, 20),
                    Ok(ClaimInteractionResult::Claimed(_, _))
                )
            })
        });
        entered.wait();
        let (replacement_tx, replacement_rx) = std::sync::mpsc::channel();
        let replacement_targets = Arc::clone(&fixture.targets);
        let replacement_environment = fixture.environment_id.clone();
        let replacer = std::thread::spawn(move || {
            let replacement = replacement_targets
                .connect(&replacement_environment)
                .unwrap();
            replacement_tx.send(replacement.generation).unwrap();
        });
        assert!(
            replacement_rx
                .recv_timeout(Duration::from_millis(80))
                .is_err(),
            "replacement must not invalidate a generation during its claim CAS"
        );
        release.wait();
        assert_eq!(worker.join().unwrap(), Some(true));
        let new_generation = replacement_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(new_generation > generation);
        replacer.join().unwrap();
        assert!(
            fixture
                .targets
                .with_generation_current(&fixture.environment_id, generation, || {
                    fixture
                        .state
                        .store
                        .claim_chat_interaction(&pending, 1, "reject", None, None, 21)
                })
                .is_none(),
            "an old generation must not enter the claim CAS after replacement"
        );
        let current = fixture
            .state
            .store
            .find_chat_interaction_for_account(&fixture.session_id, "permission:per_gate", 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "claimed");
        assert_eq!(current.decision.as_deref(), Some("once"));
    }

    #[tokio::test]
    async fn interaction_ack_timeout_persists_uncertain_and_broadcasts_resolution() {
        let mut fixture = connection_fixture();
        let targets = Arc::new(TargetBroker::with_interaction_timeout(
            Duration::from_millis(30),
            Arc::clone(&fixture.presence),
        ));
        let mut connection = targets.connect(&fixture.environment_id).unwrap();
        let generation = connection.generation;
        fixture.state.targets = Arc::clone(&targets);
        let pending = seed_permission(&fixture, generation, "per_dispatch_timeout");
        let ClaimInteractionResult::Claimed(claimed, _) = fixture
            .state
            .store
            .claim_chat_interaction(&pending, 1, "once", None, None, 20)
            .unwrap()
        else {
            panic!("permission must be claimed before dispatch")
        };
        let mut broadcasts = fixture.state.chat_events.subscribe();
        let reply = ChatInteractionReply {
            message_type: clowder_protocol::CHAT_INTERACTION_REPLY_TYPE.into(),
            interaction_id: claimed.interaction_id.clone(),
            request_id: claimed.request_id.clone(),
            session_id: claimed.session_id.clone(),
            environment_id: claimed.environment_id.clone(),
            expected_system_account: "alice".into(),
            kind: InteractionKind::Permission,
            decision: InteractionDecision::Once,
            answer: None,
            message: None,
        };
        let dispatch = tokio::spawn(dispatch_interaction_reply(
            fixture.state.clone(),
            1,
            claimed.clone(),
            reply,
        ));
        let outbound = connection.interaction_outbound.recv().await.unwrap();
        assert!(outbound.payload.contains("chat_interaction_reply"));
        tokio::time::timeout(Duration::from_secs(1), dispatch)
            .await
            .expect("dispatch must settle after its injected ACK timeout")
            .unwrap();
        let current = fixture
            .state
            .store
            .find_chat_interaction_for_account(
                &fixture.session_id,
                "permission:per_dispatch_timeout",
                1,
            )
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "uncertain");
        assert_eq!(current.outcome.as_deref(), Some("timeout"));
        let broadcast = tokio::time::timeout(Duration::from_secs(1), broadcasts.recv())
            .await
            .expect("resolution broadcast")
            .unwrap();
        assert_eq!(broadcast.kind, "interaction_resolved");
        assert!(broadcast.payload.contains("\"state\":\"uncertain\""));
        assert!(broadcast.payload.contains("\"outcome\":\"timeout\""));

        fixture
            .state
            .store
            .append_chat_event(NewChatEvent {
                session_id: fixture.session_id.clone(),
                request_id: fixture.request_id.clone(),
                daemon_seq: None,
                event_id: None,
                kind: "terminal".into(),
                payload: json!({"kind":"terminal","status":"succeeded"}).to_string(),
                interaction: None,
                expire_interactions: true,
                now: 30,
            })
            .unwrap();
        let expired = fixture
            .state
            .store
            .find_chat_interaction_for_account(
                &fixture.session_id,
                "permission:per_dispatch_timeout",
                1,
            )
            .unwrap()
            .unwrap();
        assert_eq!(expired.state, "expired");
        assert_eq!(expired.outcome.as_deref(), Some("expired"));
    }

    #[tokio::test]
    async fn target_waiter_cancel_under_pending_write_keeps_chat_terminal_and_generation() {
        let fixture = connection_fixture();
        let environment_id = fixture.environment_id.clone();
        let generation = fixture.generation;
        let session_id = fixture.session_id.clone();
        let request_id = fixture.request_id.clone();
        let (sink, sink_state, started_rx) = controlled_sink(true);
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let stream = TestStream { rx: incoming_rx };
        let connection = fixture.connection;
        let connection_task = tokio::spawn(run_daemon_connection(
            sink,
            stream,
            DaemonConnectionWiring {
                state: fixture.state.clone(),
                environment_id: environment_id.clone(),
                system_account: "alice".into(),
                generation,
                target_outbound: connection.outbound,
                target_cancel_outbound: connection.target_cancel_outbound,
                target_pending: connection.pending,
                chat_outbound: connection.chat_outbound,
                chat_pending: connection.chat_pending,
                interaction_outbound: connection.interaction_outbound,
                interaction_pending: connection.interaction_pending,
                stop_outbound: connection.stop_outbound,
                stop_pending: connection.stop_pending,
                file_outbound: connection.file_outbound,
                file_pending: connection.file_pending,
                git_outbound: connection.git_outbound,
                git_pending: connection.git_pending,
                delegation_submit_outbound: connection.delegation_submit_outbound,
                delegation_submit_pending: connection.delegation_submit_pending,
                delegation_cancel_outbound: connection.delegation_cancel_outbound,
                delegation_cancel_pending: connection.delegation_cancel_pending,
                target_invalidated: connection.invalidated,
                write_timeout: Duration::from_secs(2),
                recovery: Default::default(),
                delegation_sync_round: None,
            },
        ));

        let request_targets = Arc::clone(&fixture.targets);
        let env_for_request = environment_id.clone();
        let target_waiter = tokio::spawn(async move {
            request_targets
                .request_instances(&env_for_request, "alice")
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), started_rx)
            .await
            .expect("target write must start")
            .expect("started signal");
        // The target_request frame is now buffered in a Pending WSS write.
        assert!(sink_state.lock().unwrap().pending.is_some());
        target_waiter.abort();
        let _ = target_waiter.await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !connection_task.is_finished(),
            "browser cancel must not abort a started target_request write"
        );
        assert!(
            fixture
                .targets
                .is_generation_current(&environment_id, generation)
        );

        // Chat terminal for the independent active request must still be read
        // and persisted while the outbound write remains Pending.
        let event = ChatEventFrame {
            message_type: CHAT_EVENT_TYPE.to_owned(),
            request_id: request_id.clone(),
            environment_id: environment_id.clone(),
            session_id: session_id.clone(),
            event_id: None,
            daemon_seq: None,
            event: ChatEventData::Terminal {
                status: "succeeded".to_owned(),
                error: None,
            },
        };
        incoming_tx
            .send(Ok(Message::Text(
                serde_json::to_string(&event).unwrap().into(),
            )))
            .unwrap();
        let mut persisted = false;
        for _ in 0..100 {
            let events = fixture
                .state
                .store
                .chat_session_detail(&session_id, 1)
                .unwrap()
                .unwrap()
                .events;
            if events.iter().any(|item| {
                item.request_id == request_id
                    && item.kind == "terminal"
                    && item.payload.contains("\"succeeded\"")
            }) {
                persisted = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            persisted,
            "active chat terminal must persist during pending target write"
        );
        assert!(
            fixture
                .targets
                .is_generation_current(&environment_id, generation)
        );
        let current = fixture
            .state
            .store
            .find_chat_request_for_account(&request_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(current.state, "accepted");

        // Resume transport: the started target frame is delivered once and the
        // connection remains reusable without a new generation.
        {
            let mut state = sink_state.lock().unwrap();
            state.block_flush = false;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
        }
        let mut sent_target = false;
        for _ in 0..100 {
            let target_frame_count = {
                let state = sink_state.lock().unwrap();
                state
                    .sent
                    .iter()
                    .filter(|frame| frame.contains(TARGET_REQUEST_TYPE))
                    .count()
            };
            if target_frame_count == 1 {
                sent_target = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            sent_target,
            "started target_request must be sent once after resume"
        );
        assert!(
            sink_state
                .lock()
                .unwrap()
                .sent
                .iter()
                .all(|frame| !frame.contains(CHAT_SUBMIT_TYPE)),
            "cross-type cancellation must not dispatch duplicate chat work"
        );
        assert!(
            fixture
                .targets
                .is_generation_current(&environment_id, generation)
        );

        let _ = incoming_tx.send(Ok(Message::Close(None)));
        tokio::time::timeout(Duration::from_secs(1), connection_task)
            .await
            .expect("connection loop must stop after close")
            .unwrap();
    }

    #[tokio::test]
    async fn transport_write_timeout_closes_connection_and_cancels_waiters() {
        let fixture = connection_fixture();
        let environment_id = fixture.environment_id.clone();
        let generation = fixture.generation;
        let (sink, sink_state, started_rx) = controlled_sink(true);
        let (_incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let stream = TestStream { rx: incoming_rx };
        let connection = fixture.connection;
        let connection_task = tokio::spawn(run_daemon_connection(
            sink,
            stream,
            DaemonConnectionWiring {
                state: fixture.state.clone(),
                environment_id: environment_id.clone(),
                system_account: "alice".into(),
                generation,
                target_outbound: connection.outbound,
                target_cancel_outbound: connection.target_cancel_outbound,
                target_pending: connection.pending,
                chat_outbound: connection.chat_outbound,
                chat_pending: connection.chat_pending,
                interaction_outbound: connection.interaction_outbound,
                interaction_pending: connection.interaction_pending,
                stop_outbound: connection.stop_outbound,
                stop_pending: connection.stop_pending,
                file_outbound: connection.file_outbound,
                file_pending: connection.file_pending,
                git_outbound: connection.git_outbound,
                git_pending: connection.git_pending,
                delegation_submit_outbound: connection.delegation_submit_outbound,
                delegation_submit_pending: connection.delegation_submit_pending,
                delegation_cancel_outbound: connection.delegation_cancel_outbound,
                delegation_cancel_pending: connection.delegation_cancel_pending,
                target_invalidated: connection.invalidated,
                write_timeout: Duration::from_millis(80),
                recovery: Default::default(),
                delegation_sync_round: None,
            },
        ));
        let request_targets = Arc::clone(&fixture.targets);
        let env_for_request = environment_id.clone();
        let target_waiter = tokio::spawn(async move {
            request_targets
                .request_instances(&env_for_request, "alice")
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), started_rx)
            .await
            .expect("target write must start")
            .expect("started signal");
        tokio::time::timeout(Duration::from_secs(1), connection_task)
            .await
            .expect("backpressured write must hit bounded deadline")
            .unwrap();
        assert!(
            !fixture
                .targets
                .is_generation_current(&environment_id, generation)
        );
        assert!(
            fixture
                .presence
                .current_generation(&environment_id)
                .is_none()
        );
        assert_eq!(
            target_waiter.await.unwrap().unwrap_err(),
            TargetError::Unavailable
        );
        assert!(sink_state.lock().unwrap().sent.is_empty());
    }

    #[tokio::test]
    async fn stop_ack_timeout_returns_accepted_and_keeps_marker() {
        let mut fixture = connection_fixture();
        let targets = Arc::new(TargetBroker::with_interaction_timeout(
            Duration::from_millis(30),
            Arc::clone(&fixture.presence),
        ));
        let mut connection = targets.connect(&fixture.environment_id).unwrap();
        let generation = connection.generation;
        fixture.state.targets = Arc::clone(&targets);
        targets.set_interrupt_capability(
            &fixture.environment_id,
            generation,
            "opencode-work",
            true,
        );
        let context = AuthContext {
            account_id: 1,
            username: "alice".into(),
            method: AuthMethod::Browser(BrowserAuth {
                transport: Transport::Https,
                session_id: 1,
                csrf_token: "csrf".into(),
            }),
        };
        let mut headers = HeaderMap::new();
        headers.insert("origin", HeaderValue::from_static("https://test.local"));
        headers.insert("x-csrf-token", HeaderValue::from_static("csrf"));
        let uri: Uri = format!(
            "https://test.local/api/sessions/{}/stop",
            fixture.session_id
        )
        .parse()
        .unwrap();
        let response = stop_chat(
            State(fixture.state.clone()),
            Extension(context.clone()),
            AxumPath(fixture.session_id.clone()),
            headers.clone(),
            uri.clone(),
            Ok(Json(StopChatPayload {
                connection_generation: generation,
            })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let outbound = connection
            .stop_outbound
            .recv()
            .await
            .expect("stop frame queued before HTTP timeout");
        assert!(outbound.payload.contains(CHAT_STOP_TYPE));
        assert!(outbound.payload.contains(&fixture.request_id));
        let detail = fixture
            .state
            .store
            .chat_session_detail(&fixture.session_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail.active_request_id.as_deref(),
            Some(fixture.request_id.as_str())
        );
        assert!(detail.stop_pending);
        assert!(
            detail
                .events
                .iter()
                .any(|event| event.kind == "stop_requested")
        );
        assert!(detail.events.iter().all(|event| event.kind != "terminal"));

        // An already pending marker is idempotent and does not queue a duplicate
        // frame; the queued frame above remains owned by the connection loop.
        let repeated = stop_chat(
            State(fixture.state.clone()),
            Extension(context),
            AxumPath(fixture.session_id.clone()),
            headers,
            uri,
            Ok(Json(StopChatPayload {
                connection_generation: generation,
            })),
        )
        .await;
        assert_eq!(repeated.status(), StatusCode::ACCEPTED);
        assert!(connection.stop_outbound.try_recv().is_err());
    }

    #[tokio::test]
    async fn cancelled_stop_waiter_still_delivers_outbound_frame() {
        let mut fixture = connection_fixture();
        let generation = fixture.generation;
        let environment_id = fixture.environment_id.clone();
        let request_id = fixture.request_id.clone();
        fixture.targets.set_interrupt_capability(
            &environment_id,
            generation,
            "opencode-work",
            true,
        );
        let stop = ChatStop {
            message_type: CHAT_STOP_TYPE.into(),
            request_id,
            session_id: fixture.session_id.clone(),
            environment_id: environment_id.clone(),
            connection_generation: generation,
            expected_system_account: "alice".into(),
        };
        let waiter = tokio::spawn({
            let targets = Arc::clone(&fixture.targets);
            let stop = stop.clone();
            async move { targets.stop_chat(generation, "alice", stop).await }
        });
        let mut invalidated = fixture.connection.invalidated.clone();
        let outbound = fixture
            .connection
            .stop_outbound
            .recv()
            .await
            .expect("stop frame queued");
        waiter.abort();
        let _ = waiter.await;
        let mut sent = false;
        let delivery = deliver_stop_outbound(
            &fixture.targets,
            &environment_id,
            generation,
            &mut invalidated,
            async {
                sent = true;
                Ok::<(), ()>(())
            },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::Sent));
        assert!(
            sent,
            "cancelled HTTP waiter must not discard queued stop frame"
        );
        assert!(outbound.payload.contains(CHAT_STOP_TYPE));
    }

    fn reference_request(
        fixture: &ConnectionFixture,
        request_id: &str,
        generation: u64,
    ) -> ChatRequestRecord {
        let reference = clowder_protocol::ChatReference {
            kind: clowder_protocol::ReferenceKind::File,
            path: "note.txt".into(),
            digest: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            binding: clowder_protocol::FileSessionBinding {
                account: "alice".into(),
                session_id: fixture.session_id.clone(),
                environment_id: fixture.environment_id.clone(),
                instance_id: "opencode-work".into(),
                system_account: "alice".into(),
                connection_generation: generation,
                root: "/tmp/work".into(),
            },
            diff_scope: None,
            baseline: None,
        };
        let (_, references_json) =
            clowder_protocol::canonical_chat_references(&[reference]).unwrap();
        let session = ChatSessionRecord {
            id: fixture.session_id.clone(),
            account_id: 1,
            environment_id: fixture.environment_id.clone(),
            instance_id: "opencode-work".into(),
            directory: "/tmp/work".into(),
            canonical_directory: "/tmp/work".into(),
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            created_at: 1,
            updated_at: 1,
            device_name: "laptop".into(),
            system_account: "alice".into(),
            first_message: None,
            needs_verification: false,
            verification_reason: None,
            continuation_unavailable_reason: None,
            bot_id: None,
            bot_snapshot: None,
        };
        let request = ChatRequestRecord {
            request_id: request_id.into(),
            session_id: fixture.session_id.clone(),
            account_id: 1,
            environment_id: fixture.environment_id.clone(),
            instance_id: "opencode-work".into(),
            directory: "/tmp/work".into(),
            canonical_directory: "/tmp/work".into(),
            provider_id: "litellm".into(),
            model_id: "glm--glm-5.4".into(),
            variant: "default".into(),
            text: "reference dispatch".into(),
            references_json,
            state: "submitting".into(),
            error: None,
            attempt_id: format!("att_{request_id}"),
            created_at: 2,
            updated_at: 2,
        };
        match fixture
            .state
            .store
            .start_chat_request(&session, &request, false, None, None)
            .unwrap()
        {
            crate::db::StartChatRequestResult::Created(record) => record,
            other => panic!("unexpected start result: {other:?}"),
        }
    }

    fn chat_reference_dispatch_context() -> AuthContext {
        AuthContext {
            account_id: 1,
            username: "alice".into(),
            method: AuthMethod::Browser(BrowserAuth {
                transport: Transport::Https,
                session_id: 1,
                csrf_token: "csrf".into(),
            }),
        }
    }

    async fn response_status_and_json(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn interaction_http_rejects_duplicate_keys_before_session_lookup() {
        let fixture = connection_fixture();
        let mut headers = HeaderMap::new();
        headers.insert("origin", HeaderValue::from_static("https://test.local"));
        headers.insert("x-csrf-token", HeaderValue::from_static("csrf"));
        for (body, expected) in [
            (
                r#"{"decision":"answer","answer":{"a":"a","b":"a"}}"#,
                StatusCode::NOT_FOUND,
            ),
            (
                r#"{"decision":"answer","answer":{"a":"a","\u0061":"b"}}"#,
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = reply_chat_interaction(
                State(fixture.state.clone()),
                Extension(chat_reference_dispatch_context()),
                AxumPath(("missing".to_owned(), "missing".to_owned())),
                headers.clone(),
                "https://test.local/api/sessions/missing/interactions/missing/reply"
                    .parse()
                    .unwrap(),
                Json::from_bytes(body.as_bytes()),
            )
            .await;
            let (status, json) = response_status_and_json(response).await;
            assert_eq!(status, expected, "{json}");
            if status == StatusCode::BAD_REQUEST {
                assert_eq!(json["error"], "invalid_request");
            }
        }
    }

    #[tokio::test]
    async fn chat_reference_dispatch_old_daemon_unsupported_fails_new_request_only() {
        let fixture = connection_fixture();
        let context = chat_reference_dispatch_context();
        let generation = fixture.generation;

        let new_request = reference_request(&fixture, "req_cap_new_old_0001", generation);
        let (status, body) = response_status_and_json(
            dispatch_chat_request_inner(
                &fixture.state,
                &context,
                &new_request,
                generation,
                false,
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            json!({"error": "tool_unavailable", "state": "failed"})
        );
        let row = fixture
            .state
            .store
            .find_chat_request_for_account("req_cap_new_old_0001", 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "failed");
        assert_eq!(row.error.as_deref(), Some("tool_unavailable"));

        let retry_request = reference_request(&fixture, "req_cap_retry_old_01", generation);
        let (status, body) = response_status_and_json(
            dispatch_chat_request_inner(
                &fixture.state,
                &context,
                &retry_request,
                generation,
                true,
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            json!({"error": "tool_unavailable", "state": "uncertain"})
        );
        let row = fixture
            .state
            .store
            .find_chat_request_for_account("req_cap_retry_old_01", 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "uncertain");
        assert_eq!(row.error.as_deref(), Some("tool_unavailable"));
    }

    #[tokio::test]
    async fn chat_reference_dispatch_disconnect_and_generation_change_stay_uncertain() {
        let fixture = connection_fixture();
        let context = chat_reference_dispatch_context();
        let generation = fixture.generation;

        // Generation replacement racing with a stranded new request must not
        // become a permanent failed/tool_unavailable row.
        let mismatch_request = reference_request(&fixture, "req_cap_mismatch_01", generation);
        let (status, body) = response_status_and_json(
            dispatch_chat_request_inner(
                &fixture.state,
                &context,
                &mismatch_request,
                generation + 1,
                false,
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            json!({"error": "target_generation_mismatch", "state": "uncertain"})
        );
        let row = fixture
            .state
            .store
            .find_chat_request_for_account("req_cap_mismatch_01", 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "uncertain");
        assert_eq!(row.error.as_deref(), Some("target_generation_mismatch"));

        // Offline connection (including an uncertain replay) maps to uncertain
        // target_unavailable, never failed/tool_unavailable.
        fixture
            .targets
            .release_connection(&fixture.environment_id, generation);
        let offline_request = reference_request(&fixture, "req_cap_offline_001", generation);
        let (status, body) = response_status_and_json(
            dispatch_chat_request_inner(
                &fixture.state,
                &context,
                &offline_request,
                generation,
                true,
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            json!({"error": "target_unavailable", "state": "uncertain"})
        );
        let row = fixture
            .state
            .store
            .find_chat_request_for_account("req_cap_offline_001", 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "uncertain");
        assert_eq!(row.error.as_deref(), Some("target_unavailable"));
    }

    fn seed_sync_delegation(
        fixture: &ConnectionFixture,
        id: &str,
        child_request_id: &str,
        child_session_id: &str,
        generation: u64,
    ) {
        let parent_session_id = "ses_sync_parent_0123456789ab";
        {
            let conn =
                rusqlite::Connection::open(fixture._dir.path().join("connection.db")).unwrap();
            conn.execute(
                "INSERT OR IGNORE INTO chat_sessions
                    (id, account_id, environment_id, instance_id, directory,
                     canonical_directory, provider_id, model_id, variant,
                     created_at, updated_at, bot_id, bot_snapshot)
                 VALUES (?1, 1, ?2, 'opencode-work', '/tmp/work', '/tmp/work',
                         'litellm', 'glm--glm-5.4', 'default', 1, 1, NULL, NULL)",
                rusqlite::params![parent_session_id, &fixture.environment_id],
            )
            .unwrap();
        }
        fixture
            .state
            .store
            .create_delegation(
                crate::delegation_db::NewDelegation {
                    id,
                    account_id: 1,
                    parent_session_id,
                    caller_kind: clowder_protocol::DelegationPrincipalKind::ParentSession,
                    caller_id: parent_session_id,
                    parent_environment_id: Some(&fixture.environment_id),
                    request_key: &format!("sync-key-{id}"),
                    fingerprint: &"f".repeat(64),
                    target_environment_id: &fixture.environment_id,
                    target_instance_id: "opencode-work",
                    target_system_account: "alice",
                    target_directory: "/tmp/work",
                    target_canonical_directory: "/tmp/work",
                    target_provider_id: "litellm",
                    target_model_id: "glm--glm-5.4",
                    target_variant: "default",
                    task_text: "sync recovery unit task",
                    references_json: "[]",
                    child_request_id,
                    reserved_child_session_id: child_session_id,
                    target_connection_generation: generation,
                },
                None,
                1,
            )
            .unwrap();
        fixture
            .state
            .store
            .confirm_delegation_child_session(id, child_request_id, child_session_id, generation, 2)
            .unwrap();
    }

    fn sync_done_for(
        fixture: &ConnectionFixture,
        generation: u64,
        delegation_id: &str,
        state: clowder_protocol::DelegationSyncState,
        reason: Option<clowder_protocol::DelegationVerificationReason>,
        supports_delegation: bool,
    ) -> DelegationSyncDone {
        DelegationSyncDone {
            message_type: clowder_protocol::DELEGATION_SYNC_DONE_TYPE.into(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: generation,
            expected_system_account: "alice".into(),
            delegations: vec![clowder_protocol::DelegationSyncStatus {
                receipt: None,
                delegation_id: delegation_id.into(),
                sync_state: state,
                reason,
                authoritative_state: None,
                child_confirmed: true,
                supports_delegation,
            }],
        }
    }

    #[test]
    fn delegation_sync_timeout_injection_and_late_done_no_regression() {
        let fixture = connection_fixture();
        let old_generation = fixture.generation;
        let id = "dlg_sync_timeout_0123456789";
        seed_sync_delegation(
            &fixture,
            id,
            "creq_sync_timeout_0123456789",
            "ses_sync_timeout_0123456789",
            old_generation,
        );
        // Future generation G3 > G2 must stay untouched by a G2 round timeout.
        let future_id = "dlg_sync_future_0123456789a";
        let future_generation = old_generation + 2;
        seed_sync_delegation(
            &fixture,
            future_id,
            "creq_sync_future_0123456789a",
            "ses_sync_future_0123456789ab",
            future_generation,
        );
        // A row already uncertain(target_disconnected) keeps its more specific
        // reason and does not append a second verification event.
        let disconnected_id = "dlg_sync_disconn_0123456789";
        seed_sync_delegation(
            &fixture,
            disconnected_id,
            "creq_sync_disconn_0123456789",
            "ses_sync_disconn_0123456789a",
            old_generation,
        );
        fixture
            .state
            .store
            .mark_delegation_lifecycle_uncertain(disconnected_id, "target_disconnected", 3)
            .unwrap();
        // Reconnect to a newer generation G2 = G1 + 1 while the expected rows
        // still carry the old generation G1.
        let next = fixture
            .targets
            .connect(&fixture.environment_id)
            .expect("reconnected generation");
        let generation = next.generation;
        assert_eq!(generation, old_generation + 1);
        let timeout = Duration::from_millis(20);
        let cursors = fixture
            .state
            .store
            .delegation_sync_expected_cursors(&fixture.environment_id)
            .unwrap();
        assert_eq!(cursors.len(), 3);
        let oversized = vec![cursors[0].clone(); clowder_protocol::MAX_DELEGATION_SYNC_CURSORS + 1];
        assert!(
            crate::delegation::DelegationSyncRound::new(
                fixture.environment_id.clone(),
                generation,
                oversized,
                timeout,
            )
            .is_none()
        );
        let mut round = crate::delegation::DelegationSyncRound::new(
            fixture.environment_id.clone(),
            generation,
            cursors,
            timeout,
        )
        .unwrap();
        assert!(clowder_protocol::is_valid_delegation_id(&round.round_id));
        assert!(!round.round_id.starts_with("sync-"));
        assert!(!round.final_request_sent);
        assert!(
            !round.is_timed_out_at(tokio::time::Instant::now()),
            "short injected timeout must not fire immediately"
        );
        assert!(round.is_timed_out_at(tokio::time::Instant::now() + Duration::from_millis(30)));
        let production_timeout = crate::delegation::delegation_sync_wait_timeout();
        assert_eq!(
            production_timeout,
            Duration::from_secs(
                clowder_protocol::DEFAULT_SYNC_WAIT_TIMEOUT_SECS
                    .min(clowder_protocol::MAX_SYNC_WAIT_TIMEOUT_SECS)
            )
        );
        assert_eq!(production_timeout, Duration::from_secs(30));
        assert!(production_timeout <= Duration::from_secs(60));
        round.mark_final_request_sent();
        let mut round = Some(round);
        crate::delegation::handle_delegation_sync_timeout(
            &fixture.state,
            &fixture.environment_id,
            generation,
            &mut round,
        );
        assert!(round.as_ref().is_some_and(|value| !value.is_active()));
        let row = fixture
            .state
            .store
            .find_delegation_for_account(id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, clowder_protocol::DelegationState::Uncertain);
        assert_eq!(row.uncertain_reason.as_deref(), Some("sync_wait_timeout"));
        assert!(row.needs_verification);
        assert_eq!(
            row.target_connection_generation, old_generation,
            "timeout convergence must not advance the generation fence"
        );
        let future_row = fixture
            .state
            .store
            .find_delegation_for_account(future_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(future_row.state, clowder_protocol::DelegationState::Running);
        assert_eq!(future_row.target_connection_generation, future_generation);
        let disconnected_row = fixture
            .state
            .store
            .find_delegation_for_account(disconnected_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            disconnected_row.uncertain_reason.as_deref(),
            Some("target_disconnected")
        );
        assert_eq!(
            disconnected_row.target_connection_generation,
            old_generation
        );
        let conn = rusqlite::Connection::open(fixture._dir.path().join("connection.db")).unwrap();
        let verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(verification, 1);
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        let object = payload.as_object().unwrap();
        assert_eq!(object.len(), 3, "payload={payload}");
        assert_eq!(payload["kind"], json!("verification_required"));
        assert_eq!(payload["dimension"], json!("lifecycle"));
        assert_eq!(payload["reason"], json!("sync_wait_timeout"));
        let future_verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [future_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(future_verification, 0);
        let disconnected_verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [disconnected_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(disconnected_verification, 1);

        // Late done after timeout is rejected by the invalidated round with zero effect.
        let late = sync_done_for(
            &fixture,
            generation,
            id,
            clowder_protocol::DelegationSyncState::NeedsVerification,
            Some(clowder_protocol::DelegationVerificationReason::DaemonRestarted),
            true,
        );
        crate::delegation::handle_delegation_sync_done(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            generation,
            &mut round,
            late,
        );
        let row = fixture
            .state
            .store
            .find_delegation_for_account(id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.uncertain_reason.as_deref(), Some("sync_wait_timeout"));
        assert_eq!(row.target_connection_generation, old_generation);
        let verification_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(verification_after, 1);
        let _keep = next;
    }

    #[test]
    fn delegation_sync_done_capability_merges_duplicates_per_instance_fail_closed() {
        let fixture = connection_fixture();
        let generation = fixture.generation;
        let id_a = "dlg_sync_capa_0123456789ab";
        let id_b = "dlg_sync_capb_0123456789ab";
        seed_sync_delegation(
            &fixture,
            id_a,
            "creq_sync_capa_0123456789ab",
            "ses_sync_capa_0123456789ab",
            generation,
        );
        seed_sync_delegation(
            &fixture,
            id_b,
            "creq_sync_capb_0123456789ab",
            "ses_sync_capb_0123456789ab",
            generation,
        );
        let make_done =
            |generation: u64, first_id: &str, first_supports: bool| DelegationSyncDone {
                message_type: clowder_protocol::DELEGATION_SYNC_DONE_TYPE.into(),
                environment_id: fixture.environment_id.clone(),
                connection_generation: generation,
                expected_system_account: "alice".into(),
                delegations: vec![
                    clowder_protocol::DelegationSyncStatus {
                        receipt: None,
                        delegation_id: first_id.into(),
                        sync_state: clowder_protocol::DelegationSyncState::NeedsVerification,
                        reason: Some(
                            clowder_protocol::DelegationVerificationReason::HistoryIncomplete,
                        ),
                        authoritative_state: None,
                        child_confirmed: true,
                        supports_delegation: first_supports,
                    },
                    clowder_protocol::DelegationSyncStatus {
                        receipt: None,
                        delegation_id: if first_id == id_a { id_b } else { id_a }.into(),
                        sync_state: clowder_protocol::DelegationSyncState::NeedsVerification,
                        reason: Some(
                            clowder_protocol::DelegationVerificationReason::HistoryIncomplete,
                        ),
                        authoritative_state: None,
                        child_confirmed: true,
                        supports_delegation: !first_supports,
                    },
                ],
            };
        let expected = fixture
            .state
            .store
            .delegation_sync_expected_cursors(&fixture.environment_id)
            .unwrap();
        assert_eq!(expected.len(), 2);
        let mut round = Some(
            crate::delegation::DelegationSyncRound::new(
                fixture.environment_id.clone(),
                generation,
                expected,
                Duration::from_secs(30),
            )
            .unwrap(),
        );
        round.as_mut().unwrap().mark_final_request_sent();
        crate::delegation::handle_delegation_sync_done(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            generation,
            &mut round,
            // false before true: fail-closed merge must still yield false.
            make_done(generation, id_a, false),
        );
        assert_eq!(
            fixture.targets.delegation_capability(
                &fixture.environment_id,
                generation,
                "opencode-work"
            ),
            Some(false)
        );
        for id in [id_a, id_b] {
            let row = fixture
                .state
                .store
                .find_delegation_for_account(id, 1)
                .unwrap()
                .unwrap();
            assert_eq!(row.state, clowder_protocol::DelegationState::Uncertain);
            assert_eq!(row.uncertain_reason.as_deref(), Some("history_incomplete"));
        }

        let next = fixture
            .targets
            .connect(&fixture.environment_id)
            .expect("reconnected generation");
        let generation = next.generation;
        let expected = fixture
            .state
            .store
            .delegation_sync_expected_cursors(&fixture.environment_id)
            .unwrap();
        assert_eq!(expected.len(), 2);
        let mut round = Some(
            crate::delegation::DelegationSyncRound::new(
                fixture.environment_id.clone(),
                generation,
                expected,
                Duration::from_secs(30),
            )
            .unwrap(),
        );
        round.as_mut().unwrap().mark_final_request_sent();
        crate::delegation::handle_delegation_sync_done(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            generation,
            &mut round,
            make_done(generation, id_b, true),
        );
        assert_eq!(
            fixture.targets.delegation_capability(
                &fixture.environment_id,
                generation,
                "opencode-work"
            ),
            Some(false)
        );
        let conn = rusqlite::Connection::open(fixture._dir.path().join("connection.db")).unwrap();
        for id in [id_a, id_b] {
            let row = fixture
                .state
                .store
                .find_delegation_for_account(id, 1)
                .unwrap()
                .unwrap();
            assert_eq!(row.uncertain_reason.as_deref(), Some("history_incomplete"));
            assert_eq!(row.target_connection_generation, generation);
            let verification: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM delegation_events
                     WHERE delegation_id = ?1 AND kind = 'verification_required'",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(verification, 1, "id={id}");
        }
        let _keep = next;
    }

    #[test]
    fn delegation_sync_done_exact_round_generation_and_batch_guard() {
        let fixture = connection_fixture();
        let id = "dlg_sync_round_0123456789ab";
        let child_req = "creq_sync_round_0123456789ab";
        let child_sess = "ses_sync_round_0123456789ab";
        seed_sync_delegation(&fixture, id, child_req, child_sess, fixture.generation);
        let expected = fixture
            .state
            .store
            .delegation_sync_expected_cursors(&fixture.environment_id)
            .unwrap();
        let make_round = |request_final_sent: bool| {
            let mut value = crate::delegation::DelegationSyncRound::new(
                fixture.environment_id.clone(),
                fixture.generation,
                expected.clone(),
                Duration::from_secs(30),
            )
            .unwrap();
            if request_final_sent {
                value.mark_final_request_sent();
            }
            Some(value)
        };

        // Empty/short/extra done and final-before-done are rejected with zero DB effect.
        for (round_mut, done_modifier) in [
            (make_round(true), 0u8),
            (make_round(true), 1u8),
            (make_round(true), 2u8),
            (make_round(false), 3u8),
        ] {
            let mut round = round_mut;
            let mut done = sync_done_for(
                &fixture,
                fixture.generation,
                id,
                clowder_protocol::DelegationSyncState::NeedsVerification,
                Some(clowder_protocol::DelegationVerificationReason::DaemonRestarted),
                true,
            );
            match done_modifier {
                0 => done.delegations.clear(),
                1 => {
                    done.delegations = vec![clowder_protocol::DelegationSyncStatus {
                        receipt: None,
                        delegation_id: "dlg_sync_extra_0123456789ab".into(),
                        sync_state: clowder_protocol::DelegationSyncState::NeedsVerification,
                        reason: Some(
                            clowder_protocol::DelegationVerificationReason::DaemonRestarted,
                        ),
                        authoritative_state: None,
                        child_confirmed: true,
                        supports_delegation: true,
                    }];
                }
                2 => {
                    done.delegations
                        .push(clowder_protocol::DelegationSyncStatus {
                            receipt: None,
                            delegation_id: "dlg_sync_extra2_0123456789a".into(),
                            sync_state: clowder_protocol::DelegationSyncState::NeedsVerification,
                            reason: Some(
                                clowder_protocol::DelegationVerificationReason::DaemonRestarted,
                            ),
                            authoritative_state: None,
                            child_confirmed: true,
                            supports_delegation: true,
                        });
                }
                _ => {}
            }
            crate::delegation::handle_delegation_sync_done(
                &fixture.state,
                &fixture.environment_id,
                "alice",
                fixture.generation,
                &mut round,
                done,
            );
            assert!(round.as_ref().is_some_and(|value| !value.is_active()));
            let row = fixture
                .state
                .store
                .find_delegation_for_account(id, 1)
                .unwrap()
                .unwrap();
            assert_eq!(row.state, clowder_protocol::DelegationState::Running);
            assert_eq!(row.target_connection_generation, fixture.generation);
        }

        // Old-generation done frame is zero side effect and does not invalidate
        // the current round.
        let mut round = make_round(true);
        let mut old_done = sync_done_for(
            &fixture,
            fixture.generation.saturating_sub(1),
            id,
            clowder_protocol::DelegationSyncState::NeedsVerification,
            Some(clowder_protocol::DelegationVerificationReason::DaemonRestarted),
            true,
        );
        // Keep expected fields valid except connection_generation.
        old_done.connection_generation = fixture.generation - 1;
        crate::delegation::handle_delegation_sync_done(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            fixture.generation,
            &mut round,
            old_done,
        );
        assert!(round.as_ref().is_some_and(|value| value.is_active()));

        // done(synced) rejection invalidates the round with zero DB effect.
        let mut round_synced = make_round(true);
        let synced = sync_done_for(
            &fixture,
            fixture.generation,
            id,
            clowder_protocol::DelegationSyncState::Synced,
            None,
            true,
        );
        crate::delegation::handle_delegation_sync_done(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            fixture.generation,
            &mut round_synced,
            synced,
        );
        assert!(
            round_synced
                .as_ref()
                .is_some_and(|value| !value.is_active())
        );
        let row = fixture
            .state
            .store
            .find_delegation_for_account(id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, clowder_protocol::DelegationState::Running);

        // Production batch is unconditionally zero ACK and zero write, even with
        // verified_delegation_id, and invalidates a matching active round.
        let mut round_batch = round.clone();
        let batch = DelegationSyncBatch {
            message_type: clowder_protocol::DELEGATION_SYNC_BATCH_TYPE.into(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: fixture.generation,
            expected_system_account: "alice".into(),
            verified_delegation_id: Some(id.into()),
            events: vec![clowder_protocol::DelegationSyncEvent {
                delegation_id: id.into(),
                child_request_id: child_req.into(),
                child_session_id: child_sess.into(),
                event_id: format!("{child_req}:1"),
                daemon_seq: 1,
                event: clowder_protocol::DelegationEventData::Status {
                    state: clowder_protocol::DelegationDaemonStatus::Waiting,
                },
            }],
        };
        let acks = crate::delegation::handle_delegation_sync_batch(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            fixture.generation,
            &mut round_batch,
            &batch,
        );
        assert!(acks.is_empty());
        assert!(round_batch.as_ref().is_some_and(|value| !value.is_active()));
        let row = fixture
            .state
            .store
            .find_delegation_for_account(id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, clowder_protocol::DelegationState::Running);
        assert_eq!(row.last_daemon_seq, 0);
        let conn = rusqlite::Connection::open(fixture._dir.path().join("connection.db")).unwrap();
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events, 0);

        // Old-generation batch frame has zero side effect and keeps current round.
        let mut round_old_batch = round;
        let mut old_batch = batch;
        old_batch.connection_generation = fixture.generation - 1;
        let acks = crate::delegation::handle_delegation_sync_batch(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            fixture.generation,
            &mut round_old_batch,
            &old_batch,
        );
        assert!(acks.is_empty());
        assert!(
            round_old_batch
                .as_ref()
                .is_some_and(|value| value.is_active())
        );

        // Valid exact done advances generation and updates supports_delegation
        // capability cache in the current generation.
        let next = fixture
            .targets
            .connect(&fixture.environment_id)
            .expect("replacement connection");
        let new_generation = next.generation;
        assert!(new_generation > fixture.generation);
        let mut round_next = Some(
            crate::delegation::DelegationSyncRound::new(
                fixture.environment_id.clone(),
                new_generation,
                fixture
                    .state
                    .store
                    .delegation_sync_expected_cursors(&fixture.environment_id)
                    .unwrap(),
                Duration::from_secs(30),
            )
            .unwrap(),
        );
        round_next.as_mut().unwrap().mark_final_request_sent();
        let done = sync_done_for(
            &fixture,
            new_generation,
            id,
            clowder_protocol::DelegationSyncState::NeedsVerification,
            Some(clowder_protocol::DelegationVerificationReason::HistoryIncomplete),
            true,
        );
        crate::delegation::handle_delegation_sync_done(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            new_generation,
            &mut round_next,
            done,
        );
        assert!(round_next.as_ref().is_some_and(|value| !value.is_active()));
        let row = fixture
            .state
            .store
            .find_delegation_for_account(id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, clowder_protocol::DelegationState::Uncertain);
        assert_eq!(row.uncertain_reason.as_deref(), Some("history_incomplete"));
        assert_eq!(row.target_connection_generation, new_generation);
        assert_eq!(
            fixture.targets.delegation_capability(
                &fixture.environment_id,
                new_generation,
                "opencode-work"
            ),
            Some(true)
        );
        let verification: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'verification_required'",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(verification, 1);
    }

    #[tokio::test]
    async fn delegation_sync_reader_timeout_branch_converges_with_injected_short_timeout() {
        let fixture = connection_fixture();
        let environment_id = fixture.environment_id.clone();
        let old_generation = fixture.generation;
        let id = "dlg_sync_rto_0123456789abcd";
        seed_sync_delegation(
            &fixture,
            id,
            "creq_sync_rto_0123456789abcd",
            "ses_sync_rto_0123456789abcd",
            old_generation,
        );
        let future_id = "dlg_sync_rtf_0123456789abcd";
        let future_generation = old_generation + 2;
        seed_sync_delegation(
            &fixture,
            future_id,
            "creq_sync_rtf_0123456789abcd",
            "ses_sync_rtf_0123456789abcd",
            future_generation,
        );
        let disconnected_id = "dlg_sync_rtd_0123456789abcd";
        seed_sync_delegation(
            &fixture,
            disconnected_id,
            "creq_sync_rtd_0123456789abcd",
            "ses_sync_rtd_0123456789abcd",
            old_generation,
        );
        fixture
            .state
            .store
            .mark_delegation_lifecycle_uncertain(disconnected_id, "target_disconnected", 3)
            .unwrap();
        let connection = fixture
            .targets
            .connect(&environment_id)
            .expect("reconnected generation");
        let generation = connection.generation;
        assert_eq!(generation, old_generation + 1);
        let expected = fixture
            .state
            .store
            .delegation_sync_expected_cursors(&environment_id)
            .unwrap();
        assert_eq!(expected.len(), 3);
        let mut round = crate::delegation::DelegationSyncRound::new(
            environment_id.clone(),
            generation,
            expected,
            Duration::from_millis(30),
        )
        .unwrap();
        round.mark_final_request_sent();
        let (sink, _sink_state, _started) = controlled_sink(false);
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let stream = TestStream { rx: incoming_rx };
        let connection_task = tokio::spawn(run_daemon_connection(
            sink,
            stream,
            DaemonConnectionWiring {
                state: fixture.state.clone(),
                environment_id: environment_id.clone(),
                system_account: "alice".into(),
                generation,
                target_outbound: connection.outbound,
                target_cancel_outbound: connection.target_cancel_outbound,
                target_pending: connection.pending,
                chat_outbound: connection.chat_outbound,
                chat_pending: connection.chat_pending,
                interaction_outbound: connection.interaction_outbound,
                interaction_pending: connection.interaction_pending,
                stop_outbound: connection.stop_outbound,
                stop_pending: connection.stop_pending,
                file_outbound: connection.file_outbound,
                file_pending: connection.file_pending,
                git_outbound: connection.git_outbound,
                git_pending: connection.git_pending,
                delegation_submit_outbound: connection.delegation_submit_outbound,
                delegation_submit_pending: connection.delegation_submit_pending,
                delegation_cancel_outbound: connection.delegation_cancel_outbound,
                delegation_cancel_pending: connection.delegation_cancel_pending,
                target_invalidated: connection.invalidated,
                write_timeout: Duration::from_secs(2),
                recovery: Default::default(),
                delegation_sync_round: Some(round),
            },
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let row = fixture
                .state
                .store
                .find_delegation_for_account(id, 1)
                .unwrap()
                .unwrap();
            if row.state == clowder_protocol::DelegationState::Uncertain {
                assert_eq!(row.uncertain_reason.as_deref(), Some("sync_wait_timeout"));
                assert!(row.needs_verification);
                assert_eq!(row.target_connection_generation, old_generation);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "short round timeout did not fire"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let future_row = fixture
            .state
            .store
            .find_delegation_for_account(future_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(future_row.state, clowder_protocol::DelegationState::Running);
        assert_eq!(future_row.target_connection_generation, future_generation);
        let disconnected_row = fixture
            .state
            .store
            .find_delegation_for_account(disconnected_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            disconnected_row.uncertain_reason.as_deref(),
            Some("target_disconnected")
        );
        assert_eq!(
            disconnected_row.target_connection_generation,
            old_generation
        );
        let conn = rusqlite::Connection::open(fixture._dir.path().join("connection.db")).unwrap();
        for (delegation_id, expected_verification) in
            [(id, 1i64), (future_id, 0i64), (disconnected_id, 1i64)]
        {
            let verification: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM delegation_events
                     WHERE delegation_id = ?1 AND kind = 'verification_required'",
                    [delegation_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(verification, expected_verification, "id={delegation_id}");
        }
        drop(incoming_tx);
        let _ = tokio::time::timeout(Duration::from_secs(2), connection_task).await;
    }

    fn browser_mutation_headers(epoch: Option<i64>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("origin", HeaderValue::from_static("https://test.local"));
        headers.insert("x-csrf-token", HeaderValue::from_static("csrf"));
        if let Some(epoch) = epoch {
            headers.insert(
                "x-controller-epoch",
                HeaderValue::from_str(&epoch.to_string()).unwrap(),
            );
        }
        headers
    }

    async fn read_response_json(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 64)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
        (status, body)
    }

    async fn call_takeover_http(
        state: AppState,
        context: AuthContext,
        delegation_id: &str,
        expected_epoch: i64,
    ) -> (StatusCode, serde_json::Value) {
        let headers = match &context.method {
            AuthMethod::Browser(_) => browser_mutation_headers(None),
            AuthMethod::Bearer(_) => HeaderMap::new(),
        };
        let uri: Uri = format!("https://test.local/api/delegations/{delegation_id}/takeover")
            .parse()
            .unwrap();
        let body = axum::body::Body::from(
            json!({ "expected_controller_epoch": expected_epoch }).to_string(),
        );
        let response = crate::delegation::takeover_delegation_http(
            State(state),
            Extension(context),
            AxumPath(delegation_id.to_owned()),
            headers,
            uri,
            body,
        )
        .await;
        read_response_json(response).await
    }

    fn seed_delegation_child_on_fixture(
        fixture: &ConnectionFixture,
        delegation_id: &str,
        parent_session_id: &str,
        child_session_id: &str,
        child_request_id: &str,
        request_key: &str,
    ) {
        let conn = fixture.state.store.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO chat_sessions (
                id, account_id, environment_id, instance_id, directory,
                canonical_directory, provider_id, model_id, variant, created_at, updated_at
             ) VALUES (
                ?1, 1, ?2, 'opencode-work', '/tmp/work', '/tmp/work',
                'openai', 'gpt-5', 'default', 1, 1
             )",
            rusqlite::params![parent_session_id, &fixture.environment_id],
        )
        .unwrap();
        drop(conn);
        let fp = format!("{:0>64}", delegation_id.len());
        let new = crate::delegation_db::NewDelegation {
            id: delegation_id,
            account_id: 1,
            parent_session_id,
            caller_kind: clowder_protocol::DelegationPrincipalKind::HttpBrowser,
            caller_id: "account:1",
            parent_environment_id: None,
            request_key,
            fingerprint: &fp,
            target_environment_id: &fixture.environment_id,
            target_instance_id: "opencode-work",
            target_system_account: "alice",
            target_directory: "/tmp/work",
            target_canonical_directory: "/tmp/work",
            target_provider_id: "openai",
            target_model_id: "gpt-5",
            target_variant: "default",
            task_text: "unit race task",
            references_json: "[]",
            child_request_id,
            reserved_child_session_id: child_session_id,
            target_connection_generation: fixture.generation,
        };
        assert!(matches!(
            fixture
                .state
                .store
                .create_delegation_with_controller(new, None, None, 10)
                .unwrap(),
            crate::delegation_db::StartDelegationResult::Created(_)
        ));
        fixture
            .state
            .store
            .confirm_delegation_child_session(
                delegation_id,
                child_request_id,
                child_session_id,
                fixture.generation,
                11,
            )
            .unwrap();
        let conn = fixture.state.store.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO chat_requests (
                request_id, session_id, account_id, environment_id, instance_id,
                directory, canonical_directory, provider_id, model_id, variant,
                text, references_json, state, attempt_id, created_at, updated_at
             ) VALUES (
                ?1, ?2, 1, ?3, 'opencode-work', '/tmp/work', '/tmp/work',
                'openai', 'gpt-5', 'default', 'seed', '[]', 'accepted',
                ?4, 11, 11
             )",
            rusqlite::params![
                child_request_id,
                child_session_id,
                &fixture.environment_id,
                format!("att_{child_request_id}")
            ],
        )
        .unwrap();
    }

    fn seed_permission_for_session(
        fixture: &ConnectionFixture,
        session_id: &str,
        request_id: &str,
        item_id: &str,
    ) -> ChatInteractionRecord {
        let event = serde_json::from_value::<ChatEventData>(json!({
            "kind":"permission",
            "permission_id":item_id,
            "action":"write",
            "resources":[{
                "raw":"allowed.txt",
                "resolved":"/tmp/work/allowed.txt",
                "outside_workspace":false
            }],
            "message":"Write the requested file",
            "source_tool":"call_1",
            "working_directory":"/tmp/work",
            "options":["once","reject"]
        }))
        .unwrap();
        let frame = ChatEventFrame {
            message_type: CHAT_EVENT_TYPE.to_owned(),
            request_id: request_id.to_owned(),
            environment_id: fixture.environment_id.clone(),
            session_id: session_id.to_owned(),
            event_id: None,
            daemon_seq: None,
            event: event.clone(),
        };
        let interaction = new_chat_interaction(&frame, fixture.generation).unwrap();
        let interaction_id = interaction.interaction_id.clone();
        fixture
            .state
            .store
            .append_chat_event(NewChatEvent {
                session_id: session_id.to_owned(),
                request_id: request_id.to_owned(),
                daemon_seq: None,
                event_id: None,
                kind: "permission".into(),
                payload: serde_json::to_string(&event).unwrap(),
                interaction: Some(interaction),
                expire_interactions: false,
                now: 20,
            })
            .unwrap();
        fixture
            .state
            .store
            .find_chat_interaction_for_account(session_id, &interaction_id, 1)
            .unwrap()
            .unwrap()
    }

    fn bearer_context_with_scopes(
        fixture: &ConnectionFixture,
        token_id: &str,
        secret: &str,
        scopes: &[crate::token::Capability],
    ) -> AuthContext {
        let now = auth::now_unix_secs();
        fixture
            .state
            .store
            .create_external_token(crate::db::NewExternalToken {
                id: token_id,
                token_hash: &auth::hash_token(secret),
                account_id: 1,
                name: token_id,
                selection: &crate::token::ScopeSelection::Explicit(
                    scopes.iter().copied().collect(),
                ),
                caller_token_id: None,
                now,
            })
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {secret}")).unwrap(),
        );
        let BearerLookupResult::Authenticated(authenticated) =
            bearer_from_headers(&fixture.state, &headers).unwrap()
        else {
            panic!("test bearer token must authenticate")
        };
        AuthContext {
            account_id: authenticated.account_id,
            username: authenticated.username,
            method: AuthMethod::Bearer(BearerAuth {
                token_id: authenticated.token_id,
                effective_scope: authenticated.effective_scope,
            }),
        }
    }

    fn spawn_target_check_responder(
        targets: Arc<TargetBroker>,
        pending: crate::targets::PendingResponses,
        mut outbound: mpsc::Receiver<crate::targets::TargetOutbound>,
        environment_id: String,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(req) = outbound.recv().await {
                let parsed: serde_json::Value = serde_json::from_str(&req.payload).unwrap();
                let request_id = parsed["request_id"].as_str().unwrap().to_owned();
                let action = parsed["action"].as_str().unwrap().to_owned();
                let response = clowder_protocol::TargetResponse {
                    bot_memory_proof: None,
                    supports_bot_prompt: false,
                    message_type: clowder_protocol::TARGET_RESPONSE_TYPE.to_owned(),
                    request_id,
                    environment_id: environment_id.clone(),
                    action,
                    ok: true,
                    instances: Vec::new(),
                    instance_id: Some("opencode-work".to_owned()),
                    directory: Some("/tmp/work".to_owned()),
                    canonical_directory: Some("/tmp/work".to_owned()),
                    models: vec![clowder_protocol::TargetModelView {
                        provider_id: "openai".to_owned(),
                        id: "gpt-5".to_owned(),
                        name: "GPT-5".to_owned(),
                        variants: vec!["default".to_owned()],
                        tools: true,
                    }],
                    interactions: vec!["permission".to_owned()],
                    supports_interrupt: true,
                    supports_delegation: true,
                    capabilities: None,
                    error: None,
                };
                targets.complete(&pending, response);
            }
        })
    }

    #[tokio::test]
    async fn takeover_before_commit_handlers_send_stop_reply_and_nested_delegate_zero_side_effects()
    {
        use crate::db::test_control_sync::{
            ControlHookResetGuard, HOOK_ENTER_TIMEOUT, HOOK_RELEASE_TIMEOUT, HookWaitOutcome,
            WORKER_RECLAIM_TIMEOUT,
        };

        let mut fixture = connection_fixture();
        fixture.targets.set_interrupt_capability(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            true,
        );
        fixture.targets.set_interaction_capabilities(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            vec!["permission".into()],
        );
        fixture.targets.set_instance_tool(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            "opencode",
        );
        fixture.targets.set_delegation_capability(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            true,
        );
        let p1_id = "dlg_h8_root_0123456789abcdef";
        let parent_id = "ses_h8_parent_0123456789abcd";
        let child_id = "ses_h8_child_0123456789abcde";
        let child_req = "creq_h8_child_0123456789abcd";
        seed_delegation_child_on_fixture(
            &fixture, p1_id, parent_id, child_id, child_req, "rk-h8-p1",
        );

        // Initial takeover 1 -> 2 to HttpBrowser.
        let (status, body) =
            call_takeover_http(fixture.state.clone(), browser_context(), p1_id, 1).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["controller_epoch"], 2);

        // 1. send_chat handler race (epoch 2 vs takeover 2 -> 3)
        {
            let mut guard =
                ControlHookResetGuard::install(&fixture.state.store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let state = fixture.state.clone();
            let req_id = "req_h8_send_stale_0123456789".to_owned();
            let payload = SendChatPayload {
                request_id: req_id.clone(),
                session_id: Some(child_id.to_owned()),
                environment_id: None,
                instance_id: None,
                directory: None,
                canonical_directory: None,
                connection_generation: Some(fixture.generation),
                model: None,
                bot_id: None,
                choice: None,
                text: "stale send".into(),
                references: Vec::new(),
            };
            let handle = spawn_control(async move {
                let _mark = mark;
                send_chat(
                    State(state),
                    Extension(browser_context()),
                    browser_mutation_headers(Some(2)),
                    "https://test.local/api/sessions".parse().unwrap(),
                    Ok(Json(payload)),
                )
                .await
            });
            assert!(guard.wait_entered_async(HOOK_ENTER_TIMEOUT).await.is_ok());
            let (ts, tb) =
                call_takeover_http(fixture.state.clone(), browser_context(), p1_id, 2).await;
            assert_eq!(ts, StatusCode::OK);
            assert_eq!(tb["controller_epoch"], 3);
            guard.release();
            let resp = tokio::time::timeout(WORKER_RECLAIM_TIMEOUT, handle)
                .await
                .expect("send_chat must finish")
                .unwrap();
            let (st, js) = read_response_json(resp).await;
            assert_eq!(st, StatusCode::CONFLICT);
            assert_eq!(js["error"], "stale_controller_epoch");
            assert!(fixture.connection.chat_outbound.try_recv().is_err());
            assert!(
                fixture
                    .state
                    .store
                    .find_chat_request_for_account(&req_id, 1)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
        }

        // 2. stop_chat handler race (epoch 3 vs takeover 3 -> 4)
        {
            let mut guard =
                ControlHookResetGuard::install(&fixture.state.store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let state = fixture.state.clone();
            let generation = fixture.generation;
            let handle = spawn_control(async move {
                let _mark = mark;
                stop_chat(
                    State(state),
                    Extension(browser_context()),
                    AxumPath(child_id.to_owned()),
                    browser_mutation_headers(Some(3)),
                    format!("https://test.local/api/sessions/{child_id}/stop")
                        .parse()
                        .unwrap(),
                    Ok(Json(StopChatPayload {
                        connection_generation: generation,
                    })),
                )
                .await
            });
            assert!(guard.wait_entered_async(HOOK_ENTER_TIMEOUT).await.is_ok());
            let (ts, tb) =
                call_takeover_http(fixture.state.clone(), browser_context(), p1_id, 3).await;
            assert_eq!(ts, StatusCode::OK);
            assert_eq!(tb["controller_epoch"], 4);
            guard.release();
            let resp = tokio::time::timeout(WORKER_RECLAIM_TIMEOUT, handle)
                .await
                .expect("stop_chat must finish")
                .unwrap();
            let (st, js) = read_response_json(resp).await;
            assert_eq!(st, StatusCode::CONFLICT);
            assert_eq!(js["error"], "stale_controller_epoch");
            assert!(fixture.connection.stop_outbound.try_recv().is_err());
            let detail = fixture
                .state
                .store
                .chat_session_detail(child_id, 1)
                .unwrap()
                .unwrap();
            assert!(!detail.stop_pending);
            assert!(
                detail
                    .events
                    .iter()
                    .all(|e| e.kind != "stop_requested" && e.kind != "stop_failed")
            );
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
        }

        // 3. reply_chat_interaction handler race (epoch 4 vs takeover 4 -> 5)
        //    Under ADR-0030/B2, `takeover_delegation_http` commits inside `generation_gate`,
        //    so pausing strictly before `with_generation_current` linearizes takeover -> reply.
        {
            let pending = seed_permission_for_session(&fixture, child_id, child_req, "per_h8_race");
            let pre_gate = crate::delegation::TestRedeemHookHandle::install(
                &fixture.state.delegation_handles,
                crate::delegation::TestRedeemHookPoint::BeforeGenerationGate,
                crate::delegation::TestRedeemHookAction::Pause,
            );
            let state = fixture.state.clone();
            let interaction_id = pending.interaction_id.clone();
            let handle = spawn_control(async move {
                reply_chat_interaction(
                    State(state),
                    Extension(browser_context()),
                    AxumPath((child_id.to_owned(), interaction_id.clone())),
                    browser_mutation_headers(Some(4)),
                    format!("https://test.local/api/sessions/{child_id}/interactions/{interaction_id}/reply")
                        .parse()
                        .unwrap(),
                    Ok(Json(InteractionReplyPayload {
                        decision: "once".into(),
                        answer: None,
                        message: None,
                    })),
                )
                .await
            });
            tokio::time::timeout(HOOK_ENTER_TIMEOUT, pre_gate.wait_entered())
                .await
                .expect("reply_chat_interaction must enter pre-gate hook");
            let (ts, tb) =
                call_takeover_http(fixture.state.clone(), browser_context(), p1_id, 4).await;
            assert_eq!(ts, StatusCode::OK);
            assert_eq!(tb["controller_epoch"], 5);
            pre_gate.release();
            let resp = tokio::time::timeout(WORKER_RECLAIM_TIMEOUT, handle)
                .await
                .expect("reply_chat_interaction must finish")
                .unwrap();
            let (st, js) = read_response_json(resp).await;
            assert_eq!(st, StatusCode::CONFLICT);
            assert_eq!(js["error"], "stale_controller_epoch");
            assert!(fixture.connection.interaction_outbound.try_recv().is_err());
            let after = fixture
                .state
                .store
                .find_chat_interaction_for_account(child_id, &pending.interaction_id, 1)
                .unwrap()
                .unwrap();
            assert_eq!(after.state, "pending");
            assert_eq!(after.decision, None);
        }

        let p_wss = "dlg_h8_wss_0123456789abcdef0";
        let s_wss = "ses_h8_wss_child_0123456789a";
        seed_delegation_child_on_fixture(
            &fixture,
            p_wss,
            parent_id,
            s_wss,
            "creq_h8_wss_0123456789abcdef",
            "rk-h8-pwss",
        );

        // Spawn target_check responder for handlers 4 & 5.
        let responder = spawn_target_check_responder(
            Arc::clone(&fixture.targets),
            Arc::clone(&fixture.connection.pending),
            fixture.connection.outbound,
            fixture.environment_id.clone(),
        );

        // 4. create_delegation_http nested handler race (epoch 5 vs takeover 5 -> 6)
        {
            let before_dlgs: i64 = fixture
                .state
                .store
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
                .unwrap();
            let pre_gate = crate::delegation::TestRedeemHookHandle::install(
                &fixture.state.delegation_handles,
                crate::delegation::TestRedeemHookPoint::BeforeGenerationGate,
                crate::delegation::TestRedeemHookAction::Pause,
            );
            let state = fixture.state.clone();
            let env_id = fixture.environment_id.clone();
            let mut headers = browser_mutation_headers(Some(5));
            headers.insert(
                "idempotency-key",
                HeaderValue::from_static("idem-h8-http-nested"),
            );
            let req_body = json!({
                "parent_session_id": child_id,
                "target": {
                    "environment_id": env_id,
                    "instance_id": "opencode-work",
                    "system_account": "alice",
                    "directory": "/tmp/work",
                    "provider_id": "openai",
                    "model_id": "gpt-5",
                    "variant": "default"
                },
                "task_text": "nested http task",
                "references": []
            })
            .to_string();
            let handle = spawn_control(async move {
                crate::delegation::create_delegation_http(
                    State(state),
                    Extension(browser_context()),
                    headers,
                    "https://test.local/api/delegations".parse().unwrap(),
                    axum::body::Body::from(req_body),
                )
                .await
            });
            tokio::time::timeout(HOOK_ENTER_TIMEOUT, pre_gate.wait_entered())
                .await
                .expect("create_delegation_http must enter pre-gate hook");
            let (ts, tb) =
                call_takeover_http(fixture.state.clone(), browser_context(), p1_id, 5).await;
            assert_eq!(ts, StatusCode::OK);
            assert_eq!(tb["controller_epoch"], 6);
            pre_gate.release();
            let resp = tokio::time::timeout(WORKER_RECLAIM_TIMEOUT, handle)
                .await
                .expect("create_delegation_http must finish")
                .unwrap();
            let (st, js) = read_response_json(resp).await;
            assert_eq!(st, StatusCode::CONFLICT);
            assert_eq!(js["error"], "stale_controller_epoch");
            assert!(
                fixture
                    .connection
                    .delegation_submit_outbound
                    .try_recv()
                    .is_err()
            );
            let after_dlgs: i64 = fixture
                .state
                .store
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
                .unwrap();
            assert_eq!(after_dlgs, before_dlgs);
        }

        // 5. handle_delegation_call(DelegateTask) WSS nested handler race (un-taken-over P_wss epoch 1 vs takeover 1 -> 2)
        {
            let before_dlgs: i64 = fixture
                .state
                .store
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
                .unwrap();
            let pre_gate = crate::delegation::TestRedeemHookHandle::install(
                &fixture.state.delegation_handles,
                crate::delegation::TestRedeemHookPoint::BeforeGenerationGate,
                crate::delegation::TestRedeemHookAction::Pause,
            );
            let (control_tx, mut control_rx) = mpsc::unbounded_channel();
            let call = clowder_protocol::DelegationCall {
                message_type: clowder_protocol::DELEGATION_CALL_TYPE.to_owned(),
                call_id: "call_h8_wss_0123456789abcdef".to_owned(),
                environment_id: fixture.environment_id.clone(),
                connection_generation: fixture.generation,
                expected_system_account: "alice".to_owned(),
                parent_session_id: s_wss.to_owned(),
                action: clowder_protocol::DelegationCallAction::DelegateTask,
                request_key: Some("rk-h8-wss-nested".to_owned()),
                fingerprint: None,
                target: Some(clowder_protocol::DelegationTargetSpec {
                    environment_id: fixture.environment_id.clone(),
                    instance_id: "opencode-work".to_owned(),
                    system_account: "alice".to_owned(),
                    directory: "/tmp/work".to_owned(),
                    provider_id: "openai".to_owned(),
                    model_id: "gpt-5".to_owned(),
                    variant: "default".to_owned(),
                }),
                target_handle: None,
                task_text: Some("nested wss task".to_owned()),
                references: Some(Vec::new()),
                wait_timeout_secs: Some(5),
                delegation_id: None,
            };
            let state = fixture.state.clone();
            let env_id = fixture.environment_id.clone();
            let generation = fixture.generation;
            let handle = tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current().block_on(async move {
                    crate::delegation::handle_delegation_call(
                        state,
                        env_id,
                        "alice".to_owned(),
                        generation,
                        call,
                        control_tx,
                    )
                    .await;
                })
            });
            tokio::time::timeout(HOOK_ENTER_TIMEOUT, pre_gate.wait_entered())
                .await
                .expect("handle_delegation_call must enter pre-gate hook");
            let (ts, tb) =
                call_takeover_http(fixture.state.clone(), browser_context(), p_wss, 1).await;
            assert_eq!(ts, StatusCode::OK);
            assert_eq!(tb["controller_epoch"], 2);
            pre_gate.release();
            tokio::time::timeout(WORKER_RECLAIM_TIMEOUT, handle)
                .await
                .expect("handle_delegation_call must finish")
                .unwrap();
            let sent = tokio::time::timeout(Duration::from_secs(1), control_rx.recv())
                .await
                .expect("expected delegation_result frame")
                .expect("control frame");
            let DaemonSocketControl::Send(Message::Text(text)) = sent else {
                panic!("expected text delegation_result frame");
            };
            let res: clowder_protocol::DelegationResult = serde_json::from_str(&text).unwrap();
            assert!(!res.ok);
            assert_eq!(res.error.as_deref(), Some("stale_controller_epoch"));
            assert!(
                fixture
                    .connection
                    .delegation_submit_outbound
                    .try_recv()
                    .is_err()
            );
            let after_dlgs: i64 = fixture
                .state
                .store
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM delegations", [], |r| r.get(0))
                .unwrap();
            assert_eq!(after_dlgs, before_dlgs);
        }

        responder.abort();
    }

    #[tokio::test]
    async fn takeover_after_commit_allows_existing_operation_settlement_and_fences_followup() {
        let mut fixture = connection_fixture();
        fixture.targets.set_interrupt_capability(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            true,
        );
        fixture.targets.set_interaction_capabilities(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            vec!["permission".into()],
        );
        let p1_id = "dlg_h9_root_0123456789abcdef";
        let parent_id = "ses_h9_parent_0123456789abcd";
        let child_id = "ses_h9_child_0123456789abcde";
        let child_req = "creq_h9_child_0123456789abcd";
        seed_delegation_child_on_fixture(
            &fixture, p1_id, parent_id, child_id, child_req, "rk-h9-p1",
        );

        let token_a = bearer_context_with_scopes(
            &fixture,
            "tok_h9_ctrl_a_0123456789abcd",
            "clw_token_h9_ctrl_a_0000000000000000000000000000",
            &[
                crate::token::Capability::Delegation,
                crate::token::Capability::WriteSessions,
                crate::token::Capability::ControlStop,
                crate::token::Capability::ControlInteractions,
            ],
        );

        // Token A takes over 1 -> 2.
        let (st, js) = call_takeover_http(fixture.state.clone(), token_a.clone(), p1_id, 1).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(js["controller_epoch"], 2);

        // (a1) send_chat committed -> takeover 2 -> 3 -> Daemon ACK settles to `accepted`.
        let req_ack = "req_h9_ack_0123456789abcdef0".to_owned();
        let mut h_send_ack = tokio::spawn({
            let state = fixture.state.clone();
            let ctx = token_a.clone();
            let generation = fixture.generation;
            let req_id = req_ack.clone();
            async move {
                let mut h = HeaderMap::new();
                h.insert("x-controller-epoch", HeaderValue::from_static("2"));
                send_chat(
                    State(state),
                    Extension(ctx),
                    h,
                    "https://test.local/api/sessions".parse().unwrap(),
                    Ok(Json(SendChatPayload {
                        request_id: req_id,
                        session_id: Some(child_id.to_owned()),
                        environment_id: None,
                        instance_id: None,
                        directory: None,
                        canonical_directory: None,
                        connection_generation: Some(generation),
                        model: None,
                        bot_id: None,
                        choice: None,
                        text: "post-commit ack".into(),
                        references: Vec::new(),
                    })),
                )
                .await
            }
        });
        let outbound = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("chat_outbound must receive committed send")
        .unwrap();
        assert!(outbound.payload.contains(&req_ack));

        // Browser takes over 2 -> 3 while send is in flight.
        let (st, js) = call_takeover_http(fixture.state.clone(), browser_context(), p1_id, 2).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(js["controller_epoch"], 3);

        // Daemon ACK settles the already-committed send cleanly.
        assert!(fixture.targets.complete_chat(
            &fixture.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: req_ack.clone(),
                environment_id: fixture.environment_id.clone(),
                session_id: child_id.to_owned(),
                ok: true,
                error: None,
                interactions: Vec::new(),
                supports_interrupt: true,
                capabilities: None,
            },
        ));
        let send_resp = tokio::time::timeout(Duration::from_secs(2), &mut h_send_ack)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(send_resp.status(), StatusCode::ACCEPTED);
        assert_eq!(
            fixture
                .state
                .store
                .find_chat_request_for_account(&req_ack, 1)
                .unwrap()
                .unwrap()
                .state,
            "accepted"
        );

        // (a2) send_chat committed -> takeover -> waiter cancelled -> ChatDispatchGuard::drop marks `uncertain`,
        // then old controller retry is fenced 409, new controller retry succeeds!
        let (st, _) = call_takeover_http(fixture.state.clone(), token_a.clone(), p1_id, 3).await;
        assert_eq!(st, StatusCode::OK);
        let req_unc = "req_h9_unc_0123456789abcdef0".to_owned();
        let h_send_unc = tokio::spawn({
            let state = fixture.state.clone();
            let ctx = token_a.clone();
            let generation = fixture.generation;
            let req_id = req_unc.clone();
            async move {
                let mut h = HeaderMap::new();
                h.insert("x-controller-epoch", HeaderValue::from_static("4"));
                send_chat(
                    State(state),
                    Extension(ctx),
                    h,
                    "https://test.local/api/sessions".parse().unwrap(),
                    Ok(Json(SendChatPayload {
                        request_id: req_id,
                        session_id: Some(child_id.to_owned()),
                        environment_id: None,
                        instance_id: None,
                        directory: None,
                        canonical_directory: None,
                        connection_generation: Some(generation),
                        model: None,
                        bot_id: None,
                        choice: None,
                        text: "post-commit uncertain".into(),
                        references: Vec::new(),
                    })),
                )
                .await
            }
        });
        let outbound = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("chat_outbound must receive second committed send")
        .unwrap();
        assert!(outbound.payload.contains(&req_unc));

        // Browser takes over 4 -> 5, then abort waiter so ChatDispatchGuard::drop runs mark_chat_request_uncertain.
        let (st, js) = call_takeover_http(fixture.state.clone(), browser_context(), p1_id, 4).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(js["controller_epoch"], 5);
        h_send_unc.abort();
        let _ = h_send_unc.await;
        assert_eq!(
            fixture
                .state
                .store
                .find_chat_request_for_account(&req_unc, 1)
                .unwrap()
                .unwrap()
                .state,
            "uncertain"
        );

        // Old controller A retries `req_unc` with old epoch 4 -> 409 stale_controller_epoch, 0 outbound.
        let stale_retry = send_chat(
            State(fixture.state.clone()),
            Extension(token_a.clone()),
            {
                let mut h = HeaderMap::new();
                h.insert("x-controller-epoch", HeaderValue::from_static("4"));
                h
            },
            "https://test.local/api/sessions".parse().unwrap(),
            Ok(Json(SendChatPayload {
                request_id: req_unc.clone(),
                session_id: Some(child_id.to_owned()),
                environment_id: None,
                instance_id: None,
                directory: None,
                canonical_directory: None,
                connection_generation: Some(fixture.generation),
                model: None,
                bot_id: None,
                choice: None,
                text: "post-commit uncertain".into(),
                references: Vec::new(),
            })),
        )
        .await;
        let (st, js) = read_response_json(stale_retry).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(js["error"], "stale_controller_epoch");
        assert!(fixture.connection.chat_outbound.try_recv().is_err());

        // New controller Browser retries `req_unc` with epoch 5 -> succeeds!
        let mut h_new_retry = tokio::spawn({
            let state = fixture.state.clone();
            let generation = fixture.generation;
            let req_id = req_unc.clone();
            async move {
                send_chat(
                    State(state),
                    Extension(browser_context()),
                    browser_mutation_headers(Some(5)),
                    "https://test.local/api/sessions".parse().unwrap(),
                    Ok(Json(SendChatPayload {
                        request_id: req_id,
                        session_id: Some(child_id.to_owned()),
                        environment_id: None,
                        instance_id: None,
                        directory: None,
                        canonical_directory: None,
                        connection_generation: Some(generation),
                        model: None,
                        bot_id: None,
                        choice: None,
                        text: "post-commit uncertain".into(),
                        references: Vec::new(),
                    })),
                )
                .await
            }
        });
        let outbound = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("new controller retry must dispatch")
        .unwrap();
        assert!(outbound.payload.contains(&req_unc));
        assert!(fixture.targets.complete_chat(
            &fixture.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: req_unc.clone(),
                environment_id: fixture.environment_id.clone(),
                session_id: child_id.to_owned(),
                ok: true,
                error: None,
                interactions: Vec::new(),
                supports_interrupt: true,
                capabilities: None,
            },
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), &mut h_new_retry)
                .await
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );

        // (b) stop_chat committed -> takeover -> Daemon failure settles via fail_chat_stop,
        // then old controller stop is 409 and new controller stop succeeds.
        let (st, _) = call_takeover_http(fixture.state.clone(), token_a.clone(), p1_id, 5).await;
        assert_eq!(st, StatusCode::OK);
        let mut h_stop = tokio::spawn({
            let state = fixture.state.clone();
            let ctx = token_a.clone();
            let generation = fixture.generation;
            async move {
                let mut h = HeaderMap::new();
                h.insert("x-controller-epoch", HeaderValue::from_static("6"));
                stop_chat(
                    State(state),
                    Extension(ctx),
                    AxumPath(child_id.to_owned()),
                    h,
                    format!("https://test.local/api/sessions/{child_id}/stop")
                        .parse()
                        .unwrap(),
                    Ok(Json(StopChatPayload {
                        connection_generation: generation,
                    })),
                )
                .await
            }
        });
        let stop_out = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.stop_outbound.recv(),
        )
        .await
        .expect("stop_outbound must receive committed stop")
        .unwrap();
        let stop_req_id =
            serde_json::from_str::<serde_json::Value>(&stop_out.payload).unwrap()["request_id"]
                .as_str()
                .unwrap()
                .to_owned();

        // Browser takes over 6 -> 7 while stop is in flight.
        let (st, _) = call_takeover_http(fixture.state.clone(), browser_context(), p1_id, 6).await;
        assert_eq!(st, StatusCode::OK);
        assert!(fixture.targets.complete_stop(
            &fixture.connection.stop_pending,
            clowder_protocol::ChatStopAck {
                message_type: clowder_protocol::CHAT_STOP_ACK_TYPE.into(),
                request_id: stop_req_id.clone(),
                session_id: child_id.to_owned(),
                environment_id: fixture.environment_id.clone(),
                connection_generation: fixture.generation,
                expected_system_account: "alice".into(),
                ok: false,
                outcome: StopOutcome::Failed,
            },
        ));
        let stop_resp = tokio::time::timeout(Duration::from_secs(2), &mut h_stop)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stop_resp.status(), StatusCode::BAD_GATEWAY);
        let detail = fixture
            .state
            .store
            .chat_session_detail(child_id, 1)
            .unwrap()
            .unwrap();
        assert!(
            !detail.stop_pending,
            "fail_chat_stop must clear stop_pending"
        );
        assert!(detail.events.iter().any(|e| e.kind == "stop_failed"));

        // Old controller A follow-up stop with epoch 6 -> 409 stale_controller_epoch.
        let stale_stop = stop_chat(
            State(fixture.state.clone()),
            Extension(token_a.clone()),
            AxumPath(child_id.to_owned()),
            {
                let mut h = HeaderMap::new();
                h.insert("x-controller-epoch", HeaderValue::from_static("6"));
                h
            },
            format!("https://test.local/api/sessions/{child_id}/stop")
                .parse()
                .unwrap(),
            Ok(Json(StopChatPayload {
                connection_generation: fixture.generation,
            })),
        )
        .await;
        let (st, js) = read_response_json(stale_stop).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(js["error"], "stale_controller_epoch");
        assert!(fixture.connection.stop_outbound.try_recv().is_err());

        // New controller Browser stop with epoch 7 -> succeeds!
        let mut h_new_stop = tokio::spawn({
            let state = fixture.state.clone();
            let generation = fixture.generation;
            async move {
                stop_chat(
                    State(state),
                    Extension(browser_context()),
                    AxumPath(child_id.to_owned()),
                    browser_mutation_headers(Some(7)),
                    format!("https://test.local/api/sessions/{child_id}/stop")
                        .parse()
                        .unwrap(),
                    Ok(Json(StopChatPayload {
                        connection_generation: generation,
                    })),
                )
                .await
            }
        });
        let stop_out2 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.stop_outbound.recv(),
        )
        .await
        .unwrap()
        .unwrap();
        let stop_req_id2 =
            serde_json::from_str::<serde_json::Value>(&stop_out2.payload).unwrap()["request_id"]
                .as_str()
                .unwrap()
                .to_owned();
        assert!(fixture.targets.complete_stop(
            &fixture.connection.stop_pending,
            clowder_protocol::ChatStopAck {
                message_type: clowder_protocol::CHAT_STOP_ACK_TYPE.into(),
                request_id: stop_req_id2,
                session_id: child_id.to_owned(),
                environment_id: fixture.environment_id.clone(),
                connection_generation: fixture.generation,
                expected_system_account: "alice".into(),
                ok: true,
                outcome: StopOutcome::Accepted,
            },
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), &mut h_new_stop)
                .await
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );

        // (c) reply_chat_interaction committed -> takeover -> settle_chat_interaction converges,
        // then old controller follow-up reply is 409, new controller reply succeeds.
        let (st, _) = call_takeover_http(fixture.state.clone(), token_a.clone(), p1_id, 7).await;
        assert_eq!(st, StatusCode::OK);
        let inter1 = seed_permission_for_session(&fixture, child_id, &req_ack, "per_h9_post1");
        let reply_resp = reply_chat_interaction(
            State(fixture.state.clone()),
            Extension(token_a.clone()),
            AxumPath((child_id.to_owned(), inter1.interaction_id.clone())),
            {
                let mut h = HeaderMap::new();
                h.insert("x-controller-epoch", HeaderValue::from_static("8"));
                h
            },
            format!(
                "https://test.local/api/sessions/{child_id}/interactions/{}/reply",
                inter1.interaction_id
            )
            .parse()
            .unwrap(),
            Ok(Json(InteractionReplyPayload {
                decision: "once".into(),
                answer: None,
                message: None,
            })),
        )
        .await;
        assert_eq!(reply_resp.status(), StatusCode::ACCEPTED);
        let inter_out = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.interaction_outbound.recv(),
        )
        .await
        .expect("interaction_outbound must receive claimed reply")
        .unwrap();
        assert!(inter_out.payload.contains(&inter1.interaction_id));

        // Browser takes over 8 -> 9 while interaction dispatch is awaiting ACK.
        let (st, _) = call_takeover_http(fixture.state.clone(), browser_context(), p1_id, 8).await;
        assert_eq!(st, StatusCode::OK);
        assert!(fixture.targets.complete_interaction(
            &fixture.connection.interaction_pending,
            clowder_protocol::ChatInteractionAck {
                message_type: clowder_protocol::CHAT_INTERACTION_ACK_TYPE.into(),
                interaction_id: inter1.interaction_id.clone(),
                request_id: req_ack.clone(),
                session_id: child_id.to_owned(),
                environment_id: fixture.environment_id.clone(),
                expected_system_account: "alice".into(),
                kind: InteractionKind::Permission,
                decision: InteractionDecision::Once,
                ok: true,
                outcome: InteractionOutcome::Applied,
            },
        ));
        // Poll briefly for background dispatch_interaction_reply to settle the interaction.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let current = fixture
                .state
                .store
                .find_chat_interaction_for_account(child_id, &inter1.interaction_id, 1)
                .unwrap()
                .unwrap();
            if current.state == "applied" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "interaction must settle to applied after takeover, got {}",
                current.state
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Old controller A follow-up reply with epoch 8 -> 409 stale_controller_epoch.
        let stale_reply = reply_chat_interaction(
            State(fixture.state.clone()),
            Extension(token_a.clone()),
            AxumPath((child_id.to_owned(), inter1.interaction_id.clone())),
            {
                let mut h = HeaderMap::new();
                h.insert("x-controller-epoch", HeaderValue::from_static("8"));
                h
            },
            format!(
                "https://test.local/api/sessions/{child_id}/interactions/{}/reply",
                inter1.interaction_id
            )
            .parse()
            .unwrap(),
            Ok(Json(InteractionReplyPayload {
                decision: "once".into(),
                answer: None,
                message: None,
            })),
        )
        .await;
        let (st, js) = read_response_json(stale_reply).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(js["error"], "stale_controller_epoch");

        // New controller Browser replies to a new pending interaction with epoch 9 -> 202!
        let inter2 = seed_permission_for_session(&fixture, child_id, &req_ack, "per_h9_post2");
        let new_reply = reply_chat_interaction(
            State(fixture.state.clone()),
            Extension(browser_context()),
            AxumPath((child_id.to_owned(), inter2.interaction_id.clone())),
            browser_mutation_headers(Some(9)),
            format!(
                "https://test.local/api/sessions/{child_id}/interactions/{}/reply",
                inter2.interaction_id
            )
            .parse()
            .unwrap(),
            Ok(Json(InteractionReplyPayload {
                decision: "once".into(),
                answer: None,
                message: None,
            })),
        )
        .await;
        assert_eq!(new_reply.status(), StatusCode::ACCEPTED);
        let inter_out2 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.interaction_outbound.recv(),
        )
        .await
        .expect("new controller reply must dispatch")
        .unwrap();
        assert!(inter_out2.payload.contains(&inter2.interaction_id));
    }

    async fn call_cancel_http_raw(
        state: AppState,
        context: AuthContext,
        delegation_id: &str,
        idem_key: &str,
        scope: &str,
        expected_epoch: i64,
    ) -> Response {
        let mut headers = match &context.method {
            AuthMethod::Browser(_) => browser_mutation_headers(None),
            AuthMethod::Bearer(_) => HeaderMap::new(),
        };
        headers.insert("idempotency-key", HeaderValue::from_str(idem_key).unwrap());
        let body = axum::body::Body::from(
            serde_json::to_vec(&json!({
                "scope": scope,
                "expected_controller_epoch": expected_epoch,
            }))
            .unwrap(),
        );
        crate::delegation::cancel_delegation_http(
            State(state),
            Extension(context),
            AxumPath(delegation_id.to_owned()),
            headers,
            format!("https://test.local/api/delegations/{delegation_id}/cancel")
                .parse()
                .unwrap(),
            body,
        )
        .await
    }

    async fn call_cancel_http(
        state: AppState,
        context: AuthContext,
        delegation_id: &str,
        idem_key: &str,
        scope: &str,
        expected_epoch: i64,
    ) -> (StatusCode, serde_json::Value) {
        let resp = call_cancel_http_raw(
            state,
            context,
            delegation_id,
            idem_key,
            scope,
            expected_epoch,
        )
        .await;
        read_response_json(resp).await
    }

    fn chat_stop_ack_for_test(
        request_id: &str,
        session_id: &str,
        environment_id: &str,
        generation: u64,
        expected_system_account: &str,
        outcome: StopOutcome,
    ) -> ChatStopAck {
        ChatStopAck {
            message_type: clowder_protocol::CHAT_STOP_ACK_TYPE.into(),
            request_id: request_id.into(),
            session_id: session_id.into(),
            environment_id: environment_id.into(),
            connection_generation: generation,
            expected_system_account: expected_system_account.into(),
            ok: matches!(outcome, StopOutcome::Accepted),
            outcome,
        }
    }

    fn seed_unconfirmed_current_turn(
        fixture: &ConnectionFixture,
        delegation_id: &str,
        parent_session_id: &str,
        child_session_id: &str,
        child_request_id: &str,
        cancel_id: &str,
        idem_key: &str,
    ) {
        seed_delegation_child_on_fixture(
            fixture,
            delegation_id,
            parent_session_id,
            child_session_id,
            child_request_id,
            &format!("rk-{delegation_id}"),
        );
        let live = crate::delegation_db::CancelLiveSnapshot {
            env_generations: HashMap::from([(fixture.environment_id.clone(), fixture.generation)]),
            root_supports_interrupt: true,
        };
        let created = fixture
            .state
            .store
            .begin_cancel_operation(
                crate::delegation_db::BeginCancelParams {
                    cancel_id,
                    account_id: 1,
                    target_delegation_id: delegation_id,
                    scope: clowder_protocol::DelegationCancelScope::CurrentTurn,
                    expectation: crate::delegation_db::ControllerExpectation {
                        identity: crate::delegation_db::ControllerIdentity {
                            kind: clowder_protocol::DelegationPrincipalKind::ParentSession,
                            id: parent_session_id,
                        },
                        expected_epoch: Some(1),
                        bearer_token_id: None,
                    },
                    expected_controller_epoch: 1,
                    idempotency_key: idem_key,
                },
                &live,
                100,
            )
            .unwrap();
        assert!(matches!(
            created,
            crate::delegation_db::BeginCancelResult::Created { .. }
        ));
        let settled = fixture
            .state
            .store
            .settle_cancel_operation_target(
                cancel_id,
                delegation_id,
                crate::delegation_db::CancelTargetSettlementInput::ChatStopTransportError(
                    crate::delegation_db::CancelTransportFailure::Timeout,
                ),
                101,
            )
            .unwrap();
        assert!(settled.updated);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct LateAckSnapshot {
        target_outcome: String,
        target_error: Option<String>,
        target_updated_at: i64,
        operation_status: String,
        operation_updated_at: i64,
        delegation_state: String,
        delegation_last_event_seq: i64,
        delegation_updated_at: i64,
        delegation_events: i64,
        chat_events: i64,
    }

    fn late_ack_snapshot(
        fixture: &ConnectionFixture,
        cancel_id: &str,
        delegation_id: &str,
        session_id: &str,
    ) -> LateAckSnapshot {
        let conn = fixture.state.store.conn.lock().unwrap();
        let (target_outcome, target_error, target_updated_at): (String, Option<String>, i64) = conn
            .query_row(
                "SELECT outcome, error_code, updated_at
                 FROM cancel_operation_targets
                 WHERE cancel_id = ?1 AND delegation_id = ?2",
                rusqlite::params![cancel_id, delegation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let (operation_status, operation_updated_at): (String, i64) = conn
            .query_row(
                "SELECT status, updated_at FROM cancel_operations WHERE cancel_id = ?1",
                rusqlite::params![cancel_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let (delegation_state, delegation_last_event_seq, delegation_updated_at): (
            String,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT state, last_event_seq, updated_at FROM delegations WHERE id = ?1",
                rusqlite::params![delegation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let delegation_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
                rusqlite::params![delegation_id],
                |row| row.get(0),
            )
            .unwrap();
        let chat_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
                rusqlite::params![session_id],
                |row| row.get(0),
            )
            .unwrap();
        LateAckSnapshot {
            target_outcome,
            target_error,
            target_updated_at,
            operation_status,
            operation_updated_at,
            delegation_state,
            delegation_last_event_seq,
            delegation_updated_at,
            delegation_events,
            chat_events,
        }
    }

    async fn check_sync_before_teardown(outcome: StopOutcome, already_uncertain: bool) {
        let mut fixture = connection_fixture();
        let env = &fixture.environment_id;
        let id = "dlg_f225_sync_0123456789";
        let child = "ses_f225_sync_c_0123456789";
        let req = "creq_f225_sync_0123456789";
        let cancel = "can_f225_sync_0123456789";
        seed_unconfirmed_current_turn(
            &fixture,
            id,
            "ses_f225_sync_p_0123456789",
            child,
            req,
            cancel,
            "idem-f225-sync",
        );
        let store = &fixture.state.store;
        if already_uncertain {
            store
                .mark_delegation_lifecycle_uncertain(id, "target_disconnected", 102)
                .unwrap()
                .unwrap();
        }
        assert_eq!(
            late_ack_snapshot(&fixture, cancel, id, child)
                .target_error
                .as_deref(),
            Some("cancel_unconfirmed")
        );
        let mut next = fixture.targets.connect(env).unwrap();
        let generation = next.generation;
        assert_eq!(generation, fixture.generation + 1);
        let mut round = crate::delegation::DelegationSyncRound::new(
            env.clone(),
            generation,
            store.delegation_sync_expected_cursors(env).unwrap(),
            Duration::from_secs(30),
        )
        .unwrap();
        round.mark_final_request_sent();
        let done = sync_done_for(
            &fixture,
            generation,
            id,
            clowder_protocol::DelegationSyncState::NeedsVerification,
            Some(clowder_protocol::DelegationVerificationReason::DaemonRestarted),
            true,
        );
        let mut updates = fixture.state.delegation_updates.subscribe();
        let mut events = fixture.state.chat_events.subscribe();
        crate::delegation::handle_delegation_sync_done(
            &fixture.state,
            env,
            "alice",
            generation,
            &mut Some(round),
            done,
        );
        assert_eq!(updates.try_recv().unwrap(), id);
        let row = store.find_delegation_for_account(id, 1).unwrap().unwrap();
        assert_eq!(row.target_connection_generation, generation);
        assert_eq!(row.state, clowder_protocol::DelegationState::Uncertain);
        let snapshot = late_ack_snapshot(&fixture, cancel, id, child);
        assert_eq!(
            store
                .converge_delegations_on_connection_teardown(env, fixture.generation, 104)
                .unwrap(),
            0
        );
        assert_eq!(late_ack_snapshot(&fixture, cancel, id, child), snapshot);
        let ack = chat_stop_ack_for_test(req, child, env, generation, "alice", outcome);
        assert!(
            !crate::delegation::handle_chat_stop_ack(
                &fixture.state,
                env,
                "alice",
                generation,
                &next.stop_pending,
                ack
            )
            .await
        );
        assert_eq!(late_ack_snapshot(&fixture, cancel, id, child), snapshot);
        assert_eq!(snapshot.target_outcome, "unconfirmed");
        assert_eq!(
            snapshot.target_error.as_deref(),
            Some("delegation_uncertain")
        );
        let marker: String = store.conn.lock().unwrap().query_row(
            "SELECT payload FROM chat_events WHERE session_id=?1 AND request_id=?2 AND event_id=?3 AND kind='stop_failed'",
            rusqlite::params![child, req, format!("cancel:{cancel}:stop_failed")], |row| row.get(0)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&marker).unwrap()["error"],
            "target_unavailable"
        );
        assert!(
            !store
                .chat_session_detail(child, 1)
                .unwrap()
                .unwrap()
                .stop_pending
        );
        assert!(updates.try_recv().is_err());
        assert!(events.try_recv().is_err());
        // The old cancellation must not block a fresh key. An uncertain
        // delegation accepts the operation without dispatching a stop.
        let (status, _) = call_takeover_http(fixture.state.clone(), browser_context(), id, 1).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call_cancel_http(
            fixture.state.clone(),
            browser_context(),
            id,
            "idem-sync-retry",
            "current_turn",
            2,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["targets"][0]["error_code"], "delegation_uncertain");
        assert!(next.stop_outbound.try_recv().is_err());
        assert!(fixture.connection.stop_outbound.try_recv().is_err());
    }

    #[tokio::test]
    async fn sync_before_teardown_fences_accepted_ack() {
        check_sync_before_teardown(StopOutcome::Accepted, false).await;
    }

    #[tokio::test]
    async fn sync_before_teardown_fences_rejection_on_uncertain_delegation() {
        check_sync_before_teardown(StopOutcome::Failed, true).await;
    }

    #[tokio::test]
    async fn late_chat_stop_ack_converges_unconfirmed_current_turn_and_ignores_stale_or_ordinary_stop()
     {
        let fixture = connection_fixture();
        let environment_id = fixture.environment_id.clone();
        let generation = fixture.generation;
        let parent_id = "ses_f225_parent_0123456789ab";

        // Scenario A: late Accepted only upgrades to cancelling, never a fake terminal.
        let dlg_a = "dlg_f225_acc_0123456789abc";
        let child_a = "ses_f225_acc_child_0123456789";
        let req_a = "creq_f225_acc_0123456789abcd";
        let can_a = "can_f225_acc_0123456789abc";
        seed_unconfirmed_current_turn(
            &fixture,
            dlg_a,
            parent_id,
            child_a,
            req_a,
            can_a,
            "idem-f225-acc",
        );
        let mut chat_events_a = fixture.state.chat_events.subscribe();
        let mut updates_a = fixture.state.delegation_updates.subscribe();
        assert!(
            !crate::delegation::handle_chat_stop_ack(
                &fixture.state,
                &environment_id,
                "alice",
                generation,
                &fixture.connection.stop_pending,
                chat_stop_ack_for_test(
                    req_a,
                    child_a,
                    &environment_id,
                    generation,
                    "alice",
                    StopOutcome::Accepted,
                ),
            )
            .await
        );
        let detail_a = fixture
            .state
            .store
            .read_cancel_operation_detail(can_a)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail_a.status,
            crate::delegation_db::CancelOperationStatus::Accepted
        );
        assert_eq!(detail_a.targets.len(), 1);
        assert_eq!(
            detail_a.targets[0].outcome,
            crate::delegation_db::CancelTargetOutcome::Cancelling
        );
        assert_eq!(detail_a.targets[0].error_code, None);
        let state_a: String = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM delegations WHERE id = ?1",
                rusqlite::params![dlg_a],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_a, "running");
        let stop_failed_a: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
                rusqlite::params![format!("cancel:{can_a}:stop_failed")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stop_failed_a, 0);
        assert!(chat_events_a.try_recv().is_err());
        assert_eq!(updates_a.try_recv().unwrap(), dlg_a);

        // Scenario B: late Failed -> failed(query_failed) + exclusive stop_failed
        // event once + exactly one broadcast; duplicates are monotonic no-op.
        let dlg_b = "dlg_f225_fail_0123456789ab";
        let child_b = "ses_f225_fail_child_01234567";
        let req_b = "creq_f225_fail_0123456789ab";
        let can_b = "can_f225_fail_0123456789ab";
        seed_unconfirmed_current_turn(
            &fixture,
            dlg_b,
            parent_id,
            child_b,
            req_b,
            can_b,
            "idem-f225-fail",
        );
        let mut chat_events_b = fixture.state.chat_events.subscribe();
        let mut updates_b = fixture.state.delegation_updates.subscribe();
        let failed_ack_b = chat_stop_ack_for_test(
            req_b,
            child_b,
            &environment_id,
            generation,
            "alice",
            StopOutcome::Failed,
        );
        assert!(
            !crate::delegation::handle_chat_stop_ack(
                &fixture.state,
                &environment_id,
                "alice",
                generation,
                &fixture.connection.stop_pending,
                failed_ack_b.clone(),
            )
            .await
        );
        let detail_b = fixture
            .state
            .store
            .read_cancel_operation_detail(can_b)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail_b.status,
            crate::delegation_db::CancelOperationStatus::Failed
        );
        assert_eq!(
            detail_b.targets[0].outcome,
            crate::delegation_db::CancelTargetOutcome::Failed
        );
        assert_eq!(
            detail_b.targets[0].error_code.as_deref(),
            Some("query_failed")
        );
        let stop_failed_id_b = format!("cancel:{can_b}:stop_failed");
        let payload_b: String = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT payload FROM chat_events
                 WHERE session_id = ?1 AND event_id = ?2 AND kind = 'stop_failed'",
                rusqlite::params![child_b, &stop_failed_id_b],
                |row| row.get(0),
            )
            .unwrap();
        let parsed_b: serde_json::Value = serde_json::from_str(&payload_b).unwrap();
        assert_eq!(parsed_b["kind"], "stop_failed");
        assert_eq!(parsed_b["error"], "stop_failed");
        let broadcast_b = chat_events_b
            .try_recv()
            .expect("late rejection must broadcast exclusive stop_failed");
        assert_eq!(broadcast_b.account_id, 1);
        assert_eq!(broadcast_b.session_id, child_b);
        assert_eq!(broadcast_b.request_id, req_b);
        assert_eq!(broadcast_b.kind, "stop_failed");
        assert_eq!(broadcast_b.payload, payload_b);
        assert_eq!(updates_b.try_recv().unwrap(), dlg_b);
        assert!(
            !crate::delegation::handle_chat_stop_ack(
                &fixture.state,
                &environment_id,
                "alice",
                generation,
                &fixture.connection.stop_pending,
                failed_ack_b,
            )
            .await
        );
        let stop_failed_count_b: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events
                 WHERE session_id = ?1 AND event_id = ?2",
                rusqlite::params![child_b, &stop_failed_id_b],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stop_failed_count_b, 1);
        assert!(chat_events_b.try_recv().is_err());
        assert!(updates_b.try_recv().is_err());

        // Scenario C: stale generation, wrong account, wrong request id and
        // sealed/non-matching targets are strict no-ops with zero writes/broadcasts.
        let dlg_c = "dlg_f225_noop_0123456789abc";
        let child_c = "ses_f225_noop_child_01234567";
        let req_c = "creq_f225_noop_0123456789abc";
        let can_c = "can_f225_noop_0123456789abc";
        seed_unconfirmed_current_turn(
            &fixture,
            dlg_c,
            parent_id,
            child_c,
            req_c,
            can_c,
            "idem-f225-noop",
        );
        let baseline_c = late_ack_snapshot(&fixture, can_c, dlg_c, child_c);
        let mut chat_events_c = fixture.state.chat_events.subscribe();
        let mut updates_c = fixture.state.delegation_updates.subscribe();
        for stale_ack in [
            chat_stop_ack_for_test(
                req_c,
                child_c,
                &environment_id,
                generation + 1,
                "alice",
                StopOutcome::Failed,
            ),
            chat_stop_ack_for_test(
                req_c,
                child_c,
                &environment_id,
                generation,
                "bob",
                StopOutcome::Failed,
            ),
            chat_stop_ack_for_test(
                "creq_f225_wrong_00000001",
                child_c,
                &environment_id,
                generation,
                "alice",
                StopOutcome::Failed,
            ),
        ] {
            assert!(
                !crate::delegation::handle_chat_stop_ack(
                    &fixture.state,
                    &environment_id,
                    "alice",
                    generation,
                    &fixture.connection.stop_pending,
                    stale_ack,
                )
                .await
            );
            assert_eq!(
                late_ack_snapshot(&fixture, can_c, dlg_c, child_c),
                baseline_c
            );
        }
        // Direct DB precheck also rejects wrong account / generation even if a
        // caller bypasses the handler-level connection checks.
        for direct_ack in [
            chat_stop_ack_for_test(
                req_c,
                child_c,
                &environment_id,
                generation,
                "bob",
                StopOutcome::Failed,
            ),
            chat_stop_ack_for_test(
                req_c,
                child_c,
                &environment_id,
                generation + 1,
                "alice",
                StopOutcome::Failed,
            ),
        ] {
            assert!(
                fixture
                    .state
                    .store
                    .apply_late_chat_stop_ack(&direct_ack, None, 200)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                late_ack_snapshot(&fixture, can_c, dlg_c, child_c),
                baseline_c
            );
        }
        assert!(chat_events_c.try_recv().is_err());
        assert!(updates_c.try_recv().is_err());

        // Scenario D: marker no longer active (ordinary stop_failed superseded
        // the owned marker) -> strict no-op, never touches ordinary marker.
        let dlg_d = "dlg_f225_inact_0123456789ab";
        let child_d = "ses_f225_inact_child_01234567";
        let req_d = "creq_f225_inact_0123456789ab";
        let can_d = "can_f225_inact_0123456789ab";
        seed_unconfirmed_current_turn(
            &fixture,
            dlg_d,
            parent_id,
            child_d,
            req_d,
            can_d,
            "idem-f225-inact",
        );
        assert!(
            fixture
                .state
                .store
                .fail_chat_stop(child_d, req_d, 1, "stop_failed", 150)
                .unwrap()
                .is_some()
        );
        let baseline_d = late_ack_snapshot(&fixture, can_d, dlg_d, child_d);
        let mut chat_events_d = fixture.state.chat_events.subscribe();
        let mut updates_d = fixture.state.delegation_updates.subscribe();
        assert!(
            !crate::delegation::handle_chat_stop_ack(
                &fixture.state,
                &environment_id,
                "alice",
                generation,
                &fixture.connection.stop_pending,
                chat_stop_ack_for_test(
                    req_d,
                    child_d,
                    &environment_id,
                    generation,
                    "alice",
                    StopOutcome::Failed,
                ),
            )
            .await
        );
        assert_eq!(
            late_ack_snapshot(&fixture, can_d, dlg_d, child_d),
            baseline_d
        );
        let exclusive_stop_failed_d: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1",
                rusqlite::params![format!("cancel:{can_d}:stop_failed")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exclusive_stop_failed_d, 0);
        assert!(chat_events_d.try_recv().is_err());
        assert!(updates_d.try_recv().is_err());

        // Scenario E: ordinary ADR-0018 stop marker (`event_id IS NULL`) is never
        // touched or converted by a late chat_stop_ack.
        assert!(matches!(
            fixture
                .state
                .store
                .begin_chat_stop(&fixture.session_id, &fixture.request_id, 1, None, 180,)
                .unwrap(),
            crate::db::BeginChatStopResult::Created(_)
        ));
        let ordinary_chat_events_before: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
                rusqlite::params![fixture.session_id],
                |row| row.get(0),
            )
            .unwrap();
        let mut chat_events_e = fixture.state.chat_events.subscribe();
        let mut updates_e = fixture.state.delegation_updates.subscribe();
        assert!(
            !crate::delegation::handle_chat_stop_ack(
                &fixture.state,
                &environment_id,
                "alice",
                generation,
                &fixture.connection.stop_pending,
                chat_stop_ack_for_test(
                    &fixture.request_id,
                    &fixture.session_id,
                    &environment_id,
                    generation,
                    "alice",
                    StopOutcome::Failed,
                ),
            )
            .await
        );
        let conn = fixture.state.store.conn.lock().unwrap();
        let ordinary_chat_events_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
                rusqlite::params![fixture.session_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ordinary_chat_events_after, ordinary_chat_events_before);
        let ordinary_stop_failed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_events
                 WHERE session_id = ?1 AND kind = 'stop_failed'",
                rusqlite::params![fixture.session_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ordinary_stop_failed, 0);
        let ordinary_markers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chat_events
                 WHERE session_id = ?1 AND request_id = ?2
                   AND kind = 'stop_requested' AND event_id IS NULL",
                rusqlite::params![fixture.session_id, fixture.request_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ordinary_markers, 1);
        drop(conn);
        assert!(chat_events_e.try_recv().is_err());
        assert!(updates_e.try_recv().is_err());
    }

    #[tokio::test]
    async fn cancel_http_bearer_capability_precheck_precedes_idempotency_and_body_validation() {
        let fixture = connection_fixture();
        let delegation_id = "dlg_f225_precheck_0123456789ab";
        let scope_sets: [&[crate::token::Capability]; 3] = [
            &[crate::token::Capability::ControlStop],
            &[crate::token::Capability::Delegation],
            &[crate::token::Capability::WriteSessions],
        ];
        for (idx, scopes) in scope_sets.iter().enumerate() {
            let token_id = format!("tok_f225_precheck_{idx:02}");
            let secret = format!("clw_token_f225_precheck_{idx:02}_0000000000000000000000");
            let context = bearer_context_with_scopes(&fixture, &token_id, &secret, scopes);
            let uri: Uri = format!("https://test.local/api/delegations/{delegation_id}/cancel")
                .parse()
                .unwrap();

            // Missing/delegation+control_stop bearer wins over missing
            // Idempotency-Key (400) and malformed JSON (400).
            let response = crate::delegation::cancel_delegation_http(
                State(fixture.state.clone()),
                Extension(context.clone()),
                AxumPath(delegation_id.to_owned()),
                HeaderMap::new(),
                uri.clone(),
                axum::body::Body::from(b"{".to_vec()),
            )
            .await;
            let (status, body) = read_response_json(response).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "scopes {scopes:?}");
            assert_eq!(body["error"], "forbidden");

            // Missing idempotency omitted + oversized body wins over 413/400.
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("5000"));
            let response = crate::delegation::cancel_delegation_http(
                State(fixture.state.clone()),
                Extension(context.clone()),
                AxumPath(delegation_id.to_owned()),
                headers,
                uri.clone(),
                axum::body::Body::from(vec![b'x'; 5000]),
            )
            .await;
            let (status, body) = read_response_json(response).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "scopes {scopes:?}");
            assert_eq!(body["error"], "forbidden");

            // Valid idempotency + oversized body still wins over 413.
            let mut headers = HeaderMap::new();
            headers.insert(
                "idempotency-key",
                HeaderValue::from_static("idem-f225-precheck"),
            );
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("5000"));
            let response = crate::delegation::cancel_delegation_http(
                State(fixture.state.clone()),
                Extension(context.clone()),
                AxumPath(delegation_id.to_owned()),
                headers,
                uri.clone(),
                axum::body::Body::from(vec![b'x'; 5000]),
            )
            .await;
            let (status, body) = read_response_json(response).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "scopes {scopes:?}");
            assert_eq!(body["error"], "forbidden");

            // Valid idempotency + malformed JSON still wins over 400.
            let mut headers = HeaderMap::new();
            headers.insert(
                "idempotency-key",
                HeaderValue::from_static("idem-f225-precheck"),
            );
            let response = crate::delegation::cancel_delegation_http(
                State(fixture.state.clone()),
                Extension(context),
                AxumPath(delegation_id.to_owned()),
                headers,
                uri,
                axum::body::Body::from(b"{".to_vec()),
            )
            .await;
            let (status, body) = read_response_json(response).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "scopes {scopes:?}");
            assert_eq!(body["error"], "forbidden");
        }
    }

    #[tokio::test]
    async fn cancel_http_real_route_capability_gate_and_error_precedence() {
        use crate::token::Capability::{ControlStop, Delegation, ReadTargets};

        let fixture = connection_fixture();
        let id = "dlg_cancel_route_0123456789";
        seed_delegation_child_on_fixture(
            &fixture,
            id,
            "ses_cancel_parent_0123456789",
            "ses_cancel_child_0123456789",
            "creq_cancel_route_0123456789",
            "rk-cancel-route",
        );
        let issue = |scopes: &[_]| {
            let secret = crate::token::generate_token_secret();
            bearer_context_with_scopes(
                &fixture,
                &crate::token::generate_token_id(),
                &secret,
                scopes,
            );
            secret
        };
        let stop_only = issue(&[ControlStop]);
        let read_only = issue(&[ReadTargets]);
        let delegation_only = issue(&[Delegation]);
        let both = issue(&[Delegation, ControlStop]);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app =
            build_router(fixture.state.clone()).into_make_service_with_connect_info::<SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let url = format!("http://{addr}/api/delegations/{id}/cancel");
        let bad_query = format!("{url}?bad=1");
        let bad_id = format!("http://{addr}/api/delegations/bad/cancel");
        let post = |url: &str, secret: &str| client.post(url).bearer_auth(secret);
        let keyed = |url: &str, secret: &str| {
            post(url, secret).header("Idempotency-Key", "idem-cancel-route")
        };
        let check = async |request: reqwest::RequestBuilder, status: u16, error: &str| {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), status, "expected {error}");
            assert_eq!(
                response.json::<serde_json::Value>().await.unwrap()["error"],
                error
            );
        };

        // Only the outer guard can reject a missing delegation scope before query validation.
        for secret in [&stop_only, &read_only] {
            check(post(&bad_query, secret).body("{"), 403, "forbidden").await;
        }
        for secret in [&delegation_only, &both] {
            check(post(&bad_query, secret).body("{"), 400, "invalid_query").await;
        }
        let oversized = |url: &str, secret: &str| keyed(url, secret).body(vec![b'x'; 4097]);
        check(
            oversized(&bad_id, &delegation_only),
            400,
            "invalid_delegation",
        )
        .await;
        check(post(&url, &delegation_only).body("{"), 403, "forbidden").await;
        check(oversized(&url, &delegation_only), 403, "forbidden").await;

        check(post(&url, &both).body("{"), 400, "invalid_idempotency_key").await;
        check(keyed(&url, &both).body("{"), 400, "invalid_request").await;
        check(oversized(&url, &both), 413, "frame_too_large").await;

        // Exactly 4 KiB reaches the transaction. The browser owns this delegation at epoch 1.
        let mut valid = br#"{"scope":"current_turn","expected_controller_epoch":1}"#.to_vec();
        valid.resize(4096, b' ');
        check(
            keyed(&url, &both).body(valid),
            409,
            "stale_controller_epoch",
        )
        .await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn cancel_http_capability_denial_precedes_oversized_body_read() {
        use crate::token::Capability::{ControlStop, Delegation};
        use std::sync::atomic::{AtomicBool, Ordering};

        let fixture = connection_fixture();
        let id = "dlg_cancel_body_0123456789";
        let uri: Uri = format!("/api/delegations/{id}/cancel").parse().unwrap();
        for (scopes, status, error) in [
            (&[Delegation][..], StatusCode::FORBIDDEN, "forbidden"),
            (&[ControlStop][..], StatusCode::FORBIDDEN, "forbidden"),
            (
                &[Delegation, ControlStop][..],
                StatusCode::PAYLOAD_TOO_LARGE,
                "frame_too_large",
            ),
        ] {
            let context = bearer_context_with_scopes(
                &fixture,
                &crate::token::generate_token_id(),
                &crate::token::generate_token_secret(),
                scopes,
            );
            for declared in [true, false] {
                let mut headers = HeaderMap::new();
                headers.insert(
                    "idempotency-key",
                    HeaderValue::from_static("idem-cancel-body"),
                );
                if declared {
                    headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("4097"));
                }
                let polled = Arc::new(AtomicBool::new(false));
                let probe = Arc::clone(&polled);
                let stream = futures_util::stream::once(async move {
                    probe.store(true, Ordering::Relaxed);
                    Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![b'x'; 4097]))
                });
                let response = crate::delegation::cancel_delegation_http(
                    State(fixture.state.clone()),
                    Extension(context.clone()),
                    AxumPath(id.to_owned()),
                    headers,
                    uri.clone(),
                    axum::body::Body::from_stream(stream),
                )
                .await;
                let (actual, body) = read_response_json(response).await;
                assert_eq!(actual, status, "scopes={scopes:?}, declared={declared}");
                assert_eq!(body["error"], error);
                // Only an authorized request of unknown length needs to poll the stream.
                assert_eq!(
                    polled.load(Ordering::Relaxed),
                    status == StatusCode::PAYLOAD_TOO_LARGE && !declared,
                    "scopes={scopes:?}, declared={declared}"
                );
            }
        }
    }

    async fn run_chat_stop_timeout_handoff_case(outcome: StopOutcome, tag: &str) {
        let mut fixture = connection_fixture();
        let environment_id = fixture.environment_id.clone();
        let targets = Arc::new(TargetBroker::with_interaction_timeout(
            Duration::from_millis(40),
            Arc::clone(&fixture.presence),
        ));
        let connection = targets
            .connect(&environment_id)
            .expect("timeout connection");
        let generation = connection.generation;
        fixture.generation = generation;
        fixture.state.targets = Arc::clone(&targets);
        targets.set_interrupt_capability(&environment_id, generation, "opencode-work", true);
        let stop_pending_observe = Arc::clone(&connection.stop_pending);
        let crate::targets::TargetConnection {
            pending: target_pending,
            chat_pending,
            interaction_pending,
            stop_pending,
            file_pending,
            git_pending,
            delegation_submit_pending,
            delegation_cancel_pending,
            mut stop_outbound,
            ..
        } = connection;
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<Result<Message, axum::Error>>();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let (resolve_outbound, _resolve_rx) =
            crate::delegation::resolve_outbound_channel(control_tx.clone());
        let reader_task = tokio::spawn(run_daemon_reader(
            TestStream { rx: incoming_rx },
            fixture.state.clone(),
            environment_id.clone(),
            "alice".to_owned(),
            generation,
            DaemonReaderPending {
                target: target_pending,
                chat: chat_pending,
                interaction: interaction_pending,
                stop: stop_pending,
                file: file_pending,
                git: git_pending,
                delegation_submit: delegation_submit_pending,
                delegation_cancel: delegation_cancel_pending,
                recovery: Default::default(),
                delegation_sync_round: None,
                resolve_outbound,
            },
            control_tx,
        ));

        let dlg_id = format!("dlg_f225_hop_{tag}_0123456789a");
        let parent_id = format!("ses_f225_hop_p_{tag}_0123456789");
        let child_id = format!("ses_f225_hop_c_{tag}_0123456789");
        let child_req = format!("creq_f225_hop_{tag}_0123456789");
        let idem_key = format!("idem-f225-hop-{tag}");
        seed_delegation_child_on_fixture(
            &fixture,
            &dlg_id,
            &parent_id,
            &child_id,
            &child_req,
            &format!("rk-f225-hop-{tag}"),
        );
        let (takeover_status, takeover_body) =
            call_takeover_http(fixture.state.clone(), browser_context(), &dlg_id, 1).await;
        assert_eq!(takeover_status, StatusCode::OK);
        assert_eq!(takeover_body["controller_epoch"], 2);
        let settlement_hook = crate::delegation::TestCancelSettlementHookHandle::install(&dlg_id);
        let mut chat_events = fixture.state.chat_events.subscribe();
        let mut updates = fixture.state.delegation_updates.subscribe();
        let state_for_cancel = fixture.state.clone();
        let dlg_for_task = dlg_id.clone();
        let idem_for_task = idem_key.clone();
        let cancel_task = tokio::spawn(async move {
            call_cancel_http(
                state_for_cancel,
                browser_context(),
                &dlg_for_task,
                &idem_for_task,
                "current_turn",
                2,
            )
            .await
        });
        let stop_frame = tokio::time::timeout(Duration::from_secs(2), stop_outbound.recv())
            .await
            .expect("chat_stop must dispatch before timeout")
            .expect("stop outbound open");
        assert!(stop_frame.payload.contains(&child_req));
        assert!(stop_frame.payload.contains(CHAT_STOP_TYPE));

        // The settlement hook pauses Stage-3 persistence after the broker
        // timeout guard has unregistered the waiter.
        tokio::time::timeout(Duration::from_secs(2), settlement_hook.wait_entered())
            .await
            .expect("timeout settlement hook must be reached");
        assert!(
            stop_pending_observe.lock().unwrap().is_empty(),
            "waiter must be unregistered before timeout settlement"
        );
        let external =
            rusqlite::Connection::open(fixture._dir.path().join("connection.db")).unwrap();
        let cancel_id: String = external
            .query_row(
                "SELECT cancel_id FROM cancel_operations
                 WHERE target_delegation_id = ?1 AND scope = 'current_turn'",
                rusqlite::params![&dlg_id],
                |row| row.get(0),
            )
            .unwrap();
        let pending_before: (String, Option<String>) = external
            .query_row(
                "SELECT outcome, error_code FROM cancel_operation_targets
                 WHERE cancel_id = ?1 AND delegation_id = ?2",
                rusqlite::params![&cancel_id, &dlg_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(pending_before, ("pending".to_owned(), None));
        drop(external);

        let ack = chat_stop_ack_for_test(
            &child_req,
            &child_id,
            &environment_id,
            generation,
            "alice",
            outcome,
        );
        incoming_tx
            .send(Ok(Message::Text(
                serde_json::to_string(&ack).unwrap().into(),
            )))
            .unwrap();
        incoming_tx.send(Ok(Message::Text("ping".into()))).unwrap();
        let pong = tokio::time::timeout(Duration::from_millis(500), control_rx.recv()).await;
        let pong_ok = matches!(
            pong,
            Ok(Some(DaemonSocketControl::Send(Message::Text(ref text))))
                if text.as_str() == r#"{"type":"pong"}"#
        );
        settlement_hook.release();
        if !pong_ok {
            reader_task.abort();
            cancel_task.abort();
        }
        assert!(
            pong_ok,
            "Daemon reader must process the same-generation ACK while timeout settlement is paused"
        );
        let (status, body) = tokio::time::timeout(Duration::from_secs(2), cancel_task)
            .await
            .expect("cancel must finish after settlement release")
            .unwrap();
        let detail = fixture
            .state
            .store
            .read_cancel_operation_detail(&cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(detail.targets.len(), 1);
        let exclusive_stop_failed_id = format!("cancel:{cancel_id}:stop_failed");
        let stop_failed_count: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
                rusqlite::params![&exclusive_stop_failed_id],
                |row| row.get(0),
            )
            .unwrap();
        match outcome {
            StopOutcome::Accepted => {
                assert_eq!(status, StatusCode::ACCEPTED);
                assert_eq!(body["status"], "accepted");
                assert_eq!(body["targets"][0]["outcome"], "cancelling");
                assert_eq!(
                    detail.status,
                    crate::delegation_db::CancelOperationStatus::Accepted
                );
                assert_eq!(
                    detail.targets[0].outcome,
                    crate::delegation_db::CancelTargetOutcome::Cancelling
                );
                assert_eq!(detail.targets[0].error_code, None);
                assert_eq!(stop_failed_count, 0);
                let delegation = fixture
                    .state
                    .store
                    .find_delegation_for_account(&dlg_id, 1)
                    .unwrap()
                    .unwrap();
                assert!(!delegation.state.is_terminal());
            }
            StopOutcome::Failed => {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body["status"], "failed");
                assert_eq!(body["targets"][0]["outcome"], "failed");
                assert_eq!(body["targets"][0]["error_code"], "query_failed");
                assert_eq!(
                    detail.status,
                    crate::delegation_db::CancelOperationStatus::Failed
                );
                assert_eq!(
                    detail.targets[0].outcome,
                    crate::delegation_db::CancelTargetOutcome::Failed
                );
                assert_eq!(
                    detail.targets[0].error_code.as_deref(),
                    Some("query_failed")
                );
                assert_eq!(stop_failed_count, 1);
            }
            other => panic!("unexpected timeout handoff outcome: {other:?}"),
        }

        let mut broadcasts = Vec::new();
        while let Ok(event) = chat_events.try_recv() {
            broadcasts.push(event);
        }
        let stop_failed_broadcasts: Vec<_> = broadcasts
            .iter()
            .filter(|event| event.kind == "stop_failed")
            .collect();
        if matches!(outcome, StopOutcome::Failed) {
            assert_eq!(stop_failed_broadcasts.len(), 1);
            let broadcast = stop_failed_broadcasts[0];
            assert_eq!(broadcast.account_id, 1);
            assert_eq!(broadcast.session_id, child_id);
            assert_eq!(broadcast.request_id, child_req);
            assert_eq!(broadcast.kind, "stop_failed");
        } else {
            assert!(stop_failed_broadcasts.is_empty());
        }
        let first_update = updates
            .try_recv()
            .expect("settlement handoff must notify exactly once");
        assert_eq!(first_update, dlg_id);
        assert!(
            updates.try_recv().is_err(),
            "settlement handoff must emit a single delegation update"
        );

        // Duplicate same-generation ACK after settlement is a strict no-op.
        let snapshot_before = late_ack_snapshot(&fixture, &cancel_id, &dlg_id, &child_id);
        incoming_tx
            .send(Ok(Message::Text(
                serde_json::to_string(&ack).unwrap().into(),
            )))
            .unwrap();
        incoming_tx.send(Ok(Message::Text("ping".into()))).unwrap();
        let pong = tokio::time::timeout(Duration::from_millis(500), control_rx.recv()).await;
        assert!(matches!(
            pong,
            Ok(Some(DaemonSocketControl::Send(Message::Text(ref text))))
                if text.as_str() == r#"{"type":"pong"}"#
        ));
        assert_eq!(
            late_ack_snapshot(&fixture, &cancel_id, &dlg_id, &child_id),
            snapshot_before
        );
        assert!(chat_events.try_recv().is_err());
        assert!(updates.try_recv().is_err());
        reader_task.abort();
        let _ = reader_task.await;
    }

    #[tokio::test]
    async fn timeout_handoff_late_accepted_ack_only_reaches_cancelling() {
        run_chat_stop_timeout_handoff_case(StopOutcome::Accepted, "acc").await;
    }

    #[tokio::test]
    async fn timeout_handoff_late_rejected_ack_writes_single_stop_failed_and_broadcasts_once() {
        run_chat_stop_timeout_handoff_case(StopOutcome::Failed, "rej").await;
    }

    struct TimeoutHandoffHarness {
        _dir: tempfile::TempDir,
        state: AppState,
        environment_id: String,
        generation: u64,
        dlg_id: String,
        child_id: String,
        child_req: String,
        idem_key: String,
        reader_task: tokio::task::JoinHandle<()>,
        incoming_tx: mpsc::UnboundedSender<Result<Message, axum::Error>>,
        control_rx: mpsc::UnboundedReceiver<DaemonSocketControl>,
        stop_outbound: mpsc::UnboundedReceiver<crate::targets::StopOutbound>,
        chat_events: broadcast::Receiver<ChatBroadcast>,
        updates: broadcast::Receiver<String>,
    }

    async fn setup_timeout_handoff_harness(tag: &str) -> TimeoutHandoffHarness {
        let mut fixture = connection_fixture();
        let environment_id = fixture.environment_id.clone();
        let targets = Arc::new(TargetBroker::with_interaction_timeout(
            Duration::from_millis(40),
            Arc::clone(&fixture.presence),
        ));
        let connection = targets
            .connect(&environment_id)
            .expect("timeout connection");
        let generation = connection.generation;
        fixture.generation = generation;
        fixture.state.targets = Arc::clone(&targets);
        targets.set_interrupt_capability(&environment_id, generation, "opencode-work", true);
        let crate::targets::TargetConnection {
            pending: target_pending,
            chat_pending,
            interaction_pending,
            stop_pending,
            file_pending,
            git_pending,
            delegation_submit_pending,
            delegation_cancel_pending,
            stop_outbound,
            ..
        } = connection;
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel::<Result<Message, axum::Error>>();
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (resolve_outbound, _resolve_rx) =
            crate::delegation::resolve_outbound_channel(control_tx.clone());
        let reader_task = tokio::spawn(run_daemon_reader(
            TestStream { rx: incoming_rx },
            fixture.state.clone(),
            environment_id.clone(),
            "alice".to_owned(),
            generation,
            DaemonReaderPending {
                target: target_pending,
                chat: chat_pending,
                interaction: interaction_pending,
                stop: stop_pending,
                file: file_pending,
                git: git_pending,
                delegation_submit: delegation_submit_pending,
                delegation_cancel: delegation_cancel_pending,
                recovery: Default::default(),
                delegation_sync_round: None,
                resolve_outbound,
            },
            control_tx,
        ));

        let dlg_id = format!("dlg_f225_h_{tag}_0123456789");
        let parent_id = format!("ses_f225_hp_{tag}_0123456789");
        let child_id = format!("ses_f225_hc_{tag}_0123456789");
        let child_req = format!("creq_f225_hr_{tag}_0123456789");
        let idem_key = format!("idem-f225-h-{tag}");
        seed_delegation_child_on_fixture(
            &fixture,
            &dlg_id,
            &parent_id,
            &child_id,
            &child_req,
            &format!("rk-f225-h-{tag}"),
        );
        let (takeover_status, takeover_body) =
            call_takeover_http(fixture.state.clone(), browser_context(), &dlg_id, 1).await;
        assert_eq!(takeover_status, StatusCode::OK);
        assert_eq!(takeover_body["controller_epoch"], 2);
        let chat_events = fixture.state.chat_events.subscribe();
        let updates = fixture.state.delegation_updates.subscribe();
        let dir = fixture._dir;
        let state = fixture.state;
        TimeoutHandoffHarness {
            _dir: dir,
            state,
            environment_id,
            generation,
            dlg_id,
            child_id,
            child_req,
            idem_key,
            reader_task,
            incoming_tx,
            control_rx,
            stop_outbound,
            chat_events,
            updates,
        }
    }

    impl TimeoutHandoffHarness {
        fn ack(&self, outcome: StopOutcome) -> ChatStopAck {
            chat_stop_ack_for_test(
                &self.child_req,
                &self.child_id,
                &self.environment_id,
                self.generation,
                "alice",
                outcome,
            )
        }

        async fn send_ack_and_wait_pong(&mut self, ack: &ChatStopAck) {
            self.incoming_tx
                .send(Ok(Message::Text(
                    serde_json::to_string(ack).unwrap().into(),
                )))
                .unwrap();
            self.wait_pong().await;
        }

        async fn wait_pong(&mut self) {
            self.incoming_tx
                .send(Ok(Message::Text("ping".into())))
                .unwrap();
            let pong =
                tokio::time::timeout(Duration::from_millis(500), self.control_rx.recv()).await;
            assert!(matches!(
                pong,
                Ok(Some(DaemonSocketControl::Send(Message::Text(ref text))))
                    if text.as_str() == r#"{"type":"pong"}"#
            ));
        }

        fn cancel_id(&self) -> String {
            let external =
                rusqlite::Connection::open(self._dir.path().join("connection.db")).unwrap();
            external
                .query_row(
                    "SELECT cancel_id FROM cancel_operations
                     WHERE target_delegation_id = ?1 AND scope = 'current_turn'",
                    rusqlite::params![&self.dlg_id],
                    |row| row.get(0),
                )
                .unwrap()
        }

        async fn wait_settlement_hook(hook: &crate::delegation::TestCancelSettlementHookHandle) {
            tokio::time::timeout(Duration::from_secs(2), hook.wait_entered())
                .await
                .expect("timeout settlement hook must be reached");
        }

        fn snapshot(&self, cancel_id: &str) -> LateAckSnapshot {
            let conn = self.state.store.conn.lock().unwrap();
            let (target_outcome, target_error, target_updated_at): (String, Option<String>, i64) =
                conn.query_row(
                    "SELECT outcome, error_code, updated_at
                     FROM cancel_operation_targets
                     WHERE cancel_id = ?1 AND delegation_id = ?2",
                    rusqlite::params![cancel_id, &self.dlg_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            let (operation_status, operation_updated_at): (String, i64) = conn
                .query_row(
                    "SELECT status, updated_at FROM cancel_operations WHERE cancel_id = ?1",
                    rusqlite::params![cancel_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            let (delegation_state, delegation_last_event_seq, delegation_updated_at): (
                String,
                i64,
                i64,
            ) = conn
                .query_row(
                    "SELECT state, last_event_seq, updated_at FROM delegations WHERE id = ?1",
                    rusqlite::params![&self.dlg_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            let delegation_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1",
                    rusqlite::params![&self.dlg_id],
                    |row| row.get(0),
                )
                .unwrap();
            let chat_events: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM chat_events WHERE session_id = ?1",
                    rusqlite::params![&self.child_id],
                    |row| row.get(0),
                )
                .unwrap();
            LateAckSnapshot {
                target_outcome,
                target_error,
                target_updated_at,
                operation_status,
                operation_updated_at,
                delegation_state,
                delegation_last_event_seq,
                delegation_updated_at,
                delegation_events,
                chat_events,
            }
        }

        fn start_continuation(&mut self) {
            let initial = self.child_req.clone();
            // Reuse the fixture's synthetic active request as the continuation.
            self.child_req.push_str("_next");
            assert_eq!(
                self.state
                    .store
                    .conn
                    .lock()
                    .unwrap()
                    .execute(
                        "UPDATE chat_requests SET request_id=?1 WHERE request_id=?2",
                        [&self.child_req, &initial]
                    )
                    .unwrap(),
                1
            );
        }

        fn start_cancel(&self) -> tokio::task::JoinHandle<(StatusCode, serde_json::Value)> {
            let state = self.state.clone();
            let dlg = self.dlg_id.clone();
            let key = self.idem_key.clone();
            tokio::spawn(async move {
                call_cancel_http(state, browser_context(), &dlg, &key, "current_turn", 2).await
            })
        }

        async fn expect_stop(&mut self) {
            let frame = tokio::time::timeout(Duration::from_secs(2), self.stop_outbound.recv())
                .await
                .expect("stop must dispatch")
                .unwrap();
            assert!(frame.payload.contains(&self.child_req));
            assert_eq!(self.chat_events.try_recv().unwrap().kind, "stop_requested");
        }

        async fn pause_matched_reader(
            &mut self,
            outcome: StopOutcome,
        ) -> crate::delegation::TestCompleteStopBackupHookHandle {
            let hook =
                crate::delegation::TestCompleteStopBackupHookHandle::install(&self.child_req);
            self.incoming_tx
                .send(Ok(Message::Text(
                    serde_json::to_string(&self.ack(outcome)).unwrap().into(),
                )))
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), hook.wait_entered())
                .await
                .expect("ACK matched the waiter");
            hook
        }

        async fn resume_reader(
            &mut self,
            hook: crate::delegation::TestCompleteStopBackupHookHandle,
        ) {
            hook.release();
            self.wait_pong().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_reader_late_ack_after_real_chat_stop_timeout_converges_same_generation() {
        let mut h = setup_timeout_handoff_harness("late_failed").await;
        let cancel = h.start_cancel();
        h.expect_stop().await;
        let (status, body) = cancel.await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["status"], "unconfirmed");
        assert_eq!(body["targets"][0]["outcome"], "unconfirmed");
        assert_eq!(body["targets"][0]["error_code"], "cancel_unconfirmed");
        let id = body["cancel_id"].as_str().unwrap();
        assert_eq!(h.updates.try_recv().unwrap(), h.dlg_id);
        assert!(h.updates.try_recv().is_err());

        // The HTTP response is complete, so this frame cannot use the timeout handoff.
        let before = h.snapshot(id);
        let ack = h.ack(StopOutcome::Failed);
        h.send_ack_and_wait_pong(&ack).await;
        let settled = h.snapshot(id);
        assert_eq!(settled.chat_events, before.chat_events + 1);
        assert_eq!(settled.target_outcome, "failed");
        assert_eq!(settled.target_error.as_deref(), Some("query_failed"));
        assert_eq!(settled.operation_status, "failed");
        assert_eq!(settled.delegation_state, "running");
        assert_eq!(h.updates.try_recv().unwrap(), h.dlg_id);
        let event = h.chat_events.try_recv().unwrap();
        assert_eq!(event.session_id, h.child_id);
        assert_eq!(event.request_id, h.child_req);
        assert_eq!(event.kind, "stop_failed");
        let payload: String = h
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT payload FROM chat_events
             WHERE session_id=?1 AND request_id=?2 AND event_id=?3 AND kind='stop_failed'",
                rusqlite::params![h.child_id, h.child_req, format!("cancel:{id}:stop_failed")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(event.payload, payload);
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["kind"], "stop_failed");
        assert_eq!(parsed["error"], "stop_failed");

        h.send_ack_and_wait_pong(&ack).await;
        assert_eq!(h.snapshot(id), settled);
        assert!(h.updates.try_recv().is_err());
        assert!(h.chat_events.try_recv().is_err());
        assert!(h.stop_outbound.try_recv().is_err());
        stop_timeout_handoff_harness(&mut h).await;
    }

    async fn check_rejected_stop_retry(ordinary: bool, resume_after_timeout: bool, tag: &str) {
        let mut h = setup_timeout_handoff_harness(tag).await;
        let first = if ordinary {
            h.start_continuation();
            let state = h.state.clone();
            let child = h.child_id.clone();
            let generation = h.generation;
            tokio::spawn(async move {
                let uri = format!("https://test.local/api/sessions/{child}/stop")
                    .parse()
                    .unwrap();
                read_response_json(
                    stop_chat(
                        State(state),
                        Extension(browser_context()),
                        AxumPath(child),
                        browser_mutation_headers(Some(2)),
                        uri,
                        Ok(Json(StopChatPayload {
                            connection_generation: generation,
                        })),
                    )
                    .await,
                )
                .await
            })
        } else {
            h.start_cancel()
        };
        h.expect_stop().await;
        let hook = h.pause_matched_reader(StopOutcome::Failed).await;
        let (status, body) = first.await.unwrap();
        if ordinary {
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert_eq!(body["error"], "stop_failed");
        } else {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["status"], "failed");
            assert_eq!(h.updates.try_recv().unwrap(), h.dlg_id);
        }
        assert_eq!(h.chat_events.try_recv().unwrap().kind, "stop_failed");
        assert!(h.updates.try_recv().is_err());
        h.idem_key.push_str("-retry");
        let second = h.start_cancel();
        h.expect_stop().await;
        let id: String = h
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT cancel_id FROM cancel_operations WHERE idempotency_key=?1",
                [&h.idem_key],
                |row| row.get(0),
            )
            .unwrap();
        let mut hook = Some(hook);
        if !resume_after_timeout {
            let pending = h.snapshot(&id);
            assert_eq!(pending.target_outcome, "pending");
            h.resume_reader(hook.take().unwrap()).await;
            assert_eq!(h.snapshot(&id), pending);
            assert!(h.updates.try_recv().is_err());
        }
        let (status, body) = second.await.unwrap();
        if ordinary {
            assert_eq!(body["target_turn_kind"], "continuation_turn");
        }
        assert_eq!(body["targets"][0]["error_code"], "cancel_unconfirmed");
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(h.updates.try_recv().unwrap(), h.dlg_id);
        if let Some(hook) = hook {
            let before = h.snapshot(&id);
            h.resume_reader(hook).await;
            assert_eq!(h.snapshot(&id), before);
        }
        assert_eq!(
            h.snapshot(&id).target_error.as_deref(),
            Some("cancel_unconfirmed")
        );
        assert!(h.chat_events.try_recv().is_err());
        assert!(h.updates.try_recv().is_err());
        h.send_ack_and_wait_pong(&h.ack(StopOutcome::Accepted))
            .await;
        assert_eq!(h.snapshot(&id).target_outcome, "cancelling");
        assert_eq!(h.updates.try_recv().unwrap(), h.dlg_id);
        assert!(h.updates.try_recv().is_err());
        assert!(h.chat_events.try_recv().is_err());
        assert!(h.stop_outbound.try_recv().is_err());
        stop_timeout_handoff_harness(&mut h).await;
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_cancel_backup_cannot_enter_retry_slot() {
        check_rejected_stop_retry(false, false, "retry").await;
    }

    #[tokio::test(start_paused = true)]
    async fn ordinary_stop_backup_cannot_enter_retry_slot() {
        check_rejected_stop_retry(true, false, "ordinary").await;
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_cancel_backup_cannot_settle_timed_out_retry() {
        check_rejected_stop_retry(false, true, "closed").await;
    }

    async fn stop_timeout_handoff_harness(h: &mut TimeoutHandoffHarness) {
        h.reader_task.abort();
        let _ = (&mut h.reader_task).await;
    }

    fn seed_pending_current_turn(
        fixture: &ConnectionFixture,
        delegation_id: &str,
        parent_session_id: &str,
        child_session_id: &str,
        child_request_id: &str,
        cancel_id: &str,
        idem_key: &str,
    ) {
        seed_delegation_child_on_fixture(
            fixture,
            delegation_id,
            parent_session_id,
            child_session_id,
            child_request_id,
            &format!("rk-{delegation_id}"),
        );
        let live = crate::delegation_db::CancelLiveSnapshot {
            env_generations: HashMap::from([(fixture.environment_id.clone(), fixture.generation)]),
            root_supports_interrupt: true,
        };
        let created = fixture
            .state
            .store
            .begin_cancel_operation(
                crate::delegation_db::BeginCancelParams {
                    cancel_id,
                    account_id: 1,
                    target_delegation_id: delegation_id,
                    scope: clowder_protocol::DelegationCancelScope::CurrentTurn,
                    expectation: crate::delegation_db::ControllerExpectation {
                        identity: crate::delegation_db::ControllerIdentity {
                            kind: clowder_protocol::DelegationPrincipalKind::ParentSession,
                            id: parent_session_id,
                        },
                        expected_epoch: Some(1),
                        bearer_token_id: None,
                    },
                    expected_controller_epoch: 1,
                    idempotency_key: idem_key,
                },
                &live,
                100,
            )
            .unwrap();
        assert!(matches!(
            created,
            crate::delegation_db::BeginCancelResult::Created { .. }
        ));
    }

    async fn run_complete_stop_backup_race_case(outcome: StopOutcome, tag: &str) {
        let mut fixture = connection_fixture();
        let environment_id = fixture.environment_id.clone();
        let targets = Arc::new(TargetBroker::with_interaction_timeout(
            Duration::from_secs(5),
            Arc::clone(&fixture.presence),
        ));
        let connection = targets
            .connect(&environment_id)
            .expect("timeout connection");
        let generation = connection.generation;
        fixture.generation = generation;
        fixture.state.targets = Arc::clone(&targets);
        targets.set_interrupt_capability(&environment_id, generation, "opencode-work", true);
        let crate::targets::TargetConnection {
            stop_pending,
            mut stop_outbound,
            ..
        } = connection;

        let dlg_id = format!("dlg_f225_csr_{tag}_0123456789");
        let parent_id = format!("ses_f225_csr_p_{tag}_0123456789");
        let child_id = format!("ses_f225_csr_c_{tag}_0123456789");
        let child_req = format!("creq_f225_csr_r_{tag}_0123456789");
        let cancel_id = format!("can_f225_csr_k_{tag}_0123456789");
        seed_pending_current_turn(
            &fixture,
            &dlg_id,
            &parent_id,
            &child_id,
            &child_req,
            &cancel_id,
            &format!("idem-f225-csr-{tag}"),
        );

        let stop = clowder_protocol::ChatStop {
            message_type: CHAT_STOP_TYPE.to_owned(),
            request_id: child_req.clone(),
            session_id: child_id.clone(),
            environment_id: environment_id.clone(),
            connection_generation: generation,
            expected_system_account: "alice".to_owned(),
        };
        let handoff = fixture.state.chat_stop_handoffs.register(&stop);
        let waiter_broker = Arc::clone(&targets);
        let waiter_stop = stop.clone();
        let waiter_task = tokio::spawn(async move {
            waiter_broker
                .stop_chat(generation, "alice", waiter_stop)
                .await
        });
        let _stop_frame = tokio::time::timeout(Duration::from_secs(2), stop_outbound.recv())
            .await
            .expect("stop must dispatch")
            .expect("stop outbound open");
        assert!(
            stop_pending
                .lock()
                .unwrap()
                .contains_key(&format!("{child_req}\0{child_id}")),
            "waiter must be registered before complete_stop"
        );

        let backup_hook = crate::delegation::TestCompleteStopBackupHookHandle::install(&child_req);
        let mut chat_events = fixture.state.chat_events.subscribe();
        let mut updates = fixture.state.delegation_updates.subscribe();
        let ack = chat_stop_ack_for_test(
            &child_req,
            &child_id,
            &environment_id,
            generation,
            "alice",
            outcome,
        );
        let ack_state = fixture.state.clone();
        let ack_env = environment_id.clone();
        let ack_pending = Arc::clone(&stop_pending);
        let ack_task = tokio::spawn(async move {
            crate::delegation::handle_chat_stop_ack(
                &ack_state,
                &ack_env,
                "alice",
                generation,
                &ack_pending,
                ack,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), backup_hook.wait_entered())
            .await
            .expect("complete_stop backup hook must be reached");
        assert!(
            stop_pending.lock().unwrap().is_empty(),
            "complete_stop must have unregistered the waiter before backup pauses"
        );

        // Observe the committed timeout before its owner applies the backup.
        let convergence = crate::delegation::TestCancelLateConvergenceHookHandle::install(&dlg_id);
        let settlement = crate::delegation::settle_cancel_target_stage3(
            &fixture.state,
            &cancel_id,
            &dlg_id,
            crate::delegation_db::CancelTargetSettlementInput::ChatStopTransportError(
                crate::delegation_db::CancelTransportFailure::Timeout,
            ),
            Some(handoff),
            200,
        );
        tokio::pin!(settlement);
        tokio::select! {
            result = &mut settlement => panic!("settled before handoff: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(2), convergence.wait_entered()) => result.expect("handoff must start"),
        }
        let late_ids: Vec<_> = std::iter::from_fn(|| updates.try_recv().ok()).collect();
        assert!(late_ids.is_empty());
        let detail_before = fixture
            .state
            .store
            .read_cancel_operation_detail(&cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail_before.targets[0].outcome,
            crate::delegation_db::CancelTargetOutcome::Unconfirmed
        );
        assert_eq!(
            detail_before.targets[0].error_code.as_deref(),
            Some("cancel_unconfirmed")
        );

        backup_hook.release();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), ack_task)
                .await
                .expect("reader must resume")
                .unwrap(),
            "complete_stop must retain its in-flight waiter return value"
        );

        assert!(updates.is_empty());
        convergence.release();
        let late_ids = settlement.await.expect("timeout settlement must complete");
        assert_eq!(late_ids, std::slice::from_ref(&dlg_id));
        crate::delegation::notify_cancel_settlement(&fixture.state, dlg_id.clone(), late_ids);
        let detail = fixture
            .state
            .store
            .read_cancel_operation_detail(&cancel_id)
            .unwrap()
            .unwrap();
        let exclusive_stop_failed_id = format!("cancel:{cancel_id}:stop_failed");
        let stop_failed_count: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
                rusqlite::params![&exclusive_stop_failed_id],
                |row| row.get(0),
            )
            .unwrap();
        match outcome {
            StopOutcome::Accepted => {
                assert_eq!(
                    detail.status,
                    crate::delegation_db::CancelOperationStatus::Accepted
                );
                assert_eq!(
                    detail.targets[0].outcome,
                    crate::delegation_db::CancelTargetOutcome::Cancelling
                );
                assert_eq!(detail.targets[0].error_code, None);
                assert_eq!(stop_failed_count, 0);
                let delegation = fixture
                    .state
                    .store
                    .find_delegation_for_account(&dlg_id, 1)
                    .unwrap()
                    .unwrap();
                assert!(!delegation.state.is_terminal());
                assert!(chat_events.try_recv().is_err());
            }
            StopOutcome::Failed => {
                assert_eq!(
                    detail.status,
                    crate::delegation_db::CancelOperationStatus::Failed
                );
                assert_eq!(
                    detail.targets[0].outcome,
                    crate::delegation_db::CancelTargetOutcome::Failed
                );
                assert_eq!(
                    detail.targets[0].error_code.as_deref(),
                    Some("query_failed")
                );
                assert_eq!(stop_failed_count, 1);
                let broadcast = chat_events
                    .try_recv()
                    .expect("rejected fallback convergence must broadcast stop_failed once");
                assert_eq!(broadcast.account_id, 1);
                assert_eq!(broadcast.session_id, child_id);
                assert_eq!(broadcast.request_id, child_req);
                assert_eq!(broadcast.kind, "stop_failed");
                assert!(chat_events.try_recv().is_err());
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(updates.try_recv().unwrap(), dlg_id);
        assert!(
            updates.try_recv().is_err(),
            "fallback late convergence must notify exactly once"
        );

        let snapshot = late_ack_snapshot(&fixture, &cancel_id, &dlg_id, &child_id);
        let duplicate_ack = chat_stop_ack_for_test(
            &child_req,
            &child_id,
            &environment_id,
            generation,
            "alice",
            outcome,
        );
        assert!(
            !crate::delegation::handle_chat_stop_ack(
                &fixture.state,
                &environment_id,
                "alice",
                generation,
                &stop_pending,
                duplicate_ack,
            )
            .await
        );
        assert_eq!(
            late_ack_snapshot(&fixture, &cancel_id, &dlg_id, &child_id),
            snapshot,
            "duplicate ACK after fallback convergence must perform zero writes"
        );
        assert!(chat_events.try_recv().is_err());
        assert!(updates.try_recv().is_err());
        waiter_task.abort();
        let _ = waiter_task.await;
    }

    #[tokio::test]
    async fn complete_stop_backup_race_accepted_ack_converges_after_timeout_settlement() {
        run_complete_stop_backup_race_case(StopOutcome::Accepted, "acc").await;
    }

    #[tokio::test]
    async fn complete_stop_backup_race_rejected_ack_converges_after_timeout_settlement() {
        run_complete_stop_backup_race_case(StopOutcome::Failed, "rej").await;
    }

    async fn run_second_frame_race_case(first: StopOutcome, second: StopOutcome, tag: &str) {
        let mut h = setup_timeout_handoff_harness(tag).await;
        let settlement_hook = crate::delegation::TestCancelSettlementHookHandle::install(&h.dlg_id);
        let late_hook = crate::delegation::TestCancelLateConvergenceHookHandle::install(&h.dlg_id);
        let state_for_cancel = h.state.clone();
        let dlg_for_task = h.dlg_id.clone();
        let idem_for_task = h.idem_key.clone();
        let cancel_task = tokio::spawn(async move {
            call_cancel_http(
                state_for_cancel,
                browser_context(),
                &dlg_for_task,
                &idem_for_task,
                "current_turn",
                2,
            )
            .await
        });
        let stop_frame = tokio::time::timeout(Duration::from_secs(2), h.stop_outbound.recv())
            .await
            .expect("chat_stop must dispatch")
            .expect("stop outbound open");
        assert!(stop_frame.payload.contains(&h.child_req));
        TimeoutHandoffHarness::wait_settlement_hook(&settlement_hook).await;
        let cancel_id = h.cancel_id();
        let first_ack = h.ack(first);
        h.send_ack_and_wait_pong(&first_ack).await;
        settlement_hook.release();
        tokio::time::timeout(Duration::from_secs(2), late_hook.wait_entered())
            .await
            .expect("late convergence hook must be reached");

        let snapshot_before_second = h.snapshot(&cancel_id);
        let second_ack = h.ack(second);
        h.send_ack_and_wait_pong(&second_ack).await;
        assert_eq!(
            h.snapshot(&cancel_id),
            snapshot_before_second,
            "second frame must not persist ahead of the retained first frame"
        );

        late_hook.release();
        let (status, body) = tokio::time::timeout(Duration::from_secs(2), cancel_task)
            .await
            .expect("cancel must finish after late convergence release")
            .unwrap();
        let detail = h
            .state
            .store
            .read_cancel_operation_detail(&cancel_id)
            .unwrap()
            .unwrap();
        let stop_failed_id = format!("cancel:{cancel_id}:stop_failed");
        let stop_failed_count: i64 = h
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
                rusqlite::params![&stop_failed_id],
                |row| row.get(0),
            )
            .unwrap();
        match first {
            StopOutcome::Accepted => {
                assert_eq!(status, StatusCode::ACCEPTED);
                assert_eq!(body["targets"][0]["outcome"], "cancelling");
                assert_eq!(
                    detail.status,
                    crate::delegation_db::CancelOperationStatus::Accepted
                );
                assert_eq!(
                    detail.targets[0].outcome,
                    crate::delegation_db::CancelTargetOutcome::Cancelling
                );
                assert_eq!(stop_failed_count, 0);
            }
            StopOutcome::Failed => {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body["targets"][0]["outcome"], "failed");
                assert_eq!(body["targets"][0]["error_code"], "query_failed");
                assert_eq!(
                    detail.status,
                    crate::delegation_db::CancelOperationStatus::Failed
                );
                assert_eq!(
                    detail.targets[0].outcome,
                    crate::delegation_db::CancelTargetOutcome::Failed
                );
                assert_eq!(
                    detail.targets[0].error_code.as_deref(),
                    Some("query_failed")
                );
                assert_eq!(stop_failed_count, 1);
            }
            other => panic!("unexpected first outcome: {other:?}"),
        }
        let mut stop_failed_broadcasts = 0;
        while let Ok(event) = h.chat_events.try_recv() {
            if event.kind == "stop_failed" {
                stop_failed_broadcasts += 1;
            }
        }
        if matches!(first, StopOutcome::Failed) {
            assert_eq!(stop_failed_broadcasts, 1);
        } else {
            assert_eq!(stop_failed_broadcasts, 0);
        }
        assert_eq!(h.updates.try_recv().unwrap(), h.dlg_id);
        assert!(h.updates.try_recv().is_err());

        let snapshot = h.snapshot(&cancel_id);
        h.send_ack_and_wait_pong(&first_ack).await;
        h.send_ack_and_wait_pong(&second_ack).await;
        assert_eq!(h.snapshot(&cancel_id), snapshot);
        assert!(h.chat_events.try_recv().is_err());
        assert!(h.updates.try_recv().is_err());
        stop_timeout_handoff_harness(&mut h).await;
    }
    #[tokio::test]
    async fn second_frame_cannot_preempt_retained_accepted_ack_during_late_convergence() {
        run_second_frame_race_case(StopOutcome::Accepted, StopOutcome::Failed, "acc").await;
    }

    #[tokio::test]
    async fn second_frame_cannot_preempt_retained_rejected_ack_during_late_convergence() {
        run_second_frame_race_case(StopOutcome::Failed, StopOutcome::Accepted, "rej").await;
    }

    async fn run_cancelled_http_retained_ack_case(outcome: StopOutcome, tag: &str) {
        let mut h = setup_timeout_handoff_harness(tag).await;
        let settlement_hook = crate::delegation::TestCancelSettlementHookHandle::install(&h.dlg_id);
        let state_for_cancel = h.state.clone();
        let dlg_for_task = h.dlg_id.clone();
        let idem_for_task = h.idem_key.clone();
        let cancel_task = tokio::spawn(async move {
            call_cancel_http(
                state_for_cancel,
                browser_context(),
                &dlg_for_task,
                &idem_for_task,
                "current_turn",
                2,
            )
            .await
        });
        let stop_frame = tokio::time::timeout(Duration::from_secs(2), h.stop_outbound.recv())
            .await
            .expect("chat_stop must dispatch")
            .expect("stop outbound open");
        assert!(stop_frame.payload.contains(&h.child_req));
        TimeoutHandoffHarness::wait_settlement_hook(&settlement_hook).await;
        let cancel_id = h.cancel_id();
        let ack = h.ack(outcome);
        h.send_ack_and_wait_pong(&ack).await;

        cancel_task.abort();
        let cancelled = cancel_task.await;
        assert!(cancelled.is_err(), "HTTP task must be cancelled");
        settlement_hook.release();

        let update = tokio::time::timeout(Duration::from_secs(2), h.updates.recv())
            .await
            .expect("independent settlement must still notify once")
            .unwrap();
        assert_eq!(update, h.dlg_id);
        assert!(
            h.updates.try_recv().is_err(),
            "cancelled HTTP settlement must notify exactly once"
        );

        let detail = h
            .state
            .store
            .read_cancel_operation_detail(&cancel_id)
            .unwrap()
            .unwrap();
        let stop_failed_id = format!("cancel:{cancel_id}:stop_failed");
        let stop_failed_count: i64 = h
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
                rusqlite::params![&stop_failed_id],
                |row| row.get(0),
            )
            .unwrap();
        let mut stop_failed_broadcasts = 0;
        while let Ok(event) = h.chat_events.try_recv() {
            if event.kind == "stop_failed" {
                stop_failed_broadcasts += 1;
            }
        }
        match outcome {
            StopOutcome::Accepted => {
                assert_eq!(
                    detail.status,
                    crate::delegation_db::CancelOperationStatus::Accepted
                );
                assert_eq!(
                    detail.targets[0].outcome,
                    crate::delegation_db::CancelTargetOutcome::Cancelling
                );
                assert_eq!(detail.targets[0].error_code, None);
                assert_eq!(stop_failed_count, 0);
                assert_eq!(stop_failed_broadcasts, 0);
                let delegation = h
                    .state
                    .store
                    .find_delegation_for_account(&h.dlg_id, 1)
                    .unwrap()
                    .unwrap();
                assert!(!delegation.state.is_terminal());
            }
            StopOutcome::Failed => {
                assert_eq!(
                    detail.status,
                    crate::delegation_db::CancelOperationStatus::Failed
                );
                assert_eq!(
                    detail.targets[0].outcome,
                    crate::delegation_db::CancelTargetOutcome::Failed
                );
                assert_eq!(
                    detail.targets[0].error_code.as_deref(),
                    Some("query_failed")
                );
                assert_eq!(stop_failed_count, 1);
                assert_eq!(stop_failed_broadcasts, 1);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }

        let snapshot = h.snapshot(&cancel_id);
        h.send_ack_and_wait_pong(&ack).await;
        assert_eq!(h.snapshot(&cancel_id), snapshot);
        assert!(h.chat_events.try_recv().is_err());
        assert!(h.updates.try_recv().is_err());
        stop_timeout_handoff_harness(&mut h).await;
    }

    #[tokio::test]
    async fn cancelled_http_task_retained_accepted_ack_still_converges_once() {
        run_cancelled_http_retained_ack_case(StopOutcome::Accepted, "ca").await;
    }

    #[tokio::test]
    async fn cancelled_http_task_retained_rejected_ack_still_converges_once() {
        run_cancelled_http_retained_ack_case(StopOutcome::Failed, "cr").await;
    }

    enum LateConvergenceFailureTrigger {
        StopFailedInsert,
        SecondTargetUpdate,
    }

    fn inject_late_failure(
        h: &TimeoutHandoffHarness,
        cancel_id: &str,
        trigger: &LateConvergenceFailureTrigger,
    ) {
        let trigger_sql = match trigger {
            LateConvergenceFailureTrigger::StopFailedInsert => format!(
                "CREATE TRIGGER fail_f225_late_stop_failed
                 BEFORE INSERT ON chat_events
                 WHEN NEW.event_id = 'cancel:{cancel_id}:stop_failed'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected_late_stop_failed_failure');
                 END;"
            ),
            LateConvergenceFailureTrigger::SecondTargetUpdate => format!(
                "CREATE TRIGGER fail_f225_second_target_update
                 BEFORE UPDATE ON cancel_operation_targets
                 WHEN OLD.cancel_id = '{cancel_id}'
                   AND OLD.outcome = 'unconfirmed'
                   AND NEW.outcome = 'failed'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected_second_target_update_failure');
                 END;"
            ),
        };
        h.state
            .store
            .conn
            .lock()
            .unwrap()
            .execute_batch(&trigger_sql)
            .unwrap();
    }

    async fn check_matched_timeout_handoff(
        outcome: StopOutcome,
        failure: Option<LateConvergenceFailureTrigger>,
        tag: &str,
    ) {
        let mut h = setup_timeout_handoff_harness(tag).await;
        let closed = crate::delegation::TestCancelSettlementHookHandle::install(&format!(
            "matched-timeout:{}",
            h.dlg_id
        ));
        let cancel = h.start_cancel();
        h.expect_stop().await;
        let id = h.cancel_id();
        if let Some(trigger) = &failure {
            inject_late_failure(&h, &id, trigger);
        }
        let hook = h.pause_matched_reader(outcome).await;
        TimeoutHandoffHarness::wait_settlement_hook(&closed).await;
        let before = h.snapshot(&id);
        assert_eq!(before.target_error.as_deref(), Some("cancel_unconfirmed"));
        assert!(h.updates.try_recv().is_err());
        h.resume_reader(hook).await;
        closed.release();
        let (status, body) = tokio::time::timeout(Duration::from_secs(2), cancel)
            .await
            .unwrap()
            .unwrap();
        if failure.is_some() {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body["error"], "internal_error");
            assert_eq!(h.snapshot(&id), before, "second transaction must roll back");
            // The same trigger also rejects a genuinely independent late ACK.
            let log = h._dir.path().join("late-ack.log");
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::ERROR)
                .with_writer(std::fs::File::create(&log).unwrap())
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            h.send_ack_and_wait_pong(&h.ack(outcome)).await;
            let logged = std::fs::read_to_string(log).unwrap();
            assert!(logged.contains("late_chat_stop_ack_persistence_failed"));
            assert!(logged.contains("late_entry"));
            assert!(!logged.contains("injected_"));
            assert!(!logged.contains(&h.child_req));
            assert!(!logged.contains(&id));
            assert_eq!(h.snapshot(&id), before);
        } else {
            assert_eq!(h.updates.try_recv().unwrap(), h.dlg_id);
            assert!(
                h.updates.try_recv().is_err(),
                "duplicate handoff notification"
            );
            if outcome == StopOutcome::Accepted {
                assert_eq!(status, StatusCode::ACCEPTED);
                assert_eq!(body["targets"][0]["outcome"], "cancelling");
            } else {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(body["targets"][0]["error_code"], "query_failed");
                assert_eq!(h.chat_events.try_recv().unwrap().kind, "stop_failed");
            }
            let snapshot = h.snapshot(&id);
            assert_eq!(
                snapshot.chat_events,
                before.chat_events + i64::from(outcome == StopOutcome::Failed)
            );
            h.send_ack_and_wait_pong(&h.ack(outcome)).await;
            assert_eq!(h.snapshot(&id), snapshot);
        }
        assert!(h.updates.try_recv().is_err());
        assert!(h.chat_events.try_recv().is_err());
        assert!(h.stop_outbound.try_recv().is_err());
        stop_timeout_handoff_harness(&mut h).await;
    }

    #[tokio::test(start_paused = true)]
    async fn matched_timeout_accepted_notifies_once() {
        check_matched_timeout_handoff(StopOutcome::Accepted, None, "mta").await;
    }

    #[tokio::test(start_paused = true)]
    async fn matched_timeout_failed_notifies_once() {
        check_matched_timeout_handoff(StopOutcome::Failed, None, "mtf").await;
    }

    #[tokio::test(start_paused = true)]
    async fn matched_timeout_stop_failed_insert_returns_500() {
        check_matched_timeout_handoff(
            StopOutcome::Failed,
            Some(LateConvergenceFailureTrigger::StopFailedInsert),
            "mti",
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn matched_timeout_target_update_returns_500() {
        check_matched_timeout_handoff(
            StopOutcome::Failed,
            Some(LateConvergenceFailureTrigger::SecondTargetUpdate),
            "mtu",
        )
        .await;
    }

    async fn run_handoff_late_persistence_failure_case(
        trigger: LateConvergenceFailureTrigger,
        tag: &str,
    ) {
        let mut h = setup_timeout_handoff_harness(tag).await;
        let settlement_hook = crate::delegation::TestCancelSettlementHookHandle::install(&h.dlg_id);
        let state_for_cancel = h.state.clone();
        let dlg_for_task = h.dlg_id.clone();
        let idem_for_task = h.idem_key.clone();
        let cancel_task = tokio::spawn(async move {
            call_cancel_http(
                state_for_cancel,
                browser_context(),
                &dlg_for_task,
                &idem_for_task,
                "current_turn",
                2,
            )
            .await
        });
        let stop_frame = tokio::time::timeout(Duration::from_secs(2), h.stop_outbound.recv())
            .await
            .expect("chat_stop must dispatch")
            .expect("stop outbound open");
        assert!(stop_frame.payload.contains(&h.child_req));
        TimeoutHandoffHarness::wait_settlement_hook(&settlement_hook).await;
        let cancel_id = h.cancel_id();
        inject_late_failure(&h, &cancel_id, &trigger);
        let ack = h.ack(StopOutcome::Failed);
        h.send_ack_and_wait_pong(&ack).await;
        settlement_hook.release();

        let (status, body) = tokio::time::timeout(Duration::from_secs(2), cancel_task)
            .await
            .expect("cancel must finish")
            .unwrap();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"], "internal_error");

        let detail = h
            .state
            .store
            .read_cancel_operation_detail(&cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail.status,
            crate::delegation_db::CancelOperationStatus::Unconfirmed
        );
        assert_eq!(
            detail.targets[0].outcome,
            crate::delegation_db::CancelTargetOutcome::Unconfirmed
        );
        assert_eq!(
            detail.targets[0].error_code.as_deref(),
            Some("cancel_unconfirmed")
        );
        let stop_failed_count: i64 = h
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
                rusqlite::params![format!("cancel:{cancel_id}:stop_failed")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stop_failed_count, 0);
        let outcome_events: i64 = h
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM delegation_events
                 WHERE delegation_id = ?1 AND kind = 'cancel_outcome'",
                rusqlite::params![&h.dlg_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            outcome_events, 1,
            "second settlement transaction must roll back without partial writes"
        );
        while let Ok(event) = h.chat_events.try_recv() {
            assert_ne!(
                event.kind, "stop_failed",
                "rolled back late convergence must not broadcast stop_failed"
            );
        }
        assert!(h.updates.try_recv().is_err());

        // After the injected failure is removed, a retried same-generation ACK
        // still converges through the strict late path exactly once.
        let drop_sql = match trigger {
            LateConvergenceFailureTrigger::StopFailedInsert => {
                "DROP TRIGGER fail_f225_late_stop_failed;"
            }
            LateConvergenceFailureTrigger::SecondTargetUpdate => {
                "DROP TRIGGER fail_f225_second_target_update;"
            }
        };
        h.state
            .store
            .conn
            .lock()
            .unwrap()
            .execute_batch(drop_sql)
            .unwrap();
        h.send_ack_and_wait_pong(&ack).await;
        let detail = h
            .state
            .store
            .read_cancel_operation_detail(&cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail.status,
            crate::delegation_db::CancelOperationStatus::Failed
        );
        assert_eq!(
            detail.targets[0].outcome,
            crate::delegation_db::CancelTargetOutcome::Failed
        );
        assert_eq!(
            detail.targets[0].error_code.as_deref(),
            Some("query_failed")
        );
        let stop_failed_count: i64 = h
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_events WHERE event_id = ?1 AND kind = 'stop_failed'",
                rusqlite::params![format!("cancel:{cancel_id}:stop_failed")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stop_failed_count, 1);
        let broadcast = h
            .chat_events
            .try_recv()
            .expect("retried ACK must broadcast stop_failed once");
        assert_eq!(broadcast.kind, "stop_failed");
        assert!(h.chat_events.try_recv().is_err());
        assert_eq!(h.updates.try_recv().unwrap(), h.dlg_id);
        assert!(h.updates.try_recv().is_err());
        stop_timeout_handoff_harness(&mut h).await;
    }

    #[tokio::test]
    async fn handoff_late_stop_failed_insert_failure_returns_500_without_partial_writes() {
        run_handoff_late_persistence_failure_case(
            LateConvergenceFailureTrigger::StopFailedInsert,
            "sf",
        )
        .await;
    }

    #[tokio::test]
    async fn handoff_late_second_target_update_failure_returns_500_without_partial_writes() {
        run_handoff_late_persistence_failure_case(
            LateConvergenceFailureTrigger::SecondTargetUpdate,
            "su",
        )
        .await;
    }

    fn seed_unconfirmed_continuation_turn(
        fixture: &ConnectionFixture,
        delegation_id: &str,
        parent_session_id: &str,
        child_session_id: &str,
        initial_request_id: &str,
        continuation_request_id: &str,
        cancel_id: &str,
    ) {
        let idem_key = format!("idem-{cancel_id}");
        seed_delegation_child_on_fixture(
            fixture,
            delegation_id,
            parent_session_id,
            child_session_id,
            initial_request_id,
            &format!("rk-{delegation_id}"),
        );
        fixture
            .state
            .store
            .append_chat_event(NewChatEvent {
                session_id: child_session_id.to_owned(),
                request_id: initial_request_id.to_owned(),
                daemon_seq: None,
                event_id: None,
                kind: "terminal".into(),
                payload: json!({"kind": "terminal", "status": "succeeded"}).to_string(),
                interaction: None,
                expire_interactions: false,
                now: 12,
            })
            .unwrap();
        {
            let conn = fixture.state.store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO chat_requests (
                    request_id, session_id, account_id, environment_id, instance_id,
                    directory, canonical_directory, provider_id, model_id, variant,
                    text, references_json, state, attempt_id, created_at, updated_at
                 ) VALUES (
                    ?1, ?2, 1, ?3, 'opencode-work', '/tmp/work', '/tmp/work',
                    'openai', 'gpt-5', 'default', 'continuation', '[]', 'accepted',
                    ?4, 12, 12
                 )",
                rusqlite::params![
                    continuation_request_id,
                    child_session_id,
                    &fixture.environment_id,
                    format!("att_{continuation_request_id}")
                ],
            )
            .unwrap();
        }
        let live = crate::delegation_db::CancelLiveSnapshot {
            env_generations: HashMap::from([(fixture.environment_id.clone(), fixture.generation)]),
            root_supports_interrupt: true,
        };
        let created = fixture
            .state
            .store
            .begin_cancel_operation(
                crate::delegation_db::BeginCancelParams {
                    cancel_id,
                    account_id: 1,
                    target_delegation_id: delegation_id,
                    scope: clowder_protocol::DelegationCancelScope::CurrentTurn,
                    expectation: crate::delegation_db::ControllerExpectation {
                        identity: crate::delegation_db::ControllerIdentity {
                            kind: clowder_protocol::DelegationPrincipalKind::ParentSession,
                            id: parent_session_id,
                        },
                        expected_epoch: Some(1),
                        bearer_token_id: None,
                    },
                    expected_controller_epoch: 1,
                    idempotency_key: &idem_key,
                },
                &live,
                100,
            )
            .unwrap();
        assert!(matches!(
            created,
            crate::delegation_db::BeginCancelResult::Created { .. }
        ));
        let settled = fixture
            .state
            .store
            .settle_cancel_operation_target(
                cancel_id,
                delegation_id,
                crate::delegation_db::CancelTargetSettlementInput::ChatStopTransportError(
                    crate::delegation_db::CancelTransportFailure::Timeout,
                ),
                101,
            )
            .unwrap();
        assert!(settled.updated);
    }

    struct LateRejectionCase<'a> {
        outcome: StopOutcome,
        error_code: &'a str,
        stop_failed_error: &'a str,
    }

    async fn assert_late_rejection_ack_fails(
        fixture: &ConnectionFixture,
        delegation_id: &str,
        child_session_id: &str,
        child_request_id: &str,
        cancel_id: &str,
        case: &LateRejectionCase<'_>,
    ) {
        let outcome = case.outcome;
        let expected_error_code = case.error_code;
        let expected_stop_failed_error = case.stop_failed_error;
        let environment_id = fixture.environment_id.clone();
        let generation = fixture.generation;
        fixture
            .state
            .store
            .mark_delegation_lifecycle_uncertain(delegation_id, "target_disconnected", 120)
            .unwrap()
            .expect("delegation must exist");
        let mut chat_events = fixture.state.chat_events.subscribe();
        let mut updates = fixture.state.delegation_updates.subscribe();
        let ack = chat_stop_ack_for_test(
            child_request_id,
            child_session_id,
            &environment_id,
            generation,
            "alice",
            outcome,
        );
        assert!(
            !crate::delegation::handle_chat_stop_ack(
                &fixture.state,
                &environment_id,
                "alice",
                generation,
                &fixture.connection.stop_pending,
                ack.clone(),
            )
            .await
        );
        let detail = fixture
            .state
            .store
            .read_cancel_operation_detail(cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail.status,
            crate::delegation_db::CancelOperationStatus::Failed,
            "late rejection {outcome:?} must converge failed"
        );
        assert_eq!(
            detail.targets[0].outcome,
            crate::delegation_db::CancelTargetOutcome::Failed
        );
        assert_eq!(
            detail.targets[0].error_code.as_deref(),
            Some(expected_error_code)
        );
        let stop_failed_id = format!("cancel:{cancel_id}:stop_failed");
        let payload: String = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT payload FROM chat_events
                 WHERE session_id = ?1 AND event_id = ?2 AND kind = 'stop_failed'",
                rusqlite::params![child_session_id, &stop_failed_id],
                |row| row.get(0),
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["kind"], "stop_failed");
        assert_eq!(parsed["error"], expected_stop_failed_error);
        let broadcast = chat_events
            .try_recv()
            .expect("late rejection must broadcast exactly one stop_failed");
        assert_eq!(broadcast.account_id, 1);
        assert_eq!(broadcast.session_id, child_session_id);
        assert_eq!(broadcast.request_id, child_request_id);
        assert_eq!(broadcast.kind, "stop_failed");
        assert_eq!(broadcast.payload, payload);
        assert_eq!(updates.try_recv().unwrap(), delegation_id);
        assert!(chat_events.try_recv().is_err());
        assert!(updates.try_recv().is_err());
        let snapshot = late_ack_snapshot(fixture, cancel_id, delegation_id, child_session_id);
        assert!(
            !crate::delegation::handle_chat_stop_ack(
                &fixture.state,
                &environment_id,
                "alice",
                generation,
                &fixture.connection.stop_pending,
                ack,
            )
            .await
        );
        assert_eq!(
            late_ack_snapshot(fixture, cancel_id, delegation_id, child_session_id),
            snapshot,
            "duplicate late rejection {outcome:?} must perform zero writes"
        );
        assert!(chat_events.try_recv().is_err());
        assert!(updates.try_recv().is_err());
    }

    #[tokio::test]
    async fn late_chat_stop_ack_rejections_converge_failed_under_uncertain_lifecycle() {
        let fixture = connection_fixture();
        let cases = [
            (
                StopOutcome::Unauthorized,
                "binding_mismatch",
                "unauthorized",
            ),
            (
                StopOutcome::Conflict,
                "invalid_state_transition",
                "conflict",
            ),
            (StopOutcome::Failed, "query_failed", "stop_failed"),
            (
                StopOutcome::NotActive,
                "invalid_state_transition",
                "not_active",
            ),
        ];
        for (idx, case) in cases.into_iter().enumerate() {
            let (outcome, error_code, stop_failed_error) = case;
            let dlg_id = format!("dlg_f225_late_rej_{idx}_0123456789");
            let parent_id = format!("ses_f225_late_p_{idx}_0123456789");
            let child_id = format!("ses_f225_late_c_{idx}_0123456789");
            let child_req = format!("creq_f225_late_r_{idx}_0123456789");
            let cancel_id = format!("can_f225_late_k_{idx}_0123456789");
            seed_unconfirmed_current_turn(
                &fixture,
                &dlg_id,
                &parent_id,
                &child_id,
                &child_req,
                &cancel_id,
                &format!("idem-f225-late-{idx}"),
            );
            assert_late_rejection_ack_fails(
                &fixture,
                &dlg_id,
                &child_id,
                &child_req,
                &cancel_id,
                &LateRejectionCase {
                    outcome,
                    error_code,
                    stop_failed_error,
                },
            )
            .await;
        }

        // Continuation turn under uncertain lifecycle also converges failed.
        let dlg_id = "dlg_f225_late_cont_0123456789";
        let parent_id = "ses_f225_late_cont_p_0123456789";
        let child_id = "ses_f225_late_cont_c_0123456789";
        let initial_req = "creq_f225_late_cont_i_0123456789";
        let continuation_req = "creq_f225_late_cont_n_0123456789";
        let cancel_id = "can_f225_late_cont_k_0123456789";
        seed_unconfirmed_continuation_turn(
            &fixture,
            dlg_id,
            parent_id,
            child_id,
            initial_req,
            continuation_req,
            cancel_id,
        );
        assert_late_rejection_ack_fails(
            &fixture,
            dlg_id,
            child_id,
            continuation_req,
            cancel_id,
            &LateRejectionCase {
                outcome: StopOutcome::NotActive,
                error_code: "invalid_state_transition",
                stop_failed_error: "not_active",
            },
        )
        .await;
    }

    #[tokio::test]
    async fn handler_cancel_takeover_before_and_after_commit() {
        use crate::db::test_control_sync::{
            ControlHookResetGuard, HOOK_ENTER_TIMEOUT, HOOK_RELEASE_TIMEOUT, HookWaitOutcome,
            WORKER_RECLAIM_TIMEOUT,
        };

        let mut fixture = connection_fixture();
        fixture.targets.set_interrupt_capability(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            true,
        );
        fixture.targets.set_instance_tool(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            "opencode",
        );
        fixture.targets.set_delegation_capability(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            true,
        );
        let dlg_id = "dlg_h17_root_0123456789abcde";
        let parent_id = "ses_h17_parent_0123456789abc";
        let child_id = "ses_h17_child_0123456789abcd";
        let child_req = "creq_h17_child_0123456789abc";
        seed_delegation_child_on_fixture(
            &fixture,
            dlg_id,
            parent_id,
            child_id,
            child_req,
            "rk-h17-p1",
        );

        // Takeover 1 -> 2 to HttpBrowser.
        let (ts, tb) =
            call_takeover_http(fixture.state.clone(), browser_context(), dlg_id, 1).await;
        assert_eq!(ts, StatusCode::OK);
        assert_eq!(tb["controller_epoch"], 2);

        // Seed queued supplement to verify zero mutation on takeover-before-commit.
        fixture
            .state
            .store
            .enqueue_delegation_supplement(
                "que_h17_supp_0123456789abcde",
                1,
                dlg_id,
                child_id,
                clowder_protocol::DelegationPrincipalKind::HttpBrowser,
                "account:1",
                2,
                "idem-q-h17",
                "queued item",
                20,
            )
            .unwrap();

        // Part A: takeover-before-commit (epoch 2 vs takeover 2 -> 3) => 409, 0 frames, 0 writes.
        {
            let mut guard =
                ControlHookResetGuard::install(&fixture.state.store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let state = fixture.state.clone();
            let handle = spawn_control(async move {
                let _mark = mark;
                call_cancel_http_raw(
                    state,
                    browser_context(),
                    dlg_id,
                    "idem-h17-before",
                    "child",
                    2,
                )
                .await
            });
            assert!(guard.wait_entered_async(HOOK_ENTER_TIMEOUT).await.is_ok());
            let (ts, tb) =
                call_takeover_http(fixture.state.clone(), browser_context(), dlg_id, 2).await;
            assert_eq!(ts, StatusCode::OK);
            assert_eq!(tb["controller_epoch"], 3);
            guard.release();
            let resp = tokio::time::timeout(WORKER_RECLAIM_TIMEOUT, handle)
                .await
                .expect("cancel must finish")
                .unwrap();
            let (st, js) = read_response_json(resp).await;
            assert_eq!(st, StatusCode::CONFLICT);
            assert_eq!(js["error"], "stale_controller_epoch");
            assert!(
                fixture
                    .connection
                    .delegation_cancel_outbound
                    .try_recv()
                    .is_err()
            );
            let op_count: i64 = fixture
                .state
                .store
                .conn
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM cancel_operations", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(op_count, 0);
            // Under #116, winning takeover(2 -> 3) proactively marks the epoch-2 queued
            // supplement `epoch_invalidated` (never `cancelled` by the fenced cancel).
            let q_state: String = fixture
                .state
                .store
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT state FROM queued_supplements WHERE queue_id = 'que_h17_supp_0123456789abcde'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(q_state, "epoch_invalidated");
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
        }

        // Part B: takeover-after-commit (committed at epoch 3, takeover 3 -> 4 to token A while
        // Stage 3 awaits ACK -> converges cleanly, old controller replay & new cancel both 409).
        // Seed a fresh epoch-3 supplement so Part B verifies `cancelled_supplements_count == 1`.
        fixture
            .state
            .store
            .enqueue_delegation_supplement(
                "que_h17_e3_0123456789abcdef0",
                1,
                dlg_id,
                child_id,
                clowder_protocol::DelegationPrincipalKind::HttpBrowser,
                "account:1",
                3,
                "idem-q-h17-e3",
                "epoch 3 queued item",
                25,
            )
            .unwrap();
        let token_a = bearer_context_with_scopes(
            &fixture,
            "tok_h17_ctrl_a_0123456789abc",
            "clw_token_h17_ctrl_a_000000000000000000000000000",
            &[
                crate::token::Capability::Delegation,
                crate::token::Capability::ControlStop,
            ],
        );
        let state_for_cancel = fixture.state.clone();
        let cancel_task = tokio::spawn(async move {
            call_cancel_http(
                state_for_cancel,
                browser_context(),
                dlg_id,
                "idem-h17-after",
                "child",
                3,
            )
            .await
        });

        let outbound = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.delegation_cancel_outbound.recv(),
        )
        .await
        .expect("delegation_cancel must dispatch")
        .unwrap();
        let cancel_frame: clowder_protocol::DelegationCancel =
            serde_json::from_str(&outbound.payload).unwrap();

        // Takeover 3 -> 4 to Token A AFTER commit while cancel ACK is still in flight.
        let (ts, tb) = call_takeover_http(fixture.state.clone(), token_a.clone(), dlg_id, 3).await;
        assert_eq!(ts, StatusCode::OK);
        assert_eq!(tb["controller_epoch"], 4);

        // Daemon replies Cancelling ACK -> Stage 3 settles cleanly despite takeover!
        let ack = clowder_protocol::DelegationCancelAck {
            message_type: DELEGATION_CANCEL_ACK_TYPE.to_owned(),
            cancel_id: cancel_frame.cancel_id.clone(),
            delegation_id: dlg_id.to_owned(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: fixture.generation,
            ok: true,
            outcome: clowder_protocol::DelegationCancelAckOutcome::Cancelling,
            error: None,
        };
        assert!(crate::delegation::handle_delegation_cancel_ack(
            &fixture.state,
            &fixture.environment_id,
            fixture.generation,
            &fixture.connection.delegation_cancel_pending,
            ack,
        ));
        let (st, body) = cancel_task.await.unwrap();
        assert_eq!(st, StatusCode::ACCEPTED);
        assert_eq!(body["status"], "accepted");
        assert_eq!(body["targets"][0]["outcome"], "cancelling");
        assert_eq!(body["cancelled_supplements_count"], 1);

        // Authoritative delegation_event(Terminal(Cancelled)) converges the committed cancel op!
        let term = clowder_protocol::DelegationEventFrame {
            message_type: clowder_protocol::DELEGATION_EVENT_TYPE.to_owned(),
            delegation_id: dlg_id.to_owned(),
            child_request_id: child_req.to_owned(),
            child_session_id: child_id.to_owned(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: fixture.generation,
            daemon_seq: 1,
            event_id: format!("{child_req}:1"),
            event: clowder_protocol::DelegationEventData::Terminal {
                state: clowder_protocol::DelegationTerminalState::Cancelled,
                error_code: None,
                summary: None,
            },
        };
        assert!(
            crate::delegation::handle_delegation_event(
                &fixture.state,
                &fixture.environment_id,
                fixture.generation,
                term,
            )
            .is_some()
        );
        let detail = fixture
            .state
            .store
            .read_cancel_operation_detail(&cancel_frame.cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail.status,
            crate::delegation_db::CancelOperationStatus::Confirmed
        );
        assert_eq!(
            detail.targets[0].outcome,
            crate::delegation_db::CancelTargetOutcome::Cancelled
        );

        // Old controller (Browser, epoch 3) replay and new cancel both fail with 409 stale_controller_epoch.
        let (replay_st, replay_js) = call_cancel_http(
            fixture.state.clone(),
            browser_context(),
            dlg_id,
            "idem-h17-after",
            "child",
            3,
        )
        .await;
        assert_eq!(replay_st, StatusCode::CONFLICT);
        assert_eq!(replay_js["error"], "stale_controller_epoch");

        let (new_st, new_js) = call_cancel_http(
            fixture.state.clone(),
            browser_context(),
            dlg_id,
            "idem-h17-old-new",
            "child",
            3,
        )
        .await;
        assert_eq!(new_st, StatusCode::CONFLICT);
        assert_eq!(new_js["error"], "stale_controller_epoch");
    }

    #[tokio::test]
    async fn handler_cancel_settlement_write_failure_returns_500_without_stale_state() {
        let mut fixture = connection_fixture();
        fixture.targets.set_instance_tool(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            "opencode",
        );
        fixture.targets.set_delegation_capability(
            &fixture.environment_id,
            fixture.generation,
            "opencode-work",
            true,
        );

        // Part A: Single-target settlement write failure rolls back target tx and returns 500.
        let dlg_single = "dlg_h28_single_0123456789abc";
        let parent_single = "ses_h28_p1_0123456789abcdef0";
        let child_single = "ses_h28_c1_0123456789abcdef0";
        let creq_single = "creq_h28_c1_0123456789abcdef";
        seed_delegation_child_on_fixture(
            &fixture,
            dlg_single,
            parent_single,
            child_single,
            creq_single,
            "rk-h28-single",
        );
        let (ts, _) =
            call_takeover_http(fixture.state.clone(), browser_context(), dlg_single, 1).await;
        assert_eq!(ts, StatusCode::OK);

        fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_h28_single_outcome
                 BEFORE INSERT ON delegation_events
                 WHEN NEW.kind = 'cancel_outcome' AND NEW.delegation_id = '{dlg_single}'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected_single_settlement_failure');
                 END;"
            ))
            .unwrap();

        let state_a = fixture.state.clone();
        let task_a = tokio::spawn(async move {
            call_cancel_http(
                state_a,
                browser_context(),
                dlg_single,
                "idem-h28-single",
                "child",
                2,
            )
            .await
        });
        let out_a = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.delegation_cancel_outbound.recv(),
        )
        .await
        .expect("single cancel frame must dispatch")
        .unwrap();
        let frame_a: clowder_protocol::DelegationCancel =
            serde_json::from_str(&out_a.payload).unwrap();
        assert!(crate::delegation::handle_delegation_cancel_ack(
            &fixture.state,
            &fixture.environment_id,
            fixture.generation,
            &fixture.connection.delegation_cancel_pending,
            clowder_protocol::DelegationCancelAck {
                message_type: DELEGATION_CANCEL_ACK_TYPE.to_owned(),
                cancel_id: frame_a.cancel_id.clone(),
                delegation_id: dlg_single.to_owned(),
                environment_id: fixture.environment_id.clone(),
                connection_generation: fixture.generation,
                ok: true,
                outcome: clowder_protocol::DelegationCancelAckOutcome::Cancelling,
                error: None,
            },
        ));
        let (st_a, body_a) = task_a.await.unwrap();
        assert_eq!(st_a, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body_a["error"], "internal_error");

        // Verify target transaction rolled back completely: outcome is still `pending`, 0 cancel_outcome rows.
        let detail_a = fixture
            .state
            .store
            .read_cancel_operation_detail(&frame_a.cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail_a.status,
            crate::delegation_db::CancelOperationStatus::Accepted
        );
        assert_eq!(
            detail_a.targets[0].outcome,
            crate::delegation_db::CancelTargetOutcome::Pending
        );
        let outcome_events_a: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'cancel_outcome'",
                rusqlite::params![dlg_single],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(outcome_events_a, 0);

        fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_h28_single_outcome;")
            .unwrap();

        // Part B: Multi-target tree where target 1 (root) commits and target 2 (child) fails
        // settlement write -> target 1 stays committed, target 2 rolls back, HTTP returns 500,
        // and same-key replay observes authoritative DB state (target1=cancelling, target2=pending).
        let dlg_root = "dlg_h28_tree_r_0123456789abc";
        let dlg_child = "dlg_h28_tree_c_0123456789abc";
        let parent_tree = "ses_h28_tp_0123456789abcdef0";
        let root_child_sid = "ses_h28_tr_0123456789abcdef0";
        let leaf_child_sid = "ses_h28_tl_0123456789abcdef0";
        let root_creq = "creq_h28_tr_0123456789abcdef";
        let leaf_creq = "creq_h28_tl_0123456789abcdef";
        seed_delegation_child_on_fixture(
            &fixture,
            dlg_root,
            parent_tree,
            root_child_sid,
            root_creq,
            "rk-h28-tree-r",
        );
        // Create depth-2 child under root_child_sid (owned by ParentSession).
        let leaf_new = crate::delegation_db::NewDelegation {
            id: dlg_child,
            account_id: 1,
            parent_session_id: root_child_sid,
            caller_kind: clowder_protocol::DelegationPrincipalKind::ParentSession,
            caller_id: root_child_sid,
            parent_environment_id: Some(&fixture.environment_id),
            request_key: "rk-h28-tree-c",
            fingerprint: &"b".repeat(64),
            target_environment_id: &fixture.environment_id,
            target_instance_id: "opencode-work",
            target_system_account: "alice",
            target_directory: "/tmp/work",
            target_canonical_directory: "/tmp/work",
            target_provider_id: "openai",
            target_model_id: "gpt-5",
            target_variant: "default",
            task_text: "leaf task",
            references_json: "[]",
            child_request_id: leaf_creq,
            reserved_child_session_id: leaf_child_sid,
            target_connection_generation: fixture.generation,
        };
        assert!(matches!(
            fixture
                .state
                .store
                .create_delegation_with_controller(leaf_new, None, None, 12)
                .unwrap(),
            crate::delegation_db::StartDelegationResult::Created(_)
        ));
        fixture
            .state
            .store
            .confirm_delegation_child_session(
                dlg_child,
                leaf_creq,
                leaf_child_sid,
                fixture.generation,
                13,
            )
            .unwrap();
        let (ts, _) =
            call_takeover_http(fixture.state.clone(), browser_context(), dlg_root, 1).await;
        assert_eq!(ts, StatusCode::OK);

        // Fail ONLY the second target's `cancel_outcome` insert.
        fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_h28_tree_child_outcome
                 BEFORE INSERT ON delegation_events
                 WHEN NEW.kind = 'cancel_outcome' AND NEW.delegation_id = '{dlg_child}'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected_child_settlement_failure');
                 END;"
            ))
            .unwrap();

        let state_b = fixture.state.clone();
        let task_b = tokio::spawn(async move {
            call_cancel_http(
                state_b,
                browser_context(),
                dlg_root,
                "idem-h28-tree",
                "tree",
                2,
            )
            .await
        });

        let mut tree_cancel_id = String::new();
        for _ in 0..2 {
            let out = tokio::time::timeout(
                Duration::from_secs(2),
                fixture.connection.delegation_cancel_outbound.recv(),
            )
            .await
            .expect("tree cancel frame must dispatch")
            .unwrap();
            let frame: clowder_protocol::DelegationCancel =
                serde_json::from_str(&out.payload).unwrap();
            tree_cancel_id = frame.cancel_id.clone();
            assert!(crate::delegation::handle_delegation_cancel_ack(
                &fixture.state,
                &fixture.environment_id,
                fixture.generation,
                &fixture.connection.delegation_cancel_pending,
                clowder_protocol::DelegationCancelAck {
                    message_type: DELEGATION_CANCEL_ACK_TYPE.to_owned(),
                    cancel_id: frame.cancel_id,
                    delegation_id: frame.delegation_id,
                    environment_id: fixture.environment_id.clone(),
                    connection_generation: fixture.generation,
                    ok: true,
                    outcome: clowder_protocol::DelegationCancelAckOutcome::Cancelling,
                    error: None,
                },
            ));
        }
        let (st_b, body_b) = task_b.await.unwrap();
        assert_eq!(st_b, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body_b["error"], "internal_error");

        // Verify target 1 (root) stayed committed (`cancelling`) while target 2 (child) rolled back (`pending`).
        let detail_b = fixture
            .state
            .store
            .read_cancel_operation_detail(&tree_cancel_id)
            .unwrap()
            .unwrap();
        let root_target = detail_b
            .targets
            .iter()
            .find(|t| t.delegation_id == dlg_root)
            .unwrap();
        let child_target = detail_b
            .targets
            .iter()
            .find(|t| t.delegation_id == dlg_child)
            .unwrap();
        assert_eq!(
            root_target.outcome,
            crate::delegation_db::CancelTargetOutcome::Cancelling
        );
        assert_eq!(
            child_target.outcome,
            crate::delegation_db::CancelTargetOutcome::Pending
        );
        let child_outcome_events: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'cancel_outcome'",
                rusqlite::params![dlg_child],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(child_outcome_events, 0);

        // Same-key replay returns the real authoritative DB state (no writes, no frames).
        let (replay_st, replay_body) = call_cancel_http(
            fixture.state.clone(),
            browser_context(),
            dlg_root,
            "idem-h28-tree",
            "tree",
            2,
        )
        .await;
        assert_eq!(replay_st, StatusCode::ACCEPTED);
        assert_eq!(replay_body["idempotent_replay"], true);
        assert_eq!(replay_body["status"], "accepted");
        let replay_targets = replay_body["targets"].as_array().unwrap();
        let replay_root = replay_targets
            .iter()
            .find(|t| t["delegation_id"] == dlg_root)
            .unwrap();
        let replay_child = replay_targets
            .iter()
            .find(|t| t["delegation_id"] == dlg_child)
            .unwrap();
        assert_eq!(replay_root["outcome"], "cancelling");
        assert_eq!(replay_child["outcome"], "pending");
        assert!(
            fixture
                .connection
                .delegation_cancel_outbound
                .try_recv()
                .is_err()
        );

        // Drop trigger and verify a full-success cancel re-reads authoritative settled DB state.
        fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_h28_tree_child_outcome;")
            .unwrap();
        let state_c = fixture.state.clone();
        let task_c = tokio::spawn(async move {
            call_cancel_http(
                state_c,
                browser_context(),
                dlg_root,
                "idem-h28-tree-ok",
                "tree",
                2,
            )
            .await
        });
        for _ in 0..2 {
            let out = tokio::time::timeout(
                Duration::from_secs(2),
                fixture.connection.delegation_cancel_outbound.recv(),
            )
            .await
            .expect("second tree cancel frame must dispatch")
            .unwrap();
            let frame: clowder_protocol::DelegationCancel =
                serde_json::from_str(&out.payload).unwrap();
            assert!(crate::delegation::handle_delegation_cancel_ack(
                &fixture.state,
                &fixture.environment_id,
                fixture.generation,
                &fixture.connection.delegation_cancel_pending,
                clowder_protocol::DelegationCancelAck {
                    message_type: DELEGATION_CANCEL_ACK_TYPE.to_owned(),
                    cancel_id: frame.cancel_id,
                    delegation_id: frame.delegation_id,
                    environment_id: fixture.environment_id.clone(),
                    connection_generation: fixture.generation,
                    ok: true,
                    outcome: clowder_protocol::DelegationCancelAckOutcome::Cancelling,
                    error: None,
                },
            ));
        }
        let (st_c, body_c) = task_c.await.unwrap();
        assert_eq!(st_c, StatusCode::ACCEPTED);
        assert_eq!(body_c["status"], "accepted");
        for target in body_c["targets"].as_array().unwrap() {
            assert_eq!(target["outcome"], "cancelling");
        }
    }

    async fn call_enqueue_supplement_http_raw(
        state: AppState,
        context: AuthContext,
        delegation_id: &str,
        idem_key: &str,
        text: &str,
        expected_epoch: i64,
    ) -> Response {
        let mut headers = match &context.method {
            AuthMethod::Browser(_) => browser_mutation_headers(None),
            AuthMethod::Bearer(_) => HeaderMap::new(),
        };
        headers.insert("idempotency-key", HeaderValue::from_str(idem_key).unwrap());
        let body = serde_json::json!({
            "text": text,
            "expected_controller_epoch": expected_epoch,
        })
        .to_string();
        crate::delegation::enqueue_delegation_supplement_http(
            State(state),
            Extension(context),
            AxumPath(delegation_id.to_owned()),
            headers,
            format!("https://test.local/api/delegations/{delegation_id}/supplements")
                .parse()
                .unwrap(),
            axum::body::Body::from(body),
        )
        .await
    }

    async fn call_enqueue_supplement_http(
        state: AppState,
        context: AuthContext,
        delegation_id: &str,
        idem_key: &str,
        text: &str,
        expected_epoch: i64,
    ) -> (StatusCode, serde_json::Value) {
        let resp = call_enqueue_supplement_http_raw(
            state,
            context,
            delegation_id,
            idem_key,
            text,
            expected_epoch,
        )
        .await;
        read_response_json(resp).await
    }

    /// #116 Group #13 (HTTP handler): takeover-before-commit deterministic race on
    /// `enqueue_delegation_supplement_http` returns `409 stale_controller_epoch`
    /// with 0 rows and 0 events while takeover invalidates existing epoch-2 queued items.
    #[tokio::test]
    async fn queue_takeover_before_commit_deterministic_race() {
        use crate::db::test_control_sync::{
            ControlHookResetGuard, HOOK_ENTER_TIMEOUT, HOOK_RELEASE_TIMEOUT, HookWaitOutcome,
            WORKER_RECLAIM_TIMEOUT,
        };

        let fixture = connection_fixture();
        let dlg_id = "dlg_q13_h_0123456789abcdef01";
        let parent_id = "ses_q13_hp_0123456789abcdef0";
        let child_id = "ses_q13_hc_0123456789abcdef0";
        let child_req = "creq_q13_h_0123456789abcdef0";
        seed_delegation_child_on_fixture(
            &fixture,
            dlg_id,
            parent_id,
            child_id,
            child_req,
            "rk-q13-h1",
        );

        let (ts, tb) =
            call_takeover_http(fixture.state.clone(), browser_context(), dlg_id, 1).await;
        assert_eq!(ts, StatusCode::OK);
        assert_eq!(tb["controller_epoch"], 2);

        let (s1, b1) = call_enqueue_supplement_http(
            fixture.state.clone(),
            browser_context(),
            dlg_id,
            "idem-q13-h-1",
            "epoch 2 item",
            2,
        )
        .await;
        assert_eq!(s1, StatusCode::ACCEPTED);
        let q1_id = b1["queue_id"].as_str().unwrap().to_owned();

        {
            let mut guard =
                ControlHookResetGuard::install(&fixture.state.store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let state = fixture.state.clone();
            let handle = spawn_control(async move {
                let _mark = mark;
                call_enqueue_supplement_http_raw(
                    state,
                    browser_context(),
                    dlg_id,
                    "idem-q13-h-race",
                    "stale raced item",
                    2,
                )
                .await
            });
            assert!(guard.wait_entered_async(HOOK_ENTER_TIMEOUT).await.is_ok());
            let (ts2, tb2) =
                call_takeover_http(fixture.state.clone(), browser_context(), dlg_id, 2).await;
            assert_eq!(ts2, StatusCode::OK);
            assert_eq!(tb2["controller_epoch"], 3);
            guard.release();
            let resp = tokio::time::timeout(WORKER_RECLAIM_TIMEOUT, handle)
                .await
                .expect("enqueue must finish")
                .unwrap();
            let (st, js) = read_response_json(resp).await;
            assert_eq!(st, StatusCode::CONFLICT);
            assert_eq!(js["error"], "stale_controller_epoch");
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
        }

        let total_q: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM queued_supplements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total_q, 1);
        let q1_state: String = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                rusqlite::params![q1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(q1_state, "epoch_invalidated");
    }

    /// #116 Group #23 (Server handler): Duplicate `chat_sync_batch` terminal after
    /// crash converges q1 once, spawns q2 once (cross-generation waits for
    /// `chat_sync_done(Synced)`), repeat Duplicate/sync_done is 0-frame, and two
    /// distinct `Store` instances sharing the same `delegation_id` never collide.
    #[tokio::test]
    async fn queue_sync_duplicate_terminal_after_crash_converges_head_and_materializes_next_once() {
        let mut fixture_a = connection_fixture();
        let mut fixture_b = connection_fixture();
        let shared_dlg_id = "dlg_q23_shared_0123456789abc";
        let parent_id = "ses_q23_par_0123456789abcdef";
        let child_id = "ses_q23_chd_0123456789abcdef";
        let child_req = "creq_q23_0123456789abcdef012";

        for fixture in [&fixture_a, &fixture_b] {
            seed_delegation_child_on_fixture(
                fixture,
                shared_dlg_id,
                parent_id,
                child_id,
                child_req,
                "rk-q23-shared",
            );
            // Clear the helper's synthetic in-flight chat_request so initial turn is represented
            // purely by the delegation lifecycle.
            fixture
                .state
                .store
                .conn
                .lock()
                .unwrap()
                .execute(
                    "DELETE FROM chat_requests WHERE session_id = ?1",
                    rusqlite::params![child_id],
                )
                .unwrap();
            let (ts, _) =
                call_takeover_http(fixture.state.clone(), browser_context(), shared_dlg_id, 1)
                    .await;
            assert_eq!(ts, StatusCode::OK);
            for (idx, text) in [(1, "q1"), (2, "q2"), (3, "q3")] {
                let (st, _) = call_enqueue_supplement_http(
                    fixture.state.clone(),
                    browser_context(),
                    shared_dlg_id,
                    &format!("idem-q23-{idx}"),
                    text,
                    2,
                )
                .await;
                assert_eq!(st, StatusCode::ACCEPTED);
            }
            // Complete initial turn Succeeded + Delivered.
            let frame = clowder_protocol::DelegationEventFrame {
                message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
                delegation_id: shared_dlg_id.into(),
                child_request_id: child_req.into(),
                child_session_id: child_id.into(),
                environment_id: fixture.environment_id.clone(),
                connection_generation: fixture.generation,
                daemon_seq: 1,
                event_id: format!("{child_req}:1"),
                event: clowder_protocol::DelegationEventData::Terminal {
                    state: clowder_protocol::DelegationTerminalState::Succeeded,
                    error_code: None,
                    summary: None,
                },
            };
            let _ = fixture
                .state
                .store
                .append_daemon_delegation_event_with_chat_events(&frame, 20)
                .unwrap();
            let _ = fixture
                .state
                .store
                .project_delegation_result_to_parent(shared_dlg_id, 21)
                .unwrap();
        }

        // On Store A: claim q1 -> commit Terminal(succeeded) to chat_events -> crash before convergence -> restart -> uncertain.
        let claimed_a1 = fixture_a
            .state
            .store
            .claim_next_queued_supplement(
                shared_dlg_id,
                fixture_a.generation,
                "att_q23_a1_0123456789abcdef",
                22,
            )
            .unwrap()
            .unwrap();
        let req_a1 = claimed_a1.materialized_request_id.clone();
        fixture_a
            .state
            .store
            .append_chat_event(crate::db::NewChatEvent {
                session_id: child_id.into(),
                request_id: req_a1.clone(),
                daemon_seq: Some(1),
                event_id: Some(format!("{req_a1}:1")),
                kind: "terminal".into(),
                payload: serde_json::to_string(&ChatEventData::Terminal {
                    status: "succeeded".into(),
                    error: None,
                })
                .unwrap(),
                interaction: None,
                expire_interactions: true,
                now: 23,
            })
            .unwrap();
        let rec = fixture_a
            .state
            .store
            .recover_delegations_on_startup_with_followup(24)
            .unwrap();
        assert_eq!(rec.report.converged_dispatching_supplements, 1);

        // Record pending on Store B for the SAME delegation_id to verify cross-Store isolation.
        crate::delegation::record_pending_recovery_materialization(
            &fixture_b.state.store,
            shared_dlg_id,
        );

        // Replay Duplicate terminal via `handle_chat_sync_batch` on Store A!
        let batch = ChatSyncBatch {
            message_type: CHAT_SYNC_BATCH_TYPE.into(),
            environment_id: fixture_a.environment_id.clone(),
            connection_generation: fixture_a.generation,
            expected_system_account: "alice".into(),
            verified_request_id: None,
            events: vec![clowder_protocol::ChatSyncEvent {
                session_id: child_id.into(),
                request_id: req_a1.clone(),
                event_id: format!("{req_a1}:1"),
                daemon_seq: 1,
                event: ChatEventData::Terminal {
                    status: "succeeded".into(),
                    error: None,
                },
            }],
        };
        let acks = handle_chat_sync_batch(
            &fixture_a.state,
            &fixture_a.environment_id,
            "alice",
            fixture_a.generation,
            batch.clone(),
        );
        assert_eq!(acks.len(), 1);

        // Store A dispatches q2 ONCE (never resends q1)!
        let outbound_a2 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture_a.connection.chat_outbound.recv(),
        )
        .await
        .expect("q2 chat_submit must dispatch on Store A")
        .unwrap();
        let sub_a2: clowder_protocol::ChatSubmit =
            serde_json::from_str(&outbound_a2.payload).unwrap();
        assert_ne!(sub_a2.request_id, req_a1, "must never resend q1");
        assert_eq!(sub_a2.text, "q2");
        assert!(!sub_a2.allow_create_session);

        // ACK q2 so Store A settles cleanly.
        assert!(fixture_a.targets.complete_chat(
            &fixture_a.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: sub_a2.request_id.clone(),
                session_id: child_id.into(),
                environment_id: fixture_a.environment_id.clone(),
                ok: true,
                error: None,
                interactions: vec![],
                supports_interrupt: true,
                capabilities: None,
            },
        ));
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Repeat Duplicate batch + sync_done + concurrent T1/T2/T3 signals produce ZERO extra frames!
        let _ = handle_chat_sync_batch(
            &fixture_a.state,
            &fixture_a.environment_id,
            "alice",
            fixture_a.generation,
            batch,
        );
        handle_chat_sync_done(
            &fixture_a.state,
            &fixture_a.environment_id,
            "alice",
            fixture_a.generation,
            ChatSyncDone {
                message_type: CHAT_SYNC_DONE_TYPE.into(),
                environment_id: fixture_a.environment_id.clone(),
                connection_generation: fixture_a.generation,
                expected_system_account: "alice".into(),
                sessions: vec![clowder_protocol::ChatSyncSessionStatus {
                    session_id: child_id.into(),
                    state: ChatSyncSessionState::Synced,
                    reason: None,
                    unverified_request_id: None,
                    active_interactions: vec![],
                    interactions: vec![],
                    supports_interrupt: true,
                    capabilities: None,
                }],
            },
            SyncInterruptDeclarations {
                sessions: vec![SyncInterruptDeclaration {
                    supports_interrupt: Some(true),
                }],
            },
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            fixture_a.connection.chat_outbound.try_recv().is_err(),
            "repeat Duplicate and sync_done must emit 0 extra frames"
        );
        assert!(
            fixture_b.connection.chat_outbound.try_recv().is_err(),
            "Store A activity must not trigger Store B"
        );
        // Store B's own pending entry is untouched and still available for Store B!
        assert!(crate::delegation::take_pending_recovery_materialization(
            &fixture_b.state.store,
            shared_dlg_id
        ));
    }

    /// #202 (Server regression): after restart the floor-initialized Presence
    /// issues generation 3 above the persisted target 2. A duplicate terminal
    /// sync defers pending materialization, and `chat_sync_done(Synced)` at
    /// generation 3 reconciles the target and dispatches q2 strictly once.
    #[tokio::test]
    async fn restart_generation_floor_unblocks_supplement_dispatch_once_on_synced() {
        verify_restart_supplement(true).await;
    }

    #[tokio::test]
    async fn restart_supplement_to_legacy_daemon_fails_without_dispatch() {
        verify_restart_supplement(false).await;
    }

    async fn verify_restart_supplement(supports_supplement: bool) {
        let mut fixture = connection_fixture();
        let dlg_id = "dlg_q202_srv_0123456789abcdef";
        let parent_id = "ses_q202_srv_par_0123456789ab";
        let child_id = "ses_q202_srv_chd_0123456789ab";
        let child_req = "creq_q202_srv_0123456789abcdef";
        seed_delegation_child_on_fixture(
            &fixture,
            dlg_id,
            parent_id,
            child_id,
            child_req,
            "rk-q202-server",
        );
        fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM chat_requests WHERE session_id = ?1",
                rusqlite::params![child_id],
            )
            .unwrap();
        let (status, _) =
            call_takeover_http(fixture.state.clone(), browser_context(), dlg_id, 1).await;
        assert_eq!(status, StatusCode::OK);
        for (idx, text) in [(1, "q1"), (2, "q2")] {
            let (status, _) = call_enqueue_supplement_http(
                fixture.state.clone(),
                browser_context(),
                dlg_id,
                &format!("idem-q202-{idx}"),
                text,
                2,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
        }
        let frame = clowder_protocol::DelegationEventFrame {
            message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
            delegation_id: dlg_id.into(),
            child_request_id: child_req.into(),
            child_session_id: child_id.into(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: fixture.generation,
            daemon_seq: 1,
            event_id: format!("{child_req}:1"),
            event: clowder_protocol::DelegationEventData::Terminal {
                state: clowder_protocol::DelegationTerminalState::Succeeded,
                error_code: None,
                summary: None,
            },
        };
        let _ = fixture
            .state
            .store
            .append_daemon_delegation_event_with_chat_events(&frame, 20)
            .unwrap();
        let _ = fixture
            .state
            .store
            .project_delegation_result_to_parent(dlg_id, 21)
            .unwrap();

        // Before the restart, q1 materialized under target generation 2.
        let reconciled = fixture
            .state
            .store
            .reconcile_succeeded_delegation_generation_on_chat_sync(
                &fixture.environment_id,
                "alice",
                2,
                child_id,
                22,
            )
            .unwrap();
        assert_eq!(reconciled.as_deref(), Some(dlg_id));
        let q1 = fixture
            .state
            .store
            .claim_next_queued_supplement(dlg_id, 2, "att_q202_srv_1_0123456789ab", 23)
            .unwrap()
            .unwrap();
        assert!(
            fixture
                .state
                .store
                .settle_dispatching_supplement_materialized(
                    &q1.queue_id,
                    &q1.materialized_request_id,
                    dlg_id,
                    1,
                    &q1.attempt_id,
                    24,
                )
                .unwrap()
        );
        fixture
            .state
            .store
            .append_chat_event(crate::db::NewChatEvent {
                session_id: child_id.into(),
                request_id: q1.materialized_request_id.clone(),
                daemon_seq: Some(1),
                event_id: Some(format!("{}:1", q1.materialized_request_id)),
                kind: "terminal".into(),
                payload: serde_json::to_string(&ChatEventData::Terminal {
                    status: "succeeded".into(),
                    error: None,
                })
                .unwrap(),
                interaction: None,
                expire_interactions: true,
                now: 25,
            })
            .unwrap();

        // Restart: Presence starts above the persisted floor (2 -> first generation 3).
        let floor = fixture
            .state
            .store
            .max_target_connection_generation()
            .unwrap();
        assert_eq!(floor, 2);
        let restarted_presence = Arc::new(Presence::with_initial_floor(floor).unwrap());
        let restarted_targets = Arc::new(TargetBroker::new(Arc::clone(&restarted_presence)));
        let restarted_connection = restarted_targets
            .connect_with_capabilities(
                &fixture.environment_id,
                supplement_capabilities(supports_supplement),
            )
            .unwrap();
        assert_eq!(restarted_connection.generation, 3);
        fixture.presence = Arc::clone(&restarted_presence);
        fixture.targets = Arc::clone(&restarted_targets);
        fixture.state.presence = restarted_presence;
        fixture.state.targets = restarted_targets;
        fixture.connection = restarted_connection;
        fixture.generation = 3;

        // Daemon duplicate terminal at generation 3 cannot dispatch yet because
        // the persisted target is still 2; it records a pending follow-up.
        let batch = ChatSyncBatch {
            message_type: CHAT_SYNC_BATCH_TYPE.into(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: 3,
            expected_system_account: "alice".into(),
            verified_request_id: None,
            events: vec![clowder_protocol::ChatSyncEvent {
                session_id: child_id.into(),
                request_id: q1.materialized_request_id.clone(),
                event_id: format!("{}:1", q1.materialized_request_id),
                daemon_seq: 1,
                event: ChatEventData::Terminal {
                    status: "succeeded".into(),
                    error: None,
                },
            }],
        };
        let acks =
            handle_chat_sync_batch(&fixture.state, &fixture.environment_id, "alice", 3, batch);
        assert_eq!(acks.len(), 1);
        assert!(
            fixture.connection.chat_outbound.try_recv().is_err(),
            "generation 3 must not dispatch before target reconciliation"
        );

        let mut updates = fixture.state.delegation_updates.subscribe();
        // `chat_sync_done(Synced)` reconciles 2 -> 3 and releases q2 once.
        handle_chat_sync_done(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            3,
            ChatSyncDone {
                message_type: CHAT_SYNC_DONE_TYPE.into(),
                environment_id: fixture.environment_id.clone(),
                connection_generation: 3,
                expected_system_account: "alice".into(),
                sessions: vec![clowder_protocol::ChatSyncSessionStatus {
                    session_id: child_id.into(),
                    state: ChatSyncSessionState::Synced,
                    reason: None,
                    unverified_request_id: None,
                    active_interactions: vec![],
                    interactions: vec![],
                    supports_interrupt: true,
                    capabilities: None,
                }],
            },
            SyncInterruptDeclarations {
                sessions: vec![SyncInterruptDeclaration {
                    supports_interrupt: Some(true),
                }],
            },
        );
        if !supports_supplement {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    tokio::select! {
                        _ = fixture.connection.chat_outbound.recv() => panic!("legacy Daemon received q2"),
                        update = updates.recv() => { update.unwrap(); }
                    }
                    let failed: bool = fixture.state.store.conn.lock().unwrap().query_row(
                        "SELECT EXISTS(SELECT 1 FROM queued_supplements q
                         JOIN chat_requests r ON r.request_id = q.materialized_request_id
                         WHERE q.delegation_id = ?1 AND q.text = 'q2'
                         AND q.state = 'failed' AND q.error_code = 'target_unavailable'
                         AND r.state = 'failed' AND r.error = 'tool_unavailable')",
                        [dlg_id], |row| row.get(0)).unwrap();
                    if failed {
                        break;
                    }
                }
            }).await.unwrap();
            assert!(fixture.connection.chat_outbound.try_recv().is_err());
            return;
        }
        let outbound = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("q2 chat_submit must dispatch after Synced reconciliation")
        .unwrap();
        let submit: ChatSubmit = serde_json::from_str(&outbound.payload).unwrap();
        assert_eq!(submit.text, "q2");
        let wire: serde_json::Value = serde_json::from_str(&outbound.payload).unwrap();
        assert_eq!(wire["delegation_generation"], 3);
        assert_ne!(submit.request_id, q1.materialized_request_id);
        assert!(fixture.targets.complete_chat(
            &fixture.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: submit.request_id.clone(),
                session_id: child_id.into(),
                environment_id: fixture.environment_id.clone(),
                ok: true,
                error: None,
                interactions: vec![],
                supports_interrupt: true,
                capabilities: None,
            },
        ));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            fixture.connection.chat_outbound.try_recv().is_err(),
            "q2 must dispatch strictly once"
        );

        // Repeated Synced at the same generation is a zero-frame no-op.
        handle_chat_sync_done(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            3,
            ChatSyncDone {
                message_type: CHAT_SYNC_DONE_TYPE.into(),
                environment_id: fixture.environment_id.clone(),
                connection_generation: 3,
                expected_system_account: "alice".into(),
                sessions: vec![clowder_protocol::ChatSyncSessionStatus {
                    session_id: child_id.into(),
                    state: ChatSyncSessionState::Synced,
                    reason: None,
                    unverified_request_id: None,
                    active_interactions: vec![],
                    interactions: vec![],
                    supports_interrupt: true,
                    capabilities: None,
                }],
            },
            SyncInterruptDeclarations {
                sessions: vec![SyncInterruptDeclaration {
                    supports_interrupt: Some(true),
                }],
            },
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            fixture.connection.chat_outbound.try_recv().is_err(),
            "repeated Synced must not emit a duplicate chat_submit"
        );

        let target_generation = fixture
            .state
            .store
            .find_delegation_by_id_internal(dlg_id)
            .unwrap()
            .unwrap()
            .target_connection_generation;
        assert_eq!(target_generation, 3);
        let mat_events: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
                rusqlite::params![dlg_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mat_events, 2, "q1 and q2 each materialize once");
        let requests: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM chat_requests WHERE session_id = ?1",
                rusqlite::params![child_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(requests, 2, "no duplicate materialized request rows");
    }

    /// BLOCKER 1 deterministic regression: proves zero lost-wakeup window in
    /// `materialize_next_queued_supplement` singleflight exit AND verifies
    /// pre-decision rerun stays in the same guard lifecycle while post-decision
    /// pre-Drop exit does not drop a newly arriving signal or delete a new
    /// leader's slot.
    #[tokio::test]
    async fn singleflight_exit_window_does_not_drop_wakeup_and_preserves_new_leader() {
        use crate::delegation::{
            TestMaterializeHookHandle, TestMaterializeHookPoint, is_materialize_in_flight,
        };

        // --- Part 1: Exact BLOCKER 1 post-decision / pre-Drop window ---
        let mut fixture = connection_fixture();
        let dlg_id = "dlg_sf_exit_0123456789abcdef";
        let parent_id = "ses_sf_par_0123456789abcdef0";
        let child_id = "ses_sf_chd_0123456789abcdef0";
        let child_req = "creq_sf_0123456789abcdef0123";
        seed_delegation_child_on_fixture(
            &fixture, dlg_id, parent_id, child_id, child_req, "rk-sf-1",
        );
        fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM chat_requests WHERE session_id = ?1",
                rusqlite::params![child_id],
            )
            .unwrap();
        let (ts, _) = call_takeover_http(fixture.state.clone(), browser_context(), dlg_id, 1).await;
        assert_eq!(ts, StatusCode::OK);
        for (idx, text) in [(1, "sf-q1"), (2, "sf-q2"), (3, "sf-q3"), (4, "sf-q4")] {
            let (st, _) = call_enqueue_supplement_http(
                fixture.state.clone(),
                browser_context(),
                dlg_id,
                &format!("idem-sf-{idx}"),
                text,
                2,
            )
            .await;
            assert_eq!(st, StatusCode::ACCEPTED);
        }
        // Complete initial turn Succeeded + Delivered (does NOT spawn yet because we use DB helper).
        let init_frame = clowder_protocol::DelegationEventFrame {
            message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
            delegation_id: dlg_id.into(),
            child_request_id: child_req.into(),
            child_session_id: child_id.into(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: fixture.generation,
            daemon_seq: 1,
            event_id: format!("{child_req}:1"),
            event: clowder_protocol::DelegationEventData::Terminal {
                state: clowder_protocol::DelegationTerminalState::Succeeded,
                error_code: None,
                summary: None,
            },
        };
        let _ = fixture
            .state
            .store
            .append_daemon_delegation_event_with_chat_events(&init_frame, 20)
            .unwrap();
        let _ = fixture
            .state
            .store
            .project_delegation_result_to_parent(dlg_id, 21)
            .unwrap();

        // Install hook strictly AFTER `finish_or_take_rerun()` returns false and
        // strictly BEFORE `MaterializeInFlightGuard::drop` runs!
        let exit_hook = TestMaterializeHookHandle::install(
            &fixture.state.store,
            dlg_id,
            TestMaterializeHookPoint::AfterFinishDecisionBeforeDrop,
        );

        // Spawn Leader A -> materializes q1.
        crate::delegation::spawn_supplement_materialization(
            fixture.state.clone(),
            dlg_id.to_owned(),
        );
        let out_q1 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("q1 must dispatch")
        .unwrap();
        let sub_q1: clowder_protocol::ChatSubmit = serde_json::from_str(&out_q1.payload).unwrap();
        assert_eq!(sub_q1.text, "sf-q1");

        // ACK q1 -> Leader A settles q1=materialized, decides rerun==false,
        // removes its key atomically, disarms Drop, and pauses right BEFORE Drop!
        assert!(fixture.targets.complete_chat(
            &fixture.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: sub_q1.request_id.clone(),
                session_id: child_id.into(),
                environment_id: fixture.environment_id.clone(),
                ok: true,
                error: None,
                interactions: vec![],
                supports_interrupt: true,
                capabilities: None,
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), exit_hook.wait_entered())
            .await
            .expect("Leader A must pause at exact post-decision pre-Drop window");

        // Under the OLD buggy code, the key was still present here so T2 would set rerun=true
        // and exit, and Leader A's Drop would delete the key -> q2 permanently stuck!
        // Under the NEW atomic code, the key is ALREADY absent before Leader A drops!
        assert!(
            !is_materialize_in_flight(&fixture.state.store, dlg_id),
            "departing leader must have atomically released singleflight key before Drop"
        );

        // Fire T2 (`handle_chat_event` Terminal(succeeded) for q1) WHILE Leader A is paused pre-Drop!
        let ack = handle_chat_event(
            &fixture.state,
            &fixture.environment_id,
            fixture.generation,
            ChatEventFrame {
                message_type: CHAT_EVENT_TYPE.into(),
                request_id: sub_q1.request_id.clone(),
                environment_id: fixture.environment_id.clone(),
                session_id: child_id.into(),
                event_id: Some(format!("{}:1", sub_q1.request_id)),
                daemon_seq: Some(1),
                event: ChatEventData::Terminal {
                    status: "succeeded".into(),
                    error: None,
                },
            },
        );
        assert!(ack.is_some());

        // Leader B IMMEDIATELY acquires a fresh slot and dispatches q2 EVEN WHILE Leader A
        // has NOT executed Drop yet!
        let out_q2 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("q2 MUST dispatch while Leader A is paused pre-Drop")
        .unwrap();
        let sub_q2: clowder_protocol::ChatSubmit = serde_json::from_str(&out_q2.payload).unwrap();
        assert_eq!(sub_q2.text, "sf-q2");
        assert!(
            is_materialize_in_flight(&fixture.state.store, dlg_id),
            "Leader B must hold the live singleflight slot while awaiting q2 ACK"
        );

        // Release Leader A so its `MaterializeInFlightGuard::drop` executes NOW.
        exit_hook.release();
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Leader A's disarmed Drop MUST NOT delete Leader B's active slot!
        assert!(
            is_materialize_in_flight(&fixture.state.store, dlg_id),
            "Leader A Drop must be a no-op and preserve Leader B's active slot"
        );

        // ACK q2 -> Leader B settles and exits cleanly.
        assert!(fixture.targets.complete_chat(
            &fixture.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: sub_q2.request_id.clone(),
                session_id: child_id.into(),
                environment_id: fixture.environment_id.clone(),
                ok: true,
                error: None,
                interactions: vec![],
                supports_interrupt: true,
                capabilities: None,
            },
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while is_materialize_in_flight(&fixture.state.store, dlg_id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Leader B should exit cleanly after q2 ACK"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // --- Part 2: Pre-decision rerun window (signal arrives before finish_or_take_rerun) ---
        let before_hook = TestMaterializeHookHandle::install(
            &fixture.state.store,
            dlg_id,
            TestMaterializeHookPoint::BeforeFinishDecision,
        );
        // Complete q2 -> spawns Leader C to dispatch q3.
        assert!(
            handle_chat_event(
                &fixture.state,
                &fixture.environment_id,
                fixture.generation,
                ChatEventFrame {
                    message_type: CHAT_EVENT_TYPE.into(),
                    request_id: sub_q2.request_id.clone(),
                    environment_id: fixture.environment_id.clone(),
                    session_id: child_id.into(),
                    event_id: Some(format!("{}:2", sub_q2.request_id)),
                    daemon_seq: Some(2),
                    event: ChatEventData::Terminal {
                        status: "succeeded".into(),
                        error: None,
                    },
                },
            )
            .is_some()
        );
        let out_q3 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("q3 must dispatch")
        .unwrap();
        let sub_q3: clowder_protocol::ChatSubmit = serde_json::from_str(&out_q3.payload).unwrap();
        assert_eq!(sub_q3.text, "sf-q3");
        assert!(fixture.targets.complete_chat(
            &fixture.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: sub_q3.request_id.clone(),
                session_id: child_id.into(),
                environment_id: fixture.environment_id.clone(),
                ok: true,
                error: None,
                interactions: vec![],
                supports_interrupt: true,
                capabilities: None,
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), before_hook.wait_entered())
            .await
            .expect("Leader C must pause before finish_or_take_rerun");

        // While Leader C still owns the slot, complete q3 -> sets rerun=true on Leader C's slot.
        assert!(
            handle_chat_event(
                &fixture.state,
                &fixture.environment_id,
                fixture.generation,
                ChatEventFrame {
                    message_type: CHAT_EVENT_TYPE.into(),
                    request_id: sub_q3.request_id.clone(),
                    environment_id: fixture.environment_id.clone(),
                    session_id: child_id.into(),
                    event_id: Some(format!("{}:3", sub_q3.request_id)),
                    daemon_seq: Some(3),
                    event: ChatEventData::Terminal {
                        status: "succeeded".into(),
                        error: None,
                    },
                },
            )
            .is_some()
        );
        // No q4 dispatch yet while Leader C is paused!
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(fixture.connection.chat_outbound.try_recv().is_err());

        // Release Leader C -> `finish_or_take_rerun()` sees rerun==true, keeps same guard, loops, dispatches q4!
        before_hook.release();
        let out_q4 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("Leader C must loop on rerun=true and dispatch q4")
        .unwrap();
        let sub_q4: clowder_protocol::ChatSubmit = serde_json::from_str(&out_q4.payload).unwrap();
        assert_eq!(sub_q4.text, "sf-q4");
        assert!(fixture.targets.complete_chat(
            &fixture.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: sub_q4.request_id,
                session_id: child_id.into(),
                environment_id: fixture.environment_id.clone(),
                ok: true,
                error: None,
                interactions: vec![],
                supports_interrupt: true,
                capabilities: None,
            },
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(fixture.connection.chat_outbound.try_recv().is_err());
    }

    /// Truly concurrent T1/T2/T3 simultaneous signal injection via `tokio::sync::Barrier`:
    /// verifies singleflight + atomic claim materialize q2 EXACTLY ONCE with 0 duplicates.
    #[tokio::test]
    async fn concurrent_t1_t2_t3_signals_singleflight_materialize_next_exactly_once() {
        let mut fixture = connection_fixture();
        let dlg_id = "dlg_conc_t123_0123456789abcd";
        let parent_id = "ses_ct123_par_0123456789abcd";
        let child_id = "ses_ct123_chd_0123456789abcd";
        let child_req = "creq_ct123_0123456789abcdef0";
        seed_delegation_child_on_fixture(
            &fixture, dlg_id, parent_id, child_id, child_req, "rk-ct123",
        );
        fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM chat_requests WHERE session_id = ?1",
                rusqlite::params![child_id],
            )
            .unwrap();
        assert_eq!(
            call_takeover_http(fixture.state.clone(), browser_context(), dlg_id, 1)
                .await
                .0,
            StatusCode::OK
        );
        for (idx, text) in [(1, "conc-q1"), (2, "conc-q2"), (3, "conc-q3")] {
            assert_eq!(
                call_enqueue_supplement_http(
                    fixture.state.clone(),
                    browser_context(),
                    dlg_id,
                    &format!("idem-ct123-{idx}"),
                    text,
                    2,
                )
                .await
                .0,
                StatusCode::ACCEPTED
            );
        }
        // Complete initial turn Succeeded + Delivered, claim & materialize q1 via ChatAck.
        let init_frame = clowder_protocol::DelegationEventFrame {
            message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
            delegation_id: dlg_id.into(),
            child_request_id: child_req.into(),
            child_session_id: child_id.into(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: fixture.generation,
            daemon_seq: 1,
            event_id: format!("{child_req}:1"),
            event: clowder_protocol::DelegationEventData::Terminal {
                state: clowder_protocol::DelegationTerminalState::Succeeded,
                error_code: None,
                summary: None,
            },
        };
        let _ = fixture
            .state
            .store
            .append_daemon_delegation_event_with_chat_events(&init_frame, 20)
            .unwrap();
        let _ = fixture
            .state
            .store
            .project_delegation_result_to_parent(dlg_id, 21)
            .unwrap();
        let claimed1 = fixture
            .state
            .store
            .claim_next_queued_supplement(
                dlg_id,
                fixture.generation,
                "att_ct123_1_0123456789abcdef",
                22,
            )
            .unwrap()
            .unwrap();
        assert!(
            fixture
                .state
                .store
                .settle_dispatching_supplement_materialized(
                    &claimed1.queue_id,
                    &claimed1.materialized_request_id,
                    dlg_id,
                    1,
                    &claimed1.attempt_id,
                    23,
                )
                .unwrap()
        );
        // Commit canonical Terminal(succeeded) for q1 and record pending recovery so T1/T2/T3
        // all race simultaneously on the exact same delegation!
        let req1 = claimed1.materialized_request_id.clone();
        crate::delegation::record_pending_recovery_materialization(&fixture.state.store, dlg_id);

        let barrier = Arc::new(tokio::sync::Barrier::new(4));
        let t1_task = {
            let st = fixture.state.clone();
            let b = Arc::clone(&barrier);
            tokio::spawn(async move {
                b.wait().await;
                let _ = crate::delegation::converge_delegation_result_delivery(&st, dlg_id, 24);
                crate::delegation::spawn_supplement_materialization(st, dlg_id.to_owned());
            })
        };
        let t2_task = {
            let st = fixture.state.clone();
            let env = fixture.environment_id.clone();
            let conn_gen = fixture.generation;
            let r1 = req1.clone();
            let b = Arc::clone(&barrier);
            tokio::spawn(async move {
                b.wait().await;
                let _ = handle_chat_event(
                    &st,
                    &env,
                    conn_gen,
                    ChatEventFrame {
                        message_type: CHAT_EVENT_TYPE.into(),
                        request_id: r1.clone(),
                        environment_id: env.clone(),
                        session_id: child_id.into(),
                        event_id: Some(format!("{r1}:1")),
                        daemon_seq: Some(1),
                        event: ChatEventData::Terminal {
                            status: "succeeded".into(),
                            error: None,
                        },
                    },
                );
            })
        };
        let t3_batch_task = {
            let st = fixture.state.clone();
            let env = fixture.environment_id.clone();
            let conn_gen = fixture.generation;
            let r1 = req1.clone();
            let b = Arc::clone(&barrier);
            tokio::spawn(async move {
                b.wait().await;
                let _ = handle_chat_sync_batch(
                    &st,
                    &env,
                    "alice",
                    conn_gen,
                    ChatSyncBatch {
                        message_type: CHAT_SYNC_BATCH_TYPE.into(),
                        environment_id: env.clone(),
                        connection_generation: conn_gen,
                        expected_system_account: "alice".into(),
                        verified_request_id: None,
                        events: vec![clowder_protocol::ChatSyncEvent {
                            session_id: child_id.into(),
                            request_id: r1.clone(),
                            event_id: format!("{r1}:1"),
                            daemon_seq: 1,
                            event: ChatEventData::Terminal {
                                status: "succeeded".into(),
                                error: None,
                            },
                        }],
                    },
                );
            })
        };
        let t3_done_task = {
            let st = fixture.state.clone();
            let env = fixture.environment_id.clone();
            let conn_gen = fixture.generation;
            let b = Arc::clone(&barrier);
            tokio::spawn(async move {
                b.wait().await;
                handle_chat_sync_done(
                    &st,
                    &env,
                    "alice",
                    conn_gen,
                    ChatSyncDone {
                        message_type: CHAT_SYNC_DONE_TYPE.into(),
                        environment_id: env.clone(),
                        connection_generation: conn_gen,
                        expected_system_account: "alice".into(),
                        sessions: vec![clowder_protocol::ChatSyncSessionStatus {
                            session_id: child_id.into(),
                            state: ChatSyncSessionState::Synced,
                            reason: None,
                            unverified_request_id: None,
                            active_interactions: vec![],
                            interactions: vec![],
                            supports_interrupt: true,
                            capabilities: None,
                        }],
                    },
                    SyncInterruptDeclarations {
                        sessions: vec![SyncInterruptDeclaration {
                            supports_interrupt: Some(true),
                        }],
                    },
                );
            })
        };

        let _ = tokio::join!(t1_task, t2_task, t3_batch_task, t3_done_task);

        let out_q2 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("q2 must be dispatched once under simultaneous T1/T2/T3")
        .unwrap();
        let sub_q2: clowder_protocol::ChatSubmit = serde_json::from_str(&out_q2.payload).unwrap();
        assert_eq!(sub_q2.text, "conc-q2");
        assert_ne!(sub_q2.request_id, req1);
        assert!(fixture.targets.complete_chat(
            &fixture.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: sub_q2.request_id,
                session_id: child_id.into(),
                environment_id: fixture.environment_id.clone(),
                ok: true,
                error: None,
                interactions: vec![],
                supports_interrupt: true,
                capabilities: None,
            },
        ));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            fixture.connection.chat_outbound.try_recv().is_err(),
            "simultaneous T1/T2/T3 must produce strictly 1 chat_submit frame"
        );
        let mat_events: i64 = fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = ?1 AND kind = 'supplement_materialized'",
                rusqlite::params![dlg_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mat_events, 2, "q1 + q2 each materialized strictly once");
    }

    /// Matrix #15 (Server unit): real `TargetError::Timeout` (short broker timeout)
    /// and real `TargetError::Unavailable` (connection teardown in flight) both
    /// settle `dispatching -> uncertain("delegation_uncertain")` with exact
    /// `chat_requests.error` (`target_timeout` / `target_unavailable`) and keep
    /// subsequent queued items strictly blocked.
    #[tokio::test]
    async fn supplement_materialize_target_timeout_and_disconnect_map_to_uncertain() {
        // Case 1: Real TargetError::Timeout (80ms TargetBroker timeout, Daemon holds ChatSubmit without ACK).
        let mut fixture = connection_fixture();
        let short_presence = Arc::new(Presence::new());
        let short_targets = Arc::new(TargetBroker::with_timeout(
            Duration::from_millis(80),
            Arc::clone(&short_presence),
        ));
        let short_conn = short_targets
            .connect_with_capabilities(&fixture.environment_id, supplement_capabilities(true))
            .unwrap();
        fixture.generation = short_conn.generation;
        fixture.connection = short_conn;
        fixture.presence = Arc::clone(&short_presence);
        fixture.targets = Arc::clone(&short_targets);
        fixture.state.presence = short_presence;
        fixture.state.targets = short_targets;

        let dlg_t = "dlg_q15_to_0123456789abcdef0";
        let par_t = "ses_q15_to_par_0123456789abc";
        let chd_t = "ses_q15_to_chd_0123456789abc";
        let creq_t = "creq_q15_to_0123456789abcdef";
        seed_delegation_child_on_fixture(&fixture, dlg_t, par_t, chd_t, creq_t, "rk-q15-to");
        fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM chat_requests WHERE session_id = ?1",
                rusqlite::params![chd_t],
            )
            .unwrap();
        assert_eq!(
            call_takeover_http(fixture.state.clone(), browser_context(), dlg_t, 1)
                .await
                .0,
            StatusCode::OK
        );
        let (s1, b1) = call_enqueue_supplement_http(
            fixture.state.clone(),
            browser_context(),
            dlg_t,
            "idem-q15-to-1",
            "timeout q1",
            2,
        )
        .await;
        assert_eq!(s1, StatusCode::ACCEPTED);
        let q1_id = b1["queue_id"].as_str().unwrap().to_owned();
        let (s2, b2) = call_enqueue_supplement_http(
            fixture.state.clone(),
            browser_context(),
            dlg_t,
            "idem-q15-to-2",
            "timeout q2",
            2,
        )
        .await;
        assert_eq!(s2, StatusCode::ACCEPTED);
        let q2_id = b2["queue_id"].as_str().unwrap().to_owned();
        let init_frame = clowder_protocol::DelegationEventFrame {
            message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
            delegation_id: dlg_t.into(),
            child_request_id: creq_t.into(),
            child_session_id: chd_t.into(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: fixture.generation,
            daemon_seq: 1,
            event_id: format!("{creq_t}:1"),
            event: clowder_protocol::DelegationEventData::Terminal {
                state: clowder_protocol::DelegationTerminalState::Succeeded,
                error_code: None,
                summary: None,
            },
        };
        let _ = fixture
            .state
            .store
            .append_daemon_delegation_event_with_chat_events(&init_frame, 20)
            .unwrap();
        let _ = crate::delegation::converge_delegation_result_delivery(&fixture.state, dlg_t, 21);

        let out1 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect("q1 must dispatch before timing out")
        .unwrap();
        let sub1: clowder_protocol::ChatSubmit = serde_json::from_str(&out1.payload).unwrap();
        // Deliberately do NOT send ChatAck -> wait for real TargetError::Timeout!
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let state_str: String = fixture
                .state
                .store
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                    rusqlite::params![&q1_id],
                    |r| r.get(0),
                )
                .unwrap();
            if state_str == "uncertain" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "q1 must settle to uncertain on TargetError::Timeout, got {state_str}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let (q1_err, req1_state, req1_err, q2_state): (
            Option<String>,
            String,
            Option<String>,
            String,
        ) = {
            let conn = fixture.state.store.conn.lock().unwrap();
            let q1_err = conn
                .query_row(
                    "SELECT error_code FROM queued_supplements WHERE queue_id = ?1",
                    rusqlite::params![&q1_id],
                    |r| r.get(0),
                )
                .unwrap();
            let (rs, re) = conn
                .query_row(
                    "SELECT state, error FROM chat_requests WHERE request_id = ?1",
                    rusqlite::params![&sub1.request_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let q2_s = conn
                .query_row(
                    "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                    rusqlite::params![&q2_id],
                    |r| r.get(0),
                )
                .unwrap();
            (q1_err, rs, re, q2_s)
        };
        assert_eq!(q1_err.as_deref(), Some("delegation_uncertain"));
        assert_eq!(req1_state, "uncertain");
        assert_eq!(req1_err.as_deref(), Some("target_timeout"));
        assert_eq!(q2_state, "queued");

        // Case 2: Real TargetError::Unavailable via connection release while ChatSubmit is in flight.
        let mut fixture2 = connection_fixture();
        let dlg_d = "dlg_q15_dc_0123456789abcdef0";
        let par_d = "ses_q15_dc_par_0123456789abc";
        let chd_d = "ses_q15_dc_chd_0123456789abc";
        let creq_d = "creq_q15_dc_0123456789abcdef";
        seed_delegation_child_on_fixture(&fixture2, dlg_d, par_d, chd_d, creq_d, "rk-q15-dc");
        fixture2
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM chat_requests WHERE session_id = ?1",
                rusqlite::params![chd_d],
            )
            .unwrap();
        assert_eq!(
            call_takeover_http(fixture2.state.clone(), browser_context(), dlg_d, 1)
                .await
                .0,
            StatusCode::OK
        );
        let (_, bd1) = call_enqueue_supplement_http(
            fixture2.state.clone(),
            browser_context(),
            dlg_d,
            "idem-q15-dc-1",
            "disconnect q1",
            2,
        )
        .await;
        let qd1_id = bd1["queue_id"].as_str().unwrap().to_owned();
        let init_d = clowder_protocol::DelegationEventFrame {
            message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
            delegation_id: dlg_d.into(),
            child_request_id: creq_d.into(),
            child_session_id: chd_d.into(),
            environment_id: fixture2.environment_id.clone(),
            connection_generation: fixture2.generation,
            daemon_seq: 1,
            event_id: format!("{creq_d}:1"),
            event: clowder_protocol::DelegationEventData::Terminal {
                state: clowder_protocol::DelegationTerminalState::Succeeded,
                error_code: None,
                summary: None,
            },
        };
        let _ = fixture2
            .state
            .store
            .append_daemon_delegation_event_with_chat_events(&init_d, 20)
            .unwrap();
        let _ = crate::delegation::converge_delegation_result_delivery(&fixture2.state, dlg_d, 21);

        let out_d = tokio::time::timeout(
            Duration::from_secs(2),
            fixture2.connection.chat_outbound.recv(),
        )
        .await
        .expect("q1 must dispatch before disconnect")
        .unwrap();
        let sub_d: clowder_protocol::ChatSubmit = serde_json::from_str(&out_d.payload).unwrap();
        // Tear down connection while ChatSubmit is awaiting ACK -> TargetError::Unavailable!
        fixture2
            .targets
            .release_connection(&fixture2.environment_id, fixture2.generation);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let state_str: String = fixture2
                .state
                .store
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                    rusqlite::params![&qd1_id],
                    |r| r.get(0),
                )
                .unwrap();
            if state_str == "uncertain" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "q1 must settle to uncertain on disconnect, got {state_str}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let (qd_err, rd_state, rd_err): (Option<String>, String, Option<String>) = {
            let conn = fixture2.state.store.conn.lock().unwrap();
            let qe = conn
                .query_row(
                    "SELECT error_code FROM queued_supplements WHERE queue_id = ?1",
                    rusqlite::params![&qd1_id],
                    |r| r.get(0),
                )
                .unwrap();
            let (rs, re) = conn
                .query_row(
                    "SELECT state, error FROM chat_requests WHERE request_id = ?1",
                    rusqlite::params![&sub_d.request_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            (qe, rs, re)
        };
        assert_eq!(qd_err.as_deref(), Some("delegation_uncertain"));
        assert_eq!(rd_state, "uncertain");
        assert_eq!(rd_err.as_deref(), Some("target_unavailable"));
    }

    /// Review non-blocking #7: in a single `handle_chat_sync_batch`, a later
    /// non-terminal event for the same delegation MUST NOT overwrite an earlier
    /// `should_schedule_followup == true` outcome.
    #[tokio::test]
    async fn chat_sync_batch_preserves_followup_true_when_followed_by_non_terminal_event() {
        let mut fixture = connection_fixture();
        let dlg_id = "dlg_batch_or_0123456789abcde";
        let parent_id = "ses_bor_par_0123456789abcdef";
        let child_id = "ses_bor_chd_0123456789abcdef";
        let child_req = "creq_bor_0123456789abcdef012";
        seed_delegation_child_on_fixture(
            &fixture, dlg_id, parent_id, child_id, child_req, "rk-bor",
        );
        fixture
            .state
            .store
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM chat_requests WHERE session_id = ?1",
                rusqlite::params![child_id],
            )
            .unwrap();
        assert_eq!(
            call_takeover_http(fixture.state.clone(), browser_context(), dlg_id, 1)
                .await
                .0,
            StatusCode::OK
        );
        for (idx, text) in [(1, "bor-q1"), (2, "bor-q2")] {
            assert_eq!(
                call_enqueue_supplement_http(
                    fixture.state.clone(),
                    browser_context(),
                    dlg_id,
                    &format!("idem-bor-{idx}"),
                    text,
                    2,
                )
                .await
                .0,
                StatusCode::ACCEPTED
            );
        }
        let init_frame = clowder_protocol::DelegationEventFrame {
            message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
            delegation_id: dlg_id.into(),
            child_request_id: child_req.into(),
            child_session_id: child_id.into(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: fixture.generation,
            daemon_seq: 1,
            event_id: format!("{child_req}:1"),
            event: clowder_protocol::DelegationEventData::Terminal {
                state: clowder_protocol::DelegationTerminalState::Succeeded,
                error_code: None,
                summary: None,
            },
        };
        let _ = fixture
            .state
            .store
            .append_daemon_delegation_event_with_chat_events(&init_frame, 20)
            .unwrap();
        let _ = fixture
            .state
            .store
            .project_delegation_result_to_parent(dlg_id, 21)
            .unwrap();
        let claimed1 = fixture
            .state
            .store
            .claim_next_queued_supplement(
                dlg_id,
                fixture.generation,
                "att_bor_1_0123456789abcdef01",
                22,
            )
            .unwrap()
            .unwrap();
        let req1 = claimed1.materialized_request_id.clone();

        // Single batch: seq 1 is Terminal(succeeded) (should_schedule_followup=true),
        // followed by seq 2 Delta on the same request (should_schedule_followup=false).
        let batch = ChatSyncBatch {
            message_type: CHAT_SYNC_BATCH_TYPE.into(),
            environment_id: fixture.environment_id.clone(),
            connection_generation: fixture.generation,
            expected_system_account: "alice".into(),
            verified_request_id: None,
            events: vec![
                clowder_protocol::ChatSyncEvent {
                    session_id: child_id.into(),
                    request_id: req1.clone(),
                    event_id: format!("{req1}:1"),
                    daemon_seq: 1,
                    event: ChatEventData::Terminal {
                        status: "succeeded".into(),
                        error: None,
                    },
                },
                clowder_protocol::ChatSyncEvent {
                    session_id: child_id.into(),
                    request_id: req1.clone(),
                    event_id: format!("{req1}:2"),
                    daemon_seq: 2,
                    event: ChatEventData::Delta {
                        message_id: "msg_after_term".into(),
                        delta: "trailing".into(),
                    },
                },
            ],
        };
        let acks = handle_chat_sync_batch(
            &fixture.state,
            &fixture.environment_id,
            "alice",
            fixture.generation,
            batch,
        );
        assert_eq!(acks.len(), 2);

        // q2 MUST STILL be scheduled and dispatched once!
        let out_q2 = tokio::time::timeout(
            Duration::from_secs(2),
            fixture.connection.chat_outbound.recv(),
        )
        .await
        .expect(
            "q2 must still dispatch even when non-terminal event follows terminal in same batch",
        )
        .unwrap();
        let sub_q2: clowder_protocol::ChatSubmit = serde_json::from_str(&out_q2.payload).unwrap();
        assert_eq!(sub_q2.text, "bor-q2");
        assert!(fixture.targets.complete_chat(
            &fixture.connection.chat_pending,
            ChatAck {
                message_type: CHAT_ACK_TYPE.into(),
                request_id: sub_q2.request_id,
                session_id: child_id.into(),
                environment_id: fixture.environment_id.clone(),
                ok: true,
                error: None,
                interactions: vec![],
                supports_interrupt: true,
                capabilities: None,
            },
        ));
    }

    #[tokio::test]
    async fn queued_resolve_result_closes_revoked_or_replaced_socket_without_sending_data() {
        for (code, reason) in [(4403, "environment_revoked"), (4409, "connection_replaced")] {
            let fixture = connection_fixture();
            let id = &fixture.environment_id;
            let (mut sink, output, _) = controlled_sink(false);
            let queued = Message::Text("queued result".into());

            // Invalidate after the result is ready, before the writer can send it.
            if code == 4403 {
                fixture
                    .targets
                    .revoke_with(id, || {
                        fixture.state.store.revoke_environment_for_account(id, 1, 3)
                    })
                    .unwrap();
            } else {
                let replacement = fixture.targets.connect(id).unwrap();
                assert_ne!(fixture.generation, replacement.generation);
            }

            assert!(
                !send_resolve_result(
                    &mut sink,
                    &fixture.state,
                    id,
                    fixture.generation,
                    queued,
                    WS_OUTBOUND_WRITE_TIMEOUT,
                )
                .await
            );
            let output = output.lock().unwrap();
            assert_eq!(output.close_frames, [(code, reason.to_owned())]);
            assert_eq!(output.sent, ["close"]);
        }
    }

    #[tokio::test]
    async fn resolve_delegation_blocked_writer_enforces_bounded_queue_closes_4429_and_times_out_cleanly()
     {
        // Part 1: Writer blocked on the 1st resolve_delegation result while 20 more
        // resolve_delegation frames arrive -> bounded queue overflows cleanly, does NOT
        // panic or grow unbounded, and once the blocked write unblocks the connection
        // immediately closes with 4429 ("resolve_queue_full") without draining the flood.
        {
            let fixture = connection_fixture();
            let environment_id = fixture.environment_id.clone();
            let generation = fixture.generation;
            let session_id = fixture.session_id.clone();
            let (sink, sink_state, started_rx) = controlled_sink(true);
            let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
            let stream = TestStream { rx: incoming_rx };
            let connection = fixture.connection;
            let connection_task = tokio::spawn(run_daemon_connection(
                sink,
                stream,
                DaemonConnectionWiring {
                    state: fixture.state.clone(),
                    environment_id: environment_id.clone(),
                    system_account: "alice".into(),
                    generation,
                    target_outbound: connection.outbound,
                    target_cancel_outbound: connection.target_cancel_outbound,
                    target_pending: connection.pending,
                    chat_outbound: connection.chat_outbound,
                    chat_pending: connection.chat_pending,
                    interaction_outbound: connection.interaction_outbound,
                    interaction_pending: connection.interaction_pending,
                    stop_outbound: connection.stop_outbound,
                    stop_pending: connection.stop_pending,
                    file_outbound: connection.file_outbound,
                    file_pending: connection.file_pending,
                    git_outbound: connection.git_outbound,
                    git_pending: connection.git_pending,
                    delegation_submit_outbound: connection.delegation_submit_outbound,
                    delegation_submit_pending: connection.delegation_submit_pending,
                    delegation_cancel_outbound: connection.delegation_cancel_outbound,
                    delegation_cancel_pending: connection.delegation_cancel_pending,
                    target_invalidated: connection.invalidated,
                    write_timeout: Duration::from_secs(2),
                    recovery: Default::default(),
                    delegation_sync_round: None,
                },
            ));

            let fp = "a".repeat(64);
            let make_wire = |idx: usize| {
                json!({
                    "type": DELEGATION_CALL_TYPE,
                    "call_id": format!("call_bw_{idx:016}"),
                    "environment_id": environment_id,
                    "connection_generation": generation,
                    "parent_session_id": session_id,
                    "expected_system_account": "alice",
                    "action": "resolve_delegation",
                    "request_key": format!("rk-bw-{idx}"),
                    "fingerprint": fp,
                })
                .to_string()
            };

            // 1st call enters sink.send(...) and blocks in poll_flush.
            incoming_tx
                .send(Ok(Message::Text(make_wire(0).into())))
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), started_rx)
                .await
                .expect("first resolve result write must start")
                .expect("started signal");
            assert!(sink_state.lock().unwrap().pending.is_some());

            // Flood 20 additional resolve_delegation calls while write side is blocked
            // (> RESOLVE_RESULT_QUEUE_MAX_MESSAGES = 8).
            for i in 1..=20 {
                incoming_tx
                    .send(Ok(Message::Text(make_wire(i).into())))
                    .unwrap();
            }
            // Give reader & spawned handlers time to fill the bounded queue and trigger overflow.
            tokio::time::sleep(Duration::from_millis(80)).await;

            // Unblock the sink -> connection must flush the 1 started frame, immediately
            // send Close(4429, "resolve_queue_full"), exit cleanly, and release generation.
            {
                let mut st = sink_state.lock().unwrap();
                st.block_flush = false;
                if let Some(waker) = st.waker.take() {
                    waker.wake();
                }
            }
            tokio::time::timeout(Duration::from_secs(2), connection_task)
                .await
                .expect("connection must exit promptly on bounded queue overflow")
                .expect("connection task must not panic");

            let st = sink_state.lock().unwrap();
            assert!(
                st.close_frames.iter().any(|(code, reason)| *code
                    == crate::delegation::RESOLVE_QUEUE_FULL_CLOSE_CODE
                    && reason == crate::delegation::RESOLVE_QUEUE_FULL_CLOSE_REASON),
                "expected Close(4429, resolve_queue_full), got: {:?}, sent: {:?}",
                st.close_frames,
                st.sent
            );
            // Only the 1 already-started result frame plus the close frame were sent (not the 20 flooded frames).
            let sent_text_count = st.sent.iter().filter(|s| s.as_str() != "close").count();
            assert_eq!(
                sent_text_count, 1,
                "must stop draining resolve queue immediately after overflow; sent={:?}",
                st.sent
            );
            assert!(
                !fixture
                    .targets
                    .is_generation_current(&environment_id, generation),
                "generation must be released on overflow disconnect"
            );
        }

        // Part 2: Permanently stalled writer hits write_timeout cleanly while Resolve calls
        // arrive; no panic and generation is released.
        {
            let fixture = connection_fixture();
            let environment_id = fixture.environment_id.clone();
            let generation = fixture.generation;
            let session_id = fixture.session_id.clone();
            let (sink, _sink_state, started_rx) = controlled_sink(true);
            let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
            let stream = TestStream { rx: incoming_rx };
            let connection = fixture.connection;
            let connection_task = tokio::spawn(run_daemon_connection(
                sink,
                stream,
                DaemonConnectionWiring {
                    state: fixture.state.clone(),
                    environment_id: environment_id.clone(),
                    system_account: "alice".into(),
                    generation,
                    target_outbound: connection.outbound,
                    target_cancel_outbound: connection.target_cancel_outbound,
                    target_pending: connection.pending,
                    chat_outbound: connection.chat_outbound,
                    chat_pending: connection.chat_pending,
                    interaction_outbound: connection.interaction_outbound,
                    interaction_pending: connection.interaction_pending,
                    stop_outbound: connection.stop_outbound,
                    stop_pending: connection.stop_pending,
                    file_outbound: connection.file_outbound,
                    file_pending: connection.file_pending,
                    git_outbound: connection.git_outbound,
                    git_pending: connection.git_pending,
                    delegation_submit_outbound: connection.delegation_submit_outbound,
                    delegation_submit_pending: connection.delegation_submit_pending,
                    delegation_cancel_outbound: connection.delegation_cancel_outbound,
                    delegation_cancel_pending: connection.delegation_cancel_pending,
                    target_invalidated: connection.invalidated,
                    write_timeout: Duration::from_millis(200),
                    recovery: Default::default(),
                    delegation_sync_round: None,
                },
            ));

            let fp = "b".repeat(64);
            for i in 0..15 {
                let wire = json!({
                    "type": DELEGATION_CALL_TYPE,
                    "call_id": format!("call_wt_{i:016}"),
                    "environment_id": environment_id,
                    "connection_generation": generation,
                    "parent_session_id": session_id,
                    "expected_system_account": "alice",
                    "action": "resolve_delegation",
                    "request_key": format!("rk-wt-{i}"),
                    "fingerprint": fp,
                })
                .to_string();
                incoming_tx.send(Ok(Message::Text(wire.into()))).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(2), started_rx)
                .await
                .expect("write started")
                .expect("started signal");
            tokio::time::timeout(Duration::from_secs(2), connection_task)
                .await
                .expect("stalled writer must terminate on write_timeout")
                .expect("no panic on write_timeout");
            assert!(
                !fixture
                    .targets
                    .is_generation_current(&environment_id, generation),
                "generation must be released after write_timeout"
            );
        }
    }

    struct FakeDaemonStreamState {
        queue: VecDeque<Result<Message, axum::Error>>,
        poll_count: usize,
        pending_count: usize,
    }

    #[derive(Clone)]
    struct FakeDaemonStream {
        state: Arc<Mutex<FakeDaemonStreamState>>,
    }

    impl FakeDaemonStream {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeDaemonStreamState {
                    queue: VecDeque::new(),
                    poll_count: 0,
                    pending_count: 0,
                })),
            }
        }

        fn push(&self, item: Result<Message, axum::Error>) {
            self.state.lock().unwrap().queue.push_back(item);
        }

        fn poll_count(&self) -> usize {
            self.state.lock().unwrap().poll_count
        }

        fn pending_count(&self) -> usize {
            self.state.lock().unwrap().pending_count
        }
    }

    impl Stream for FakeDaemonStream {
        type Item = Result<Message, axum::Error>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let mut guard = self.state.lock().unwrap();
            guard.poll_count += 1;
            if let Some(item) = guard.queue.pop_front() {
                Poll::Ready(Some(item))
            } else {
                guard.pending_count += 1;
                Poll::Pending
            }
        }
    }

    async fn poll_once<F: Future + Unpin>(fut: &mut F) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(std::pin::Pin::new(&mut *fut).poll(cx))).await
    }

    struct ReaderHarness {
        _dir: tempfile::TempDir,
        _resolve_rx: crate::delegation::ResolveOutboundReceiver,
        _control_tx: mpsc::UnboundedSender<DaemonSocketControl>,
        targets: Arc<TargetBroker>,
        environment_id: String,
        generation: u64,
        stream: FakeDaemonStream,
        control_rx: mpsc::UnboundedReceiver<DaemonSocketControl>,
        target_outbound: mpsc::Receiver<TargetOutbound>,
        reader: Pin<Box<dyn Future<Output = ()>>>,
    }

    fn build_reader_harness(fixture: ConnectionFixture) -> ReaderHarness {
        let ConnectionFixture {
            _dir,
            state,
            presence: _,
            targets,
            connection,
            environment_id,
            generation,
            session_id: _,
            request_id: _,
        } = fixture;
        let crate::targets::TargetConnection {
            outbound: target_outbound,
            pending: target_pending,
            chat_pending,
            interaction_pending,
            stop_pending,
            file_pending,
            git_pending,
            delegation_submit_pending,
            delegation_cancel_pending,
            ..
        } = connection;
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let harness_control_tx = control_tx.clone();
        let (resolve_outbound, resolve_rx) =
            crate::delegation::resolve_outbound_channel(control_tx.clone());
        let stream = FakeDaemonStream::new();
        let reader_stream = stream.clone();
        let reader: Pin<Box<dyn Future<Output = ()>>> = Box::pin(run_daemon_reader(
            reader_stream,
            state,
            environment_id.clone(),
            "alice".to_owned(),
            generation,
            DaemonReaderPending {
                target: target_pending,
                chat: chat_pending,
                interaction: interaction_pending,
                stop: stop_pending,
                file: file_pending,
                git: git_pending,
                delegation_submit: delegation_submit_pending,
                delegation_cancel: delegation_cancel_pending,
                recovery: Default::default(),
                delegation_sync_round: None,
                resolve_outbound,
            },
            control_tx,
        ));
        ReaderHarness {
            _dir,
            _resolve_rx: resolve_rx,
            _control_tx: harness_control_tx,
            targets,
            environment_id,
            generation,
            stream,
            control_rx,
            target_outbound,
            reader,
        }
    }

    fn describe_control_result(
        result: Result<DaemonSocketControl, mpsc::error::TryRecvError>,
    ) -> String {
        match result {
            Ok(DaemonSocketControl::Send(message)) => {
                format!("Send({})", describe_message(&message))
            }
            Ok(DaemonSocketControl::Close { code, reason }) => {
                format!("Close {{ code: {code}, reason: \"{reason}\" }}")
            }
            Ok(DaemonSocketControl::Disconnected) => "Disconnected".to_owned(),
            Err(mpsc::error::TryRecvError::Empty) => "Empty".to_owned(),
            Err(mpsc::error::TryRecvError::Disconnected) => "DisconnectedChannel".to_owned(),
        }
    }

    async fn poll_reader_expect_pending(harness: &mut ReaderHarness, context: &str) {
        let polled = poll_once(&mut harness.reader).await;
        if !matches!(polled, Poll::Pending) {
            let control = harness.control_rx.try_recv();
            panic!(
                "{context}: reader returned Poll::Ready(()) instead of staying pending; control={}",
                describe_control_result(control)
            );
        }
    }

    fn assert_liveness_close(control: DaemonSocketControl) {
        match control {
            DaemonSocketControl::Close { code, reason } => {
                assert_eq!(code, 4408, "unexpected close code");
                assert_eq!(reason, "liveness_timeout", "unexpected close reason");
            }
            other => panic!(
                "expected Close(4408, liveness_timeout), got {}",
                describe_control_result(Ok(other))
            ),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_reader_prefers_ready_ping_over_expired_idle_timeout() {
        let mut harness = build_reader_harness(connection_fixture());
        poll_reader_expect_pending(&mut harness, "initial poll").await;

        for round in 0..64 {
            tokio::time::advance(Duration::from_millis(2500)).await;
            let ws_ping = round % 2 == 1;
            if ws_ping {
                harness
                    .stream
                    .push(Ok(Message::Ping(b"hb".to_vec().into())));
            } else {
                harness.stream.push(Ok(Message::Text("ping".into())));
            }
            if round < 32 {
                tokio::time::advance(Duration::from_millis(500)).await;
            } else {
                tokio::time::advance(Duration::from_millis(1000)).await;
            }
            poll_reader_expect_pending(&mut harness, &format!("round {round} after frame")).await;
            let control = harness.control_rx.try_recv();
            match control {
                Ok(DaemonSocketControl::Send(Message::Text(text))) => {
                    assert!(!ws_ping, "round {round}: text ping produced text pong");
                    assert_eq!(text.as_str(), r#"{"type":"pong"}"#, "round {round}");
                }
                Ok(DaemonSocketControl::Send(Message::Pong(payload))) => {
                    assert!(ws_ping, "round {round}: ws ping produced ws pong");
                    assert_eq!(payload.as_ref(), b"hb", "round {round}");
                }
                other => panic!(
                    "round {round}: expected pong before any close, got {}",
                    describe_control_result(other)
                ),
            }
            let extra = harness.control_rx.try_recv();
            assert!(
                matches!(extra, Err(mpsc::error::TryRecvError::Empty)),
                "round {round}: unexpected extra control frame {}",
                describe_control_result(extra)
            );
        }

        tokio::time::advance(WS_LIVENESS_TIMEOUT).await;
        let polled = poll_once(&mut harness.reader).await;
        assert!(
            matches!(polled, Poll::Ready(())),
            "pure silence after active frames must still end the reader"
        );
        assert_liveness_close(
            harness
                .control_rx
                .try_recv()
                .expect("liveness timeout must send Close(4408)"),
        );
        assert!(
            matches!(
                harness.control_rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "liveness timeout must not emit extra control frames"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_reader_prefers_ready_target_response_over_expired_idle_timeout() {
        let mut harness = build_reader_harness(connection_fixture());
        let environment_id = harness.environment_id.clone();
        let generation = harness.generation;

        for round in 0..64 {
            let request_targets = Arc::clone(&harness.targets);
            let env_for_request = environment_id.clone();
            let target_waiter = tokio::spawn(async move {
                request_targets
                    .check_directory(
                        &env_for_request,
                        "opencode-work",
                        "/tmp/work",
                        generation,
                        "alice",
                    )
                    .await
            });
            let queued = harness
                .target_outbound
                .recv()
                .await
                .expect("target request must be queued");

            poll_reader_expect_pending(&mut harness, &format!("round {round} before frame")).await;
            tokio::time::advance(Duration::from_millis(2500)).await;
            let wire = json!({
                "type": TARGET_RESPONSE_TYPE,
                "request_id": queued.request_id.clone(),
                "environment_id": environment_id,
                "action": "check_directory",
                "ok": true,
                "instance_id": "opencode-work",
                "directory": "/tmp/work",
                "canonical_directory": "/tmp/work",
                "interactions": ["permission"],
                "supports_interrupt": true,
            })
            .to_string();
            harness.stream.push(Ok(Message::Text(wire.into())));
            tokio::time::advance(Duration::from_millis(500)).await;
            poll_reader_expect_pending(&mut harness, &format!("round {round} after response"))
                .await;

            let control = harness.control_rx.try_recv();
            assert!(
                matches!(control, Err(mpsc::error::TryRecvError::Empty)),
                "round {round}: target_response must not trigger a close, got {}",
                describe_control_result(control)
            );
            let (waiter_generation, response, capabilities_rejected) = target_waiter
                .await
                .expect("target waiter task must not panic")
                .unwrap_or_else(|error| panic!("round {round}: target waiter failed: {error:?}"));
            assert_eq!(waiter_generation, generation, "round {round}");
            assert_eq!(response.request_id, queued.request_id, "round {round}");
            assert!(response.ok, "round {round}");
            assert_eq!(response.directory.as_deref(), Some("/tmp/work"));
            assert!(!capabilities_rejected, "round {round}");
            assert!(
                harness
                    .targets
                    .is_generation_current(&environment_id, generation),
                "round {round}: connection generation must stay current"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_reader_closes_with_4408_after_pure_liveness_timeout() {
        let mut harness = build_reader_harness(connection_fixture());
        poll_reader_expect_pending(&mut harness, "initial poll").await;
        assert!(harness.stream.poll_count() >= 1);
        assert!(harness.stream.pending_count() >= 1);

        tokio::time::advance(WS_LIVENESS_TIMEOUT - Duration::from_millis(1)).await;
        poll_reader_expect_pending(&mut harness, "at 2999ms").await;
        let control = harness.control_rx.try_recv();
        assert!(
            matches!(control, Err(mpsc::error::TryRecvError::Empty)),
            "2999ms must not close the connection, got {}",
            describe_control_result(control)
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        let polled = poll_once(&mut harness.reader).await;
        assert!(
            matches!(polled, Poll::Ready(())),
            "deadline at 3000ms must end the reader"
        );
        assert_liveness_close(
            harness
                .control_rx
                .try_recv()
                .expect("liveness timeout at 3000ms must send Close(4408)"),
        );
        assert!(
            matches!(
                harness.control_rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "liveness timeout must not emit extra control frames"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_reader_resets_idle_window_after_handling_ready_frame() {
        let mut harness = build_reader_harness(connection_fixture());
        poll_reader_expect_pending(&mut harness, "initial poll").await;

        tokio::time::advance(WS_LIVENESS_TIMEOUT - Duration::from_millis(1)).await;
        harness.stream.push(Ok(Message::Text("ping".into())));
        poll_reader_expect_pending(&mut harness, "after frame at 2999ms").await;
        match harness.control_rx.try_recv() {
            Ok(DaemonSocketControl::Send(Message::Text(text))) => {
                assert_eq!(text.as_str(), r#"{"type":"pong"}"#);
            }
            other => panic!(
                "expected pong after frame at 2999ms, got {}",
                describe_control_result(other)
            ),
        }
        assert!(matches!(
            harness.control_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        tokio::time::advance(WS_LIVENESS_TIMEOUT - Duration::from_millis(1)).await;
        poll_reader_expect_pending(&mut harness, "at 2999ms after frame").await;
        let control = harness.control_rx.try_recv();
        assert!(
            matches!(control, Err(mpsc::error::TryRecvError::Empty)),
            "2999ms after handled frame must not close the connection, got {}",
            describe_control_result(control)
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        let polled = poll_once(&mut harness.reader).await;
        assert!(
            matches!(polled, Poll::Ready(())),
            "deadline 3000ms after handled frame must end the reader"
        );
        assert_liveness_close(
            harness
                .control_rx
                .try_recv()
                .expect("reset liveness deadline must send Close(4408)"),
        );
        assert!(
            matches!(
                harness.control_rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "liveness timeout must not emit extra control frames"
        );
    }
}

#[cfg(test)]
mod target_cancel_delivery_tests {
    use super::*;
    use crate::presence::Presence;
    use crate::targets::{TargetBroker, TargetConnection};
    use clowder_protocol::{
        TARGET_ACTION_LIST_INSTANCES, TARGET_CANCEL_TYPE, TARGET_RESPONSE_TYPE, TargetCancel,
        TargetResponse,
    };
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    fn list_response(request_id: &str, environment_id: &str) -> TargetResponse {
        TargetResponse {
            bot_memory_proof: None,
            supports_bot_prompt: false,
            message_type: TARGET_RESPONSE_TYPE.to_owned(),
            request_id: request_id.to_owned(),
            environment_id: environment_id.to_owned(),
            action: TARGET_ACTION_LIST_INSTANCES.to_owned(),
            ok: true,
            instances: Vec::new(),
            instance_id: None,
            directory: None,
            canonical_directory: None,
            models: Vec::new(),
            interactions: Vec::new(),
            supports_interrupt: false,
            supports_delegation: false,
            capabilities: None,
            error: None,
        }
    }

    #[tokio::test]
    async fn server_cancel_emits_target_cancel_only_after_first_send_poll() {
        let presence = Arc::new(Presence::new());
        let broker = Arc::new(TargetBroker::new(Arc::clone(&presence)));

        // (a) Cancellation before the first send poll: StaleRequest, no send poll,
        // no target_cancel frame.
        let conn = broker.connect("env_cancel_a").expect("connect a");
        let generation = conn.generation;
        let TargetConnection {
            mut outbound,
            mut target_cancel_outbound,
            mut invalidated,
            ..
        } = conn;
        let b = Arc::clone(&broker);
        let waiter =
            tokio::spawn(async move { b.request_instances("env_cancel_a", "alice").await });
        let mut item = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("queued item")
            .expect("channel open");
        waiter.abort();
        let _ = waiter.await;
        let delivery = deliver_target_outbound(
            &broker,
            "env_cancel_a",
            generation,
            &mut item,
            &mut invalidated,
            async move {
                if true {
                    panic!("send must not be polled for a stale request");
                }
                Ok::<(), axum::Error>(())
            },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::StaleRequest));
        assert!(target_cancel_outbound.try_recv().is_err());

        // (b) Cancel after the first send poll: target_cancel is queued with the
        // exact request/environment/generation binding.
        let conn = broker.connect("env_cancel_b").expect("connect b");
        let generation = conn.generation;
        let TargetConnection {
            mut outbound,
            mut target_cancel_outbound,
            mut invalidated,
            ..
        } = conn;
        let b = Arc::clone(&broker);
        let waiter =
            tokio::spawn(async move { b.request_instances("env_cancel_b", "alice").await });
        let mut item = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("queued item")
            .expect("channel open");
        let request_id = item.request_id.clone();
        let (polled_tx, polled_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let deliver_broker = Arc::clone(&broker);
        let send_task = tokio::spawn(async move {
            deliver_target_outbound(
                &deliver_broker,
                "env_cancel_b",
                generation,
                &mut item,
                &mut invalidated,
                async move {
                    let _ = polled_tx.send(());
                    let _ = release_rx.await;
                    Ok::<(), axum::Error>(())
                },
            )
            .await
        });
        polled_rx.await.expect("send first poll");
        waiter.abort();
        let _ = waiter.await;
        let cancel_item = timeout(Duration::from_secs(1), target_cancel_outbound.recv())
            .await
            .expect("cancel frame timeout")
            .expect("cancel channel open");
        let cancel: TargetCancel = serde_json::from_str(&cancel_item.payload).unwrap();
        assert_eq!(cancel.message_type, TARGET_CANCEL_TYPE);
        assert_eq!(cancel.request_id, request_id);
        assert_eq!(cancel.environment_id, "env_cancel_b");
        assert_eq!(cancel.connection_generation, Some(generation));
        assert_eq!(cancel_item.request_id, request_id);
        assert_eq!(cancel_item.generation, generation);
        release_tx.send(()).unwrap();
        let delivery = timeout(Duration::from_secs(1), send_task)
            .await
            .expect("send task")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Sent));
        assert!(target_cancel_outbound.try_recv().is_err());

        // (c) Normal completion and connection replacement emit no cancel.
        let conn = broker.connect("env_cancel_c").expect("connect c");
        let generation = conn.generation;
        let TargetConnection {
            mut outbound,
            mut target_cancel_outbound,
            pending,
            mut invalidated,
            ..
        } = conn;
        let b = Arc::clone(&broker);
        let waiter =
            tokio::spawn(async move { b.request_instances("env_cancel_c", "alice").await });
        let mut item = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("queued item")
            .expect("channel open");
        let request_id = item.request_id.clone();
        let delivery = deliver_target_outbound(
            &broker,
            "env_cancel_c",
            generation,
            &mut item,
            &mut invalidated,
            async { Ok::<(), axum::Error>(()) },
        )
        .await;
        assert!(matches!(delivery, OutboundDelivery::Sent));
        assert!(broker.complete(&pending, list_response(&request_id, "env_cancel_c")));
        timeout(Duration::from_secs(1), waiter)
            .await
            .expect("normal waiter")
            .unwrap()
            .expect("normal ok");
        assert!(target_cancel_outbound.try_recv().is_err());
        assert!(
            pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty()
        );

        let b = Arc::clone(&broker);
        let waiter =
            tokio::spawn(async move { b.request_instances("env_cancel_c", "alice").await });
        let _queued = timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("replacement queued item")
            .expect("channel open");
        let replacement = broker.connect("env_cancel_c").expect("replacement");
        assert!(replacement.generation > generation);
        assert_eq!(
            timeout(Duration::from_secs(1), waiter)
                .await
                .expect("replaced waiter")
                .unwrap(),
            Err(TargetError::Unavailable)
        );
        assert!(target_cancel_outbound.try_recv().is_err());
        assert!(
            pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty()
        );
    }
}
