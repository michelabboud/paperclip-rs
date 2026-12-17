//! Personal sidebar order and inbox dismissal routes (P01,
//! migration 0060): `GET`/`PUT /api/sidebar-preferences/me`,
//! `GET`/`PUT /api/companies/{cid}/sidebar-preferences/me`,
//! `GET`/`POST /api/companies/{cid}/inbox-dismissals`, and
//! `DELETE /api/companies/{cid}/inbox-dismissals/{itemKey}`.
//! Everything is personal to the board caller: rows are keyed
//! by `board_user_id` (`local-board` for the local board) and
//! nobody sees or changes another person's settings. Viewers
//! may change their own settings; the company checks are the
//! three `set_preference` checks from
//! `routes_workspace_preferences` (parse, `can_access_company`,
//! `get_company`), answering 404 where the original answers 403.
//!
//! Validation failures are 400 through `ApiError::bad_request`;
//! unknown body keys are ignored. Activity is written after
//! the change, best-effort, as in `set_preference`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use paperclip_db::{InboxDismissalRow, SidebarOrderRow};
use serde_json::{Value, json};
use std::collections::HashSet;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

const MAX_ORDER_IDS: usize = 1000;
const MAX_ITEM_KEY_CHARS: usize = 300;
const MAX_FINGERPRINT_CHARS: usize = 200;
const ITEM_KEY_PREFIXES: [&str; 4] = ["approval:", "join:", "run:", "attention:"];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/sidebar-preferences/me", get(get_company_order))
        .route("/api/sidebar-preferences/me", put(put_company_order))
        .route(
            "/api/companies/{cid}/sidebar-preferences/me",
            get(get_project_order),
        )
        .route(
            "/api/companies/{cid}/sidebar-preferences/me",
            put(put_project_order),
        )
        .route(
            "/api/companies/{cid}/inbox-dismissals",
            get(list_dismissals),
        )
        .route(
            "/api/companies/{cid}/inbox-dismissals",
            post(post_dismissal),
        )
        .route(
            "/api/companies/{cid}/inbox-dismissals/{itemKey}",
            delete(delete_dismissal),
        )
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((
        status,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(value),
    )
        .into_response())
}

fn order_json(row: Option<&SidebarOrderRow>) -> Value {
    match row {
        Some(row) => json!({
            "orderedIds": row.ordered_ids,
            "updatedAt": row.updated_at,
        }),
        None => json!({
            "orderedIds": [],
            "updatedAt": Value::Null,
        }),
    }
}

fn item_json(row: &InboxDismissalRow) -> Value {
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "userId": row.user_id,
        "itemKey": row.item_key,
        "kind": row.kind,
        "dismissedAt": row.dismissed_at,
        "snoozedUntil": row.snoozed_until,
        "fingerprint": row.fingerprint,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

/// The three `set_preference` company checks, in order: parse
/// the id, `can_access_company`, then `get_company`. Viewers
/// pass `can_access_company`, so they may change their own
/// settings.
async fn company_access(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    let company_id = Uuid::parse_str(cid).map_err(|_| ApiError::not_found("company not found"))?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::not_found(format!(
            "company {company_id} not found"
        )));
    }
    state.store.get_company(company_id).await?;
    Ok(company_id)
}

async fn log_activity_best_effort(
    state: &AppState,
    company_id: Uuid,
    user_id: &str,
    action: &str,
    details: &Value,
) {
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            "user",
            user_id,
            action,
            "company",
            &company_id.to_string(),
            None,
            None,
            details,
        )
        .await
    {
        tracing::warn!(%err, %user_id, %company_id, "personal view activity log failed");
    }
}

// -- validation --------------------------------------------------------------

fn bad(message: &str) -> ApiError {
    ApiError::bad_request(message)
}

fn parse_order_body(body: &Value) -> Result<Vec<String>, ApiError> {
    let Some(object) = body.as_object() else {
        return Err(bad("request body must be a JSON object"));
    };
    let Some(Value::Array(items)) = object.get("orderedIds") else {
        return Err(bad("orderedIds must be a list of ids"));
    };
    if items.len() > MAX_ORDER_IDS {
        return Err(bad("orderedIds must be a list of ids"));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered_ids: Vec<String> = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(bad("orderedIds must be a list of ids"));
        };
        let trimmed = text.trim();
        if Uuid::parse_str(trimmed).is_err() {
            return Err(bad("orderedIds must be a list of ids"));
        }
        if seen.insert(trimmed.to_owned()) {
            ordered_ids.push(trimmed.to_owned());
        }
    }
    Ok(ordered_ids)
}

fn parse_item_key(raw: &str) -> Result<String, ApiError> {
    let key = raw.trim();
    let prefixed = ITEM_KEY_PREFIXES
        .iter()
        .any(|prefix| key.starts_with(prefix) && key.len() > prefix.len());
    if key.chars().count() > MAX_ITEM_KEY_CHARS || !prefixed {
        return Err(bad("Unsupported inbox item key"));
    }
    Ok(key.to_owned())
}

struct DismissalInput {
    item_key: String,
    snoozed_until: Option<OffsetDateTime>,
    fingerprint: Option<String>,
}

fn parse_dismissal_body(body: &Value) -> Result<DismissalInput, ApiError> {
    let Some(object) = body.as_object() else {
        return Err(bad("request body must be a JSON object"));
    };
    let item_key = match object.get("itemKey") {
        Some(Value::String(text)) => parse_item_key(text)?,
        _ => return Err(bad("Unsupported inbox item key")),
    };
    let snooze = match object.get("kind") {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) if text == "dismiss" => false,
        Some(Value::String(text)) if text == "snooze" => true,
        _ => return Err(bad("kind must be dismiss or snooze")),
    };
    let snoozed_raw = object.get("snoozedUntil").filter(|v| !v.is_null());
    if !snooze && snoozed_raw.is_some() {
        return Err(bad("Dismissals must not include snoozedUntil"));
    }
    let snoozed_until = if snooze {
        let Some(raw) = snoozed_raw else {
            return Err(bad("Snooze requires snoozedUntil"));
        };
        let Some(text) = raw.as_str() else {
            return Err(bad("snoozedUntil must be an ISO timestamp"));
        };
        let parsed = OffsetDateTime::parse(text, &Rfc3339)
            .map_err(|_| bad("snoozedUntil must be an ISO timestamp"))?;
        if parsed <= OffsetDateTime::now_utc() {
            return Err(bad("snoozedUntil must be in the future"));
        }
        Some(parsed)
    } else {
        None
    };
    let fingerprint = match object.get("fingerprint").filter(|v| !v.is_null()) {
        None => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > MAX_FINGERPRINT_CHARS
                || !item_key.starts_with("attention:")
            {
                return Err(bad("Only attention items carry a fingerprint"));
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err(bad("Only attention items carry a fingerprint")),
    };
    Ok(DismissalInput {
        item_key,
        snoozed_until,
        fingerprint,
    })
}

// -- handlers ----------------------------------------------------------------

async fn get_company_order(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let row = state
        .store
        .get_company_order(&user_id)
        .await
        .map_err(ApiError::from)?;
    json_response(StatusCode::OK, order_json(row.as_ref()))
}

async fn put_company_order(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let ordered_ids = parse_order_body(&body)?;
    let row = state
        .store
        .set_company_order(&user_id, &ordered_ids)
        .await
        .map_err(ApiError::from)?;
    json_response(StatusCode::OK, order_json(Some(&row)))
}

async fn get_project_order(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let row = state
        .store
        .get_project_order(company_id, &user_id)
        .await
        .map_err(ApiError::from)?;
    json_response(StatusCode::OK, order_json(row.as_ref()))
}

async fn put_project_order(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let ordered_ids = parse_order_body(&body)?;
    let row = state
        .store
        .set_project_order(company_id, &user_id, &ordered_ids)
        .await
        .map_err(ApiError::from)?;
    let details = json!({
        "userId": user_id,
        "orderedIds": row.ordered_ids,
    });
    log_activity_best_effort(
        &state,
        company_id,
        &user_id,
        "sidebar_preferences.project_order_updated",
        &details,
    )
    .await;
    json_response(StatusCode::OK, order_json(Some(&row)))
}

async fn list_dismissals(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let rows = state
        .store
        .list_inbox_dismissals(company_id, &user_id)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<Value> = rows.iter().map(item_json).collect();
    json_response(StatusCode::OK, Value::Array(items))
}

async fn post_dismissal(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let input = parse_dismissal_body(&body)?;
    let row = state
        .store
        .set_inbox_dismissal(
            company_id,
            &user_id,
            &input.item_key,
            input.snoozed_until,
            input.fingerprint.as_deref(),
        )
        .await
        .map_err(ApiError::from)?;
    let action = if row.kind == "snooze" {
        "inbox.snoozed"
    } else {
        "inbox.dismissed"
    };
    let details = json!({
        "userId": user_id,
        "itemKey": row.item_key,
        "kind": row.kind,
        "dismissedAt": row.dismissed_at,
        "snoozedUntil": row.snoozed_until,
        "fingerprint": row.fingerprint,
    });
    log_activity_best_effort(&state, company_id, &user_id, action, &details).await;
    json_response(StatusCode::CREATED, item_json(&row))
}

async fn delete_dismissal(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, item_key)): Path<(String, String)>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = crate::routes_issues::board_user_id(&actor);
    let company_id = company_access(&state, &actor, &cid).await?;
    let item_key = parse_item_key(&item_key)?;
    let removed = state
        .store
        .remove_inbox_dismissal(company_id, &user_id, &item_key)
        .await
        .map_err(ApiError::from)?;
    if let Some(row) = &removed {
        let details = json!({
            "userId": user_id,
            "itemKey": row.item_key,
            "kind": row.kind,
            "dismissedAt": row.dismissed_at,
            "snoozedUntil": row.snoozed_until,
        });
        log_activity_best_effort(&state, company_id, &user_id, "inbox.restored", &details).await;
    }
    Ok((
        StatusCode::NO_CONTENT,
        [(header::CACHE_CONTROL, "private, no-store")],
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    use crate::routes_core;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-personal-views-test-{}-{}",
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

    fn anonymous_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn create_company(router: &Router, prefix: &str) -> String {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        company["id"].as_str().expect("company id").to_owned()
    }

    async fn agent_key(router: &Router, cid: &str) -> String {
        let (status, agent) = send(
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
        let (status, key_body) = send(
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

    fn viewer_board(user_id: Uuid, company_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company_id],
            read_only_companies: vec![company_id],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn body_of(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    async fn status_of(result: HandlerResult) -> StatusCode {
        match result {
            Ok(response) => response.status(),
            Err(err) => err.status(),
        }
    }

    async fn count(state: &AppState, table: &str) -> i64 {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(state.store.pool())
            .await
            .expect("count")
    }

    fn company_uri(cid: &str) -> String {
        format!("/api/companies/{cid}/sidebar-preferences/me")
    }

    fn dismissals_uri(cid: &str) -> String {
        format!("/api/companies/{cid}/inbox-dismissals")
    }

    #[tokio::test]
    async fn orders_are_empty_before_the_first_save() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "EMP").await;
        for uri in ["/api/sidebar-preferences/me".to_owned(), company_uri(&cid)] {
            let (status, body) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body,
                json!({ "orderedIds": [], "updatedAt": Value::Null }),
                "{uri}"
            );
        }
        assert_eq!(count(&state, "user_sidebar_preferences").await, 0);
        assert_eq!(count(&state, "company_user_sidebar_preferences").await, 0);
    }

    #[tokio::test]
    async fn company_order_is_saved_trimmed_and_without_repeats() {
        let (router, _state) = local_router().await;
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                "/api/sidebar-preferences/me",
                Some(json!({
                    "orderedIds": [
                        format!("  {first}  "),
                        second.to_string(),
                        first.to_string(),
                    ]
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["orderedIds"],
            json!([first.to_string(), second.to_string()])
        );
        assert!(body["updatedAt"].as_str().is_some_and(|s| !s.is_empty()));
        let (status, fetched) = send(
            router.clone(),
            board_request(Method::GET, "/api/sidebar-preferences/me", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{fetched}");
        assert_eq!(fetched["orderedIds"], body["orderedIds"]);
    }

    #[tokio::test]
    async fn project_order_is_separate_for_each_company() {
        let (router, _state) = local_router().await;
        let company_a = create_company(&router, "PSA").await;
        let company_b = create_company(&router, "PSB").await;
        let proj_a = Uuid::new_v4();
        let proj_b = Uuid::new_v4();
        for cid in [&company_a, &company_b] {
            let id = if cid == &company_a { proj_a } else { proj_b };
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::PUT,
                    &company_uri(cid),
                    Some(json!({ "orderedIds": [id.to_string()] })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (status, order_a) = send(
            router.clone(),
            board_request(Method::GET, &company_uri(&company_a), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{order_a}");
        assert_eq!(order_a["orderedIds"], json!([proj_a.to_string()]));
        let (status, order_b) = send(
            router.clone(),
            board_request(Method::GET, &company_uri(&company_b), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{order_b}");
        assert_eq!(order_b["orderedIds"], json!([proj_b.to_string()]));
    }

    #[tokio::test]
    async fn orders_are_private_to_each_person() {
        let (_router, state) = local_router().await;
        let company = state
            .store
            .create_company("PrivCo", "PRV")
            .await
            .expect("company");
        let first_user = Uuid::new_v4();
        let second_user = Uuid::new_v4();
        let project = Uuid::new_v4();
        let saved = put_company_order(
            State(state.clone()),
            session_board(first_user, vec![company.id]),
            Json(json!({ "orderedIds": [project.to_string()] })),
        )
        .await
        .expect("first person saves");
        assert_eq!(saved.status(), StatusCode::OK);

        let response = get_company_order(
            State(state.clone()),
            session_board(second_user, vec![company.id]),
        )
        .await
        .expect("second person reads");
        let body = body_of(response).await;
        assert_eq!(body, json!({ "orderedIds": [], "updatedAt": Value::Null }));

        let response = get_project_order(
            State(state.clone()),
            session_board(second_user, vec![company.id]),
            Path(company.id.to_string()),
        )
        .await
        .expect("second person reads project order");
        let body = body_of(response).await;
        assert_eq!(body, json!({ "orderedIds": [], "updatedAt": Value::Null }));
    }

    #[tokio::test]
    async fn bad_orders_are_refused() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "BAD").await;
        let kept = Uuid::new_v4();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &company_uri(&cid),
                Some(json!({ "orderedIds": [kept.to_string()] })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let too_many: Vec<Value> = (0..1001)
            .map(|_| json!(Uuid::new_v4().to_string()))
            .collect();
        let bad_bodies = [
            json!({}),
            json!({ "orderedIds": "nope" }),
            json!({ "orderedIds": ["not-a-uuid"] }),
            json!({ "orderedIds": too_many }),
        ];
        for bad_body in bad_bodies {
            let (status, body) = send(
                router.clone(),
                board_request(Method::PUT, &company_uri(&cid), Some(bad_body)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "orderedIds must be a list of ids");
        }

        let (status, fetched) = send(
            router.clone(),
            board_request(Method::GET, &company_uri(&cid), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{fetched}");
        assert_eq!(fetched["orderedIds"], json!([kept.to_string()]));
    }

    #[tokio::test]
    async fn dismissing_twice_keeps_one_item() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "TWN").await;
        let (status, first) = send(
            router.clone(),
            board_request(
                Method::POST,
                &dismissals_uri(&cid),
                Some(json!({ "itemKey": "run:42" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        let (status, second) = send(
            router.clone(),
            board_request(
                Method::POST,
                &dismissals_uri(&cid),
                Some(json!({ "itemKey": "run:42" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{second}");
        assert_eq!(count(&state, "inbox_dismissals").await, 1);
        assert_eq!(second["id"], first["id"]);
        assert_eq!(second["createdAt"], first["createdAt"]);
        assert!(
            second["updatedAt"].as_str().expect("updatedAt")
                >= first["updatedAt"].as_str().expect("updatedAt")
        );
        let (status, items) = send(
            router.clone(),
            board_request(Method::GET, &dismissals_uri(&cid), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{items}");
        assert_eq!(items.as_array().expect("list").len(), 1);
    }

    #[tokio::test]
    async fn snooze_needs_a_future_time() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "SNZ").await;
        let future = (OffsetDateTime::now_utc() + time::Duration::hours(2))
            .format(&Rfc3339)
            .expect("rfc3339");
        let cases: Vec<(Value, &str)> = vec![
            (
                json!({ "itemKey": "run:1", "kind": "dismiss", "snoozedUntil": future }),
                "Dismissals must not include snoozedUntil",
            ),
            (
                json!({ "itemKey": "run:1", "kind": "snooze" }),
                "Snooze requires snoozedUntil",
            ),
            (
                json!({ "itemKey": "run:1", "kind": "snooze", "snoozedUntil": "soon" }),
                "snoozedUntil must be an ISO timestamp",
            ),
            (
                json!({
                    "itemKey": "run:1",
                    "kind": "snooze",
                    "snoozedUntil": "2000-01-01T00:00:00Z"
                }),
                "snoozedUntil must be in the future",
            ),
        ];
        for (body, message) in cases {
            let (status, response) = send(
                router.clone(),
                board_request(Method::POST, &dismissals_uri(&cid), Some(body)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            assert_eq!(response["error"], message);
        }
    }

    #[tokio::test]
    async fn dismissing_a_snoozed_item_clears_its_time_and_fingerprint() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "CLR").await;
        let future = (OffsetDateTime::now_utc() + time::Duration::hours(2))
            .format(&Rfc3339)
            .expect("rfc3339");
        let (status, snoozed) = send(
            router.clone(),
            board_request(
                Method::POST,
                &dismissals_uri(&cid),
                Some(json!({
                    "itemKey": "attention:a:1",
                    "kind": "snooze",
                    "snoozedUntil": future,
                    "fingerprint": "fp-1",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{snoozed}");
        assert_eq!(snoozed["kind"], "snooze");
        assert_eq!(snoozed["fingerprint"], "fp-1");

        let (status, dismissed) = send(
            router.clone(),
            board_request(
                Method::POST,
                &dismissals_uri(&cid),
                Some(json!({ "itemKey": "attention:a:1", "kind": "dismiss" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{dismissed}");
        assert_eq!(dismissed["kind"], "dismiss");
        assert_eq!(dismissed["snoozedUntil"], Value::Null);
        assert_eq!(dismissed["fingerprint"], Value::Null);
    }

    #[tokio::test]
    async fn fingerprint_only_on_attention_items() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "FPR").await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &dismissals_uri(&cid),
                Some(json!({ "itemKey": "run:1", "fingerprint": "fp-1" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Only attention items carry a fingerprint");

        let (status, item) = send(
            router.clone(),
            board_request(
                Method::POST,
                &dismissals_uri(&cid),
                Some(json!({ "itemKey": "attention:a:1", "fingerprint": "  fp-1  " })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{item}");
        assert_eq!(item["fingerprint"], "fp-1");
    }

    #[tokio::test]
    async fn unsupported_item_keys_are_refused() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "UNS").await;
        for key in ["x:1", "run:", ""] {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::POST,
                    &dismissals_uri(&cid),
                    Some(json!({ "itemKey": key })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "Unsupported inbox item key");
        }
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("{}/x:1", dismissals_uri(&cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Unsupported inbox item key");
    }

    #[tokio::test]
    async fn restoring_removes_the_item_and_can_be_repeated() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "RST").await;
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &dismissals_uri(&cid),
                Some(json!({ "itemKey": "run:7" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        for _ in 0..2 {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::DELETE,
                    &format!("{}/run:7", dismissals_uri(&cid)),
                    None,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        }
        let (status, items) = send(
            router.clone(),
            board_request(Method::GET, &dismissals_uri(&cid), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{items}");
        assert_eq!(items.as_array().expect("list").len(), 0);
        let restored: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM activity_log WHERE action = 'inbox.restored'")
                .fetch_one(state.store.pool())
                .await
                .expect("restored count");
        assert_eq!(restored, 1);
    }

    #[tokio::test]
    async fn another_persons_items_stay_hidden_and_untouched() {
        let (_router, state) = local_router().await;
        let company = state
            .store
            .create_company("MineCo", "MIN")
            .await
            .expect("company");
        let mine = session_board(Uuid::new_v4(), vec![company.id]);
        let theirs = session_board(Uuid::new_v4(), vec![company.id]);
        let created = post_dismissal(
            State(state.clone()),
            mine,
            Path(company.id.to_string()),
            Json(json!({ "itemKey": "run:9" })),
        )
        .await
        .expect("mine dismisses");
        assert_eq!(created.status(), StatusCode::CREATED);

        let response = list_dismissals(
            State(state.clone()),
            theirs.clone(),
            Path(company.id.to_string()),
        )
        .await
        .expect("theirs lists");
        let body = body_of(response).await;
        assert_eq!(body.as_array().expect("list").len(), 0);

        let status = status_of(
            delete_dismissal(
                State(state.clone()),
                theirs,
                Path((company.id.to_string(), "run:9".to_owned())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(count(&state, "inbox_dismissals").await, 1);
    }

    #[tokio::test]
    async fn viewers_may_change_their_own_settings() {
        let (_router, state) = local_router().await;
        let company = state
            .store
            .create_company("ViewCo", "VEW")
            .await
            .expect("company");
        let viewer = viewer_board(Uuid::new_v4(), company.id);
        let order_status = status_of(
            put_project_order(
                State(state.clone()),
                viewer.clone(),
                Path(company.id.to_string()),
                Json(json!({ "orderedIds": [Uuid::new_v4().to_string()] })),
            )
            .await,
        )
        .await;
        assert_eq!(order_status, StatusCode::OK);
        let dismiss_status = status_of(
            post_dismissal(
                State(state.clone()),
                viewer,
                Path(company.id.to_string()),
                Json(json!({ "itemKey": "run:3" })),
            )
            .await,
        )
        .await;
        assert_eq!(dismiss_status, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn agents_and_signed_out_callers_are_refused() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "AGN").await;
        let key = agent_key(&router, &cid).await;
        let order_body = json!({ "orderedIds": [] });
        let item_body = json!({ "itemKey": "run:1" });
        let requests: Vec<(Method, String, Option<Value>)> = vec![
            (Method::GET, "/api/sidebar-preferences/me".to_owned(), None),
            (
                Method::PUT,
                "/api/sidebar-preferences/me".to_owned(),
                Some(order_body.clone()),
            ),
            (Method::GET, company_uri(&cid), None),
            (Method::PUT, company_uri(&cid), Some(order_body)),
            (Method::GET, dismissals_uri(&cid), None),
            (Method::POST, dismissals_uri(&cid), Some(item_body)),
            (
                Method::DELETE,
                format!("{}/run:1", dismissals_uri(&cid)),
                None,
            ),
        ];
        for (method, uri, body) in &requests {
            let (status, _) = send(
                router.clone(),
                agent_request(method.clone(), uri, &key, body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            let (status, _) = send(
                router.clone(),
                anonymous_request(method.clone(), uri, body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn other_companies_are_not_found() {
        let (router, state) = local_router().await;
        let known = create_company(&router, "OWN").await;
        let missing = Uuid::new_v4().to_string();
        let order_body = json!({ "orderedIds": [] });
        let item_body = json!({ "itemKey": "run:1" });
        let cases: Vec<(Method, String, Option<Value>)> = vec![
            (Method::GET, company_uri(&missing), None),
            (Method::PUT, company_uri(&missing), Some(order_body.clone())),
            (Method::GET, dismissals_uri(&missing), None),
            (Method::POST, dismissals_uri(&missing), Some(item_body)),
            (
                Method::DELETE,
                format!("{}/run:1", dismissals_uri(&missing)),
                None,
            ),
        ];
        for (method, uri, body) in cases {
            let (status, response) = send(router.clone(), board_request(method, &uri, body)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{response}");
        }
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, &company_uri("not-a-uuid"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(count(&state, "company_user_sidebar_preferences").await, 0);
        assert_eq!(count(&state, "inbox_dismissals").await, 0);
        // The known company was only the fixture; nothing was written for it.
        let (status, items) = send(
            router.clone(),
            board_request(Method::GET, &dismissals_uri(&known), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(items.as_array().expect("list").len(), 0);
    }
}
