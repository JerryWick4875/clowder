use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRef, Path as AxumPath, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use axum_server::Handle;
use clowder_protocol::PROTOCOL_VERSION;
use serde_json::json;
use tokio::sync::{Semaphore, broadcast};

use crate::auth::{self, MAX_PASSWORD_BYTES, constant_time_eq, is_valid_username};
use crate::config::{ConfigError, ServeConfig};
use crate::db::{LoginSession, Store, StoreError};
use crate::error::CliError;
use crate::limiter::{LoginRateLimiter, RateLimitDecision};
use crate::pairing;
use crate::presence::{EnvironmentEvent, Presence};
use crate::tls;
use crate::web::{self, WebState};

const LOGIN_BODY_LIMIT: usize = 8 * 1024;
const RATE_LIMIT_ATTEMPTS: u32 = 5;
const RATE_LIMIT_WINDOW_SECS: u64 = 60;
const RATE_LIMIT_MAX_ENTRIES: usize = 1024;
const WS_MAX_MESSAGE_BYTES: usize = 64 * 1024;
const WS_SESSION_POLL_INTERVAL: Duration = Duration::from_millis(200);
const WS_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);
const WS_LIVENESS_TIMEOUT: Duration = Duration::from_millis(3000);

#[derive(Clone)]
pub struct AppState {
    pub web: WebState,
    pub store: Arc<Store>,
    pub session_ttl_secs: u64,
    pub pairing_ttl_secs: u64,
    pub limiter: Arc<LoginRateLimiter>,
    pub dummy_hash: Arc<String>,
    pub hash_semaphore: Arc<Semaphore>,
    pub revocations: broadcast::Sender<i64>,
    pub presence: Arc<Presence>,
}

#[derive(Clone, Debug)]
pub struct AuthContext {
    pub session_id: i64,
    pub account_id: i64,
    pub username: String,
    pub csrf_token: String,
}

impl FromRef<AppState> for WebState {
    fn from_ref(state: &AppState) -> Self {
        state.web.clone()
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/api/auth/login", post(login))
        .route("/api/auth/session", get(current_session))
        .route("/api/auth/logout", post(logout))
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
        .route("/api/daemon/pairing/claim", post(daemon_claim))
        .route("/api/daemon/pairing/status", post(daemon_status))
        .route("/api/daemon/pairing/complete", post(daemon_complete))
        .route("/api/daemon/ws", get(daemon_websocket))
        .route("/api/ws", get(websocket))
        .fallback(static_or_api_fallback)
        .layer(middleware::from_fn_with_state(state.clone(), api_guard))
        .layer(DefaultBodyLimit::max(LOGIN_BODY_LIMIT))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// Default-deny guard for every `/api` path except the public login endpoint.
async fn api_guard(
    State(state): State<AppState>,
    mut request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let is_api = path == "/api" || path.starts_with("/api/");
    let is_daemon_api = path == "/api/daemon" || path.starts_with("/api/daemon/");
    if !is_api || path == "/api/auth/login" || is_daemon_api {
        return next.run(request).await;
    }
    match session_from_headers(&state, request.headers()) {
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

fn session_from_headers(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<AuthContext>, StoreError> {
    let Some(token) = cookie_value(headers, "clowder_session") else {
        return Ok(None);
    };
    if token.len() < 32 || token.len() > 256 {
        return Ok(None);
    }
    let token_hash = auth::hash_token(token);
    let now = auth::now_unix_secs();
    let session = state.store.find_login_session(&token_hash, now)?;
    Ok(session.map(auth_context_from))
}

fn auth_context_from(session: LoginSession) -> AuthContext {
    AuthContext {
        session_id: session.id,
        account_id: session.account_id,
        username: session.username,
        csrf_token: session.csrf_token,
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

async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<LoginRequest>,
) -> Response {
    if !same_origin(&headers, &uri) {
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
        Err(_) => {
            tracing::error!("login account lookup failed");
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
    let token_hash = auth::hash_token(&session_token);
    let csrf_token = auth::generate_token();
    let ttl = i64::try_from(state.session_ttl_secs).unwrap_or(i64::MAX);
    let expires_at = now.saturating_add(ttl);
    if state
        .store
        .create_login_session(account.id, &token_hash, &csrf_token, now, expires_at)
        .is_err()
    {
        tracing::error!("login session creation failed");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
    }
    tracing::info!(account_id = account.id, "login succeeded");

    let session_cookie = format!(
        "clowder_session={session_token}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Strict",
        state.session_ttl_secs
    );
    let csrf_cookie = format!(
        "clowder_csrf={csrf_token}; Path=/; Max-Age={}; Secure; SameSite=Strict",
        state.session_ttl_secs
    );
    let mut response = Json(json!({
        "account": { "username": account.username },
        "csrf_token": csrf_token,
    }))
    .into_response();
    let headers = response.headers_mut();
    for cookie in [session_cookie, csrf_cookie] {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            headers.append(header::SET_COOKIE, value);
        }
    }
    response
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

async fn current_session(Extension(context): Extension<AuthContext>) -> Response {
    Json(json!({
        "account": { "username": context.username },
        "csrf_token": context.csrf_token,
    }))
    .into_response()
}

async fn logout(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if !same_origin(&headers, &uri) {
        return error_response(StatusCode::FORBIDDEN, "cross_origin");
    }
    let provided = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), context.csrf_token.as_bytes()) {
        return error_response(StatusCode::FORBIDDEN, "invalid_csrf");
    }
    if state
        .store
        .revoke_login_session(context.session_id)
        .is_err()
    {
        tracing::error!("logout revoke failed");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
    }
    let _ = state.revocations.send(context.session_id);
    tracing::info!(session_id = context.session_id, "logout succeeded");

    let mut response = StatusCode::NO_CONTENT.into_response();
    for cookie in [
        "clowder_session=; Path=/; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly; Secure; SameSite=Strict",
        "clowder_csrf=; Path=/; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Secure; SameSite=Strict",
    ] {
        if let Ok(value) = HeaderValue::from_str(cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

fn require_browser_mutation(
    headers: &HeaderMap,
    uri: &Uri,
    context: &AuthContext,
) -> Result<(), Response> {
    if !same_origin(headers, uri) {
        return Err(error_response(StatusCode::FORBIDDEN, "cross_origin"));
    }
    let provided = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), context.csrf_token.as_bytes()) {
        return Err(error_response(StatusCode::FORBIDDEN, "invalid_csrf"));
    }
    Ok(())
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
    })
}

fn environment_entries(state: &AppState) -> Result<Vec<serde_json::Value>, StoreError> {
    let records = state.store.list_directory()?;
    Ok(records
        .iter()
        .map(|record| environment_entry(record, &state.presence))
        .collect())
}

fn invitation_entries(state: &AppState) -> Result<Vec<serde_json::Value>, StoreError> {
    let invitations = state
        .store
        .list_pairing_invitations(auth::now_unix_secs())?;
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

fn directory_snapshot(state: &AppState) -> Result<serde_json::Value, StoreError> {
    Ok(json!({
        "type": "directory",
        "environments": environment_entries(state)?,
        "invitations": invitation_entries(state)?,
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
    Extension(_context): Extension<AuthContext>,
) -> Response {
    match environment_entries(&state) {
        Ok(items) => Json(json!({ "environments": items })).into_response(),
        Err(_) => {
            tracing::error!("environment listing failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

async fn list_pairing_invitations(
    State(state): State<AppState>,
    Extension(_context): Extension<AuthContext>,
) -> Response {
    match invitation_entries(&state) {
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
    match state.store.revoke_environment(&id, auth::now_unix_secs()) {
        Ok(()) => {
            state.presence.revoke(&id);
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
    Extension(_context): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match state.store.find_directory(&id) {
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

async fn daemon_claim(
    State(state): State<AppState>,
    payload: Result<Json<clowder_protocol::DaemonClaimRequest>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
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
    payload: Result<Json<clowder_protocol::DaemonClaimAuthRequest>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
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
    payload: Result<Json<clowder_protocol::DaemonClaimAuthRequest>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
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

async fn daemon_websocket(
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
    upgrade
        .max_message_size(WS_MAX_MESSAGE_BYTES)
        .max_frame_size(WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_daemon_socket(socket, state, environment_id))
}

async fn handle_daemon_socket(mut socket: WebSocket, state: AppState, environment_id: String) {
    let mut events = state.presence.subscribe();

    // Re-check after subscribing so a revocation between auth and upgrade cannot slip through.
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
    let generation = state.presence.register(&environment_id);
    if send_json(
        &mut socket,
        json!({
            "type": "daemon_ready",
            "protocol": PROTOCOL_VERSION,
            "environment_id": environment_id,
        }),
    )
    .await
    .is_err()
    {
        state.presence.release(&environment_id, generation);
        return;
    }

    let mut poll = tokio::time::interval(WS_SESSION_POLL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + WS_HEARTBEAT_INTERVAL,
        WS_HEARTBEAT_INTERVAL,
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_rx = tokio::time::Instant::now();
    loop {
        tokio::select! {
            event = events.recv() => {
                match event {
                    Ok(EnvironmentEvent::Revoked(id)) if id == environment_id => {
                        close_environment_revoked(&mut socket).await;
                        break;
                    }
                    Ok(EnvironmentEvent::Replaced { environment_id: id, generation: replaced })
                        if id == environment_id && replaced == generation =>
                    {
                        close_connection_replaced(&mut socket).await;
                        break;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        match state.store.environment_identity_status(&environment_id) {
                            Ok(Some(status)) if status == "active" => {
                                if state.presence.current_generation(&environment_id) != Some(generation) {
                                    close_connection_replaced(&mut socket).await;
                                    break;
                                }
                            }
                            Ok(_) => {
                                close_environment_revoked(&mut socket).await;
                                break;
                            }
                            Err(_) => {
                                tracing::error!("daemon identity check failed");
                                close_internal(&mut socket).await;
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = poll.tick() => {
                match state.store.environment_identity_status(&environment_id) {
                    Ok(Some(status)) if status == "active" => {
                        if state.presence.current_generation(&environment_id) != Some(generation) {
                            close_connection_replaced(&mut socket).await;
                            break;
                        }
                    }
                    Ok(_) => {
                        close_environment_revoked(&mut socket).await;
                        break;
                    }
                    Err(_) => {
                        tracing::error!("daemon identity check failed");
                        close_internal(&mut socket).await;
                        break;
                    }
                }
            }
            _ = heartbeat.tick() => {
                if last_rx.elapsed() >= WS_LIVENESS_TIMEOUT {
                    close_liveness_timeout(&mut socket).await;
                    break;
                }
                if socket
                    .send(Message::Text("ping".to_owned().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        last_rx = tokio::time::Instant::now();
                        if text.trim() == "ping"
                            && send_json(&mut socket, json!({ "type": "pong" })).await.is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_rx = tokio::time::Instant::now();
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {
                        last_rx = tokio::time::Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                }
            }
        }
    }
    state.presence.release(&environment_id, generation);
}

async fn websocket(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !same_origin(&headers, &uri) {
        return error_response(StatusCode::FORBIDDEN, "cross_origin");
    }
    let now = auth::now_unix_secs();
    match state.store.is_login_session_valid(context.session_id, now) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::UNAUTHORIZED, "unauthenticated"),
        Err(_) => {
            tracing::error!("websocket session check failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    }
    let context_for_socket = context.clone();
    upgrade
        .max_message_size(WS_MAX_MESSAGE_BYTES)
        .max_frame_size(WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state, context_for_socket))
}

async fn handle_socket(mut socket: WebSocket, state: AppState, context: AuthContext) {
    let mut revocations = state.revocations.subscribe();
    let mut environment_events = state.presence.subscribe();

    // Re-check after subscribing so a logout between middleware and upgrade cannot slip through.
    if !handle_session_check(&mut socket, check_session(&state, context.session_id)).await {
        return;
    }
    if send_json(&mut socket, json!({ "type": "ready" }))
        .await
        .is_err()
    {
        return;
    }
    match directory_snapshot(&state) {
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
                    Ok(session_id) if session_id == context.session_id => {
                        close_revoked(&mut socket).await;
                        return;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !handle_session_check(
                            &mut socket,
                            check_session(&state, context.session_id),
                        )
                        .await
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let _ = handle_session_check(
                            &mut socket,
                            check_session(&state, context.session_id),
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
                        match directory_snapshot(&state) {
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
            _ = poll.tick() => {
                if !handle_session_check(&mut socket, check_session(&state, context.session_id))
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

async fn close_liveness_timeout(socket: &mut WebSocket) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 4408,
            reason: "liveness_timeout".into(),
        })))
        .await;
}

/// Reject cross-site state changes and WebSocket handshakes.
///
/// The Origin header must identify this HTTPS host, and a present Sec-Fetch-Site
/// header must be same-origin. Browsers always send Origin for POST and WSS.
fn same_origin(headers: &HeaderMap, uri: &Uri) -> bool {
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
    if origin == format!("https://{host}") {
        return true;
    }
    if let Some(host_without_default_port) = host.strip_suffix(":443")
        && origin == format!("https://{host_without_default_port}")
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

fn error_response(status: StatusCode, code: &'static str) -> Response {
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

async fn security_headers(request: Request<axum::body::Body>, next: Next) -> Response {
    let is_api = request.uri().path().starts_with("/api");
    let host = request_host(request.headers(), request.uri()).map(ToOwned::to_owned);
    let connect_src = match host {
        Some(host) => format!("connect-src 'self' wss://{host}"),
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
    headers.insert(
        HeaderName::from_static("strict-transport-security"),
        HeaderValue::from_static("max-age=31536000"),
    );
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
            "拒绝启动：SQLite 数据库 {} 位于 Web 静态根目录 {} 内（含符号链接别名或相邻 -wal/-shm/-journal 文件）。静态目录中的文件会通过 HTTPS 公开提供；请将数据库及其附带文件移出该目录，或改用不重叠的 --database 与 --web-dir 路径后重试。",
            config.database.display(),
            config.web_dir.display()
        )));
    }
    if config.key.exists() && private_path_within(&web_root, &config.key) {
        return Err(CliError::usage(format!(
            "拒绝启动：HTTPS 私钥 {} 位于 Web 静态根目录 {} 内（或通过符号链接别名位于其中）。静态目录中的文件会通过 HTTPS 公开提供；请将私钥移出该目录，或改用不重叠的 --key 与 --web-dir 路径后重试。",
            config.key.display(),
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

pub async fn run(config: ServeConfig) -> Result<(), CliError> {
    if !config.web_dir.join("index.html").is_file() {
        return Err(CliError::usage(format!(
            "Web 构建目录 {} 缺少 index.html。请先在仓库根目录运行 npm run build，或用 --web-dir 或 CLOWDER_WEB_DIR 指向正确的构建目录。",
            config.web_dir.display()
        )));
    }

    ensure_private_paths_outside_web_root(&config)?;

    // Validate TLS configuration before opening any database.
    let tls_config = tls::load_tls_config(&config.cert, &config.key)
        .await
        .map_err(|ConfigError(message)| CliError::usage(message))?;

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
    let dummy_hash = tokio::task::spawn_blocking(|| {
        auth::hash_password(&auth::generate_token()).expect("Argon2id dummy hash")
    })
    .await
    .map_err(|err| CliError::runtime(format!("无法初始化密码校验：{err}")))?;

    let addr = SocketAddr::new(config.bind, config.port);
    let listener = std::net::TcpListener::bind(addr).map_err(|err| {
        CliError::runtime(format!(
            "无法监听 https://{addr}：{err}。请检查 --bind/--port 或 CLOWDER_BIND/CLOWDER_PORT，并确认端口未被占用。"
        ))
    })?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| CliError::runtime(format!("无法读取监听地址：{err}")))?;

    let (revocations, _) = broadcast::channel(64);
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
        dummy_hash: Arc::new(dummy_hash),
        hash_semaphore: Arc::new(Semaphore::new(4)),
        revocations,
        presence: Arc::new(Presence::new()),
    };
    let app = build_router(state);
    let handle = Handle::new();
    let shutdown_handle = handle.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            shutdown_handle.graceful_shutdown(Some(Duration::from_secs(5)));
        }
    });

    tracing::info!("listening on https://{local_addr}");
    axum_server::from_tcp_rustls(listener, tls_config)
        .map_err(|err| CliError::runtime(format!("无法启动 HTTPS 服务：{err}")))?
        .handle(handle)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .map_err(|err| CliError::runtime(format!("HTTPS 服务异常退出：{err}")))?;
    Ok(())
}
