//! Has Slack make the app of a connection, has it installed, and tries it (P119
//! and P120, plans `docs/plans/parity/p119-slack-app.md` and
//! `p120-slack-test-message.md`; TS `routes/chat-channels.ts`).

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_db::ChatEndpointRow;
use serde_json::Value;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_chat::{load_endpoint, obj, path_uuid, reject_unknown_keys};
use crate::routes_chat_activity::require_connection_manager;
use crate::routes_github_oauth::resolve_session;
use crate::services::slack_api::Slack;
use crate::services::slack_app::{self, MakeApp};
use crate::services::slack_test_message;

const LONGEST_TOKEN: usize = 4_096;
/// The browser asks again by itself, this time as from here. Only once, because
/// a code from Slack is good for one use.
const AGAIN: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
     <meta name=\"referrer\" content=\"no-referrer\">\
     <meta http-equiv=\"refresh\" content=\"0\"><title>Finishing connection</title></head>\
     <body><p>Finishing your connection…</p></body></html>";

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/chat-endpoints/{id}/slack/registration",
            post(make_app),
        )
        .route("/api/chat-endpoints/{id}/slack/install", post(install_app))
        .route("/api/chat-endpoints/{id}/slack/resume", post(resume_app))
        .route(
            "/api/chat-endpoints/{id}/slack/test-message",
            post(send_test_message),
        )
        .route("/api/chat-slack/oauth/callback", get(come_back))
}

/// Nothing of this is for a cache.
fn unkept(answer: impl IntoResponse) -> Response {
    let mut answer = answer.into_response();
    let headers = answer.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let no_referrer = HeaderValue::from_static("no-referrer");
    headers.insert(header::REFERRER_POLICY, no_referrer);
    answer
}

async fn slack_endpoint(
    state: &AppState,
    actor: &Actor,
    id: &str,
) -> Result<ChatEndpointRow, ApiError> {
    let endpoint = load_endpoint(state, actor, path_uuid(id)?).await?;
    require_connection_manager(state, actor, endpoint.company_id).await?;
    match endpoint.provider.as_str() {
        "slack" => Ok(endpoint),
        _ => Err(ApiError::validation("This is not a Slack connection")),
    }
}

async fn as_it_is(state: &AppState, endpoint: Uuid) -> Result<Response, ApiError> {
    let endpoint = state.store.get_chat_endpoint(endpoint).await?;
    Ok(unkept(Json(slack_app::shown(state, &endpoint).await?)))
}

fn read_request(body: &Value) -> Result<MakeApp, ApiError> {
    let sent = obj(body)?;
    reject_unknown_keys(sent, &["requestId", "credentials", "confirmedNoAppCreated"])?;
    let request = sent.get("requestId").and_then(Value::as_str);
    let request = request.and_then(|id| Uuid::parse_str(id).ok());
    let request = request.ok_or_else(|| ApiError::validation("requestId must be a UUID"))?;
    let secrets = obj(sent.get("credentials").unwrap_or(&Value::Null))?;
    reject_unknown_keys(secrets, &["configurationToken"])?;
    let token = secrets.get("configurationToken").and_then(Value::as_str);
    let token = token.map(str::trim);
    let token = token.filter(|token| (1..=LONGEST_TOKEN).contains(&token.len()));
    let token = token.ok_or_else(|| {
        ApiError::validation("credentials.configurationToken must have 1 to 4096 characters")
    })?;
    let is_not_there = match sent.get("confirmedNoAppCreated") {
        None => false,
        Some(Value::Bool(is_so)) => *is_so,
        Some(_) => {
            return Err(ApiError::validation(
                "confirmedNoAppCreated must be a boolean",
            ));
        }
    };
    Ok(MakeApp {
        request,
        token: token.to_owned(),
        is_not_there,
    })
}

async fn make_app(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let endpoint = slack_endpoint(&state, &actor, &id).await?;
    let asked = read_request(&body)?;
    slack_app::make(&state, &actor, &endpoint, &asked, &Slack::default()).await?;
    as_it_is(&state, endpoint.id).await
}

/// The session of a browser. One who works at the server itself has none.
async fn session_of(state: &AppState, headers: &HeaderMap) -> Result<String, ApiError> {
    let session = resolve_session(state, headers).await?;
    Ok(session.map_or_else(String::new, |(id, _, _)| id.to_string()))
}

async fn install_app(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let endpoint = slack_endpoint(&state, &actor, &id).await?;
    reject_unknown_keys(obj(&body)?, &[])?;
    let session = session_of(&state, &headers).await?;
    let where_to = slack_app::begin_install(&state, &actor, &endpoint, &session).await?;
    Ok(unkept(Json(where_to)))
}

async fn resume_app(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let endpoint = slack_endpoint(&state, &actor, &id).await?;
    reject_unknown_keys(obj(&body)?, &[])?;
    slack_app::resume(&state, &actor, endpoint.id, &Slack::default()).await?;
    as_it_is(&state, endpoint.id).await
}

/// Somebody writes to themself from here. Whose account it is has to be known
/// first.
async fn send_test_message(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let endpoint = slack_endpoint(&state, &actor, &id).await?;
    let asked = slack_test_message::read(&body)?;
    let slack = Slack::default();
    let what = slack_test_message::send(&state, &actor, &endpoint, &asked, &slack).await?;
    Ok(unkept(Json(what)))
}

/// Where Slack sends somebody back to.
async fn come_back(
    State(state): State<AppState>,
    actor: Actor,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let slack = Slack::default();
    unkept(finish(&state, &actor, &headers, &query, &slack).await)
}

pub(crate) async fn finish(
    state: &AppState,
    actor: &Actor,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    slack: &Slack,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let secret = query.get("state").map_or("", String::as_str);
    let session = session_of(state, headers).await?;
    let install = slack_app::install_of(state, actor, (secret, &session)).await?;
    let company = install.app.company;
    actor.require_company(company)?;
    require_connection_manager(state, actor, company).await?;
    let is = |name: &str, value: &str| {
        let sent = headers.get(name).and_then(|sent| sent.to_str().ok());
        sent.is_some_and(|sent| sent.contains(value))
    };
    if !install.is_over
        && is("accept", "text/html")
        && is("sec-fetch-site", "cross-site")
        && is("sec-fetch-mode", "navigate")
    {
        return Ok(Html(AGAIN).into_response());
    }
    let came = match (query.get("error"), query.get("code")) {
        (Some(why), _) => Err(why.as_str()),
        (None, Some(code)) => Ok(code.as_str()),
        (None, None) => Err(""),
    };
    slack_app::finish_install(state, actor, (&install, secret), came, slack).await?;
    let prefix = state.store.get_company(company).await?.issue_prefix;
    let back = format!(
        "/{prefix}/apps/chat/connect?provider=slack&resume={}",
        install.app.endpoint
    );
    Ok((StatusCode::SEE_OTHER, [(header::LOCATION, back)]).into_response())
}
