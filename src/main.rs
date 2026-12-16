#![forbid(unsafe_code)]

mod capture;
mod encoder;
mod input;
mod pipeline;
mod rtc_session;

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::Html,
    routing::{get, post},
};
use tokio::task::AbortHandle;
use tracing::{error, info, level_filters::LevelFilter};
use tracing_subscriber::EnvFilter;

const INDEX_HTML: &str = include_str!("../web/index.html");
const MANIFEST_JSON: &str = include_str!("../web/manifest.webmanifest");
const SERVICE_WORKER_JS: &str = include_str!("../web/sw.js");
const ICON_SVG: &str = include_str!("../web/icon.svg");
const LISTEN_ADDR: &str = "127.0.0.1:7443";

struct AppState {
    tailscale_ip: IpAddr,
    allowed_user: String,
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
    let allowed_user = std::env::var("TAILDESK_ALLOW_USER")
        .ok()
        .filter(|u| !u.is_empty())
        .context("TAILDESK_ALLOW_USER must be set to the permitted Tailscale login")?;

    info!(%tailscale_ip, %allowed_user, "Starting taildesk host on {LISTEN_ADDR}");

    let state = Arc::new(AppState {
        tailscale_ip,
        allowed_user,
        session: Mutex::new(None),
    });

    let app = Router::new()
        .route("/", get(serve_ui))
        .route(
            "/manifest.webmanifest",
            get(serve_static("application/manifest+json", MANIFEST_JSON)),
        )
        .route(
            "/sw.js",
            get(serve_static("application/javascript", SERVICE_WORKER_JS)),
        )
        .route("/icon.svg", get(serve_static("image/svg+xml", ICON_SVG)))
        .route("/offer", post(handle_offer))
        .with_state(state);

    let addr: SocketAddr = LISTEN_ADDR.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn serve_ui(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Html<&'static str>, StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    Ok(Html(INDEX_HTML))
}

type StaticResponse = Result<([(header::HeaderName, &'static str); 1], &'static str), StatusCode>;

fn serve_static(
    content_type: &'static str,
    body: &'static str,
) -> impl Fn(State<Arc<AppState>>, HeaderMap) -> std::future::Ready<StaticResponse> + Clone {
    move |State(state): State<Arc<AppState>>, headers: HeaderMap| {
        std::future::ready(
            verify_tailscale_user(&state.allowed_user, &headers)
                .map(|()| ([(header::CONTENT_TYPE, content_type)], body)),
        )
    }
}

async fn handle_offer(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    offer_sdp: String,
) -> Result<String, StatusCode> {
    verify_tailscale_user(&state.allowed_user, &headers)?;
    verify_same_origin(&headers)?;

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
/// taildesk on hosts where local users are trusted.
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
    if let Ok(ip) = std::env::var("TAILDESK_BIND_IP") {
        return ip.parse().context("invalid TAILDESK_BIND_IP");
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
