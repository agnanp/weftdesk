#![forbid(unsafe_code)]

mod auth;
mod capture;
mod encoder;
mod files;
mod hosts;
mod input;
mod pipeline;
mod rtc_session;

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, patch, post},
};
use serde::Deserialize;
use tokio::task::AbortHandle;
use tracing::{error, info, level_filters::LevelFilter};
use tracing_subscriber::EnvFilter;
use zeroize::Zeroize;

use crate::auth::PasswordAuth;

const INDEX_HTML: &str = include_str!("../web/index.html");
const HOSTS_HTML: &str = include_str!("../web/hosts.html");
const FILES_HTML: &str = include_str!("../web/files.html");
const MANIFEST_JSON: &str = include_str!("../web/manifest.webmanifest");
const SERVICE_WORKER_JS: &str = include_str!("../web/sw.js");
const ICON_SVG: &str = include_str!("../web/icon.svg");
const ICON_192_PNG: &[u8] = include_bytes!("../web/icon-192.png");
const ICON_512_PNG: &[u8] = include_bytes!("../web/icon-512.png");
const LISTEN_ADDR: &str = "127.0.0.1:7443";

struct AppState {
    tailscale_ip: IpAddr,
    allowed_user: String,
    password_auth: Option<PasswordAuth>,
    files: files::FileService,
    /// One viewer at a time: a new offer (e.g. a page refresh) replaces the running session.
    session: Mutex<Option<AbortHandle>>,
}

#[tokio::main]
async fn main() -> Result<()> {
    // INFO unless RUST_LOG says otherwise (`fmt::init` alone would default to ERROR).
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .init();

    let tailscale_ip = detect_tailscale_ipv4().await?;
    // Fail closed: this service grants full keyboard/mouse control of the desktop.
    let allowed_user = std::env::var("WEFTDESK_ALLOW_USER")
        .ok()
        .filter(|u| !u.is_empty())
        .context("WEFTDESK_ALLOW_USER must be set to the permitted Tailscale login")?;

    let password_auth = PasswordAuth::load(&allowed_user)?;
    let login_required = password_auth.is_some();

    info!(
        %tailscale_ip,
        %allowed_user,
        login_required,
        "Starting weftdesk host on {LISTEN_ADDR}"
    );

    let file_service = files::FileService::from_env()?;
    file_service.sweep_stale_uploads().await;

    let state = Arc::new(AppState {
        tailscale_ip,
        allowed_user,
        password_auth,
        files: file_service,
        session: Mutex::new(None),
    });

    let upload_chunk_router = Router::new()
        .route("/api/files/uploads/{id}", patch(handle_files_patch_upload))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024));

    let app = Router::new()
        .route("/", get(serve_ui))
        .route("/hosts", get(serve_hosts_ui))
        .route("/files", get(serve_files_ui))
        .route("/api/hosts", get(handle_hosts))
        .route("/api/files/list", get(handle_files_list))
        .route("/api/files/search", get(handle_files_search))
        .route(
            "/api/files/download",
            get(handle_files_download).head(handle_files_head),
        )
        .route("/api/files/uploads", post(handle_files_init_upload))
        .route(
            "/api/files/uploads/{id}",
            get(handle_files_upload_status).delete(handle_files_delete_upload),
        )
        .route("/api/files/mkdir", post(handle_files_mkdir))
        .route("/api/files/rename", post(handle_files_rename))
        .route("/api/files/delete", post(handle_files_delete))
        .route(
            "/manifest.webmanifest",
            get(serve_static(
                "application/manifest+json",
                MANIFEST_JSON.as_bytes(),
            )),
        )
        .route(
            "/sw.js",
            get(serve_static(
                "application/javascript",
                SERVICE_WORKER_JS.as_bytes(),
            )),
        )
        .route(
            "/icon.svg",
            get(serve_static("image/svg+xml", ICON_SVG.as_bytes())),
        )
        .route(
            "/icon-192.png",
            get(serve_static("image/png", ICON_192_PNG)),
        )
        .route(
            "/icon-512.png",
            get(serve_static("image/png", ICON_512_PNG)),
        )
        .route("/auth/status", get(handle_auth_status))
        .route("/auth/password", post(handle_change_password))
        .route("/login", post(handle_login))
        .route("/logout", post(handle_logout))
        .route("/offer", post(handle_offer))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .merge(upload_chunk_router)
        .with_state(state);

    let addr: SocketAddr = LISTEN_ADDR.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn serve_ui(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<([(header::HeaderName, &'static str); 1], Html<&'static str>), StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Html(INDEX_HTML)))
}

async fn serve_hosts_ui(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<([(header::HeaderName, &'static str); 1], Html<&'static str>), StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Html(HOSTS_HTML)))
}

async fn serve_files_ui(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<([(header::HeaderName, &'static str); 1], Html<&'static str>), StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Html(FILES_HTML)))
}

fn require_file_auth(
    state: &AppState,
    headers: &HeaderMap,
    mutate: bool,
) -> Result<(), StatusCode> {
    verify_tailscale_user(&state.allowed_user, headers)?;
    if mutate {
        verify_same_origin(headers)?;
    }
    if let Some(auth) = &state.password_auth
        && !auth.is_authenticated(headers)
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

#[derive(Deserialize)]
struct PathQuery {
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    include_hidden: bool,
}

async fn handle_files_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, false) {
        return s.into_response();
    }
    match state.files.list_dir(&query.path).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn handle_files_search(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<SearchQuery>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, false) {
        return s.into_response();
    }
    match state
        .files
        .search_dir(&query.path, &query.q, query.include_hidden)
        .await
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn handle_files_download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, false) {
        return s.into_response();
    }
    match state
        .files
        .download_file(&query.path, &headers, false)
        .await
    {
        Ok(res) => res,
        Err(e) => e.into_response(),
    }
}

async fn handle_files_head(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, false) {
        return s.into_response();
    }
    match state.files.download_file(&query.path, &headers, true).await {
        Ok(res) => res,
        Err(e) => e.into_response(),
    }
}

async fn handle_files_init_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<files::InitUploadRequest>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, true) {
        return s.into_response();
    }
    match state.files.init_upload(req).await {
        Ok((status, res)) => (status, Json(res)).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn handle_files_upload_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, false) {
        return s.into_response();
    }
    let id = match files::UploadId::parse(&id) {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    match state.files.get_upload_status(&id).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn handle_files_patch_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, true) {
        return s.into_response();
    }
    let id = match files::UploadId::parse(&id) {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    let Some(offset) = headers
        .get("Upload-Offset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"missing_upload_offset"}"#,
        )
            .into_response();
    };
    match state.files.patch_upload_chunk(&id, offset, body).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn handle_files_delete_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, true) {
        return s.into_response();
    }
    let id = match files::UploadId::parse(&id) {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    match state.files.delete_upload(&id).await {
        Ok(status) => status.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn handle_files_mkdir(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<files::MkdirRequest>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, true) {
        return s.into_response();
    }
    match state.files.mkdir(req).await {
        Ok(status) => status.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn handle_files_rename(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<files::RenameRequest>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, true) {
        return s.into_response();
    }
    match state.files.rename_entry(req).await {
        Ok(status) => status.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn handle_files_delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<files::DeleteRequest>,
) -> Response {
    if let Err(s) = require_file_auth(&state, &headers, true) {
        return s.into_response();
    }
    match state.files.delete_entry(req).await {
        Ok(status) => status.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn handle_hosts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<([(header::HeaderName, &'static str); 1], String), StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    if let Some(auth) = &state.password_auth
        && !auth.is_authenticated(&headers)
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let list = hosts::discover().await.map_err(|e| {
        error!("failed to discover tailscale hosts: {e:#}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let body = serde_json::to_string(&list).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body))
}

type StaticResponse = Result<([(header::HeaderName, &'static str); 2], &'static [u8]), StatusCode>;

fn serve_static(
    content_type: &'static str,
    body: &'static [u8],
) -> impl Fn(State<Arc<AppState>>, HeaderMap) -> std::future::Ready<StaticResponse> + Clone {
    move |State(state): State<Arc<AppState>>, headers: HeaderMap| {
        std::future::ready(
            verify_tailscale_user(&state.allowed_user, &headers).map(|()| {
                (
                    [
                        (header::CONTENT_TYPE, content_type),
                        (header::CACHE_CONTROL, "no-cache"),
                    ],
                    body,
                )
            }),
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginRequest {
    username: String,
    password: String,
}

impl Drop for LoginRequest {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangePasswordRequest {
    current_password: String,
    #[serde(default)]
    new_username: Option<String>,
    new_password: String,
}

impl Drop for ChangePasswordRequest {
    fn drop(&mut self) {
        self.current_password.zeroize();
        self.new_password.zeroize();
    }
}

async fn handle_auth_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<([(header::HeaderName, &'static str); 2], String), StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    let (login_required, authenticated, default_password) = match &state.password_auth {
        Some(auth) => (
            true,
            auth.is_authenticated(&headers),
            auth.is_default_password(),
        ),
        None => (false, true, false),
    };
    let body = format!(
        r#"{{"login_required":{login_required},"authenticated":{authenticated},"default_password":{default_password}}}"#
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    ))
}

async fn handle_change_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Result<([(header::HeaderName, String); 1], StatusCode), StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    verify_same_origin(&headers)?;

    let Some(auth) = &state.password_auth else {
        return Err(StatusCode::NOT_FOUND);
    };
    if !auth.is_authenticated(&headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let req: ChangePasswordRequest =
        serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if req.new_password.len() < auth::MIN_PASSWORD_LEN {
        return Err(StatusCode::BAD_REQUEST);
    }

    let state_bg = Arc::clone(&state);
    let outcome = tokio::task::spawn_blocking(move || {
        let Some(auth) = &state_bg.password_auth else {
            return Err(StatusCode::NOT_FOUND);
        };
        if !auth.verify_password(&req.current_password) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        auth.update_credentials(req.new_username.as_deref(), &req.new_password)
            .map_err(|e| {
                error!("failed to update credentials: {e:#}");
                StatusCode::INTERNAL_SERVER_ERROR
            })
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let token = match outcome {
        Ok(tok) => tok,
        Err(StatusCode::UNAUTHORIZED) => {
            tokio::time::sleep(Duration::from_millis(500)).await;
            return Err(StatusCode::UNAUTHORIZED);
        }
        Err(code) => return Err(code),
    };
    Ok((
        [(header::SET_COOKIE, auth::session_cookie_header(&token))],
        StatusCode::OK,
    ))
}

async fn handle_login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Result<([(header::HeaderName, String); 1], StatusCode), StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    verify_same_origin(&headers)?;

    if state.password_auth.is_none() {
        return Ok(([(header::SET_COOKIE, String::new())], StatusCode::OK));
    }

    let req: LoginRequest = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let state_bg = Arc::clone(&state);
    let ok = tokio::task::spawn_blocking(move || {
        state_bg
            .password_auth
            .as_ref()
            .is_some_and(|a| a.verify_credentials(&req.username, &req.password))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    if !ok {
        // Slow down brute-force attempts without locking out legitimate retries.
        tokio::time::sleep(Duration::from_millis(500)).await;
        return Err(StatusCode::UNAUTHORIZED);
    }

    let token = state
        .password_auth
        .as_ref()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?
        .issue_session()
        .map_err(|e| {
            error!("failed to issue session token: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok((
        [(header::SET_COOKIE, auth::session_cookie_header(&token))],
        StatusCode::OK,
    ))
}

async fn handle_logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<([(header::HeaderName, String); 1], StatusCode), StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    verify_same_origin(&headers)?;

    if let Some(auth) = &state.password_auth {
        auth.revoke(&headers);
    }
    if let Some(old) = state
        .session
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        old.abort();
    }
    Ok((
        [(header::SET_COOKIE, auth::clear_cookie_header())],
        StatusCode::OK,
    ))
}

async fn handle_offer(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    offer_sdp: String,
) -> Result<String, StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    verify_same_origin(&headers)?;
    if let Some(auth) = &state.password_auth
        && !auth.is_authenticated(&headers)
    {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let (answer, handle) = rtc_session::start_session(state.tailscale_ip, offer_sdp)
        .await
        .map_err(|e| {
            error!("failed to start session: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    let previous = state
        .session
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(handle);
    if let Some(old) = previous {
        old.abort();
    }
    Ok(answer)
}

/// A page on any other site can make the owner's browser POST here with a valid
/// Tailscale identity header. Browsers always send `Sec-Fetch-Site`, and only our
/// own page yields `same-origin`, so everything else is refused.
fn verify_same_origin(headers: &HeaderMap) -> Result<(), StatusCode> {
    match headers.get("Sec-Fetch-Site").and_then(|v| v.to_str().ok()) {
        Some("same-origin") => Ok(()),
        _ => Err(StatusCode::FORBIDDEN),
    }
}

/// `tailscale serve` overwrites this header for proxied requests. Any local
/// process can still reach 127.0.0.1:7443 directly and forge it, so only run
/// weftdesk on hosts where local users are trusted.
fn verify_tailscale_user(expected: &str, headers: &HeaderMap) -> Result<(), StatusCode> {
    let actual = headers
        .get("Tailscale-User-Login")
        .and_then(|v| v.to_str().ok());
    if actual == Some(expected) {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

async fn detect_tailscale_ipv4() -> Result<IpAddr> {
    if let Ok(ip) = std::env::var("WEFTDESK_BIND_IP") {
        return ip.parse().context("invalid WEFTDESK_BIND_IP");
    }
    let out = tokio::process::Command::new("tailscale")
        .args(["ip", "-4"])
        .output()
        .await
        .context("failed to execute `tailscale ip -4`")?;
    if !out.status.success() {
        bail!(
            "`tailscale ip -4` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let stdout = String::from_utf8(out.stdout)?;
    stdout
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .parse()
        .context("invalid IPv4 from `tailscale ip -4`")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(login: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(l) = login {
            h.insert("Tailscale-User-Login", l.parse().unwrap());
        }
        h
    }

    #[test]
    fn only_the_configured_login_passes() {
        assert!(verify_tailscale_user("a@x.com", &headers(Some("a@x.com"))).is_ok());
        assert_eq!(
            verify_tailscale_user("a@x.com", &headers(Some("b@x.com"))),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            verify_tailscale_user("a@x.com", &headers(None)),
            Err(StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn only_same_origin_requests_may_post_offers() {
        let with = |val: &str| {
            let mut h = HeaderMap::new();
            h.insert("Sec-Fetch-Site", val.parse().unwrap());
            h
        };
        assert!(verify_same_origin(&with("same-origin")).is_ok());
        assert_eq!(
            verify_same_origin(&with("cross-site")),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            verify_same_origin(&with("same-site")),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            verify_same_origin(&HeaderMap::new()),
            Err(StatusCode::FORBIDDEN)
        );
    }
}
