//! Paperclip axum server (Phase 1 foundation slice).
//!
//! This crate currently owns only the shared substrate every later route
//! lane builds on: environment config, the `ApiError` mapping, the actor
//! auth extractor, health/liveness/ready routes, and `GET /api/auth/me`.

pub mod auth;
pub mod config;
pub mod error;
pub mod routes_core;
pub mod routes_issues;
pub mod routes_routines;
pub mod services;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use tokio::sync::watch;
use tower_http::trace::TraceLayer;

use auth::Actor;
use config::{Config, normalize_host};
use error::ApiError;

/// Application state shared by every handler. Clone-cheap.
#[derive(Clone)]
pub struct AppState {
    pub store: paperclip_db::Store,
    pub config: Config,
    ready: watch::Sender<bool>,
}

impl AppState {
    pub fn new(store: paperclip_db::Store, config: Config) -> Self {
        let (tx, _rx) = watch::channel(true);
        Self {
            store,
            config,
            ready: tx,
        }
    }

    pub fn set_ready(&self, ready: bool) {
        let _ = self.ready.send(ready);
    }

    pub fn is_ready(&self) -> bool {
        *self.ready.borrow()
    }
}

/// Build the Phase-1 foundation router. Later lanes add their routes to
/// this mount point under `/api`.
///
/// Middleware: tracing, plus the host-allowlist / origin guard
/// ([`host_origin_guard`]) applied to every route except the liveness
/// and ready probes.
pub fn app(state: AppState) -> Router {
    let guard_state = state.clone();
    let ui_dir = if state.config.serve_ui {
        state.config.ui_dir.clone()
    } else {
        None
    };
    let mut router = Router::new()
        .route("/api/liveness", get(liveness).head(liveness))
        .route("/api/ready", get(ready).head(ready))
        .route("/api/health", get(health))
        .route("/api/auth/me", get(auth_me))
        .merge(routes_core::routes())
        .merge(routes_issues::routes())
        .merge(routes_routines::routes())
        .layer(axum::middleware::from_fn_with_state(
            guard_state,
            host_origin_guard,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state);
    // Static SPA serving (Phase 1): only when SERVE_UI and a UI dir that
    // contains index.html exists. /api routes were merged above and win;
    // the fallback serves index.html for client-side routes. Missing
    // /assets/* returns 404 from ServeDir rather than the SPA shell.
    {
        if let Some(dir) = &ui_dir {
            let index = dir.join("index.html");
            if index.is_file() {
                let serve = tower_http::services::ServeDir::new(dir)
                    .fallback(tower_http::services::ServeFile::new(&index));
                router = router.fallback_service(serve);
            }
        }
    }
    router
}

/// Host allowlist + same-origin mutation guard.
///
/// - Every route except `/api/liveness` and `/api/ready` requires a
///   `Host` in {localhost, 127.0.0.1, ::1} plus
///   `PAPERCLIP_ALLOWED_HOSTNAMES`. Port-insensitive, case-insensitive.
///   Rejections use static text and never echo the supplied host.
/// - On mutating methods (POST/PUT/PATCH/DELETE), a present `Origin`
///   header must match the `Host` authority (host and port) or the
///   request is rejected 403. Absent `Origin` (non-browser clients) is
///   allowed; authentication still applies downstream.
async fn host_origin_guard(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path == "/api/liveness" || path == "/api/ready" {
        return next.run(request).await;
    }

    let host_header = request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok());
    let Some(host_header) = host_header else {
        return guard_reject("host not allowed");
    };
    let host_key = normalize_host(host_header);
    let allowed = host_key == "localhost"
        || host_key == "127.0.0.1"
        || host_key == "::1"
        || state.config.allowed_hostnames.contains(&host_key);
    if !allowed {
        return guard_reject("host not allowed");
    }

    if matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) && let Some(origin) = request.headers().get(header::ORIGIN)
    {
        let Ok(origin) = origin.to_str() else {
            return guard_reject("origin not allowed");
        };
        if !origin_matches_host(origin, host_header) {
            return guard_reject("origin not allowed");
        }
    }

    next.run(request).await
}

fn guard_reject(message: &str) -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "error": message }))).into_response()
}

/// Split an authority into (normalized host, optional port).
fn authority_key(authority: &str) -> (String, Option<String>) {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').unwrap_or((rest, ""));
        let port = tail.strip_prefix(':').map(str::to_owned);
        return (host.to_ascii_lowercase(), port);
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host.to_ascii_lowercase(), Some(port.to_owned()))
        }
        _ => (authority.to_ascii_lowercase(), None),
    }
}

fn origin_matches_host(origin: &str, host_header: &str) -> bool {
    // Origin is scheme://authority[/path]. Anything else (`null`, a bare
    // host, parse garbage) fails closed.
    let Some(authority) = origin.split("://").nth(1) else {
        return false;
    };
    let authority = authority.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return false;
    }
    authority_key(authority) == authority_key(host_header)
}

async fn liveness() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn ready(axum::extract::State(state): axum::extract::State<AppState>) -> Response {
    if state.is_ready() {
        Json(json!({ "status": "ready" })).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, "1")],
            Json(json!({ "status": "not_ready" })),
        )
            .into_response()
    }
}

async fn health(axum::extract::State(state): axum::extract::State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "database": if state.store.sqlite { "sqlite" } else { "postgres" },
    }))
}

async fn auth_me(actor: Actor) -> Result<Json<Value>, ApiError> {
    match actor {
        Actor::Board { user_id, source } => Ok(Json(json!({
            "type": "board",
            "userId": user_id,
            "source": source.as_str(),
        }))),
        Actor::Agent {
            agent_id,
            company_id,
            responsible_user_id,
        } => Ok(Json(json!({
            "type": "agent",
            "agentId": agent_id.to_string(),
            "companyId": company_id.to_string(),
            "responsibleUserId": responsible_user_id,
        }))),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}
