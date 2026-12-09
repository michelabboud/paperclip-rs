//! Workspace preference routes (Phase 7 S5, contract section 8):
//! `GET /api/workspace-preferences/me` and
//! `PUT /api/companies/{cid}/workspace-preferences/me` over the
//! instance-wide per-user `user_workspace_preferences` table
//! (migration 0012 shape, contract section 8.1). The row carries
//! no company scope — `companyId` on PUT is audit context only.
//!
//! Auth (contract 8.2, pinned): `require_board` first (agent 403,
//! anonymous 401). PUT then answers 404 for an unknown company
//! and for a company-scoped board key naming another company
//! (`require_company` semantics, no cross-tenant oracle), and
//! 403 for a board user with no access to an existing company:
//! access is local-implicit, instance-admin, a company-scoped
//! key for that company, an unscoped board key (the
//! `require_company` arm), or an ACTIVE `company_memberships`
//! row re-checked in the store (`Actor::memberships` carries no
//! status). The 403-vs-404 split is deliberate and recorded in
//! the contract. Read-only board keys are refused on PUT at
//! extraction (existing behavior).
//!
//! Validation answers 400 with the upstream route shape as a
//! raw response (the `routes_environments` bad-company precedent)
//! instead of widening `ApiError` for one route; every other
//! error still flows through `ApiError`. `timeZone` is
//! pattern-validated only (zero dependencies; the zone is stored
//! and displayed, never computed with).
//!
//! Data layer: Lane D's pinned store ops over migration 0012
//! (`get_workspace_preference` / `set_workspace_preference`:
//! supplied-fields-only upsert, `classic = !coordinator`
//! mirrored, `updated_at` bump; GET never creates a row). The
//! active-membership re-check is a direct pool read (no pinned
//! op covers it). Wiring (`pub mod`, `app()` merge,
//! `ROUTE_CATALOG` rows) is INT's.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use paperclip_db::{StoreError, WorkspacePreferenceRow};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;

const MAX_TIME_ZONE_CHARS: usize = 64;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/workspace-preferences/me", get(get_preference))
        .route(
            "/api/companies/{cid}/workspace-preferences/me",
            put(set_preference),
        )
}

// -- row shape ---------------------------------------------------------------

fn preference_json(row: &WorkspacePreferenceRow) -> Value {
    json!({
        "userId": row.user_id.to_string(),
        "coordinatorWorkspaceEnabled": row.coordinator_workspace_enabled,
        "timeZone": row.time_zone,
        "updatedAt": row.updated_at,
    })
}

fn default_preference(user_id: Uuid) -> Value {
    json!({
        "userId": user_id.to_string(),
        "coordinatorWorkspaceEnabled": true,
        "timeZone": Value::Null,
        "updatedAt": Value::Null,
    })
}

fn db_err(err: sqlx::Error) -> ApiError {
    ApiError::from(StoreError::Database(err))
}

type HandlerResult = Result<Response, ApiError>;

fn pref_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((
        status,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(value),
    )
        .into_response())
}

/// 400 validation in the upstream route shape, as a raw response
/// (see module docs); `ApiError` itself is not widened.
fn bad_response(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

fn board_user_id(actor: &Actor) -> Result<Uuid, ApiError> {
    match actor {
        Actor::Board { user_id, .. } => Ok(*user_id),
        Actor::Agent { .. } => Err(ApiError::forbidden("board access required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

// -- data helpers ------------------------------------------------------------
// Lane D's pinned ops (contract 8.1) do the preference reads and
// writes; only the membership re-check below runs pool SQL.

async fn has_active_membership(
    state: &AppState,
    user_id: Uuid,
    company_id: Uuid,
) -> Result<bool, ApiError> {
    let row = sqlx::query(
        "SELECT id FROM company_memberships \
         WHERE company_id = ? AND principal_type = 'user' \
           AND principal_id = ? AND status = 'active' LIMIT 1",
    )
    .bind(company_id.to_string())
    .bind(user_id.to_string())
    .fetch_optional(state.store.pool())
    .await
    .map_err(db_err)?;
    Ok(row.is_some())
}

// -- validation --------------------------------------------------------------

/// Pattern-only zone check (contract 8.2): 1..64 chars, one to
/// three `/`-separated segments of `[A-Za-z0-9_+-]` (`UTC`
/// allowed). Fidelity-partial by design — no IANA database.
fn valid_time_zone(text: &str) -> bool {
    if text.is_empty() || text.chars().count() > MAX_TIME_ZONE_CHARS {
        return false;
    }
    let segments: Vec<&str> = text.split('/').collect();
    segments.len() <= 3
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'))
        })
}

/// Strict PUT body: unknown fields, neither field, wrong types,
/// and out-of-pattern zones all answer 400. Returns
/// `(coordinator, time_zone)` of supplied fields only; the zone
/// is stored trimmed (upstream validator semantics).
fn parse_put_body(body: &Value) -> Result<(Option<bool>, Option<String>), Response> {
    let bad = |message: &str| -> Result<(Option<bool>, Option<String>), Response> {
        Err(bad_response(message))
    };
    let Some(object) = body.as_object() else {
        return bad("request body must be a JSON object");
    };
    for key in object.keys() {
        if key != "coordinatorWorkspaceEnabled" && key != "timeZone" {
            return bad(&format!("unknown field: {key}"));
        }
    }
    let coordinator = match object.get("coordinatorWorkspaceEnabled") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => {
            return bad("coordinatorWorkspaceEnabled must be a boolean");
        }
    };
    let time_zone = match object.get("timeZone") {
        None => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if !valid_time_zone(trimmed) {
                return bad("timeZone is not a valid time zone");
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return bad("timeZone must be a string"),
    };
    if coordinator.is_none() && time_zone.is_none() {
        return bad("at least one field is required");
    }
    Ok((coordinator, time_zone))
}

// -- handlers ----------------------------------------------------------------

async fn get_preference(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    actor.require_board()?;
    let user_id = board_user_id(&actor)?;
    let pref = state
        .store
        .get_workspace_preference(user_id)
        .await
        .map_err(ApiError::from)?;
    let value = pref.map_or_else(|| default_preference(user_id), |row| preference_json(&row));
    pref_response(StatusCode::OK, value)
}

async fn set_preference(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let user_id = board_user_id(&actor)?;
    let company_id = Uuid::parse_str(&cid).map_err(|_| ApiError::not_found("company not found"))?;
    // Company must exist (404), then scoped-key mismatch (404),
    // then access (403) — the contract 8.2 split.
    state
        .store
        .get_company(company_id)
        .await
        .map_err(ApiError::from)?;
    if let Actor::Board {
        company_scope: Some(scope),
        ..
    } = &actor
        && *scope != company_id
    {
        return Err(ApiError::not_found(format!(
            "company {company_id} not found"
        )));
    }
    let granted = match &actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
        | Actor::Board {
            instance_admin: true,
            ..
        }
        | Actor::Board {
            company_scope: Some(_),
            ..
        }
        | Actor::Board {
            source: BoardSource::BoardKey,
            company_scope: None,
            ..
        } => true,
        Actor::Board { .. } => has_active_membership(&state, user_id, company_id).await?,
        _ => false,
    };
    if !granted {
        return Err(ApiError::forbidden("no active membership in this company"));
    }
    let (coordinator, time_zone) = match parse_put_body(&body) {
        Ok(parsed) => parsed,
        Err(response) => return Ok(response),
    };
    let pref = state
        .store
        .set_workspace_preference(user_id, coordinator, time_zone)
        .await
        .map_err(ApiError::from)?;
    // Audit is best-effort after commit (upstream publish
    // semantics): a failed write logs loudly and the preference
    // is still returned.
    let details = json!({
        "coordinatorWorkspaceEnabled": pref.coordinator_workspace_enabled,
        "timeZone": pref.time_zone,
    });
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            "user",
            &user_id.to_string(),
            "workspace_preferences.updated",
            "user_preference",
            &user_id.to_string(),
            None,
            None,
            &details,
        )
        .await
    {
        tracing::warn!(%err, %user_id, %company_id, "workspace preference activity log failed");
    }
    pref_response(StatusCode::OK, preference_json(&pref))
}

#[cfg(test)]
mod tests {
    use super::*;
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
            "paperclip-prefs-route-test-{}-{}",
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

    /// Local-trusted board: loopback ConnectInfo, no credential.
    /// Its user id is the nil-UUID singleton.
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

    /// No ConnectInfo, no credential: the actor resolves to None.
    fn anonymous_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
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

    async fn create_company(router: &Router, prefix: &str) -> String {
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
        company["id"].as_str().expect("company id").to_owned()
    }

    async fn agent_key(router: &Router, cid: &str) -> String {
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

    fn put_uri(cid: &str) -> String {
        format!("/api/companies/{cid}/workspace-preferences/me")
    }

    async fn pref_count(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM user_workspace_preferences")
            .fetch_one(state.store.pool())
            .await
            .expect("count prefs")
    }

    async fn classic_flag(state: &AppState, user_id: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT classic_workspace_enabled \
             FROM user_workspace_preferences WHERE user_id = ?",
        )
        .bind(user_id.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("classic flag")
    }

    #[tokio::test]
    async fn get_default_never_creates_and_put_round_trip() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "PRF").await;
        let nil = Uuid::nil().to_string();

        let (status, body, headers) = send(
            router.clone(),
            board_request(Method::GET, "/api/workspace-preferences/me", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            body,
            json!({
                "userId": nil,
                "coordinatorWorkspaceEnabled": true,
                "timeZone": Value::Null,
                "updatedAt": Value::Null,
            })
        );
        assert_eq!(pref_count(&state).await, 0, "GET must not create a row");

        // First write supplies only the toggle: zone stays null,
        // classic mirrors to 1.
        let (status, body, headers) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &put_uri(&cid),
                Some(json!({ "coordinatorWorkspaceEnabled": false })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(body["userId"], nil);
        assert_eq!(body["coordinatorWorkspaceEnabled"], false);
        assert_eq!(body["timeZone"], Value::Null);
        assert!(body["updatedAt"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(classic_flag(&state, Uuid::nil()).await, 1);

        // Partial update: zone only, toggle untouched.
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &put_uri(&cid),
                Some(json!({ "timeZone": "Europe/Berlin" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["coordinatorWorkspaceEnabled"], false);
        assert_eq!(body["timeZone"], "Europe/Berlin");

        // Both fields back: classic mirrors to 0, one row total.
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &put_uri(&cid),
                Some(json!({ "coordinatorWorkspaceEnabled": true, "timeZone": "UTC" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["coordinatorWorkspaceEnabled"], true);
        assert_eq!(body["timeZone"], "UTC");
        assert_eq!(classic_flag(&state, Uuid::nil()).await, 0);
        assert_eq!(pref_count(&state).await, 1);

        // GET now returns the stored row; one activity row per PUT.
        let (status, fetched, _) = send(
            router.clone(),
            board_request(Method::GET, "/api/workspace-preferences/me", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{fetched}");
        assert_eq!(fetched["timeZone"], "UTC");
        let activity: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log \
             WHERE action = 'workspace_preferences.updated' \
               AND entity_type = 'user_preference' AND entity_id = ?",
        )
        .bind(&nil)
        .fetch_one(state.store.pool())
        .await
        .expect("activity count");
        assert_eq!(activity, 3);
    }

    #[tokio::test]
    async fn agent_forbidden_and_anonymous_unauthorized() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "AGT").await;
        let key = agent_key(&router, &cid).await;

        let (status, body, _) = send(
            router.clone(),
            agent_request(Method::GET, "/api/workspace-preferences/me", &key, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body, _) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &put_uri(&cid),
                &key,
                Some(json!({ "coordinatorWorkspaceEnabled": false })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, _, _) = send(
            router.clone(),
            anonymous_request(Method::GET, "/api/workspace-preferences/me"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // JSON body + content-type so the request reaches the
        // handler (an empty PUT would 415 at the extractor).
        let anon_put = Request::builder()
            .method(Method::PUT)
            .uri(put_uri(&cid))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "coordinatorWorkspaceEnabled": true }).to_string(),
            ))
            .expect("request");
        let (status, _, _) = send(router.clone(), anon_put).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn put_unknown_company_404_and_validation_400() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "VAL").await;

        for uri in [
            put_uri(&Uuid::new_v4().to_string()),
            "/api/companies/not-a-uuid/workspace-preferences/me".to_owned(),
        ] {
            let (status, body, _) = send(
                router.clone(),
                board_request(
                    Method::PUT,
                    &uri,
                    Some(json!({ "coordinatorWorkspaceEnabled": true })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        }

        let long_zone = "A".repeat(65);
        for body in [
            json!({}),
            json!({ "unknownField": true }),
            json!({ "coordinatorWorkspaceEnabled": "yes" }),
            json!({ "coordinatorWorkspaceEnabled": null }),
            json!({ "timeZone": "" }),
            json!({ "timeZone": "   " }),
            json!({ "timeZone": 42 }),
            json!({ "timeZone": long_zone }),
            json!({ "timeZone": "Not A Zone" }),
            json!({ "timeZone": "Europe//Berlin" }),
            json!({ "timeZone": "/Europe/Berlin" }),
            json!({ "timeZone": "a/b/c/d" }),
            json!([1, 2]),
            json!("nope"),
        ] {
            let (status, resp, _) = send(
                router.clone(),
                board_request(Method::PUT, &put_uri(&cid), Some(body.clone())),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {resp}");
            assert!(resp.get("error").is_some(), "{resp}");
        }

        // Valid zones: UTC, two-segment, three-segment, trimmed.
        for zone in ["UTC", "Europe/Berlin", "America/Argentina/Buenos_Aires"] {
            let (status, resp, _) = send(
                router.clone(),
                board_request(
                    Method::PUT,
                    &put_uri(&cid),
                    Some(json!({ "timeZone": zone })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{zone}: {resp}");
            assert_eq!(resp["timeZone"], zone);
        }
        let (status, resp, _) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &put_uri(&cid),
                Some(json!({ "timeZone": "  Europe/Paris  " })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["timeZone"], "Europe/Paris");
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only: false,
        }
    }

    async fn insert_membership(state: &AppState, cid: Uuid, user_id: Uuid, status: &str) {
        sqlx::query(
            "INSERT INTO company_memberships \
             (id, company_id, principal_type, principal_id, status, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(cid.to_string())
        .bind(user_id.to_string())
        .bind(status)
        .execute(state.store.pool())
        .await
        .expect("membership row");
    }

    async fn put_status(state: &AppState, actor: Actor, cid: Uuid) -> StatusCode {
        match set_preference(
            State(state.clone()),
            actor,
            Path(cid.to_string()),
            Json(json!({ "coordinatorWorkspaceEnabled": true })),
        )
        .await
        {
            Ok(response) => response.status(),
            Err(err) => err.status(),
        }
    }

    /// Contract 8.2 gate matrix exercised at the handler with
    /// fabricated actors: unknown company 404, scoped-key
    /// mismatch 404, non-member 403, inactive member 403 (store
    /// re-check beats a stale Actor membership list), active
    /// member / instance admin / scoped own-company / unscoped
    /// board key admitted.
    #[tokio::test]
    async fn put_gate_matrix_404_403_admissions() {
        let (_router, state) = local_router().await;
        let company_a = state
            .store
            .create_company("Alpha", "ALP")
            .await
            .expect("company a");
        let company_b = state
            .store
            .create_company("Beta", "BET")
            .await
            .expect("company b");

        let non_member = Uuid::new_v4();
        assert_eq!(
            put_status(&state, session_board(non_member, vec![]), company_a.id).await,
            StatusCode::FORBIDDEN,
            "non-member session"
        );

        let inactive = Uuid::new_v4();
        insert_membership(&state, company_a.id, inactive, "suspended").await;
        assert_eq!(
            put_status(
                &state,
                session_board(inactive, vec![company_a.id]),
                company_a.id
            )
            .await,
            StatusCode::FORBIDDEN,
            "inactive membership re-checked in store"
        );

        let active = Uuid::new_v4();
        insert_membership(&state, company_a.id, active, "active").await;
        assert_eq!(
            put_status(
                &state,
                session_board(active, vec![company_a.id]),
                company_a.id
            )
            .await,
            StatusCode::OK,
            "active member"
        );

        let mut admin = session_board(Uuid::new_v4(), vec![]);
        if let Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        assert_eq!(
            put_status(&state, admin, company_a.id).await,
            StatusCode::OK,
            "instance admin bypass"
        );

        let scoped_key = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::BoardKey,
            company_scope: Some(company_a.id),
            instance_admin: false,
            memberships: Vec::new(),
            read_only: false,
        };
        assert_eq!(
            put_status(&state, scoped_key.clone(), company_b.id).await,
            StatusCode::NOT_FOUND,
            "scoped key, other company"
        );
        assert_eq!(
            put_status(&state, scoped_key, company_a.id).await,
            StatusCode::OK,
            "scoped key, own company"
        );

        let unscoped_key = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::BoardKey,
            company_scope: None,
            instance_admin: false,
            memberships: Vec::new(),
            read_only: false,
        };
        assert_eq!(
            put_status(&state, unscoped_key, company_a.id).await,
            StatusCode::OK,
            "unscoped board key (require_company arm)"
        );
    }
}
