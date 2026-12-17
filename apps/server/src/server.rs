use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::Poll;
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
use clowder_protocol::{
    PROTOCOL_VERSION, TARGET_RESPONSE_TYPE, TargetResponse, is_valid_instance_id,
};
use serde_json::json;
use tokio::sync::{Semaphore, broadcast};

use crate::auth::{self, MAX_PASSWORD_BYTES, constant_time_eq, is_valid_username};
use crate::config::{ConfigError, ServeConfig};
use crate::db::{LoginSession, Store, StoreError};
use crate::error::CliError;
use crate::limiter::{LoginRateLimiter, RateLimitDecision};
use crate::pairing;
use crate::presence::{EnvironmentEvent, Presence};
use crate::targets::{TargetBroker, TargetError, TargetOutbound, classify_target_error};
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
    pub targets: Arc<TargetBroker>,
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
        .route(
            "/api/environments/{id}/instances",
            get(list_environment_instances),
        )
        .route(
            "/api/environments/{id}/target/check",
            post(check_target_directory),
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

fn directory_snapshot(state: &AppState, account_id: i64) -> Result<serde_json::Value, StoreError> {
    Ok(json!({
        "type": "directory",
        "environments": environment_entries(state, account_id)?,
        "invitations": invitation_entries(state, account_id)?,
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

fn target_error_response(err: TargetError) -> Response {
    match err {
        TargetError::Unavailable => {
            error_response(StatusCode::SERVICE_UNAVAILABLE, "target_unavailable")
        }
        TargetError::Timeout => error_response(StatusCode::GATEWAY_TIMEOUT, "target_timeout"),
        TargetError::GenerationMismatch => {
            error_response(StatusCode::CONFLICT, "target_generation_mismatch")
        }
        TargetError::Mismatch | TargetError::InvalidResponse => {
            error_response(StatusCode::BAD_GATEWAY, "target_mismatch")
        }
    }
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
) -> Result<crate::db::DirectoryRecord, Response> {
    let record = match state
        .store
        .find_directory_for_account(id, context.account_id)
    {
        Ok(Some(record)) => record,
        Ok(None) => return Err(error_response(StatusCode::NOT_FOUND, "not_found")),
        Err(_) => {
            tracing::error!("target environment lookup failed");
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
            ));
        }
    };
    match record.identity_status.as_deref() {
        Some("active") => {}
        Some("revoked") => {
            return Err(error_response(StatusCode::CONFLICT, "environment_revoked"));
        }
        _ => {
            return Err(error_response(
                StatusCode::CONFLICT,
                "environment_unavailable",
            ));
        }
    }
    if !state.presence.is_online(&record.id) {
        return Err(error_response(StatusCode::CONFLICT, "environment_offline"));
    }
    Ok(record)
}

fn validate_instance_list(
    response: &TargetResponse,
    expected_account: &str,
) -> Result<Vec<clowder_protocol::TargetInstanceView>, &'static str> {
    let mut seen = std::collections::HashSet::new();
    for item in &response.instances {
        if !is_valid_instance_id(&item.id) || !seen.insert(item.id.as_str()) {
            return Err("instance_catalog_invalid");
        }
        if item.tool != "opencode"
            || item.tool_label != "OpenCode"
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

fn valid_canonical_directory(value: &str) -> bool {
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

fn validate_model_catalog(response: &TargetResponse) -> Result<(), &'static str> {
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
        Err(response) => return response,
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
            _ => return error_response(StatusCode::BAD_GATEWAY, "target_query_failed"),
        }
    }
    let instances = match validate_instance_list(&response, &record.system_account) {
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
    payload: Result<Json<TargetCheckRequest>, JsonRejection>,
) -> Response {
    if let Err(response) = require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let Ok(Json(request)) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_target");
    };
    let instance_id = request.instance_id;
    let directory = request.directory;
    let expected_generation = request.connection_generation;
    if !is_valid_instance_id(&instance_id) || expected_generation == 0 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_target");
    }
    if directory.trim().is_empty()
        || directory.chars().count() > 4096
        || directory.chars().any(char::is_control)
    {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, "invalid_directory");
    }
    let record = match target_environment(&state, &context, &id) {
        Ok(record) => record,
        Err(response) => return response,
    };
    let (generation, response) = match state
        .targets
        .check_directory(
            &id,
            &instance_id,
            &directory,
            expected_generation,
            &record.system_account,
        )
        .await
    {
        Ok(result) => result,
        Err(err) => return target_error_response(err),
    };
    if let Err(err) = ensure_current_generation(&state.presence, &record.id, generation) {
        tracing::info!(
            environment_id = %record.id,
            request_id = %response.request_id,
            "discarding stale directory result generation"
        );
        return target_error_response(err);
    }
    if !response.ok {
        let code = classify_target_error(response.error.as_deref());
        let (status, body_code) = match code {
            "invalid_directory" => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_directory"),
            "instance_not_found" | "account_mismatch" => {
                (StatusCode::NOT_FOUND, "instance_not_found")
            }
            "not_installed" => (StatusCode::CONFLICT, "tool_not_installed"),
            "tool_unavailable" => (StatusCode::CONFLICT, "tool_unavailable"),
            "login_unavailable" => (StatusCode::CONFLICT, "login_unavailable"),
            "execution_account_mismatch" => (StatusCode::CONFLICT, "execution_account_mismatch"),
            "execution_account_unavailable" => {
                (StatusCode::CONFLICT, "execution_account_unavailable")
            }
            "rate_limited" => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            _ => (StatusCode::BAD_GATEWAY, "query_failed"),
        };
        tracing::info!(
            environment_id = %record.id,
            instance_id = %instance_id,
            error = body_code,
            "target directory check rejected"
        );
        return error_response(status, body_code);
    }
    let Some(canonical_directory) = response.canonical_directory.clone() else {
        return error_response(StatusCode::BAD_GATEWAY, "target_mismatch");
    };
    if !valid_canonical_directory(&canonical_directory) {
        tracing::warn!(
            environment_id = %record.id,
            request_id = %response.request_id,
            error = "canonical_directory_invalid",
            "canonical directory binding rejected"
        );
        return error_response(StatusCode::BAD_GATEWAY, "target_mismatch");
    }
    if let Err(code) = validate_model_catalog(&response) {
        tracing::warn!(
            environment_id = %record.id,
            request_id = %response.request_id,
            error = code,
            "model catalog binding rejected"
        );
        return error_response(StatusCode::BAD_GATEWAY, "target_mismatch");
    }
    Json(json!({
        "target": {
            "environment_id": record.id,
            "instance_id": instance_id,
            "directory": directory,
            "canonical_directory": canonical_directory,
            "connection_generation": generation,
        },
        "models": response.models,
    }))
    .into_response()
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

enum OutboundDelivery {
    Sent,
    Invalidated,
    StaleRequest,
    SendFailed,
    /// The send future was already polled at least once (a frame may be in the
    /// WebSocket encoder buffer). The connection must be terminated and never
    /// reused for further socket operations.
    Aborted,
}

/// Re-check Presence, Broker, invalidation and request validity inside the
/// shared synchronous generation gate on every poll, and poll the send future
/// once in that same critical section. Returning Pending releases the gate; a
/// later generation change prevents any further send progression.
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
    tokio::pin!(send);
    let mut invalidated_signal = invalidated.clone();
    let invalidated_changed = invalidated_signal.changed();
    tokio::pin!(invalidated_changed);
    let mut cancelled_signal = item.cancelled.clone();
    let cancelled_changed = cancelled_signal.changed();
    tokio::pin!(cancelled_changed);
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
            if *item.cancelled.borrow() {
                return Poll::Ready(if send_started {
                    OutboundDelivery::Aborted
                } else {
                    OutboundDelivery::StaleRequest
                });
            }
            if !broker.is_active_locked(environment_id, generation, &item.request_id) {
                return Poll::Ready(if send_started {
                    OutboundDelivery::Aborted
                } else {
                    OutboundDelivery::StaleRequest
                });
            }
            send_started = true;
            match send.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => Poll::Ready(OutboundDelivery::Sent),
                Poll::Ready(Err(_)) => Poll::Ready(OutboundDelivery::SendFailed),
                Poll::Pending => {
                    if invalidated_changed.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(OutboundDelivery::Aborted);
                    }
                    if cancelled_changed.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(OutboundDelivery::Aborted);
                    }
                    Poll::Pending
                }
            }
        })
    })
    .await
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
    let Some(connection) = state.targets.connect(&environment_id) else {
        close_connection_replaced(&mut socket).await;
        return;
    };
    let generation = connection.generation;
    let mut target_outbound = connection.outbound;
    let target_pending = connection.pending;
    let mut target_invalidated = connection.invalidated;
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
        state
            .targets
            .release_connection(&environment_id, generation);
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
    let mut target_outbound_closed = false;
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
            outgoing = target_outbound.recv(), if !target_outbound_closed => {
                match outgoing {
                    Some(mut item) => {
                        let payload = Message::Text(item.payload.clone().into());
                        let delivery = deliver_target_outbound(
                            &state.targets,
                            &environment_id,
                            generation,
                            &mut item,
                            &mut target_invalidated,
                            socket.send(payload),
                        )
                        .await;
                        match delivery {
                            OutboundDelivery::Sent => {}
                            OutboundDelivery::Invalidated => target_outbound_closed = true,
                            OutboundDelivery::StaleRequest => {}
                            OutboundDelivery::Aborted | OutboundDelivery::SendFailed => break,
                        }
                    }
                    None => target_outbound_closed = true,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        last_rx = tokio::time::Instant::now();
                        if text.trim() == "ping" {
                            if send_json(&mut socket, json!({ "type": "pong" })).await.is_err() {
                                break;
                            }
                        } else if let Ok(response) = serde_json::from_str::<TargetResponse>(text.as_str())
                            && response.message_type == TARGET_RESPONSE_TYPE
                        {
                            state.targets.complete(&target_pending, response);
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
    state
        .targets
        .release_connection(&environment_id, generation);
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
    match directory_snapshot(&state, context.account_id) {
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
                        match directory_snapshot(&state, context.account_id) {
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
    let presence = Arc::new(Presence::new());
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
        presence: Arc::clone(&presence),
        targets: Arc::new(TargetBroker::new(presence)),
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
    async fn cancelling_waiter_interrupts_already_started_send() {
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
                    std::future::pending::<Result<(), axum::Error>>().await
                },
            )
            .await
        });
        started_rx.await.expect("send future started");
        waiter.abort();
        let _ = waiter.await;
        let delivery = tokio::time::timeout(Duration::from_secs(1), send_task)
            .await
            .expect("request cancellation must interrupt started send")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Aborted));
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
    async fn cancellation_after_first_pending_poll_prevents_further_send_polls() {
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
        let polls_for_send = Arc::clone(&polls);
        let waker_for_send = Arc::clone(&waker);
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
                ControlledSend {
                    polls: polls_for_send,
                    first_poll: Some(first_tx),
                    waker: waker_for_send,
                },
            )
            .await
        });
        first_rx.await.expect("first send poll");
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        waiter.abort();
        let _ = waiter.await;
        if let Some(waker) = waker.lock().unwrap().take() {
            waker.wake();
        }
        let delivery = tokio::time::timeout(Duration::from_secs(1), deliver_task)
            .await
            .expect("cancellation must resolve send")
            .unwrap();
        assert!(matches!(delivery, OutboundDelivery::Aborted));
        assert_eq!(
            polls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "cancelled request must not be polled again"
        );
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
    async fn cancellation_cleanup_cannot_cross_paused_send_poll_critical_section() {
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
        let _release_guard = ReleaseGuard(Arc::clone(&release));
        let waker = Arc::new(Mutex::new(None));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let send_broker = Arc::clone(&broker);
        let mut invalidated = connection.invalidated.clone();
        let polls_for_send = Arc::clone(&polls);
        let release_for_send = Arc::clone(&release);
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
        if let Some(waker) = waker.lock().unwrap().take() {
            waker.wake();
        }
        let delivery = tokio::time::timeout(Duration::from_secs(2), deliver_task)
            .await
            .expect("paused send must resolve after cancellation")
            .unwrap();
        assert!(
            !finished_during_pause,
            "cancellation cleanup must wait for the generation gate held by send poll"
        );
        assert!(matches!(delivery, OutboundDelivery::Aborted));
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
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
        RequestCancel,
        Timeout,
        Replace,
        Revoke,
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
        let broker = if matches!(scenario, SendAbortScenario::Timeout) {
            Arc::new(TargetBroker::with_timeout(
                Duration::from_millis(50),
                Arc::clone(&presence),
            ))
        } else {
            Arc::new(TargetBroker::new(Arc::clone(&presence)))
        };
        let environment_id = match scenario {
            SendAbortScenario::RequestCancel => "env_abort_cancel",
            SendAbortScenario::Timeout => "env_abort_timeout",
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
            SendAbortScenario::RequestCancel => {
                waiter.abort();
                let _ = waiter.await;
            }
            SendAbortScenario::Timeout => {
                assert_eq!(waiter.await.unwrap().unwrap_err(), TargetError::Timeout);
            }
            SendAbortScenario::Replace => {
                let _new = broker
                    .connect(environment_id)
                    .expect("replacement connection");
            }
            SendAbortScenario::Revoke => {
                broker.revoke_environment(environment_id);
            }
        }
        let delivery = tokio::time::timeout(Duration::from_secs(2), deliver_task)
            .await
            .expect("buffered send must abort")
            .unwrap();
        assert!(
            matches!(delivery, OutboundDelivery::Aborted),
            "scenario must abort connection"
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
    async fn buffered_utf8_frame_is_not_flushed_after_abort_scenarios() {
        for scenario in [
            SendAbortScenario::RequestCancel,
            SendAbortScenario::Timeout,
            SendAbortScenario::Replace,
            SendAbortScenario::Revoke,
        ] {
            run_abort_scenario(scenario).await;
        }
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
