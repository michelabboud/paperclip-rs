//! Attention run history (W4-05):
//! `GET /api/companies/{cid}/attention/run-history` pages recent
//! failed runs and provider-limit waits on tasks the calling
//! board user may read, with fixed reason/outcome labels
//! (`Failed run`/`Provider usage limit`; `Task completed`,
//! `Task cancelled`, `Work resumed`, `Recovery resolved`,
//! `Run recorded`). Visibility reuses tree control's
//! `readable_tree_issues`; no diagnostic text is projected.
//!
//! Cursor: `?at=<UTC RFC3339>&id=<uuid>` (both or neither),
//! exclusive and stable across timestamp ties. Malformed
//! cursors answer 400 `Invalid run history cursor` after the
//! access gates and before rate-limit spend. Rate limiting is
//! a rolling 60-second window of 60 hits per (company, user)
//! bucket; limited answers carry `Retry-After` and
//! `X-RateLimit-*` headers.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::StoreError;
use serde::Deserialize;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_tree_control::tree_board_actor;

const RATE_LIMIT: u32 = 60;
const RATE_WINDOW: Duration = Duration::from_secs(60);

/// Rolling-window limiter: at most 60 admitted hits per
/// (company, user) bucket in any 60-second window. Hits at
/// least 60 seconds old drop out; empty buckets are swept
/// when 60 seconds have passed since the last sweep.
pub struct RunHistoryLimiter {
    last_sweep: Instant,
    buckets: HashMap<(Uuid, String), VecDeque<Instant>>,
}

fn elapsed_since(now: Instant, then: Instant) -> Duration {
    now.checked_duration_since(then).unwrap_or_default()
}

impl RunHistoryLimiter {
    fn new() -> Self {
        Self {
            last_sweep: Instant::now(),
            buckets: HashMap::new(),
        }
    }

    fn prune(bucket: &mut VecDeque<Instant>, at: Instant) {
        while bucket
            .front()
            .is_some_and(|hit| elapsed_since(at, *hit) >= RATE_WINDOW)
        {
            bucket.pop_front();
        }
    }

    /// Consume one hit. Returns (allowed, remaining, retry_after_secs).
    fn consume(&mut self, company_id: Uuid, user_id: &str, at: Instant) -> (bool, u32, u64) {
        if elapsed_since(at, self.last_sweep) >= RATE_WINDOW {
            self.buckets.retain(|_, hits| {
                Self::prune(hits, at);
                !hits.is_empty()
            });
            self.last_sweep = at;
        }
        let hits = self
            .buckets
            .entry((company_id, user_id.to_owned()))
            .or_default();
        Self::prune(hits, at);
        if hits.len() >= RATE_LIMIT as usize {
            let oldest = *hits.front().expect("bucket at limit is non-empty");
            let remaining_window = RATE_WINDOW
                .checked_sub(elapsed_since(at, oldest))
                .unwrap_or_default();
            let retry_after =
                remaining_window.as_secs() + u64::from(remaining_window.subsec_nanos() > 0);
            return (false, 0, retry_after.max(1));
        }
        hits.push_back(at);
        let remaining = RATE_LIMIT - hits.len() as u32;
        (true, remaining, 0)
    }
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/attention/run-history",
            get(run_history),
        )
        .layer(Extension(Arc::new(Mutex::new(RunHistoryLimiter::new()))))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunHistoryCursor {
    at: Option<String>,
    id: Option<String>,
}

type HandlerResult = Result<Response, ApiError>;

fn rate_headers(response: &mut Response, remaining: u32, retry_after: Option<u64>) {
    let headers = response.headers_mut();
    headers.insert(
        header::HeaderName::from_static("x-ratelimit-limit"),
        HeaderValue::from_static("60"),
    );
    headers.insert(
        header::HeaderName::from_static("x-ratelimit-remaining"),
        HeaderValue::from(remaining),
    );
    if let Some(secs) = retry_after {
        headers.insert(header::RETRY_AFTER, HeaderValue::from(secs as u32));
    }
}

async fn run_history(
    State(state): State<AppState>,
    Extension(limiter): Extension<Arc<Mutex<RunHistoryLimiter>>>,
    actor: Actor,
    Path(raw_cid): Path<String>,
    query: Result<Query<RunHistoryCursor>, QueryRejection>,
) -> HandlerResult {
    let cid = Uuid::parse_str(raw_cid.trim()).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(cid)?;
    actor.require_board()?;
    state
        .store
        .get_company(cid)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::resource_not_found(),
            _ => ApiError::internal("internal server error"),
        })?;
    let tree_actor =
        tree_board_actor(&actor).ok_or_else(|| ApiError::forbidden("board access required"))?;

    // Deferred query validation: errors surface only after the
    // access gates above, and spend no rate budget.
    let cursor = match query {
        Ok(Query(cursor)) => cursor,
        Err(_) => return Err(ApiError::bad_request("Invalid run history cursor")),
    };
    let before = match (cursor.at, cursor.id) {
        (None, None) => None,
        (Some(at_raw), Some(id_raw)) => {
            let at = if at_raw.trim().ends_with('Z') {
                time::OffsetDateTime::parse(at_raw.trim(), &Rfc3339).ok()
            } else {
                None
            };
            let id = Uuid::parse_str(id_raw.trim()).ok();
            match (at, id) {
                (Some(at), Some(id)) => Some((at, id)),
                _ => return Err(ApiError::bad_request("Invalid run history cursor")),
            }
        }
        _ => return Err(ApiError::bad_request("Invalid run history cursor")),
    };

    let (allowed, remaining, retry_after) = {
        let mut guard = limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.consume(cid, &tree_actor.user_id, Instant::now())
    };
    if !allowed {
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": "Run history rate limit exceeded",
                "retryAfterSeconds": retry_after,
            })),
        )
            .into_response();
        rate_headers(&mut response, remaining, Some(retry_after));
        return Ok(response);
    }

    let rows = state
        .store
        .list_attention_run_history(cid, &tree_actor, before)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::resource_not_found(),
            _ => ApiError::internal("internal server error"),
        })?;
    let mut response = (StatusCode::OK, Json(Value::Array(rows))).into_response();
    rate_headers(&mut response, remaining, None);
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::HeaderMap;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-attention-run-history-route-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

    fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    fn anonymous_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value, HeaderMap) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            headers,
        )
    }

    async fn create_company(router: &Router, prefix: &str) -> Uuid {
        let (status, company, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        Uuid::parse_str(company["id"].as_str().expect("company id")).expect("uuid")
    }

    async fn agent_key(router: &Router, cid: Uuid) -> String {
        let (status, agent, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": "Worker" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        let agent_id = agent["id"].as_str().expect("agent id");
        let (status, key_body, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/agents/{agent_id}/keys"),
                Some(json!({ "name": "k1", "responsibleUserId": "user-1" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{key_body}");
        key_body["key"].as_str().expect("plaintext key").to_owned()
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/attention/run-history")
    }

    fn stamp(dt: time::OffsetDateTime) -> String {
        let utc = dt.to_offset(time::UtcOffset::UTC);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            utc.year(),
            u8::from(utc.month()),
            utc.day(),
            utc.hour(),
            utc.minute(),
            utc.second(),
            utc.nanosecond() / 1_000_000
        )
    }

    fn base_time() -> time::OffsetDateTime {
        time::OffsetDateTime::parse("2026-06-01T12:00:00.000Z", &Rfc3339).expect("base time")
    }

    async fn make_agent(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                name,
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("create agent")
            .id
    }

    async fn seed_issue(state: &AppState, cid: Uuid, title: &str) -> Uuid {
        state
            .store
            .create_issue(
                cid,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("create issue")
            .id
    }

    async fn update_issue(state: &AppState, issue_id: Uuid, sql: &str) {
        sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
            .bind(issue_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("update issue");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_run(
        state: &AppState,
        cid: Uuid,
        agent_id: Uuid,
        issue_id: Option<Uuid>,
        scope_kind: &str,
        status: &str,
        error_code: Option<&str>,
        context_snapshot: Value,
        created_at: &str,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
             status, error_code, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(scope_kind)
        .bind(issue_id.map(|v| v.to_string()))
        .bind(status)
        .bind(error_code)
        .bind(context_snapshot.to_string())
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("seed run");
        id
    }

    async fn seed_recovery(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        evidence: Value,
        created_at: &str,
    ) {
        sqlx::query(
            "INSERT INTO issue_recovery_actions (id, company_id, source_issue_id, kind, \
             status, owner_type, cause, fingerprint, evidence, next_action, attempt_count, \
             outcome, resolved_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'active_run_watchdog', 'resolved', 'system', \
             'native_provider_usage_limit', 'fp-seed', ?, 'Seeded', 1, 'restored', \
             ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(issue_id.to_string())
        .bind(evidence.to_string())
        .bind(created_at)
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("seed recovery row");
    }

    async fn body_of(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call_direct(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        cursor: Option<(String, String)>,
    ) -> (StatusCode, Value) {
        let limiter = Arc::new(Mutex::new(RunHistoryLimiter::new()));
        let query = match cursor {
            Some((at, id)) => Ok(Query(RunHistoryCursor {
                at: Some(at),
                id: Some(id),
            })),
            None => Ok(Query(RunHistoryCursor { at: None, id: None })),
        };
        match run_history(
            State(state.clone()),
            Extension(limiter),
            actor,
            Path(cid.to_string()),
            query,
        )
        .await
        {
            Ok(response) => body_of(response).await,
            Err(err) => body_of(err.into_response()).await,
        }
    }

    fn rows_by_run(body: &Value) -> HashMap<String, Value> {
        body.as_array()
            .expect("array body")
            .iter()
            .filter_map(|row| row["runId"].as_str().map(|id| (id.to_owned(), row.clone())))
            .collect()
    }

    #[tokio::test]
    async fn run_history_labels_failure_limit_and_recovery() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "JA").await;
        let agent = make_agent(&state, cid, "Worker").await;
        let base = base_time();
        let at = |secs: i64| stamp(base + time::Duration::seconds(secs));

        // Plain failed run on a todo task.
        let t_plain = seed_issue(&state, cid, "Plain").await;
        let r_plain = seed_run(
            &state,
            cid,
            agent,
            Some(t_plain),
            "issue",
            "failed",
            None,
            json!({}),
            &at(10),
        )
        .await;
        // Timed-out run whose task completed.
        let t_done = seed_issue(&state, cid, "Done task").await;
        update_issue(
            &state,
            t_done,
            "UPDATE issues SET status = 'done' WHERE id = ?",
        )
        .await;
        let r_done = seed_run(
            &state,
            cid,
            agent,
            Some(t_done),
            "issue",
            "timed_out",
            None,
            json!({}),
            &at(20),
        )
        .await;
        // Provider-limit wait on a todo task.
        let t_limit = seed_issue(&state, cid, "Limit task").await;
        let r_limit = seed_run(
            &state,
            cid,
            agent,
            Some(t_limit),
            "issue",
            "failed",
            Some("provider_limit_wait"),
            json!({}),
            &at(30),
        )
        .await;
        // Failed run later resolved by a native provider-limit recovery.
        let t_rec = seed_issue(&state, cid, "Recovered task").await;
        let r_rec = seed_run(
            &state,
            cid,
            agent,
            Some(t_rec),
            "issue",
            "failed",
            None,
            json!({}),
            &at(40),
        )
        .await;
        seed_recovery(
            &state,
            cid,
            t_rec,
            json!({ "runId": r_rec.to_string() }),
            &at(41),
        )
        .await;
        // Failed run followed by a later running run on the same task.
        let t_resume = seed_issue(&state, cid, "Resumed task").await;
        let r_resume = seed_run(
            &state,
            cid,
            agent,
            Some(t_resume),
            "issue",
            "failed",
            None,
            json!({}),
            &at(50),
        )
        .await;
        seed_run(
            &state,
            cid,
            agent,
            Some(t_resume),
            "issue",
            "running",
            None,
            json!({}),
            &at(60),
        )
        .await;
        // Failed run with only a later queued run: not resumed.
        let t_queued = seed_issue(&state, cid, "Queued task").await;
        let r_queued = seed_run(
            &state,
            cid,
            agent,
            Some(t_queued),
            "issue",
            "failed",
            None,
            json!({}),
            &at(70),
        )
        .await;
        seed_run(
            &state,
            cid,
            agent,
            Some(t_queued),
            "issue",
            "queued",
            None,
            json!({}),
            &at(80),
        )
        .await;
        // Failed run whose task was cancelled.
        let t_cancel = seed_issue(&state, cid, "Cancelled task").await;
        update_issue(
            &state,
            t_cancel,
            "UPDATE issues SET status = 'cancelled' WHERE id = ?",
        )
        .await;
        let r_cancel = seed_run(
            &state,
            cid,
            agent,
            Some(t_cancel),
            "issue",
            "failed",
            None,
            json!({}),
            &at(90),
        )
        .await;

        let (status, body, _) = send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = rows_by_run(&body);
        assert_eq!(rows.len(), 7, "{body}");

        let plain = &rows[r_plain.to_string().as_str()];
        assert_eq!(plain["reason"], "Failed run");
        assert_eq!(plain["outcome"], "Run recorded");
        assert_eq!(plain["agentName"], "Worker");
        assert_eq!(plain["taskTitle"], "Plain");

        let done = &rows[r_done.to_string().as_str()];
        assert_eq!(done["reason"], "Failed run");
        assert_eq!(done["outcome"], "Task completed");

        let limit = &rows[r_limit.to_string().as_str()];
        assert_eq!(limit["reason"], "Provider usage limit");
        assert_eq!(limit["outcome"], "Run recorded");

        let recovered = &rows[r_rec.to_string().as_str()];
        assert_eq!(recovered["outcome"], "Recovery resolved");

        let resumed = &rows[r_resume.to_string().as_str()];
        assert_eq!(resumed["outcome"], "Work resumed");

        let queued = &rows[r_queued.to_string().as_str()];
        assert_eq!(queued["outcome"], "Run recorded");

        let cancelled = &rows[r_cancel.to_string().as_str()];
        assert_eq!(cancelled["outcome"], "Task cancelled");
    }

    #[tokio::test]
    async fn run_history_only_includes_visible_work() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "JB").await;
        let agent = make_agent(&state, cid, "Worker").await;
        let user_one = Uuid::new_v4();
        let user_two = Uuid::new_v4();
        let base = base_time();
        let at = |secs: i64| stamp(base + time::Duration::seconds(secs));

        // Private tasks, one per person.
        let t_one = seed_issue(&state, cid, "One private").await;
        update_issue(
            &state,
            t_one,
            &format!(
                "UPDATE issues SET visibility = 'private', assignee_user_id = '{user_one}' \
                 WHERE id = ?"
            ),
        )
        .await;
        let t_two = seed_issue(&state, cid, "Two private").await;
        update_issue(
            &state,
            t_two,
            &format!(
                "UPDATE issues SET visibility = 'private', assignee_user_id = '{user_two}' \
                 WHERE id = ?"
            ),
        )
        .await;
        // Task in a private project with no access grant.
        let project = state
            .store
            .create_project(cid, None, "Secret project", None)
            .await
            .expect("create project");
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("privatize project");
        let t_proj = seed_issue(&state, cid, "Project private").await;
        update_issue(
            &state,
            t_proj,
            &format!(
                "UPDATE issues SET project_id = '{}' WHERE id = ?",
                project.id
            ),
        )
        .await;
        // Chat-scoped and hidden tasks.
        let t_chat = seed_issue(&state, cid, "Chat task").await;
        update_issue(
            &state,
            t_chat,
            "UPDATE issues SET scope = 'chat' WHERE id = ?",
        )
        .await;
        let t_hidden = seed_issue(&state, cid, "Hidden task").await;
        update_issue(
            &state,
            t_hidden,
            &format!("UPDATE issues SET hidden_at = '{}' WHERE id = ?", at(5)),
        )
        .await;

        let r_one = seed_run(
            &state,
            cid,
            agent,
            Some(t_one),
            "issue",
            "failed",
            None,
            json!({}),
            &at(100),
        )
        .await;
        let r_two = seed_run(
            &state,
            cid,
            agent,
            Some(t_two),
            "issue",
            "failed",
            None,
            json!({}),
            &at(101),
        )
        .await;
        let r_proj = seed_run(
            &state,
            cid,
            agent,
            Some(t_proj),
            "issue",
            "failed",
            None,
            json!({}),
            &at(102),
        )
        .await;
        let r_chat = seed_run(
            &state,
            cid,
            agent,
            Some(t_chat),
            "issue",
            "failed",
            None,
            json!({}),
            &at(103),
        )
        .await;
        let r_hidden = seed_run(
            &state,
            cid,
            agent,
            Some(t_hidden),
            "issue",
            "failed",
            None,
            json!({}),
            &at(104),
        )
        .await;
        // 250 newer failed runs on the other person's private task:
        // the scan must cross batch boundaries to fill the page.
        for index in 0..250 {
            seed_run(
                &state,
                cid,
                agent,
                Some(t_two),
                "issue",
                "failed",
                None,
                json!({}),
                &stamp(base_time() + time::Duration::seconds(200 + index)),
            )
            .await;
        }

        let (status, body) =
            call_direct(&state, session_board(user_one, vec![cid]), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = rows_by_run(&body);
        assert_eq!(rows.len(), 1, "{body}");
        assert!(rows.contains_key(&r_one.to_string()), "{body}");
        for excluded in [r_two, r_proj, r_chat, r_hidden] {
            assert!(!rows.contains_key(&excluded.to_string()), "{body}");
        }
        assert!(!body.to_string().contains("Secret project"));

        let (status, body_two) =
            call_direct(&state, session_board(user_two, vec![cid]), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body_two}");
        let rows_two = rows_by_run(&body_two);
        assert_eq!(rows_two.len(), 100, "{body_two}");
        // The 100 newest runs on user two's task fill the page;
        // the oldest seeded run sits beyond it.
        assert!(!rows_two.contains_key(&r_two.to_string()), "{body_two}");
        assert!(!rows_two.contains_key(&r_one.to_string()));
    }

    #[tokio::test]
    async fn run_history_gate_and_cross_company() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "JC").await;
        let foreign_cid = create_company(&router, "JD").await;

        let (status, body, _) =
            send(router.clone(), anonymous_request(Method::GET, &uri(cid))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let own_key = agent_key(&router, cid).await;
        let (status, body, _) = send(
            router.clone(),
            agent_request(Method::GET, &uri(cid), &own_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");

        let foreign_key = agent_key(&router, foreign_cid).await;
        let (status, body, _) = send(
            router.clone(),
            agent_request(Method::GET, &uri(cid), &foreign_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        let (status, body) = call_direct(
            &state,
            session_board(Uuid::new_v4(), vec![foreign_cid]),
            cid,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        let (status, body, _) = send(
            router,
            board_request(
                Method::GET,
                "/api/companies/not-a-uuid/attention/run-history",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");
    }

    #[tokio::test]
    async fn run_history_cursor_repeats_stably() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "JE").await;
        let agent = make_agent(&state, cid, "Worker").await;
        let task = seed_issue(&state, cid, "Busy task").await;
        let stamp_text = stamp(base_time());
        let mut all_ids = std::collections::HashSet::new();
        for _ in 0..105 {
            let run = seed_run(
                &state,
                cid,
                agent,
                Some(task),
                "issue",
                "failed",
                None,
                json!({}),
                &stamp_text,
            )
            .await;
            all_ids.insert(run.to_string());
        }

        let (status, page_one, _) =
            send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{page_one}");
        let page_one_rows = page_one.as_array().expect("page one array");
        assert_eq!(page_one_rows.len(), 100, "{page_one}");
        let last = page_one_rows.last().expect("last row");
        let cursor_at = last["recordedAt"].as_str().expect("recordedAt").to_owned();
        let cursor_id = last["runId"].as_str().expect("runId").to_owned();
        let page_two_uri = format!("{}?at={cursor_at}&id={cursor_id}", uri(cid));

        let (status, page_two, headers) = send(
            router.clone(),
            board_request(Method::GET, &page_two_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page_two}");
        assert_eq!(headers["x-ratelimit-limit"], "60");
        let page_two_rows = page_two.as_array().expect("page two array");
        assert_eq!(page_two_rows.len(), 5, "{page_two}");

        let mut seen = std::collections::HashSet::new();
        for row in page_one_rows.iter().chain(page_two_rows.iter()) {
            let id = row["runId"].as_str().expect("runId");
            assert!(seen.insert(id.to_owned()), "duplicate run id {id}");
        }
        assert_eq!(seen.len(), 105);
        assert_eq!(seen, all_ids);

        let (status, page_two_again, _) =
            send(router, board_request(Method::GET, &page_two_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{page_two_again}");
        assert_eq!(page_two_again, page_two);
    }

    #[tokio::test]
    async fn run_history_cursor_refuses_bad_query() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "JF").await;
        let valid_id = Uuid::new_v4();
        for suffix in [
            format!("?id={valid_id}"),
            format!("?at=not-a-time&id={valid_id}"),
            "?at=2026-06-01T12:00:00.000Z&id=nope".to_owned(),
            format!("?at=2026-06-01T12:00:00.000Z&at=2026-06-01T12:00:00.000Z&id={valid_id}"),
            format!("?at=2026-06-01T12:00:00.000Z&id={valid_id}&extra=1"),
            format!("?at=2026-06-01T12:00:00+00:00&id={valid_id}"),
        ] {
            let (status, body, _) = send(
                router.clone(),
                board_request(Method::GET, &format!("{}{suffix}", uri(cid)), None),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{suffix}: {body}");
            assert_eq!(body["error"], "Invalid run history cursor", "{suffix}");
        }

        // Bad cursors spend no rate budget: the first valid call
        // still reports 59 remaining.
        let (status, body, headers) =
            send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers["x-ratelimit-remaining"], "59");
    }

    #[test]
    fn run_history_rate_buckets_are_personal() {
        let mut limiter = RunHistoryLimiter::new();
        let company = Uuid::new_v4();
        let other_company = Uuid::new_v4();
        let start = Instant::now();

        for _ in 0..60 {
            let (allowed, _, _) = limiter.consume(company, "user-1", start);
            assert!(allowed);
        }
        let (allowed, remaining, retry_after) = limiter.consume(company, "user-1", start);
        assert!(!allowed);
        assert_eq!(remaining, 0);
        assert_eq!(retry_after, 60);

        let (allowed, remaining, _) = limiter.consume(company, "user-2", start);
        assert!(allowed);
        assert_eq!(remaining, 59);

        let (allowed, remaining, _) = limiter.consume(other_company, "user-1", start);
        assert!(allowed);
        assert_eq!(remaining, 59);

        let later = start + Duration::from_secs(60);
        let (allowed, remaining, _) = limiter.consume(company, "user-1", later);
        assert!(allowed);
        assert_eq!(remaining, 59);
    }
}
