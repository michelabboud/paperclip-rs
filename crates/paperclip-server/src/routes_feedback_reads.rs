//! Feedback vote and trace reads (W2-16): the signed-in board
//! user's votes on an issue, trace listing/metadata on an issue,
//! and single-trace detail. Reads are gated by board access,
//! company access, and issue readability before any payload or
//! query value is touched; successes carry
//! `Cache-Control: private, no-store` (the
//! `routes_workspace_preferences` pattern).

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::tree_control::TreeControlActor;
use paperclip_db::{FeedbackReadFilters, StoreError};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/issues/{id}/feedback-votes",
            get(list_feedback_votes).post(crate::routes_feedback_votes::vote),
        )
        .route(
            "/api/issues/{id}/feedback-traces",
            get(list_feedback_traces),
        )
        .route("/api/feedback-traces/{traceId}", get(get_feedback_trace))
}

type HandlerResult = Result<Response, ApiError>;

fn feedback_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((
        status,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(value),
    )
        .into_response())
}

fn fmt_time(value: OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

/// Tree readability actor for the issue check (W2-16): the local
/// implicit board counts as an instance admin here, matching
/// `routes_environments::is_full_reader`.
fn feedback_tree_actor(actor: &Actor) -> Option<TreeControlActor> {
    let Actor::Board {
        source,
        instance_admin,
        ..
    } = actor
    else {
        return None;
    };
    Some(TreeControlActor {
        user_id: crate::routes_issues::board_user_id(actor),
        instance_admin: *instance_admin || matches!(source, BoardSource::LocalImplicit),
    })
}

async fn require_issue_readable(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    issue_id: Uuid,
    not_found: fn() -> ApiError,
) -> Result<(), ApiError> {
    if !actor.can_access_company(company_id) {
        return Err(not_found());
    }
    let board =
        feedback_tree_actor(actor).ok_or_else(|| ApiError::forbidden("board access required"))?;
    let readable = state
        .store
        .readable_tree_issues(company_id, &board, &BTreeSet::from([issue_id]))
        .await
        .map_err(ApiError::from)?;
    if !readable.contains(&issue_id) {
        return Err(not_found());
    }
    Ok(())
}

pub(crate) async fn load_issue_accessible(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
) -> Result<paperclip_domain::Issue, ApiError> {
    let not_found = || ApiError::not_found("Issue not found");
    let issue_id = Uuid::parse_str(raw_id).map_err(|_| not_found())?;
    let issue = state
        .store
        .get_issue(issue_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => not_found(),
            other => ApiError::from(other),
        })?;
    require_issue_readable(state, actor, issue.company_id, issue.id, not_found).await?;
    Ok(issue)
}

async fn load_trace_accessible(
    state: &AppState,
    actor: &Actor,
    raw_trace_id: &str,
) -> Result<(Uuid, Uuid, Uuid), ApiError> {
    let not_found = || ApiError::not_found("Feedback trace not found");
    let trace_id = Uuid::parse_str(raw_trace_id).map_err(|_| not_found())?;
    let Some((company_id, issue_id)) = state
        .store
        .feedback_trace_issue(trace_id)
        .await
        .map_err(ApiError::from)?
    else {
        return Err(not_found());
    };
    require_issue_readable(state, actor, company_id, issue_id, not_found).await?;
    Ok((company_id, issue_id, trace_id))
}

// -- query parsing -----------------------------------------------------------

fn trimmed_param(map: &HashMap<String, String>, key: &str) -> Option<String> {
    map.get(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn bool_param(map: &HashMap<String, String>, key: &str, default: bool) -> bool {
    match map.get(key) {
        None => default,
        Some(value) => matches!(value.trim(), "true" | "1"),
    }
}

fn enum_param(
    map: &HashMap<String, String>,
    key: &str,
    allowed: &[&str],
) -> Result<Option<String>, ApiError> {
    match trimmed_param(map, key) {
        None => Ok(None),
        Some(value) if allowed.contains(&value.as_str()) => Ok(Some(value)),
        Some(_) => Err(ApiError::bad_request(format!("Invalid {key} query value"))),
    }
}

/// Calendar dates land at UTC midnight; anything else must be an
/// RFC 3339 timestamp with an offset (W2-16 date grammar).
fn date_bound(value: &str) -> Result<OffsetDateTime, time::error::Parse> {
    let bytes = value.as_bytes();
    let is_calendar_date = bytes.len() == 10
        && bytes.get(4) == Some(&b'-')
        && bytes.get(7) == Some(&b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit());
    let candidate = if is_calendar_date {
        format!("{value}T00:00:00.000Z")
    } else {
        value.to_owned()
    };
    OffsetDateTime::parse(&candidate, &Rfc3339)
}

fn date_param(
    map: &HashMap<String, String>,
    key: &str,
) -> Result<Option<OffsetDateTime>, ApiError> {
    match trimmed_param(map, key) {
        None => Ok(None),
        Some(value) => date_bound(&value)
            .map(Some)
            .map_err(|_| ApiError::bad_request(format!("Invalid {key} query value"))),
    }
}

fn parse_feedback_filters(map: &HashMap<String, String>) -> Result<FeedbackReadFilters, ApiError> {
    let target_type = enum_param(
        map,
        "targetType",
        &["issue_comment", "issue_document_revision"],
    )?;
    let vote = enum_param(map, "vote", &["up", "down"])?;
    let status = enum_param(map, "status", &["local_only", "pending", "sent", "failed"])?;
    let from = date_param(map, "from")?;
    let to = date_param(map, "to")?;
    if let (Some(from), Some(to)) = (from, to)
        && from > to
    {
        return Err(ApiError::bad_request("from must not be after to"));
    }
    Ok(FeedbackReadFilters {
        target_type,
        vote,
        status,
        from: from.map(fmt_time),
        to: to.map(fmt_time),
        shared_only: bool_param(map, "sharedOnly", false),
        include_payload: bool_param(map, "includePayload", false),
    })
}

fn query_params(
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<HashMap<String, String>, ApiError> {
    query
        .map(|Query(params)| params)
        .map_err(|_| ApiError::bad_request("Invalid feedback query"))
}

// -- handlers ----------------------------------------------------------------

async fn list_feedback_votes(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    actor.require_board()?;
    let issue = load_issue_accessible(&state, &actor, &id).await?;
    let author = crate::routes_issues::board_user_id(&actor);
    let votes = state
        .store
        .list_issue_feedback_votes(issue.company_id, issue.id, &author)
        .await
        .map_err(ApiError::from)?;
    feedback_response(StatusCode::OK, Value::Array(votes))
}

async fn list_feedback_traces(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> HandlerResult {
    actor.require_board()?;
    let issue = load_issue_accessible(&state, &actor, &id).await?;
    let params = query_params(query)?;
    let filters = parse_feedback_filters(&params)?;
    let traces = state
        .store
        .list_issue_feedback_traces(issue.company_id, issue.id, &filters)
        .await
        .map_err(ApiError::from)?;
    feedback_response(StatusCode::OK, Value::Array(traces))
}

async fn get_feedback_trace(
    State(state): State<AppState>,
    actor: Actor,
    Path(trace_id): Path<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> HandlerResult {
    actor.require_board()?;
    let (company_id, issue_id, trace_id) = load_trace_accessible(&state, &actor, &trace_id).await?;
    let params = query_params(query)?;
    let include_payload = bool_param(&params, "includePayload", true);
    let trace = state
        .store
        .get_issue_feedback_trace(company_id, issue_id, trace_id, include_payload)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Feedback trace not found"))?;
    feedback_response(StatusCode::OK, trace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use paperclip_db::NewIssue;
    use paperclip_domain::{IssuePriority, new_id};
    use serde_json::json;
    use tower::ServiceExt;

    use crate::auth::sha256_hex;
    use crate::config::Config;
    use crate::routes_auth;
    use crate::routes_core;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn temp_home(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "paperclip-{tag}-test-{}-{}",
                std::process::id(),
                new_id()
            ))
            .to_string_lossy()
            .into_owned()
    }

    fn local_config() -> Config {
        let home = temp_home("feedback-reads");
        Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.clone()),
            _ => None,
        })
        .expect("local config")
    }

    fn auth_config() -> Config {
        let home = temp_home("feedback-reads-auth");
        Config::from_getter(move |key| match key {
            "PAPERCLIP_HOME" => Some(home.clone()),
            "PAPERCLIP_DEPLOYMENT_MODE" => Some("authenticated".to_owned()),
            "PAPERCLIP_SIGNING_SECRET" => {
                Some("feedback-test-signing-secret-0123456789".to_owned())
            }
            "PAPERCLIP_AUTH_DISABLE_SIGN_UP" => Some("false".to_owned()),
            _ => None,
        })
        .expect("auth config")
    }

    fn local_router(store: &paperclip_db::Store) -> Router {
        let state = AppState::new(store.clone(), local_config());
        Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state)
    }

    fn auth_router(store: &paperclip_db::Store) -> Router {
        let state = AppState::new(store.clone(), auth_config());
        Router::new()
            .merge(routes_auth::routes())
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state)
    }

    /// Local-trusted board: loopback ConnectInfo, no credential.
    fn board_request(method: Method, uri: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    fn agent_request(method: Method, uri: &str, key: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .expect("request")
    }

    /// No ConnectInfo, no credential: the actor resolves to None.
    fn anonymous_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    fn key_request(method: Method, uri: &str, key: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(44)));
        req
    }

    async fn send(
        router: Router,
        req: Request<Body>,
    ) -> (StatusCode, Value, axum::http::HeaderMap) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value, headers)
    }

    async fn seed_board_user(
        store: &paperclip_db::Store,
        name: &str,
        email: &str,
    ) -> (Uuid, String) {
        let user = store
            .create_user(name, email, None)
            .await
            .expect("seed user");
        let raw_key = format!("feedback-test-key-{email}");
        sqlx::query(
            "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
             VALUES (?, ?, NULL, 'feedback-test', ?, '2026-01-01T00:00:00.000Z')",
        )
        .bind(new_id().to_string())
        .bind(user.id.to_string())
        .bind(sha256_hex(&raw_key))
        .execute(store.pool())
        .await
        .expect("seed board key");
        (user.id, raw_key)
    }

    async fn seed_member(store: &paperclip_db::Store, cid: Uuid, user_id: Uuid, role: &str) {
        store
            .ensure_membership(cid, "user", &user_id.to_string(), Some(role))
            .await
            .expect("seed membership");
    }

    async fn seed_issue(
        store: &paperclip_db::Store,
        cid: Uuid,
        title: &str,
        identifier: &str,
        visibility: &str,
    ) -> Uuid {
        let issue = store
            .create_issue(
                cid,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("seed issue");
        sqlx::query(
            "UPDATE issues SET identifier = ?, visibility = ?, \
             updated_at = '2026-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(identifier)
        .bind(visibility)
        .bind(issue.id.to_string())
        .execute(store.pool())
        .await
        .expect("seed issue fields");
        issue.id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_vote(
        store: &paperclip_db::Store,
        cid: Uuid,
        issue_id: Uuid,
        target_type: &str,
        target_id: &str,
        author: &str,
        vote: &str,
        reason: Option<&str>,
        shared_with_labs: i64,
        created_at: &str,
    ) -> Uuid {
        let vote_id = new_id();
        sqlx::query(
            "INSERT INTO feedback_votes \
                 (id, company_id, issue_id, target_type, target_id, author_user_id, \
                  vote, reason, shared_with_labs, consent_version, redaction_summary, \
                  created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'v1', ?, ?, ?)",
        )
        .bind(vote_id.to_string())
        .bind(cid.to_string())
        .bind(issue_id.to_string())
        .bind(target_type)
        .bind(target_id)
        .bind(author)
        .bind(vote)
        .bind(reason)
        .bind(shared_with_labs)
        .bind(json!({ "outcome": "kept" }).to_string())
        .bind(created_at)
        .bind(created_at)
        .execute(store.pool())
        .await
        .expect("seed vote");
        vote_id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_trace(
        store: &paperclip_db::Store,
        cid: Uuid,
        issue_id: Uuid,
        vote_id: Uuid,
        author: &str,
        target_type: &str,
        target_id: &str,
        vote: &str,
        status: &str,
        payload_snapshot: Option<&str>,
        target_summary: &str,
        failure_reason: Option<&str>,
        created_at: &str,
    ) -> Uuid {
        let trace_id = new_id();
        sqlx::query(
            "INSERT INTO feedback_exports \
                 (id, company_id, feedback_vote_id, issue_id, project_id, author_user_id, \
                  target_type, target_id, vote, status, payload_snapshot, target_summary, \
                  failure_reason, created_at, updated_at) \
             VALUES (?, ?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(trace_id.to_string())
        .bind(cid.to_string())
        .bind(vote_id.to_string())
        .bind(issue_id.to_string())
        .bind(author)
        .bind(target_type)
        .bind(target_id)
        .bind(vote)
        .bind(status)
        .bind(payload_snapshot)
        .bind(target_summary)
        .bind(failure_reason)
        .bind(created_at)
        .bind(created_at)
        .execute(store.pool())
        .await
        .expect("seed trace");
        trace_id
    }

    fn body_ids(body: &Value) -> Vec<String> {
        body.as_array()
            .expect("array body")
            .iter()
            .map(|row| row["id"].as_str().expect("row id").to_owned())
            .collect()
    }

    fn board_json_request(method: Method, uri: &str, body: Value) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    /// One active agent in `cid` with a live API key (local router).
    async fn agent_key(router: &Router, cid: Uuid) -> String {
        let (status, agent, _) = send(
            router.clone(),
            board_json_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                json!({ "name": "Worker" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        let agent_id = agent["id"].as_str().expect("agent id");
        let (status, key_body, _) = send(
            router.clone(),
            board_json_request(
                Method::POST,
                &format!("/api/agents/{agent_id}/keys"),
                json!({ "name": "k1", "responsibleUserId": "user-1" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{key_body}");
        key_body["key"].as_str().expect("plaintext key").to_owned()
    }

    #[tokio::test]
    async fn feedback_votes_are_author_scoped() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let local = local_router(&store);
        let auth = auth_router(&store);
        let cid = store
            .create_company("Alpha", "FVA")
            .await
            .expect("company")
            .id;
        let issue = seed_issue(&store, cid, "First", "FVA-1", "open").await;
        let other_issue = seed_issue(&store, cid, "Second", "FVA-2", "open").await;
        let (user1, key1) = seed_board_user(&store, "One", "one@example.com").await;
        let (user2, key2) = seed_board_user(&store, "Two", "two@example.com").await;
        let (_user3, key3) = seed_board_user(&store, "Three", "three@example.com").await;
        seed_member(&store, cid, user1, "member").await;
        seed_member(&store, cid, user2, "member").await;
        seed_member(&store, cid, _user3, "viewer").await;

        let vote1 = seed_vote(
            &store,
            cid,
            issue,
            "issue_comment",
            "c1",
            &user1.to_string(),
            "up",
            Some("api_key=supersecretvalue"),
            1,
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        let vote2 = seed_vote(
            &store,
            cid,
            issue,
            "issue_comment",
            "c1",
            &user2.to_string(),
            "down",
            None,
            0,
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        let vote_elsewhere = seed_vote(
            &store,
            cid,
            other_issue,
            "issue_comment",
            "c9",
            &user1.to_string(),
            "up",
            None,
            0,
            "2026-01-04T00:00:00.000Z",
        )
        .await;
        let local_vote = seed_vote(
            &store,
            cid,
            issue,
            "issue_comment",
            "c1",
            "local-board",
            "up",
            None,
            0,
            "2026-01-05T00:00:00.000Z",
        )
        .await;

        let uri1 = format!("/api/issues/{issue}/feedback-votes");
        let (status, body, headers) =
            send(auth.clone(), key_request(Method::GET, &uri1, &key1)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(body_ids(&body), vec![vote1.to_string()]);
        assert_eq!(body[0]["authorUserId"], user1.to_string());
        assert_eq!(body[0]["vote"], "up");
        assert_eq!(body[0]["sharedWithLabs"], true);
        assert_eq!(body[0]["consentVersion"], "v1");
        assert_eq!(body[0]["redactionSummary"], json!({ "outcome": "kept" }));
        let reason = body[0]["reason"].as_str().expect("reason");
        assert!(
            !reason.contains("supersecretvalue"),
            "reason redacted at presentation: {reason}"
        );

        let (status, body, _) = send(auth.clone(), key_request(Method::GET, &uri1, &key2)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body_ids(&body), vec![vote2.to_string()]);
        assert_eq!(body[0]["sharedWithLabs"], false);

        let (status, body, _) = send(auth.clone(), key_request(Method::GET, &uri1, &key3)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]), "third person sees no votes");

        let (status, body, _) = send(local.clone(), board_request(Method::GET, &uri1)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body_ids(&body), vec![local_vote.to_string()]);
        assert_eq!(body[0]["authorUserId"], "local-board");

        let uri2 = format!("/api/issues/{other_issue}/feedback-votes");
        let (status, body, _) = send(auth.clone(), key_request(Method::GET, &uri2, &key1)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body_ids(&body), vec![vote_elsewhere.to_string()]);
    }

    // One argument per inserted column. A seed struct would only rename the same list.
    #[allow(clippy::too_many_arguments)]
    async fn seed_trace_pair(
        store: &paperclip_db::Store,
        cid: Uuid,
        issue_id: Uuid,
        author: &str,
        target_type: &str,
        target_id: &str,
        vote: &str,
        status: &str,
        payload_snapshot: Option<&str>,
        target_summary: &str,
        created_at: &str,
    ) -> (Uuid, Uuid) {
        let vote_id = seed_vote(
            store,
            cid,
            issue_id,
            target_type,
            target_id,
            author,
            vote,
            None,
            0,
            created_at,
        )
        .await;
        let trace_id = seed_trace(
            store,
            cid,
            issue_id,
            vote_id,
            author,
            target_type,
            target_id,
            vote,
            status,
            payload_snapshot,
            target_summary,
            None,
            created_at,
        )
        .await;
        (vote_id, trace_id)
    }

    #[tokio::test]
    async fn trace_lists_filter_and_default_to_metadata() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let local = local_router(&store);
        let cid = store
            .create_company("Alpha", "FTL")
            .await
            .expect("company")
            .id;
        let issue = seed_issue(&store, cid, "Task", "FTL-1", "open").await;
        let other_issue = seed_issue(&store, cid, "Other", "FTL-2", "open").await;

        let payload1 = json!({ "token": "abc", "note": "keep", "count": 3 }).to_string();
        let (_v1, t1) = seed_trace_pair(
            &store,
            cid,
            issue,
            "author-1",
            "issue_comment",
            "c1",
            "up",
            "sent",
            Some(&payload1),
            &json!({ "label": "custom" }).to_string(),
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let payload2 = json!({ "password": "hunter2" }).to_string();
        let (_v2, t2) = seed_trace_pair(
            &store,
            cid,
            issue,
            "author-1",
            "issue_comment",
            "c2",
            "down",
            "pending",
            Some(&payload2),
            "not-json{",
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        let (_v3, t3) = seed_trace_pair(
            &store,
            cid,
            issue,
            "author-1",
            "issue_document_revision",
            "d1",
            "up",
            "local_only",
            None,
            &json!({ "excerpt": "hi", "extra": 1 }).to_string(),
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        let (_v4, t4) = seed_trace_pair(
            &store,
            cid,
            issue,
            "author-1",
            "issue_comment",
            "c4",
            "up",
            "failed",
            None,
            &json!({ "label": "x" }).to_string(),
            "2026-01-04T00:00:00.000Z",
        )
        .await;
        let vote_other = seed_vote(
            &store,
            cid,
            other_issue,
            "issue_comment",
            "cx",
            "author-1",
            "up",
            None,
            0,
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        seed_trace(
            &store,
            cid,
            other_issue,
            vote_other,
            "author-1",
            "issue_comment",
            "cx",
            "up",
            "sent",
            None,
            &json!({ "label": "other" }).to_string(),
            None,
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        // failureReason redaction probe on t4.
        sqlx::query("UPDATE feedback_exports SET failure_reason = ? WHERE id = ?")
            .bind("token=leakedvalue")
            .bind(t4.to_string())
            .execute(store.pool())
            .await
            .expect("set failure reason");

        let base = format!("/api/issues/{issue}/feedback-traces");
        let get_list = |query: &str| {
            let local = local.clone();
            let base = base.clone();
            let query = query.to_owned();
            async move {
                send(
                    local,
                    board_request(Method::GET, &format!("{base}?{query}")),
                )
                .await
            }
        };

        let (status, body, headers) = get_list("").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            body_ids(&body),
            vec![
                t4.to_string(),
                t3.to_string(),
                t2.to_string(),
                t1.to_string()
            ],
            "newest first, other issue excluded"
        );
        assert!(
            body.as_array()
                .expect("rows")
                .iter()
                .all(|row| row["payloadSnapshot"] == Value::Null),
            "snapshot omitted by default: {body}"
        );
        fn row_by_id(body: &Value, id: Uuid) -> Value {
            body.as_array()
                .expect("rows")
                .iter()
                .find(|row| row["id"] == id.to_string())
                .expect("row present")
                .clone()
        }
        let row1 = row_by_id(&body, t1);
        assert_eq!(row1["targetSummary"]["label"], "custom");
        assert_eq!(row1["targetSummary"]["excerpt"], Value::Null);
        assert_eq!(row1["targetSummary"]["revisionNumber"], Value::Null);
        assert_eq!(row1["issueIdentifier"], "FTL-1");
        assert_eq!(row1["attemptCount"], 0);
        let row2 = row_by_id(&body, t2);
        assert_eq!(
            row2["targetSummary"],
            json!({
                "label": "issue_comment", "excerpt": null, "authorAgentId": null,
                "authorUserId": null, "createdAt": null, "documentKey": null,
                "documentTitle": null, "revisionNumber": null,
            }),
            "malformed stored summary falls back whole: {}",
            row2["targetSummary"]
        );
        let row3 = row_by_id(&body, t3);
        assert_eq!(row3["targetSummary"]["label"], "issue_document_revision");
        assert_eq!(row3["targetSummary"]["excerpt"], "hi");
        assert_eq!(
            row3["targetSummary"]["extra"], 1,
            "unknown summary keys preserved"
        );
        assert_eq!(row3["targetSummary"]["documentKey"], Value::Null);
        let row4 = row_by_id(&body, t4);
        let failure = row4["failureReason"].as_str().expect("failure reason");
        assert!(
            !failure.contains("leakedvalue"),
            "failureReason redacted: {failure}"
        );

        let (status, body, _) = get_list("targetType=issue_comment").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body_ids(&body),
            vec![t4.to_string(), t2.to_string(), t1.to_string()]
        );
        let (status, body, _) = get_list("vote=down").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body_ids(&body), vec![t2.to_string()]);
        let (status, body, _) = get_list("status=pending").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body_ids(&body), vec![t2.to_string()]);
        let (status, body, _) = get_list("from=2026-01-02&to=2026-01-03").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body_ids(&body),
            vec![t3.to_string(), t2.to_string()],
            "interval endpoints inclusive at UTC midnight"
        );
        let (status, body, _) = get_list("from=2026-01-02T00:00:00%2B00:00").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body_ids(&body),
            vec![t4.to_string(), t3.to_string(), t2.to_string()]
        );
        let (status, body, _) = get_list("sharedOnly=1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body_ids(&body),
            vec![t4.to_string(), t2.to_string(), t1.to_string()],
            "sharedOnly omits local_only"
        );

        let (status, body, _) = get_list("includePayload=1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let with_payload = row_by_id(&body, t1);
        let snapshot = &with_payload["payloadSnapshot"];
        assert_ne!(snapshot["token"], "abc", "payload redacted: {snapshot}");
        assert_eq!(snapshot["note"], "keep");
        assert_eq!(snapshot["count"], 3, "numbers exempt from redaction");
        let row2_payload = body
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["id"] == t2.to_string())
            .expect("t2 row");
        assert_ne!(row2_payload["payloadSnapshot"]["password"], "hunter2");
    }

    #[tokio::test]
    async fn trace_detail_returns_snapshot_by_default() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let auth = auth_router(&store);
        let cid = store
            .create_company("Alpha", "FTD")
            .await
            .expect("company")
            .id;
        let issue = seed_issue(&store, cid, "Task", "FTD-1", "open").await;
        let (user1, _key1) = seed_board_user(&store, "One", "one@example.com").await;
        let (user2, key2) = seed_board_user(&store, "Two", "two@example.com").await;
        seed_member(&store, cid, user1, "member").await;
        seed_member(&store, cid, user2, "member").await;
        let payload = json!({ "token": "abc", "note": "keep" }).to_string();
        let (vote1, trace) = seed_trace_pair(
            &store,
            cid,
            issue,
            &user1.to_string(),
            "issue_comment",
            "c1",
            "up",
            "sent",
            Some(&payload),
            &json!({ "label": "x" }).to_string(),
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        let _vote2 = seed_vote(
            &store,
            cid,
            issue,
            "issue_comment",
            "c2",
            &user2.to_string(),
            "down",
            None,
            0,
            "2026-01-03T00:00:00.000Z",
        )
        .await;

        let uri = format!("/api/feedback-traces/{trace}");
        let (status, body, headers) =
            send(auth.clone(), key_request(Method::GET, &uri, &key2)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(body["id"], trace.to_string());
        assert_eq!(body["feedbackVoteId"], vote1.to_string());
        assert_ne!(
            body["payloadSnapshot"]["token"], "abc",
            "snapshot present and redacted by default: {}",
            body["payloadSnapshot"]
        );
        assert_eq!(body["payloadSnapshot"]["note"], "keep");

        let (status, body, _) = send(
            auth.clone(),
            key_request(Method::GET, &format!("{uri}?includePayload=0"), &key2),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], trace.to_string());
        assert_eq!(body["payloadSnapshot"], Value::Null);

        // The vote list stays author-scoped for the same reader.
        let votes_uri = format!("/api/issues/{issue}/feedback-votes");
        let (status, body, _) =
            send(auth.clone(), key_request(Method::GET, &votes_uri, &key2)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body_ids(&body), vec![_vote2.to_string()]);
    }

    #[tokio::test]
    async fn feedback_reads_require_board_and_issue_access() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let local = local_router(&store);
        let auth = auth_router(&store);
        let cid_a = store
            .create_company("Alpha", "FRA")
            .await
            .expect("company a")
            .id;
        let cid_b = store
            .create_company("Beta", "FRB")
            .await
            .expect("company b")
            .id;
        let public_issue = seed_issue(&store, cid_a, "Public", "FRA-1", "open").await;
        let private_issue = seed_issue(&store, cid_a, "Private", "FRA-2", "private").await;
        let (creator, creator_key) =
            seed_board_user(&store, "Creator", "creator@example.com").await;
        let (viewer, viewer_key) = seed_board_user(&store, "Viewer", "viewer@example.com").await;
        let (foreign, foreign_key) =
            seed_board_user(&store, "Foreign", "foreign@example.com").await;
        seed_member(&store, cid_a, creator, "member").await;
        seed_member(&store, cid_a, viewer, "viewer").await;
        seed_member(&store, cid_b, foreign, "member").await;
        sqlx::query("UPDATE issues SET created_by_user_id = ?, assignee_user_id = ? WHERE id = ?")
            .bind(creator.to_string())
            .bind(creator.to_string())
            .bind(private_issue.to_string())
            .execute(store.pool())
            .await
            .expect("private ownership");

        let payload = json!({ "note": "x" }).to_string();
        let (_vp, trace_public) = seed_trace_pair(
            &store,
            cid_a,
            public_issue,
            "author-1",
            "issue_comment",
            "c1",
            "up",
            "sent",
            Some(&payload),
            &json!({ "label": "x" }).to_string(),
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        let (_vq, trace_private) = seed_trace_pair(
            &store,
            cid_a,
            private_issue,
            "author-1",
            "issue_comment",
            "c2",
            "up",
            "sent",
            Some(&payload),
            &json!({ "label": "x" }).to_string(),
            "2026-01-03T00:00:00.000Z",
        )
        .await;

        let agent_a = agent_key(&local, cid_a).await;
        let agent_b = agent_key(&local, cid_b).await;

        let public_reads = [
            format!("/api/issues/{public_issue}/feedback-votes"),
            format!("/api/issues/{public_issue}/feedback-traces"),
            format!("/api/feedback-traces/{trace_public}"),
        ];
        let private_reads = [
            format!("/api/issues/{private_issue}/feedback-votes"),
            format!("/api/issues/{private_issue}/feedback-traces"),
            format!("/api/feedback-traces/{trace_private}"),
        ];

        // Anonymous: 401 on every read.
        for uri in public_reads.iter().chain(private_reads.iter()) {
            let (status, body, _) = send(local.clone(), anonymous_request(Method::GET, uri)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {body}");
            assert_eq!(body["error"], "authentication required", "{uri}");
        }
        // Agents (own and foreign company): 403 board access required.
        for key in [&agent_a, &agent_b] {
            for uri in public_reads.iter().chain(private_reads.iter()) {
                let (status, body, _) =
                    send(local.clone(), agent_request(Method::GET, uri, key)).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
                assert_eq!(body["error"], "board access required", "{uri}");
            }
        }
        // Foreign-company board: concealed 404 everywhere.
        for (index, uri) in public_reads.iter().enumerate() {
            let (status, body, _) =
                send(auth.clone(), key_request(Method::GET, uri, &foreign_key)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            let expected = if index == 2 {
                "Feedback trace not found"
            } else {
                "Issue not found"
            };
            assert_eq!(body["error"], expected, "{uri}");
        }
        // In-company viewer lacking private-issue access: 404 on the
        // private issue, 200 on the public one.
        for (index, uri) in private_reads.iter().enumerate() {
            let (status, body, _) =
                send(auth.clone(), key_request(Method::GET, uri, &viewer_key)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            let expected = if index == 2 {
                "Feedback trace not found"
            } else {
                "Issue not found"
            };
            assert_eq!(body["error"], expected, "{uri}");
        }
        for uri in &public_reads {
            let (status, body, _) =
                send(auth.clone(), key_request(Method::GET, uri, &viewer_key)).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        }
        // The private issue's creator still reads it.
        for uri in &private_reads {
            let (status, body, _) =
                send(auth.clone(), key_request(Method::GET, uri, &creator_key)).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        }
    }

    #[tokio::test]
    async fn feedback_rejects_bad_filters_and_ids() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let local = local_router(&store);
        let auth = auth_router(&store);
        let cid = store
            .create_company("Alpha", "FBF")
            .await
            .expect("company")
            .id;
        let other_cid = store
            .create_company("Beta", "FBB")
            .await
            .expect("other company")
            .id;
        let issue = seed_issue(&store, cid, "Task", "FBF-1", "open").await;
        let payload = json!({ "note": "x" }).to_string();
        let (_vote, trace) = seed_trace_pair(
            &store,
            cid,
            issue,
            "author-1",
            "issue_comment",
            "c1",
            "up",
            "local_only",
            Some(&payload),
            &json!({ "label": "x" }).to_string(),
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        let (foreign, foreign_key) =
            seed_board_user(&store, "Foreign", "foreign@example.com").await;
        seed_member(&store, other_cid, foreign, "member").await;

        let base = format!("/api/issues/{issue}/feedback-traces");
        for (query, message) in [
            ("targetType=bogus", "Invalid targetType query value"),
            ("vote=sideways", "Invalid vote query value"),
            ("status=unknown", "Invalid status query value"),
            ("from=2026-02-30", "Invalid from query value"),
            ("from=garbage", "Invalid from query value"),
            ("to=2026-13-01", "Invalid to query value"),
            ("from=2026-01-03&to=2026-01-02", "from must not be after to"),
        ] {
            let (status, body, _) = send(
                local.clone(),
                board_request(Method::GET, &format!("{base}?{query}")),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
            assert_eq!(body, json!({ "error": message }), "{query}");
        }

        // Bad booleans are false, not errors.
        let (status, body, _) = send(
            local.clone(),
            board_request(Method::GET, &format!("{base}?sharedOnly=banana")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body_ids(&body), vec![trace.to_string()]);
        let (status, body, _) = send(
            local.clone(),
            board_request(
                Method::GET,
                &format!("/api/feedback-traces/{trace}?includePayload=yes"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["payloadSnapshot"], Value::Null);

        // Access is checked before query values.
        let (status, body, _) = send(
            auth.clone(),
            key_request(Method::GET, &format!("{base}?vote=sideways"), &foreign_key),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");

        // Malformed and unknown IDs use the routes' 404 texts.
        for (uri, message) in [
            ("/api/issues/nope/feedback-votes", "Issue not found"),
            ("/api/issues/nope/feedback-traces", "Issue not found"),
            ("/api/feedback-traces/nope", "Feedback trace not found"),
        ] {
            let (status, body, _) = send(local.clone(), board_request(Method::GET, uri)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, json!({ "error": message }), "{uri}");
        }
        let missing_issue = Uuid::new_v4();
        let missing_trace = Uuid::new_v4();
        for (uri, message) in [
            (
                format!("/api/issues/{missing_issue}/feedback-votes"),
                "Issue not found",
            ),
            (
                format!("/api/feedback-traces/{missing_trace}"),
                "Feedback trace not found",
            ),
        ] {
            let (status, body, _) = send(local.clone(), board_request(Method::GET, &uri)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, json!({ "error": message }), "{uri}");
        }
    }

    #[tokio::test]
    async fn feedback_reads_repeat_without_side_effects() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let local = local_router(&store);
        let cid = store
            .create_company("Alpha", "FRS")
            .await
            .expect("company")
            .id;
        let issue = seed_issue(&store, cid, "Task", "FRS-1", "open").await;
        let payload = json!({ "token": "abc", "note": "keep" }).to_string();
        let (vote, trace) = seed_trace_pair(
            &store,
            cid,
            issue,
            "local-board",
            "issue_comment",
            "c1",
            "up",
            "sent",
            Some(&payload),
            &json!({ "label": "x" }).to_string(),
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        let _ = vote;

        let snapshot = |store: &paperclip_db::Store| {
            let store = store.clone();
            async move {
                use sqlx::Row as _;
                let trace_row = sqlx::query(
                    "SELECT created_at, updated_at, payload_snapshot, target_summary, \
                     COUNT(*) OVER () AS total \
                     FROM feedback_exports WHERE id = ?",
                )
                .bind(trace.to_string())
                .fetch_one(store.pool())
                .await
                .expect("trace row");
                let vote_row =
                    sqlx::query("SELECT created_at, updated_at FROM feedback_votes WHERE id = ?")
                        .bind(vote.to_string())
                        .fetch_one(store.pool())
                        .await
                        .expect("vote row");
                (
                    trace_row.get::<String, _>("created_at"),
                    trace_row.get::<String, _>("updated_at"),
                    trace_row.get::<String, _>("payload_snapshot"),
                    trace_row.get::<String, _>("target_summary"),
                    trace_row.get::<i64, _>("total"),
                    vote_row.get::<String, _>("created_at"),
                    vote_row.get::<String, _>("updated_at"),
                )
            }
        };
        let before = snapshot(&store).await;

        let uris = [
            format!("/api/issues/{issue}/feedback-votes"),
            format!("/api/issues/{issue}/feedback-traces?includePayload=1"),
            format!("/api/feedback-traces/{trace}"),
        ];
        let mut first = Vec::new();
        for _round in 0..2 {
            let mut bodies = Vec::new();
            for uri in &uris {
                let (status, body, headers) =
                    send(local.clone(), board_request(Method::GET, uri)).await;
                assert_eq!(status, StatusCode::OK, "{uri}: {body}");
                assert_eq!(
                    headers
                        .get(header::CACHE_CONTROL)
                        .and_then(|v| v.to_str().ok()),
                    Some("private, no-store"),
                    "{uri}"
                );
                bodies.push(body);
            }
            if first.is_empty() {
                first = bodies;
            } else {
                assert_eq!(bodies, first, "repeated reads return identical JSON");
            }
        }
        let after = snapshot(&store).await;
        assert_eq!(before, after, "reads change no stored rows");
    }
}
