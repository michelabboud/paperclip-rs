//! Responsibilities core routes (Phase 10 contract section S1):
//! areas + responsibilities + links CRUD over migration 0023,
//! flag-gated FIRST on `experimental.enableResponsibilities`
//! (default false -> 404 `Responsibilities are not enabled`).
//!
//! Authz pins (S1.2): the owner is the board actor's user id
//! (LocalImplicit nil UUID string, deterministic recorded
//! divergence); board writes require row owner == actor else
//! 403 `Only the person who owns this responsibility can change
//! it`; a requested `ownerUserId` mismatch answers 404. An agent
//! reads and changes the dashboard of the person who directed its
//! run ([`dashboard_owner`]), and records the reading of a bar it
//! works under ([`load_to_report`]).
//!
//! What an agent changes is saved as a version (W4-22):
//! `routes_responsibility_versions`.
//!
//! `file`, `unfile`, `delegate` and `runs` are in
//! `routes_responsibility_work` (W4-30, W4-08), metrics and their
//! history in `routes_responsibility_metrics` (W4-35).
//!
//! Shapes (S1.3): rows are the store's camelCase rows with the
//! effective metric kind resolved plus additive `health` +
//! `attainment` (computed by the pure `responsibility_bars`
//! port) and `rollup`, how it stands with the work under it
//! (W4-32); list is `{ownerUserId, areas, responsibilities,
//! proposed, totals, loose}` with the upstream split
//! (non-proposed vs proposed); detail adds
//! `area:{id,title,status}|null`, `links` and that work, but no
//! skills or artifacts yet. Area rows drop `ownerUserId`
//! (upstream `toResponsibilityArea` parity).
//!
//! Data layer: L-DB pinned ops (contract S1.4). One direct pool
//! read locates an area by id (every pinned area op is
//! company-first and the PATCH/DELETE routes carry no company
//! segment), mirroring the workspace-preferences membership
//! re-check precedent; all writes go through the pinned ops.
//! Wiring (`pub mod`, `app()` merge, ROUTE_CATALOG) is INT's.

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::responsibility_metrics::ReadBy;
use paperclip_db::responsibility_rollup::Under;
use paperclip_db::responsibility_versions::{Change, NewArea};
use paperclip_db::workspace_repositories::LOCAL_BOARD;
use paperclip_db::{Store, StoreError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, EVERYBODY};
use crate::error::ApiError;
use crate::responsibility_bars as bars;
use crate::routes_privacy::note_change;
use crate::services::authorization::{
    agent_person, blank_hidden_references, names_readable_project, readable_projects,
    require_read_scope,
};
use crate::services::responsibility_rollup::{
    HEALTHS, LATELY_DAYS, project_json, rollup_json, routine_json, task_totals,
};
use crate::services::skill_access::assert_skill_visible;
use crate::services::trust_preset::agent_has_standard_trust;

const OWNER_WRITE_MESSAGE: &str = "Only the person who owns this responsibility can change it";
const MAX_LONG_TEXT_CHARS: usize = 10_000;
const MAX_TITLE_CHARS: usize = 200;
/// So many tasks are named in the detail.
const MOST_TASKS: usize = 200;
const MAX_METRIC_VALUE: f64 = 1e15;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/responsibility-areas",
            get(list_areas).post(create_area),
        )
        .route(
            "/api/responsibility-areas/{id}",
            axum::routing::patch(patch_area).delete(delete_area),
        )
        .route(
            "/api/companies/{cid}/responsibilities",
            get(list_responsibilities).post(create_responsibility),
        )
        .route(
            "/api/companies/{cid}/responsibility-links/lookup",
            get(lookup_responsibility_links),
        )
        .route(
            "/api/responsibilities/{id}",
            get(get_responsibility)
                .patch(patch_responsibility)
                .delete(delete_responsibility),
        )
        .route("/api/responsibilities/{id}/links", post(create_link))
        .route(
            "/api/responsibilities/{id}/links/{link_id}",
            axum::routing::delete(delete_link),
        )
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

fn fmt_now() -> String {
    paperclip_domain::now()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

// -- gates ---------------------------------------------------------------------

/// Flag check FIRST on every S1 route (contract section 2.3).
pub(crate) async fn assert_enabled(state: &AppState) -> Result<(), ApiError> {
    let settings = state.store.get_instance_settings().await?;
    let enabled = settings
        .get("experimental")
        .and_then(|e| e.get("enableResponsibilities"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if enabled {
        Ok(())
    } else {
        Err(ApiError::not_found("Responsibilities are not enabled"))
    }
}

fn board_user_id(actor: &Actor) -> Result<String, ApiError> {
    match actor {
        Actor::Board { user_id, .. } => Ok(user_id.to_string()),
        Actor::Agent { .. } => Err(ApiError::forbidden("board access required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

pub(crate) fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

fn parse_uuid(raw: &str, label: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found(format!("{label} not found")))
}

/// Whose dashboard this is about (TS `dashboardOwner`): the signed-in
/// person's own, or for an agent that of the person who directed its run. A run
/// that only works for somebody sees none.
pub(crate) async fn dashboard_owner(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    requested: Option<&str>,
) -> Result<String, ApiError> {
    let store = &state.store;
    let owner = match actor {
        Actor::Board { user_id, .. } => Some(user_id.to_string()),
        Actor::Agent {
            agent_id,
            responsible_user_id,
            run_id,
            ..
        } => {
            if !agent_has_standard_trust(store, company, *agent_id, *run_id).await? {
                return Err(ApiError::forbidden(
                    "Responsibilities are outside this agent's authorization boundary",
                ));
            }
            let person = agent_person(responsible_user_id);
            match (person, run_id) {
                // The local operator has no account that a run could name.
                (None, Some(run))
                    if state.config.is_local_trusted()
                        && responsible_user_id != EVERYBODY
                        && store
                            .run_directed_by(company, *agent_id, *run, LOCAL_BOARD)
                            .await? =>
                {
                    Some(Uuid::nil().to_string())
                }
                (Some(person), Some(run))
                    if store
                        .find_membership(company, "user", &person)
                        .await?
                        .is_some_and(|row| row["status"] == "active")
                        && store
                            .run_directed_by(company, *agent_id, *run, &person)
                            .await? =>
                {
                    Some(person)
                }
                _ => None,
            }
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    let owner = owner.ok_or_else(|| {
        ApiError::forbidden("A personal dashboard requires a user or a run directed by that user")
    })?;
    if requested.is_some_and(|requested| requested != owner) {
        return Err(ApiError::not_found("Dashboard item not found"));
    }
    Ok(owner)
}

fn query_bool(params: &HashMap<String, String>, key: &str) -> Result<bool, ApiError> {
    match params.get(key).map(String::as_str) {
        None | Some("false") | Some("0") => Ok(false),
        Some("true") | Some("1") => Ok(true),
        Some(_) => Err(ApiError::validation(format!(
            "query parameter {key} must be a boolean"
        ))),
    }
}

// -- row shaping -----------------------------------------------------------------

fn row_str(row: &Value, key: &str) -> Option<String> {
    bars::row_string(row, key).or_else(|| bars::row_string(row, &snake(key)))
}

fn snake(camel: &str) -> String {
    let mut out = String::new();
    for ch in camel.chars() {
        if ch.is_ascii_uppercase() {
            out.push('_');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn row_company_id(row: &Value) -> Option<Uuid> {
    row_str(row, "companyId").and_then(|s| Uuid::parse_str(&s).ok())
}

/// `toResponsibility` (svc:153-166) plus additive health and
/// attainment: effective metric kind resolved, metric numbers
/// coerced from numeric strings, direction/override keys stable.
fn responsibility_json(row: &Value) -> Value {
    let mut obj = match row.as_object() {
        Some(map) => map.clone(),
        None => return row.clone(),
    };
    let kind = bars::resolve_metric_kind(
        row_str(row, "metricKind").as_deref(),
        row_str(row, "metricUnit").as_deref(),
    );
    obj.insert("metricKind".to_owned(), json!(kind));
    for key in ["metricTarget", "metricLow", "metricHigh", "metricCurrent"] {
        if let Some(num) = bars::row_number(row, key) {
            obj.insert(key.to_owned(), json!(num));
        }
    }
    if !obj.contains_key("metricDirection") {
        obj.insert("metricDirection".to_owned(), Value::Null);
    }
    if !obj.contains_key("healthOverride") {
        obj.insert("healthOverride".to_owned(), Value::Null);
    }
    let attainment = bars::row_attainment(row);
    let health = bars::row_health(row);
    obj.insert(
        "attainment".to_owned(),
        attainment.map_or(Value::Null, |v| json!(v)),
    );
    obj.insert("health".to_owned(), json!(health));
    Value::Object(obj)
}

/// Upstream `toResponsibilityArea` omits the owner field.
fn area_json(row: &Value) -> Value {
    match row.as_object() {
        Some(map) => {
            let mut map = map.clone();
            map.remove("ownerUserId");
            map.remove("owner_user_id");
            Value::Object(map)
        }
        None => row.clone(),
    }
}

// -- body validation -------------------------------------------------------------

fn body_object(body: &Value) -> Result<&Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| ApiError::validation("request body must be a JSON object"))
}

fn reject_only_keys(body: &Value, allowed: &[&str]) -> Result<(), ApiError> {
    if let Some(object) = body.as_object() {
        for key in object.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(ApiError::validation(format!("unknown field: {key}")));
            }
        }
    }
    Ok(())
}

fn present(body: &Value, key: &str) -> bool {
    body.as_object().is_some_and(|o| o.contains_key(key))
}

fn trimmed_string(
    body: &Value,
    key: &str,
    required: bool,
    max_chars: usize,
) -> Result<Option<String>, ApiError> {
    match body.get(key) {
        None => {
            if required {
                Err(ApiError::validation(format!("field {key} is required")))
            } else {
                Ok(None)
            }
        }
        Some(Value::Null) => {
            if required {
                Err(ApiError::validation(format!(
                    "field {key} must be a string of 1 to {max_chars} characters"
                )))
            } else {
                Ok(None)
            }
        }
        Some(Value::String(raw)) => {
            let text = raw.trim();
            let len = text.chars().count();
            if required && len == 0 || len > max_chars {
                return Err(ApiError::validation(format!(
                    "field {key} must be a string of 1 to {max_chars} characters"
                )));
            }
            Ok(Some(text.to_owned()))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a string"
        ))),
    }
}

fn optional_long_text(
    body: &Value,
    key: &str,
    patch: &mut Map<String, Value>,
) -> Result<(), ApiError> {
    if present(body, key) {
        match trimmed_string(body, key, false, MAX_LONG_TEXT_CHARS)? {
            Some(text) => {
                patch.insert(key.to_owned(), json!(text));
            }
            None => {
                patch.insert(key.to_owned(), Value::Null);
            }
        }
    }
    Ok(())
}

fn metric_value(body: &Value, key: &str) -> Result<Option<f64>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(v) if v.is_finite() && v.abs() <= MAX_METRIC_VALUE => Ok(Some(v)),
            _ => Err(ApiError::validation(format!(
                "field {key} must be a finite number"
            ))),
        },
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a finite number"
        ))),
    }
}

fn metric_reading(body: &Value, key: &str) -> Result<Option<bars::Reading>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(bars::Reading::Bool(*b))),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(v) if v.is_finite() && v.abs() <= MAX_METRIC_VALUE => {
                Ok(Some(bars::Reading::Number(v)))
            }
            _ => Err(ApiError::validation(format!(
                "field {key} must be a finite number or boolean"
            ))),
        },
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a finite number or boolean"
        ))),
    }
}

fn optional_uuid(
    body: &Value,
    key: &str,
    patch: &mut Map<String, Value>,
) -> Result<Option<Uuid>, ApiError> {
    if !present(body, key) {
        return Ok(None);
    }
    match body.get(key) {
        None | Some(Value::Null) => {
            patch.insert(key.to_owned(), Value::Null);
            Ok(None)
        }
        Some(Value::String(raw)) => {
            let id = Uuid::parse_str(raw)
                .map_err(|_| ApiError::validation(format!("field {key} must be a UUID string")))?;
            patch.insert(key.to_owned(), json!(id.to_string()));
            Ok(Some(id))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a UUID string or null"
        ))),
    }
}

/// The title of an area to use or make, in place of the id of one.
fn area_title(body: &Value) -> Result<Option<String>, ApiError> {
    if !present(body, "areaTitle") {
        return Ok(None);
    }
    if present(body, "areaId") {
        return Err(ApiError::validation("Send areaId or areaTitle, not both"));
    }
    trimmed_string(body, "areaTitle", true, MAX_TITLE_CHARS)
}

fn optional_sort_order(body: &Value, patch: &mut Map<String, Value>) -> Result<(), ApiError> {
    if present(body, "sortOrder") {
        match body.get("sortOrder").and_then(Value::as_i64) {
            Some(v) if (-1_000_000..=1_000_000).contains(&v) => {
                patch.insert("sortOrder".to_owned(), json!(v));
            }
            _ => {
                return Err(ApiError::validation(
                    "field sortOrder must be an integer between -1000000 and 1000000",
                ));
            }
        }
    }
    Ok(())
}

fn opt_f64(value: Option<f64>) -> Value {
    value.map_or(Value::Null, |v| json!(v))
}

// -- area loaders ----------------------------------------------------------------

struct AreaRow {
    row: Value,
    company_id: Uuid,
    owner: String,
}

/// Locate an area by id (company-first pinned ops cannot), then
/// load the full row through the pinned company-scoped op.
/// Cross-company actors answer 404 via `require_company`.
async fn load_area_by_id(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
) -> Result<AreaRow, ApiError> {
    let area_id = parse_uuid(raw_id, "Area")?;
    let found =
        sqlx::query("SELECT company_id, owner_user_id FROM responsibility_areas WHERE id = ?")
            .bind(area_id.to_string())
            .fetch_optional(state.store.pool())
            .await
            .map_err(|e| ApiError::from(StoreError::Database(e)))?;
    let Some(found) = found else {
        return Err(ApiError::resource_not_found());
    };
    let company_id: String = sqlx::Row::try_get(&found, "company_id").unwrap_or_default();
    let owner: Option<String> = sqlx::Row::try_get(&found, "owner_user_id").unwrap_or_default();
    let (Ok(company_id), Some(owner)) = (
        Uuid::parse_str(&company_id),
        owner.filter(|o| !o.is_empty()),
    ) else {
        return Err(ApiError::resource_not_found());
    };
    actor.require_company(company_id)?;
    let row = state
        .store
        .get_responsibility_area_in_company(company_id, &owner, area_id)
        .await?
        .ok_or_else(ApiError::resource_not_found)?;
    Ok(AreaRow {
        row,
        company_id,
        owner,
    })
}

/// Who may change this dashboard: its owner, or an agent in a run that they
/// directed.
async fn require_writer(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    owner: &str,
) -> Result<(), ApiError> {
    if matches!(actor, Actor::Agent { .. }) {
        dashboard_owner(state, actor, company, Some(owner)).await?;
    } else if board_user_id(actor)? != owner {
        return Err(ApiError::forbidden(OWNER_WRITE_MESSAGE));
    }
    Ok(())
}

pub(crate) fn agent_of(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Agent { agent_id, .. } => Some(*agent_id),
        _ => None,
    }
}

/// An entry in the activity log. That of an agent names whom it works for.
pub(crate) async fn log_change(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    owner: &str,
    (action, on): (&str, (&str, Uuid)),
    mut details: Value,
) {
    if agent_of(actor).is_some() {
        details["onBehalfOfUserId"] = json!(owner);
    }
    note_change(state, actor, company, action, on, &details).await;
}

/// Tells an agent the version that holds its change, so that it can say how to
/// take it back.
pub(crate) fn with_version(mut answer: Response, saved: Option<Uuid>, owner: &str) -> Response {
    let said = |text: &str| axum::http::HeaderValue::from_str(text).ok();
    if let (Some(version), Some(owner)) = (saved.and_then(|id| said(&id.to_string())), said(owner))
    {
        let headers = answer.headers_mut();
        headers.insert("x-paperclip-dashboard-version", version);
        headers.insert("x-paperclip-dashboard-owner", owner);
    }
    answer
}

pub(crate) fn id_of(row: &Value) -> Result<Uuid, ApiError> {
    let id = row["id"].as_str().and_then(|id| Uuid::parse_str(id).ok());
    id.ok_or_else(|| ApiError::internal("row without an id"))
}

/// Nothing brings back what an agent deletes, so it does that only when the
/// owner accepted the card on which it asked, at `since` or later. Returns the
/// card.
async fn assert_confirmed(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    owner: &str,
    params: &HashMap<String, String>,
    (key, since): (&str, &str),
) -> Result<Option<Uuid>, ApiError> {
    let Some(agent) = agent_of(actor) else {
        return Ok(None);
    };
    let card = params.get("confirmationId");
    let card = card.and_then(|id| Uuid::parse_str(id).ok());
    let by = match card {
        Some(card) => {
            let store = &state.store;
            store
                .deletion_confirmed_by(company, agent, card, (key, since))
                .await?
        }
        None => None,
    };
    let is_local = owner == Uuid::nil().to_string();
    let is_owner = by.is_some_and(|by| by == owner || (is_local && by == LOCAL_BOARD));
    let is_member = is_local
        || state
            .store
            .find_membership(company, "user", owner)
            .await?
            .is_some_and(|row| row["status"] == "active");
    if is_owner && is_member {
        return Ok(card);
    }
    Err(ApiError::detailed(
        StatusCode::FORBIDDEN,
        "A permanent delete needs the person's confirmation: post a confirmation card, then delete with its id after they accept it",
        "responsibility_delete_confirmation_required",
        json!({ "confirmationKey": key }),
    ))
}

/// The area with this title, made when there is none, and whether it is new.
async fn area_called(change: &mut Change, title: &str) -> Result<(Uuid, Option<Value>), ApiError> {
    let new = NewArea {
        title,
        description: None,
        sort_order: 0,
        status: "active",
        source: "manual",
        by_agent: change.agent(),
    };
    let (area, is_new) = change.create_area(&new).await?;
    Ok((id_of(&area)?, is_new.then_some(area)))
}

async fn log_area_made(state: &AppState, actor: &Actor, company: Uuid, owner: &str, area: &Value) {
    let Ok(id) = id_of(area) else {
        return;
    };
    let details =
        json!({ "title": area["title"], "status": area["status"], "source": area["source"] });
    let what = ("responsibility_area.created", ("responsibility_area", id));
    log_change(state, actor, company, owner, what, details).await;
}

// -- area handlers ---------------------------------------------------------------

async fn list_areas(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let owner = dashboard_owner(
        &state,
        &actor,
        company_id,
        params.get("ownerUserId").map(String::as_str),
    )
    .await?;
    let include_archived = query_bool(&params, "includeArchived")?;
    let rows = state
        .store
        .list_responsibility_areas(company_id, &owner, include_archived)
        .await?;
    json_response(
        StatusCode::OK,
        Value::Array(rows.iter().map(area_json).collect()),
    )
}

const AREA_CREATE_KEYS: [&str; 5] = ["title", "description", "sortOrder", "status", "source"];

pub(crate) async fn create_area(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let owner = dashboard_owner(&state, &actor, company_id, None).await?;
    body_object(&body)?;
    reject_only_keys(&body, &AREA_CREATE_KEYS)?;
    let title =
        trimmed_string(&body, "title", true, MAX_TITLE_CHARS)?.expect("required title validated");
    let mut patch = Map::new();
    optional_long_text(&body, "description", &mut patch)?;
    optional_sort_order(&body, &mut patch)?;
    let status = match body.get("status") {
        None => "active",
        Some(Value::String(s)) if s == "proposed" || s == "active" => {
            if s == "proposed" {
                "proposed"
            } else {
                "active"
            }
        }
        _ => {
            return Err(ApiError::validation(
                "field status must be one of proposed, active",
            ));
        }
    };
    let source = match body.get("source") {
        None => "manual",
        Some(Value::String(s)) if s == "manual" || s == "onboarding" => {
            if s == "manual" {
                "manual"
            } else {
                "onboarding"
            }
        }
        _ => {
            return Err(ApiError::validation(
                "field source must be one of manual, onboarding",
            ));
        }
    };
    let description = patch
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let sort_order = patch.get("sortOrder").and_then(Value::as_i64).unwrap_or(0);
    let agent = agent_of(&actor);
    let store = &state.store;
    let mut change = store
        .change_dashboard(company_id, &owner, agent, &[])
        .await?;
    let new = NewArea {
        title: &title,
        description: description.as_deref(),
        sort_order,
        status,
        source,
        by_agent: agent,
    };
    let (area, created) = change.create_area(&new).await?;
    let saved = change.keep().await?;
    if created {
        log_area_made(&state, &actor, company_id, &owner, &area).await;
    }
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let answer = json_response(status, area_json(&area))?;
    Ok(with_version(answer, saved, &owner))
}

const AREA_UPDATE_KEYS: [&str; 4] = ["title", "description", "sortOrder", "status"];

fn parse_area_patch(body: &Value) -> Result<Value, ApiError> {
    body_object(body)?;
    reject_only_keys(body, &AREA_UPDATE_KEYS)?;
    let mut patch = Map::new();
    if present(body, "title") {
        let title = trimmed_string(body, "title", true, MAX_TITLE_CHARS)?
            .expect("required title validated");
        patch.insert("title".to_owned(), json!(title));
    }
    optional_long_text(body, "description", &mut patch)?;
    optional_sort_order(body, &mut patch)?;
    if present(body, "status") {
        match body.get("status") {
            Some(Value::String(s)) if ["proposed", "active", "archived"].contains(&s.as_str()) => {
                patch.insert("status".to_owned(), json!(s));
            }
            _ => {
                return Err(ApiError::validation(
                    "field status must be one of proposed, active, archived",
                ));
            }
        }
    }
    Ok(Value::Object(patch))
}

async fn patch_area(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let patch = parse_area_patch(&body)?;
    let loaded = load_area_by_id(&state, &actor, &id).await?;
    require_writer(&state, &actor, loaded.company_id, &loaded.owner).await?;
    let from_status = row_str(&loaded.row, "status");
    let from_title = row_str(&loaded.row, "title");
    let (company_id, owner) = (loaded.company_id, &loaded.owner);
    let area_id = parse_uuid(&id, "Area")?;
    let agent = agent_of(&actor);
    let mut change = state
        .store
        .change_dashboard(company_id, owner, agent, &[area_id])
        .await?;
    let updated = change.update_area(area_id, &patch).await?;
    let saved = change.keep().await?;
    let mut details = json!({
        "fields": patch.as_object().map(|o| Value::Array(o.keys().map(|k| json!(k)).collect())).unwrap_or(Value::Null),
    });
    if let Some(obj) = details.as_object_mut() {
        if present(&patch, "status") {
            obj.insert("fromStatus".to_owned(), json!(from_status));
            obj.insert(
                "toStatus".to_owned(),
                updated.get("status").cloned().unwrap_or(Value::Null),
            );
        }
        if present(&patch, "title") {
            obj.insert("fromTitle".to_owned(), json!(from_title));
            obj.insert(
                "toTitle".to_owned(),
                updated.get("title").cloned().unwrap_or(Value::Null),
            );
        }
    }
    let what = (
        "responsibility_area.updated",
        ("responsibility_area", area_id),
    );
    log_change(&state, &actor, company_id, owner, what, details).await;
    let answer = json_response(StatusCode::OK, area_json(&updated))?;
    Ok(with_version(answer, saved, owner))
}

pub(crate) async fn delete_area(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let move_to = match params.get("moveResponsibilitiesTo") {
        None => None,
        Some(raw) => Some(Uuid::parse_str(raw).map_err(|_| {
            ApiError::validation("query parameter moveResponsibilitiesTo must be a UUID")
        })?),
    };
    let loaded = load_area_by_id(&state, &actor, &id).await?;
    require_writer(&state, &actor, loaded.company_id, &loaded.owner).await?;
    let area_id = parse_uuid(&id, "Area")?;
    let (company_id, owner) = (loaded.company_id, &loaded.owner);
    // An area that is put back has a new id, so a card works once.
    let key = format!("responsibility-area-delete:{area_id}");
    let card = assert_confirmed(&state, &actor, company_id, owner, &params, (&key, "")).await?;
    let mut touched = vec![area_id];
    touched.extend(move_to);
    let mut change = state
        .store
        .change_dashboard(company_id, owner, agent_of(&actor), &touched)
        .await?;
    let removed = change
        .remove_area(area_id, move_to)
        .await?
        .ok_or_else(|| ApiError::not_found("Area not found"))?;
    let saved = change.keep().await?;
    // The store returns the deleted area; normalize the moved
    // count key to the contract shape when the store reports it
    // under the upstream service name.
    let mut removed = removed;
    if let Some(obj) = removed.as_object_mut()
        && !obj.contains_key("movedResponsibilities")
        && let Some(moved) = obj.remove("moved")
    {
        obj.insert("movedResponsibilities".to_owned(), moved);
    }
    let mut details = json!({
        "title": row_str(&loaded.row, "title"),
    });
    if let Some(obj) = details.as_object_mut()
        && let Some(target) = move_to
    {
        obj.insert(
            "movedResponsibilitiesTo".to_owned(),
            json!(target.to_string()),
        );
        obj.insert(
            "moved".to_owned(),
            removed
                .get("movedResponsibilities")
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    if let Some(card) = card {
        details["confirmationInteractionId"] = json!(card);
    }
    let what = (
        "responsibility_area.deleted",
        ("responsibility_area", area_id),
    );
    log_change(&state, &actor, company_id, owner, what, details).await;
    let answer = json_response(StatusCode::OK, area_json(&removed))?;
    Ok(with_version(answer, saved, owner))
}

// -- responsibility loaders -------------------------------------------------------

pub(crate) struct LoadedResponsibility {
    pub(crate) row: Value,
    pub(crate) company_id: Uuid,
    pub(crate) owner: String,
    /// Whether this caller may see the dashboard. Who only reports may not.
    pub(crate) is_seen: bool,
}

pub(crate) async fn load_responsibility(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
    write: bool,
) -> Result<LoadedResponsibility, ApiError> {
    let id = parse_uuid(raw_id, "Responsibility")?;
    let row = state.store.get_responsibility(id).await?;
    let company_id = row_company_id(&row)
        .ok_or_else(|| ApiError::internal("responsibility row missing company"))?;
    actor.require_company(company_id)?;
    let owner = row_str(&row, "ownerUserId")
        .ok_or_else(|| ApiError::internal("responsibility row missing owner"))?;
    match actor {
        Actor::Board { user_id, .. } => {
            let own = user_id.to_string();
            if write && own != owner {
                return Err(ApiError::forbidden(OWNER_WRITE_MESSAGE));
            }
            if !write && own != owner {
                return Err(ApiError::resource_not_found());
            }
        }
        _ => {
            dashboard_owner(state, actor, company_id, Some(&owner)).await?;
        }
    }
    Ok(LoadedResponsibility {
        row,
        company_id,
        owner,
        is_seen: true,
    })
}

/// Load it for an agent that writes about it, and why it may not see the
/// dashboard, if so. In a run that works for somebody else, it needs what it
/// needs to see that.
pub(crate) async fn load_as_reporter(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
) -> Result<(LoadedResponsibility, Option<ApiError>), ApiError> {
    let Actor::Agent {
        agent_id,
        responsible_user_id,
        run_id,
        ..
    } = actor
    else {
        return Err(ApiError::forbidden("agent access required"));
    };
    let id = parse_uuid(raw_id, "Responsibility")?;
    let store = &state.store;
    let row = store.get_responsibility(id).await?;
    let company_id = row_company_id(&row)
        .ok_or_else(|| ApiError::internal("responsibility row missing company"))?;
    actor.require_company(company_id)?;
    let owner = row_str(&row, "ownerUserId")
        .ok_or_else(|| ApiError::internal("responsibility row missing owner"))?;
    let person = match agent_person(responsible_user_id) {
        None if responsible_user_id == LOCAL_BOARD => Some(Uuid::nil().to_string()),
        person => person,
    };
    let sees = dashboard_owner(state, actor, company_id, Some(&owner)).await;
    let refusal = sees.err();
    let is_for_another = person.is_some_and(|person| person != owner);
    if is_for_another && let Some(refusal) = refusal {
        return Err(refusal);
    }
    if !agent_has_standard_trust(store, company_id, *agent_id, *run_id).await? {
        return Err(ApiError::forbidden(
            "Responsibilities are outside this agent's authorization boundary",
        ));
    }
    let loaded = LoadedResponsibility {
        row,
        company_id,
        owner,
        is_seen: refusal.is_none(),
    };
    Ok((loaded, refusal))
}

/// Load it for a reading: for its owner, or for an agent that works under it.
/// The older way (`by_patch`) asks nothing more of an agent that can see the
/// dashboard, and that of all others until it is active.
pub(crate) async fn load_to_report(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
    by_patch: bool,
) -> Result<LoadedResponsibility, ApiError> {
    let Some(agent) = agent_of(actor) else {
        return load_responsibility(state, actor, raw_id, false).await;
    };
    let (loaded, refusal) = load_as_reporter(state, actor, raw_id).await?;
    let is_active = loaded.row["status"] == "active";
    match refusal {
        None if by_patch => return Ok(loaded),
        Some(refusal) if by_patch && !is_active => return Err(refusal),
        _ => {}
    }
    if !is_active {
        return Err(ApiError::forbidden(
            "An agent records readings only on an active responsibility",
        ));
    }
    let id = parse_uuid(raw_id, "Responsibility")?;
    let runs_it = loaded.row["runByAgentId"] == json!(agent);
    let scope = require_read_scope(actor)?;
    if !runs_it
        && !state
            .store
            .agent_works_under(loaded.company_id, id, agent, &scope)
            .await?
    {
        return Err(ApiError::forbidden(
            "Only the agent that runs this responsibility, or an agent assigned a task or routine under it, can record its readings",
        ));
    }
    Ok(loaded)
}

async fn assert_area_usable(
    state: &AppState,
    company_id: Uuid,
    owner: &str,
    area_id: Uuid,
) -> Result<(), ApiError> {
    let area = state
        .store
        .get_responsibility_area_in_company(company_id, owner, area_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Area not found"))?;
    if row_str(&area, "status").as_deref() == Some("archived") {
        return Err(ApiError::validation(
            "That area is archived; restore it or choose another area",
        ));
    }
    Ok(())
}

async fn assert_agent_in_company(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
) -> Result<(), ApiError> {
    let agent = state
        .store
        .get_agent(agent_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::not_found("Agent not found"),
            other => ApiError::from(other),
        })?;
    if agent.company_id != company_id {
        return Err(ApiError::not_found("Agent not found"));
    }
    Ok(())
}

/// The area of an active responsibility, when it was only proposed until now.
async fn activated_area(change: &mut Change, row: &Value) -> Result<Option<Value>, ApiError> {
    let area = row["areaId"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok());
    match area {
        Some(area) if row["status"] == "active" => Ok(change.activate_area(area).await?),
        _ => Ok(None),
    }
}

async fn log_area_activated(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    owner: &str,
    (area, responsibility): (&Value, &Value),
) {
    let Ok(id) = id_of(area) else {
        return;
    };
    let details = json!({ "title": area["title"], "responsibilityId": responsibility["id"] });
    let what = ("responsibility_area.activated", ("responsibility_area", id));
    log_change(state, actor, company, owner, what, details).await;
}

// -- responsibility body parsing ---------------------------------------------------

const CREATE_KEYS: [&str; 19] = [
    "title",
    "description",
    "standard",
    "metricKind",
    "metricName",
    "metricUnit",
    "metricDirection",
    "metricTarget",
    "metricLow",
    "metricHigh",
    "metricCurrent",
    "areaId",
    "areaTitle",
    "runByAgentId",
    "evidence",
    "ownerUserId",
    "status",
    "source",
    "sortOrder",
];

const CREATE_METRIC_KEYS: [&str; 8] = [
    "metricKind",
    "metricName",
    "metricUnit",
    "metricDirection",
    "metricTarget",
    "metricLow",
    "metricHigh",
    "metricCurrent",
];

struct ParsedCreate {
    input: Value,
    owner_requested: Option<String>,
    area_id: Option<Uuid>,
    area_title: Option<String>,
    run_by_agent_id: Option<Uuid>,
}

fn parse_create_body(body: &Value) -> Result<ParsedCreate, ApiError> {
    body_object(body)?;
    reject_only_keys(body, &CREATE_KEYS)?;
    let title =
        trimmed_string(body, "title", true, MAX_TITLE_CHARS)?.expect("required title validated");
    let mut scratch = Map::new();
    optional_long_text(body, "description", &mut scratch)?;
    optional_long_text(body, "standard", &mut scratch)?;
    optional_long_text(body, "evidence", &mut scratch)?;
    let description = scratch
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // svc create: standard trims to null when empty.
    let standard = scratch
        .get("standard")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|s| !s.is_empty());
    let evidence = scratch
        .get("evidence")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let metric_kind = if present(body, "metricKind") {
        match body.get("metricKind") {
            Some(Value::String(s)) if bars::is_metric_kind(Some(s)) => Some(s.clone()),
            _ => {
                return Err(ApiError::validation(
                    "field metricKind must be one of volume, percentage, yes_no, range",
                ));
            }
        }
    } else {
        None
    };
    let metric_name = if present(body, "metricName") {
        Some(
            trimmed_string(body, "metricName", true, MAX_TITLE_CHARS)?
                .expect("required metricName validated"),
        )
    } else {
        None
    };
    let metric_unit =
        if present(body, "metricUnit") && !body.get("metricUnit").is_some_and(Value::is_null) {
            trimmed_string(body, "metricUnit", true, 40).expect("required metricUnit validated")
        } else {
            None
        };
    let metric_direction = if present(body, "metricDirection") {
        match body.get("metricDirection") {
            Some(Value::String(s)) if s == "at_least" || s == "at_most" => Some(s.clone()),
            _ => {
                return Err(ApiError::validation(
                    "field metricDirection must be one of at_least, at_most",
                ));
            }
        }
    } else {
        None
    };
    let metric_target = metric_value(body, "metricTarget")?;
    let metric_low = metric_value(body, "metricLow")?;
    let metric_high = metric_value(body, "metricHigh")?;
    let metric_current = metric_reading(body, "metricCurrent")?;

    // Whole-bar refine (validators:91-104): any metric input
    // makes the sentence, the metric name and the template
    // inputs required.
    let measured = CREATE_METRIC_KEYS
        .iter()
        .any(|k| present(body, k) && !body.get(*k).is_some_and(Value::is_null));
    if measured {
        let mut issues: Vec<String> = Vec::new();
        if standard.as_deref().is_none_or(|s| s.trim().is_empty()) {
            issues.push(
                "A responsibility with a metric needs its bar as a sentence (standard)".to_owned(),
            );
        }
        if metric_name.as_deref().is_none_or(|s| s.trim().is_empty()) {
            issues.push(
                "A responsibility with a metric needs what is measured (metricName)".to_owned(),
            );
        }
        let kind = metric_kind
            .clone()
            .unwrap_or_else(|| bars::resolve_metric_kind(None, metric_unit.as_deref()).to_owned());
        let bar_input = bars::BarInput {
            metric_kind: kind,
            metric_unit: metric_unit.clone(),
            metric_direction: metric_direction.clone(),
            metric_target,
            metric_low,
            metric_high,
            metric_current,
        };
        for issue in bars::bar_issues(&bar_input, true) {
            issues.push(issue.message);
        }
        if !issues.is_empty() {
            return Err(ApiError::validation(issues.join("; ")));
        }
    }

    let mut uuids = Map::new();
    let area_id = optional_uuid(body, "areaId", &mut uuids)?;
    let area_title = area_title(body)?;
    let run_by_agent_id = optional_uuid(body, "runByAgentId", &mut uuids)?;
    let owner_requested = if present(body, "ownerUserId") {
        Some(
            trimmed_string(body, "ownerUserId", true, MAX_LONG_TEXT_CHARS)?
                .expect("required ownerUserId validated"),
        )
    } else {
        None
    };
    let status = if present(body, "status") {
        match body.get("status") {
            Some(Value::String(s))
                if ["proposed", "active", "let_go", "dismissed"].contains(&s.as_str()) =>
            {
                s.clone()
            }
            _ => {
                return Err(ApiError::validation(
                    "field status must be one of proposed, active, let_go, dismissed",
                ));
            }
        }
    } else {
        "active".to_owned()
    };
    let source = if present(body, "source") {
        match body.get("source") {
            Some(Value::String(s)) if s == "manual" || s == "onboarding" => s.clone(),
            _ => {
                return Err(ApiError::validation(
                    "field source must be one of manual, onboarding",
                ));
            }
        }
    } else {
        "manual".to_owned()
    };
    let mut sort_patch = Map::new();
    optional_sort_order(body, &mut sort_patch)?;

    // svc create common values: no metric name -> every metric
    // column null; with a bar -> normalized template inputs.
    let bar = metric_name.as_ref().map(|name| {
        bars::normalize_bar(&bars::NormalizedBarInput {
            standard: standard.clone().unwrap_or_default(),
            metric_kind: metric_kind.clone().unwrap_or_else(|| {
                bars::resolve_metric_kind(None, metric_unit.as_deref()).to_owned()
            }),
            metric_name: name.clone(),
            metric_unit: metric_unit.clone(),
            metric_direction: metric_direction.clone(),
            metric_target,
            metric_low,
            metric_high,
        })
    });
    let reading = bars::normalize_reading(metric_current);
    let input = json!({
        "title": title,
        "description": description,
        "standard": standard,
        "metricKind": bar.as_ref().map(|b| Value::String(b.metric_kind.clone())),
        "metricName": bar.as_ref().map(|b| Value::String(b.metric_name.clone())),
        "metricUnit": bar.as_ref().and_then(|b| b.metric_unit.clone()).map(Value::String),
        "metricDirection": bar.as_ref().and_then(|b| b.metric_direction.clone()).map(Value::String),
        "metricTarget": bar.as_ref().and_then(|b| b.metric_target).map(|v| json!(v)),
        "metricLow": bar.as_ref().and_then(|b| b.metric_low).map(|v| json!(v)),
        "metricHigh": bar.as_ref().and_then(|b| b.metric_high).map(|v| json!(v)),
        "metricCurrent": if bar.is_some() { reading.map(|v| json!(v)) } else { None },
        "areaId": uuids.get("areaId").cloned().unwrap_or(Value::Null),
        "runByAgentId": uuids.get("runByAgentId").cloned().unwrap_or(Value::Null),
        "evidence": evidence,
        "status": status,
        "source": source,
        "sortOrder": sort_patch.get("sortOrder").cloned().unwrap_or(Value::Null),
    });
    Ok(ParsedCreate {
        input,
        owner_requested,
        area_id,
        area_title,
        run_by_agent_id,
    })
}

const UPDATE_KEYS: [&str; 19] = [
    "title",
    "description",
    "standard",
    "metricName",
    "metricKind",
    "metricTarget",
    "metricLow",
    "metricHigh",
    "metricCurrent",
    "metricUnit",
    "metricDirection",
    "areaId",
    "areaTitle",
    "runByAgentId",
    "evidence",
    "sortOrder",
    "healthOverride",
    "healthNote",
    "status",
];

fn parse_update_patch(body: &Value) -> Result<Value, ApiError> {
    body_object(body)?;
    reject_only_keys(body, &UPDATE_KEYS)?;
    let mut patch = Map::new();
    if let Some(title) = area_title(body)? {
        patch.insert("areaTitle".to_owned(), json!(title));
    }
    if present(body, "title") {
        let title = trimmed_string(body, "title", true, MAX_TITLE_CHARS)?
            .expect("required title validated");
        patch.insert("title".to_owned(), json!(title));
    }
    for key in ["description", "standard", "evidence", "healthNote"] {
        optional_long_text(body, key, &mut patch)?;
    }
    if present(body, "metricName") {
        if body.get("metricName").is_some_and(Value::is_null) {
            patch.insert("metricName".to_owned(), Value::Null);
        } else {
            let name = trimmed_string(body, "metricName", true, MAX_TITLE_CHARS)?
                .expect("required metricName validated");
            patch.insert("metricName".to_owned(), json!(name));
        }
    }
    if present(body, "metricKind") {
        match body.get("metricKind") {
            Some(Value::String(s)) if bars::is_metric_kind(Some(s)) => {
                patch.insert("metricKind".to_owned(), json!(s));
            }
            _ => {
                return Err(ApiError::validation(
                    "field metricKind must be one of volume, percentage, yes_no, range",
                ));
            }
        }
    }
    for key in ["metricTarget", "metricLow", "metricHigh"] {
        if present(body, key) {
            let value = metric_value(body, key)?;
            patch.insert(key.to_owned(), opt_f64(value));
        }
    }
    if present(body, "metricCurrent") {
        metric_reading(body, "metricCurrent")?;
        patch.insert(
            "metricCurrent".to_owned(),
            body.get("metricCurrent").cloned().unwrap_or(Value::Null),
        );
    }
    if present(body, "metricUnit") {
        if body.get("metricUnit").is_some_and(Value::is_null) {
            patch.insert("metricUnit".to_owned(), Value::Null);
        } else {
            let unit = trimmed_string(body, "metricUnit", true, 40)
                .expect("required metricUnit validated");
            patch.insert("metricUnit".to_owned(), json!(unit));
        }
    }
    if present(body, "metricDirection") {
        match body.get("metricDirection") {
            Some(Value::Null) => {
                patch.insert("metricDirection".to_owned(), Value::Null);
            }
            Some(Value::String(s)) if s == "at_least" || s == "at_most" => {
                patch.insert("metricDirection".to_owned(), json!(s));
            }
            _ => {
                return Err(ApiError::validation(
                    "field metricDirection must be one of at_least, at_most",
                ));
            }
        }
    }
    optional_uuid(body, "areaId", &mut patch)?;
    optional_uuid(body, "runByAgentId", &mut patch)?;
    optional_sort_order(body, &mut patch)?;
    if present(body, "healthOverride") {
        match body.get("healthOverride") {
            Some(Value::Null) => {
                patch.insert("healthOverride".to_owned(), Value::Null);
            }
            Some(Value::String(s)) if ["behind", "at_risk", "on_track"].contains(&s.as_str()) => {
                patch.insert("healthOverride".to_owned(), json!(s));
            }
            _ => {
                return Err(ApiError::validation(
                    "field healthOverride must be one of behind, at_risk, on_track",
                ));
            }
        }
    }
    if present(body, "status") {
        match body.get("status") {
            Some(Value::String(s))
                if ["proposed", "active", "let_go", "dismissed"].contains(&s.as_str()) =>
            {
                patch.insert("status".to_owned(), json!(s));
            }
            _ => {
                return Err(ApiError::validation(
                    "field status must be one of proposed, active, let_go, dismissed",
                ));
            }
        }
    }
    Ok(Value::Object(patch))
}

/// Whether the body says what the bar reads, and nothing else.
fn is_reading(body: &Value) -> bool {
    let fields = body.as_object();
    fields.is_some_and(|fields| fields.len() == 1 && fields.contains_key("metricCurrent"))
}

/// Whether the skill is there and this person may see it.
pub(crate) async fn assert_sees_skill(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    skill: Uuid,
) -> Result<(), ApiError> {
    let found = state.store.get_company_skill(company, skill).await;
    let skill = found.map_err(|err| match err {
        StoreError::NotFound(_) => ApiError::not_found("Skill not found"),
        other => ApiError::from(other),
    })?;
    assert_skill_visible(&state.store, Some(actor), company, &skill).await
}

/// Whether the caller may read a link's target. Skills and routines are
/// the company's own.
async fn target_readable(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    column: &str,
    id: Uuid,
) -> Result<bool, ApiError> {
    let scope = require_read_scope(actor)?;
    Ok(match column {
        "project_id" => state.store.project_readable(company_id, &scope, id).await?,
        "issue_id" => !state
            .store
            .readable_issue_ids(company_id, &scope, &BTreeSet::from([id]))
            .await?
            .is_empty(),
        _ => true,
    })
}

/// The links whose task or project the caller may read (D75).
async fn readable_links(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    responsibility_id: Uuid,
) -> Result<Vec<Value>, ApiError> {
    let mut links = state
        .store
        .list_responsibility_links(responsibility_id)
        .await?;
    let named = |links: &[Value]| -> Vec<bool> {
        links
            .iter()
            .map(|link| !link["issueId"].is_null() || !link["projectId"].is_null())
            .collect()
    };
    let before = named(&links);
    blank_hidden_references(
        &state.store,
        actor,
        company_id,
        &mut links,
        &["issueId"],
        &["projectId"],
    )
    .await?;
    let after = named(&links);
    let mut kept = before.into_iter().zip(after);
    links.retain(|_| kept.next().is_some_and(|(before, after)| before == after));
    Ok(links)
}

// -- responsibility handlers -------------------------------------------------------

async fn list_responsibilities(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let owner = dashboard_owner(
        &state,
        &actor,
        company_id,
        params.get("ownerUserId").map(String::as_str),
    )
    .await?;
    let include_let_go = query_bool(&params, "includeLetGo")?;
    let rows = state
        .store
        .list_responsibilities(company_id, &owner, include_let_go)
        .await?;
    let overview = overview_of(&state, &actor, (company_id, &owner), &rows).await?;
    json_response(StatusCode::OK, overview)
}

/// What a person is responsible for, how it stands, and the work that is
/// under none of it, as this caller may see it.
pub(crate) async fn overview_of(
    state: &AppState,
    actor: &Actor,
    (company, owner): (Uuid, &str),
    rows: &[Value],
) -> Result<Value, ApiError> {
    let (store, scope) = (&state.store, require_read_scope(actor)?);
    let all = with_rollups(store, company, rows, &scope).await?;
    let mut by_health = no_healths();
    let mut in_areas: HashMap<&str, (i64, Value)> = HashMap::new();
    let mut active = Vec::new();
    for row in all.iter().filter(|row| row["status"] == "active") {
        active.push(id_of(row)?);
        let health = row["rollup"]["health"].as_str().unwrap_or_default();
        count_health(&mut by_health, health);
        if let Some(area) = row["areaId"].as_str() {
            let found = in_areas.entry(area).or_insert_with(|| (0, no_healths()));
            found.0 += 1;
            count_health(&mut found.1, health);
        }
    }
    let today = paperclip_db::fmt_time(paperclip_domain::now());
    let under = store.totals_under(company, &active, &today[..10], &scope);
    let under = under.await?;
    let mut totals = json!({
        "byHealth": by_health,
        "projects": under.projects,
        "lateProjects": under.late_projects,
    });
    for (name, count) in task_totals(&under.tasks) {
        totals[name] = json!(count);
    }
    let mut loose = store.loose_work(company, owner, &scope).await?;
    if let Some(tasks) = loose["tasks"].as_array_mut() {
        blank_hidden_references(store, actor, company, tasks, &[], &["projectId"]).await?;
    }
    // An area that is not active is shown for what is filed there.
    let areas = store
        .list_responsibility_areas(company, owner, true)
        .await?;
    let is_shown = |area: &&Value| {
        area["status"] == "active" || all.iter().any(|row| row["areaId"] == area["id"])
    };
    let areas = areas.iter().filter(is_shown).map(|area| {
        let id = area["id"].as_str().unwrap_or_default();
        let (count, healths) = in_areas.remove(id).unwrap_or_else(|| (0, no_healths()));
        let mut area = area_json(area);
        area["activeResponsibilities"] = json!(count);
        area["byHealth"] = healths;
        area
    });
    let areas: Vec<_> = areas.collect();
    let (proposed, others): (Vec<_>, Vec<_>) =
        all.iter().partition(|row| row["status"] == "proposed");
    Ok(json!({
        "ownerUserId": owner,
        "areas": areas,
        "responsibilities": others,
        "proposed": proposed,
        "totals": totals,
        "loose": loose,
    }))
}

fn no_healths() -> Value {
    HEALTHS
        .iter()
        .map(|name| ((*name).to_owned(), json!(0)))
        .collect()
}

fn count_health(counts: &mut Value, health: &str) {
    counts[health] = json!(counts[health].as_i64().unwrap_or_default() + 1);
}

/// The work under these, as somebody may see it.
async fn work_of(
    store: &Store,
    company: Uuid,
    ids: &[Uuid],
    scope: &ReadScope,
) -> Result<HashMap<String, Under>, ApiError> {
    let since = paperclip_domain::now() - time::Duration::days(LATELY_DAYS);
    let since = paperclip_db::fmt_time(since);
    Ok(store.work_under(company, ids, &since, scope).await?)
}

/// These rows as they are shown, each with how it stands.
async fn with_rollups(
    store: &Store,
    company: Uuid,
    rows: &[Value],
    scope: &ReadScope,
) -> Result<Vec<Value>, ApiError> {
    let ids = rows.iter().map(id_of).collect::<Result<Vec<_>, _>>()?;
    let under = work_of(store, company, &ids, scope).await?;
    let (now, nothing) = (paperclip_domain::now(), Under::default());
    let shown = rows.iter().zip(ids).map(|(row, id)| {
        let under = under.get(&id.to_string()).unwrap_or(&nothing);
        let mut shown = responsibility_json(row);
        shown["rollup"] = rollup_json(row, under, now);
        shown
    });
    Ok(shown.collect())
}

/// One that was made or changed, as it is shown.
async fn with_rollup(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    row: &Value,
) -> Result<Value, ApiError> {
    let (scope, rows) = (require_read_scope(actor)?, std::slice::from_ref(row));
    let mut shown = with_rollups(&state.store, company, rows, &scope).await?;
    Ok(shown.swap_remove(0))
}

pub(crate) async fn create_responsibility(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let agent = agent_of(&actor);
    if agent.is_some() {
        // Before it learns what is wrong with its request.
        dashboard_owner(&state, &actor, company_id, None).await?;
    }
    let mut parsed = parse_create_body(&body)?;
    let requested = parsed.owner_requested.as_deref();
    let owner = dashboard_owner(&state, &actor, company_id, requested).await?;
    if let Some(area_id) = parsed.area_id {
        assert_area_usable(&state, company_id, &owner, area_id).await?;
    }
    if let Some(agent_id) = parsed.run_by_agent_id {
        assert_agent_in_company(&state, company_id, agent_id).await?;
    }
    let store = &state.store;
    let mut change = store
        .change_dashboard(company_id, &owner, agent, &[])
        .await?;
    let mut made = None;
    if let Some(title) = &parsed.area_title {
        let (area, new) = area_called(&mut change, title).await?;
        parsed.input["areaId"] = json!(area);
        made = new;
    }
    parsed.input["proposedByAgentId"] = json!(agent);
    let (row, is_new) = change.create(&parsed.input).await?;
    let activated = match is_new {
        true => activated_area(&mut change, &row).await?,
        false => None,
    };
    let saved = change.keep().await?;
    if let Some(area) = &made {
        log_area_made(&state, &actor, company_id, &owner, area).await;
    }
    if is_new {
        let details = json!({
            "title": row["title"], "ownerUserId": owner, "status": row["status"],
            "source": row["source"], "areaId": row["areaId"],
        });
        let what = ("responsibility.created", ("responsibility", id_of(&row)?));
        log_change(&state, &actor, company_id, &owner, what, details).await;
    }
    if let Some(area) = &activated {
        log_area_activated(&state, &actor, company_id, &owner, (area, &row)).await;
    }
    let status = if is_new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let shown = with_rollup(&state, &actor, company_id, &row).await?;
    let answer = json_response(status, shown)?;
    Ok(with_version(answer, saved, &owner))
}

async fn get_responsibility(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, false).await?;
    json_response(StatusCode::OK, detail_of(&state, &actor, &loaded).await?)
}

/// A responsibility with its area and the work under it.
pub(crate) async fn detail_of(
    state: &AppState,
    actor: &Actor,
    loaded: &LoadedResponsibility,
) -> Result<Value, ApiError> {
    let resp_id = id_of(&loaded.row)?;
    let mut shaped = responsibility_json(&loaded.row);
    let area = match row_str(&loaded.row, "areaId").and_then(|s| Uuid::parse_str(&s).ok()) {
        Some(area_id) => state
            .store
            .get_responsibility_area_in_company(loaded.company_id, &loaded.owner, area_id)
            .await?
            .map(|a| {
                json!({
                    "id": a.get("id").cloned().unwrap_or(Value::Null),
                    "title": a.get("title").cloned().unwrap_or(Value::Null),
                    "status": a.get("status").cloned().unwrap_or(Value::Null),
                })
            }),
        None => None,
    };
    shaped["area"] = area.unwrap_or(Value::Null);
    let (store, company) = (&state.store, loaded.company_id);
    let scope = require_read_scope(actor)?;
    let mut under = work_of(store, company, &[resp_id], &scope).await?;
    let under = under.remove(&resp_id.to_string()).unwrap_or_default();
    let mut links = readable_links(state, actor, company, resp_id).await?;
    // Nor is a routine named that is left out below.
    links.retain(|link| {
        let mut routines = under.routines.iter();
        link["routineId"].is_null() || routines.any(|one| link["routineId"] == one.id)
    });
    shaped["links"] = Value::Array(links);
    shaped["rollup"] = rollup_json(&loaded.row, &under, paperclip_domain::now());
    let progress = store.progress_under(company, resp_id, &scope).await?;
    let projects = under.projects.iter();
    let projects = projects.map(|one| project_json(one, progress.get(&one.id)));
    shaped["projects"] = projects.collect();
    shaped["routines"] = under.routines.iter().map(routine_json).collect();
    let tasks = store.tasks_under(company, resp_id, MOST_TASKS + 1, &scope);
    let mut tasks = tasks.await?;
    shaped["tasksTruncated"] = json!(tasks.len() > MOST_TASKS);
    tasks.truncate(MOST_TASKS);
    // Who may read a task may not always know its project.
    blank_hidden_references(store, actor, company, &mut tasks, &[], &["projectId"]).await?;
    shaped["tasks"] = Value::Array(tasks);
    Ok(shaped)
}

/// Link lookup read (Phase 11 S7-F2 funded subset): the proposed
/// and active responsibilities a project/task/routine/skill is
/// under, directly or (task/routine) through its project — port
/// of upstream `responsibilities.ts:596-604` + service `lookup`
/// (`responsibilities.ts:1751-1787`). Owner = `dashboardOwner`
/// without a requested owner. Direct pool reads: no pinned store
/// op covers target assertion or the joined lookup (header
/// precedent `load_area_by_id`).
async fn lookup_responsibility_links(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let owner = dashboard_owner(&state, &actor, company_id, None).await?;

    // Exactly one target id (upstream zod refine).
    let present: Vec<(&str, &str)> = [
        ("projectId", "project_id"),
        ("issueId", "issue_id"),
        ("skillId", "skill_id"),
        ("routineId", "routine_id"),
    ]
    .into_iter()
    .filter(|(key, _column)| params.contains_key(*key))
    .collect();
    if present.len() != 1 {
        return Err(ApiError::validation(
            "Provide exactly one of issueId, projectId, routineId or skillId",
        ));
    }
    let (key, column) = present[0];
    let target_raw = params.get(key).map(String::as_str).unwrap_or_default();
    let target_id = Uuid::parse_str(target_raw)
        .map_err(|_| ApiError::validation(format!("query parameter {key} must be a UUID")))?;

    let readable = target_readable(&state, &actor, company_id, column, target_id).await?;
    // Target assertion in company; issue/routine also yield their
    // project for the via-project leg.
    let project_id: Option<String> = match column {
        "project_id" => {
            let row = sqlx::query("SELECT id FROM projects WHERE id = ? AND company_id = ?")
                .bind(target_id.to_string())
                .bind(company_id.to_string())
                .fetch_optional(state.store.pool())
                .await
                .map_err(|e| ApiError::from(StoreError::Database(e)))?;
            if row.is_none() || !readable {
                return Err(ApiError::not_found("Project not found"));
            }
            None
        }
        "issue_id" => {
            let row = sqlx::query(
                "SELECT id, project_id FROM issues \
                 WHERE id = ? AND company_id = ? AND hidden_at IS NULL",
            )
            .bind(target_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(state.store.pool())
            .await
            .map_err(|e| ApiError::from(StoreError::Database(e)))?;
            let Some(row) = row.filter(|_| readable) else {
                return Err(ApiError::not_found("Task not found"));
            };
            sqlx::Row::try_get(&row, "project_id").unwrap_or_default()
        }
        "skill_id" => {
            let row = sqlx::query("SELECT id FROM company_skills WHERE id = ? AND company_id = ?")
                .bind(target_id.to_string())
                .bind(company_id.to_string())
                .fetch_optional(state.store.pool())
                .await
                .map_err(|e| ApiError::from(StoreError::Database(e)))?;
            if row.is_none() {
                return Err(ApiError::not_found("Skill not found"));
            }
            None
        }
        _ => {
            let row =
                sqlx::query("SELECT id, project_id FROM routines WHERE id = ? AND company_id = ?")
                    .bind(target_id.to_string())
                    .bind(company_id.to_string())
                    .fetch_optional(state.store.pool())
                    .await
                    .map_err(|e| ApiError::from(StoreError::Database(e)))?;
            let Some(row) = row else {
                return Err(ApiError::not_found("Routine not found"));
            };
            sqlx::Row::try_get(&row, "project_id").unwrap_or_default()
        }
    };

    // A readable task may sit in a project the caller cannot open.
    let readable_projects = readable_projects(&state.store, &actor, company_id).await?;
    let project_id =
        project_id.filter(|id| names_readable_project(&readable_projects, Some(id.as_str())));
    let project_clause = if project_id.is_some() {
        " OR l.project_id = ?"
    } else {
        ""
    };
    let sql = format!(
        "SELECT r.id AS id, r.title AS title, r.area_id AS area_id, \
         r.owner_user_id AS owner_user_id, CAST((l.{column} = ?) AS INTEGER) AS direct \
         FROM responsibility_links l \
         JOIN responsibilities r ON r.id = l.responsibility_id \
         WHERE r.company_id = ? AND r.owner_user_id = ? \
         AND r.status IN ('proposed', 'active') \
         AND (l.{column} = ?{project_clause}) \
         ORDER BY r.title ASC, r.id ASC"
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(target_id.to_string())
        .bind(company_id.to_string())
        .bind(&owner)
        .bind(target_id.to_string());
    if let Some(project) = &project_id {
        query = query.bind(project);
    }
    let rows = query
        .fetch_all(state.store.pool())
        .await
        .map_err(|e| ApiError::from(StoreError::Database(e)))?;

    // Dedupe by responsibility id; `direct` wins over `project`.
    let mut out: Vec<Value> = Vec::new();
    for row in &rows {
        let id: String = sqlx::Row::try_get(row, "id").unwrap_or_default();
        let title: String = sqlx::Row::try_get(row, "title").unwrap_or_default();
        let area_id: Option<String> = sqlx::Row::try_get(row, "area_id").unwrap_or_default();
        let row_owner: String = sqlx::Row::try_get(row, "owner_user_id").unwrap_or_default();
        let direct: bool = sqlx::Row::try_get::<i64, _>(row, "direct").unwrap_or(0) != 0;
        let entry = json!({
            "id": id,
            "title": title,
            "areaId": area_id,
            "ownerUserId": row_owner,
            "via": if direct { "direct" } else { "project" },
        });
        if let Some(existing) = out.iter_mut().find(|e| e.get("id") == entry.get("id")) {
            if existing.get("via").and_then(Value::as_str) == Some("direct") {
                continue;
            }
            *existing = entry;
        } else {
            out.push(entry);
        }
    }
    json_response(StatusCode::OK, json!({ "responsibilities": out }))
}

pub(crate) async fn patch_responsibility(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let agent = agent_of(&actor);
    let loaded = if agent.is_some() && is_reading(&body) {
        load_to_report(&state, &actor, &id, true).await?
    } else {
        load_responsibility(&state, &actor, &id, true).await?
    };
    let mut patch = parse_update_patch(&body)?;
    let resp_id = parse_uuid(&id, "Responsibility")?;
    let row = &loaded.row;

    if present(&patch, "areaId")
        && let Some(area_id) = patch
            .get("areaId")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
    {
        assert_area_usable(&state, loaded.company_id, &loaded.owner, area_id).await?;
    }
    if present(&patch, "runByAgentId")
        && let Some(agent_id) = patch
            .get("runByAgentId")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
    {
        assert_agent_in_company(&state, loaded.company_id, agent_id).await?;
    }

    let existing_status = row_str(row, "status").unwrap_or_default();
    let next_status = patch
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| existing_status.clone());
    // Board semantics (svc:1541): complete when landing active,
    // metric clearing allowed.
    let bar =
        bars::merge_bar_patch(row, &patch, next_status == "active", true).map_err(|issues| {
            ApiError::validation(
                issues
                    .iter()
                    .map(|i| i.message.clone())
                    .collect::<Vec<String>>()
                    .join("; "),
            )
        })?;

    let becoming_active = next_status == "active" && existing_status != "active";
    let clearing_on_active = next_status == "active"
        && ([
            "standard",
            "metricName",
            "metricTarget",
            "metricLow",
            "metricHigh",
        ]
        .iter()
        .any(|k| present(&patch, k) && patch.get(*k).is_some_and(Value::is_null))
            || bar.kind_changed);
    if becoming_active || clearing_on_active {
        // Merged row for the completeness check (svc:1543-1553).
        let mut merged = row.as_object().cloned().unwrap_or_default();
        if let Some(bar_set) = bar.set.as_object() {
            for (key, value) in bar_set {
                if key != "metricCurrent" && key != "metricUpdatedAt" {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
        if present(&patch, "standard") {
            merged.insert(
                "standard".to_owned(),
                patch.get("standard").cloned().unwrap_or(Value::Null),
            );
        }
        if present(&patch, "metricCurrent") {
            let reading = match patch.get("metricCurrent") {
                Some(Value::Bool(b)) => Some(bars::Reading::Bool(*b)),
                Some(Value::Number(n)) => n.as_f64().map(bars::Reading::Number),
                _ => None,
            };
            merged.insert(
                "metricCurrent".to_owned(),
                bars::normalize_reading(reading).map_or(Value::Null, |v| json!(v)),
            );
        } else if let Some(current) = bar.set.get("metricCurrent") {
            merged.insert("metricCurrent".to_owned(), current.clone());
        }
        bars::assert_can_be_active(&Value::Object(merged), true).map_err(ApiError::validation)?;
    }

    // Column set: bar merge, then direct patch fields, then the
    // reading stamp.
    let mut set = bar.set.as_object().cloned().unwrap_or_default();
    for key in [
        "title",
        "description",
        "standard",
        "evidence",
        "sortOrder",
        "healthOverride",
        "healthNote",
        "status",
        "areaId",
        "runByAgentId",
    ] {
        if present(&patch, key) {
            set.insert(
                key.to_owned(),
                patch.get(key).cloned().unwrap_or(Value::Null),
            );
        }
    }
    if present(&patch, "metricCurrent") {
        let raw = patch.get("metricCurrent").cloned().unwrap_or(Value::Null);
        let reading = match &raw {
            Value::Bool(b) => Some(bars::Reading::Bool(*b)),
            Value::Number(n) => n.as_f64().map(bars::Reading::Number),
            _ => None,
        };
        set.insert(
            "metricCurrent".to_owned(),
            bars::normalize_reading(reading).map_or(Value::Null, |v| json!(v)),
        );
        if raw.is_null() {
            set.insert("metricUpdatedAt".to_owned(), Value::Null);
        } else {
            set.insert("metricUpdatedAt".to_owned(), json!(fmt_now()));
        }
    }
    // Store adaptation: the pinned update op refuses a null
    // metricDirection (its column defaults at_least). Dropping a
    // null direction keeps the stored direction instead of
    // clearing it (recorded divergence from svc merge).
    if set.get("metricDirection").is_some_and(Value::is_null) {
        set.remove("metricDirection");
    }

    let by = ReadBy {
        agent,
        user: agent.is_none().then(|| loaded.owner.clone()),
        ..ReadBy::default()
    };
    let (company_id, owner) = (loaded.company_id, &loaded.owner);
    // What one that may only report changes is not on the dashboard.
    let versioned = agent.filter(|_| loaded.is_seen);
    let mut change = state
        .store
        .change_dashboard(company_id, owner, versioned, &[])
        .await?;
    let mut made = None;
    let title = patch
        .as_object_mut()
        .and_then(|patch| patch.remove("areaTitle"));
    if let Some(title) = title.as_ref().and_then(Value::as_str) {
        let (area, new) = area_called(&mut change, title).await?;
        set.insert("areaId".to_owned(), json!(area));
        patch["areaId"] = json!(area);
        made = new;
    }
    let updated = change
        .update(resp_id, &Value::Object(set), &by, row)
        .await?;
    let activated = activated_area(&mut change, &updated).await?;
    let saved = change.keep().await?;
    if let Some(area) = &made {
        log_area_made(&state, &actor, company_id, owner, area).await;
    }

    let other_fields: Vec<Value> = patch
        .as_object()
        .map(|o| {
            o.keys()
                .filter(|k| k.as_str() != "metricCurrent")
                .map(|k| json!(k))
                .collect()
        })
        .unwrap_or_default();
    if !other_fields.is_empty() {
        let mut details = Map::new();
        details.insert("fields".to_owned(), Value::Array(other_fields));
        if present(&patch, "status") {
            details.insert("fromStatus".to_owned(), json!(existing_status));
            details.insert(
                "toStatus".to_owned(),
                updated.get("status").cloned().unwrap_or(Value::Null),
            );
        }
        if present(&patch, "healthOverride") {
            details.insert(
                "healthOverride".to_owned(),
                updated
                    .get("healthOverride")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
        }
        if present(&patch, "areaId") {
            details.insert(
                "fromAreaId".to_owned(),
                row.get("areaId").cloned().unwrap_or(Value::Null),
            );
            details.insert(
                "toAreaId".to_owned(),
                updated.get("areaId").cloned().unwrap_or(Value::Null),
            );
        }
        if present(&patch, "runByAgentId") {
            details.insert(
                "fromRunByAgentId".to_owned(),
                row.get("runByAgentId").cloned().unwrap_or(Value::Null),
            );
            details.insert(
                "toRunByAgentId".to_owned(),
                updated.get("runByAgentId").cloned().unwrap_or(Value::Null),
            );
        }
        let what = ("responsibility.updated", ("responsibility", resp_id));
        let details = Value::Object(details);
        log_change(&state, &actor, company_id, owner, what, details).await;
    }
    if present(&patch, "metricCurrent") {
        let from = bars::row_number(row, "metricCurrent");
        let to = bars::row_number(&updated, "metricCurrent");
        let details = json!({
            "metricName": updated["metricName"],
            "from": from.map_or(Value::Null, |v| json!(v)),
            "to": to.map_or(Value::Null, |v| json!(v)),
        });
        let (action, on) = ("responsibility.metric_updated", ("responsibility", resp_id));
        if loaded.is_seen {
            log_change(&state, &actor, company_id, owner, (action, on), details).await;
        } else {
            // Its run may work for nobody, so it names nobody.
            note_change(&state, &actor, company_id, action, on, &details).await;
        }
    }
    if let Some(area) = &activated {
        log_area_activated(&state, &actor, company_id, owner, (area, &updated)).await;
    }
    // Who may report does not see the dashboard by that.
    if !loaded.is_seen {
        let keys = ["id", "metricName", "metricCurrent", "metricUpdatedAt"];
        let shown = keys.map(|key| (key.to_owned(), updated[key].clone()));
        return json_response(StatusCode::OK, Value::Object(shown.into_iter().collect()));
    }
    let shown = with_rollup(&state, &actor, company_id, &updated).await?;
    let answer = json_response(StatusCode::OK, shown)?;
    Ok(with_version(answer, saved, owner))
}

pub(crate) async fn delete_responsibility(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, true).await?;
    let resp_id = parse_uuid(&id, "Responsibility")?;
    let (company_id, owner) = (loaded.company_id, &loaded.owner);
    let key = format!("responsibility-delete:{resp_id}");
    // It can be put back under its id. A card from before then is used up.
    let since = loaded.row["createdAt"]
        .as_str()
        .ok_or_else(|| ApiError::internal("responsibility row missing its time"))?;
    let asked = (key.as_str(), since);
    let card = assert_confirmed(&state, &actor, company_id, owner, &params, asked).await?;
    let mut change = state
        .store
        .change_dashboard(company_id, owner, agent_of(&actor), &[])
        .await?;
    let removed = change
        .remove(resp_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Responsibility not found"))?;
    let saved = change.keep().await?;
    let mut details = json!({ "title": removed["title"] });
    if let Some(card) = card {
        details["confirmationInteractionId"] = json!(card);
    }
    let what = ("responsibility.deleted", ("responsibility", resp_id));
    log_change(&state, &actor, company_id, owner, what, details).await;
    let answer = json_response(StatusCode::OK, responsibility_json(&removed))?;
    Ok(with_version(answer, saved, owner))
}

// -- link handlers -------------------------------------------------------------------

async fn create_link(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, true).await?;
    let resp_id = parse_uuid(&id, "Responsibility")?;
    body_object(&body)?;
    reject_only_keys(&body, &["projectId", "issueId", "routineId", "skillId"])?;
    let targets: Vec<(&str, &str)> = ["projectId", "issueId", "routineId", "skillId"]
        .iter()
        .filter(|k| present(&body, k))
        .map(|k| {
            (
                match *k {
                    "projectId" => "project",
                    "issueId" => "issue",
                    "routineId" => "routine",
                    _ => "skill",
                },
                *k,
            )
        })
        .collect();
    if targets.len() != 1 {
        return Err(ApiError::validation(
            "Provide exactly one of projectId, issueId, routineId or skillId",
        ));
    }
    let (kind, field) = targets[0];
    let target_id = match body.get(field) {
        Some(Value::String(raw)) => Uuid::parse_str(raw)
            .map_err(|_| ApiError::validation(format!("field {field} must be a UUID string")))?,
        _ => {
            return Err(ApiError::validation(format!(
                "field {field} must be a UUID string"
            )));
        }
    };
    // Target must exist in the responsibility's company
    // (upstream assertTargetInCompany messages).
    match kind {
        "project" => {
            let project = state
                .store
                .get_project(target_id)
                .await
                .map_err(|err| match err {
                    StoreError::NotFound(_) => ApiError::not_found("Project not found"),
                    other => ApiError::from(other),
                })?;
            if project.company_id != loaded.company_id
                || !target_readable(&state, &actor, loaded.company_id, "project_id", target_id)
                    .await?
            {
                return Err(ApiError::not_found("Project not found"));
            }
        }
        "issue" => {
            let issue = state
                .store
                .get_issue(target_id)
                .await
                .map_err(|err| match err {
                    StoreError::NotFound(_) => ApiError::not_found("Task not found"),
                    other => ApiError::from(other),
                })?;
            if issue.company_id != loaded.company_id
                || !target_readable(&state, &actor, loaded.company_id, "issue_id", target_id)
                    .await?
            {
                return Err(ApiError::not_found("Task not found"));
            }
        }
        "routine" => {
            let routine = state
                .store
                .get_routine(target_id)
                .await
                .map_err(|err| match err {
                    StoreError::NotFound(_) => ApiError::not_found("Routine not found"),
                    other => ApiError::from(other),
                })?;
            if row_company_id(&routine) != Some(loaded.company_id) {
                return Err(ApiError::not_found("Routine not found"));
            }
        }
        _ => assert_sees_skill(&state, &actor, loaded.company_id, target_id).await?,
    }
    let (company_id, owner) = (loaded.company_id, &loaded.owner);
    let mut change = state
        .store
        .change_dashboard(company_id, owner, agent_of(&actor), &[])
        .await?;
    let (link, created) = change.link(resp_id, kind, target_id).await?;
    let saved = change.keep().await?;
    if created {
        let details = json!({ "linkId": link["id"], "targetType": kind, "targetId": target_id });
        let what = ("responsibility.linked", ("responsibility", resp_id));
        log_change(&state, &actor, company_id, owner, what, details).await;
    }
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let answer = json_response(status, json!({ "link": link }))?;
    Ok(with_version(answer, saved, owner))
}

async fn delete_link(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, link_id)): Path<(String, String)>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, true).await?;
    let resp_id = parse_uuid(&id, "Responsibility")?;
    let link_uuid = parse_uuid(&link_id, "Link")?;
    if !readable_links(&state, &actor, loaded.company_id, resp_id)
        .await?
        .iter()
        .any(|link| link["id"].as_str() == Some(link_uuid.to_string().as_str()))
    {
        return Err(ApiError::not_found("Link not found"));
    }
    let (company_id, owner) = (loaded.company_id, &loaded.owner);
    let mut change = state
        .store
        .change_dashboard(company_id, owner, agent_of(&actor), &[])
        .await?;
    let removed = change
        .unlink(resp_id, link_uuid)
        .await?
        .ok_or_else(|| ApiError::not_found("Link not found"))?;
    let saved = change.keep().await?;
    let (target_type, target_id) = if removed.get("projectId").is_some_and(|v| !v.is_null()) {
        (
            "project",
            removed.get("projectId").cloned().unwrap_or(Value::Null),
        )
    } else if removed.get("issueId").is_some_and(|v| !v.is_null()) {
        (
            "issue",
            removed.get("issueId").cloned().unwrap_or(Value::Null),
        )
    } else if removed.get("routineId").is_some_and(|v| !v.is_null()) {
        (
            "routine",
            removed.get("routineId").cloned().unwrap_or(Value::Null),
        )
    } else {
        (
            "skill",
            removed.get("skillId").cloned().unwrap_or(Value::Null),
        )
    };
    let details = json!({ "linkId": link_uuid, "targetType": target_type, "targetId": target_id });
    let what = ("responsibility.unlinked", ("responsibility", resp_id));
    log_change(&state, &actor, company_id, owner, what, details).await;
    let answer = json_response(StatusCode::OK, removed)?;
    Ok(with_version(answer, saved, owner))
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
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    use crate::auth::hash_agent_key;
    use crate::config::Config;

    #[allow(dead_code)]
    struct Seed {
        company_a: Uuid,
        company_b: Uuid,
        agent_a: Uuid,
        key_a: String,
        key_b: String,
        project_a: Uuid,
        issue_a: Uuid,
        issue_b: Uuid,
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    async fn make_agent(
        store: &paperclip_db::Store,
        company_id: Uuid,
        name: &str,
        key: &str,
    ) -> Uuid {
        let agent = store
            .create_agent(
                company_id,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        store
            .insert_agent_key(agent.id, company_id, "t", &hash_agent_key(key), "user-1")
            .await
            .expect("agent key");
        agent.id
    }

    async fn make_issue(
        store: &paperclip_db::Store,
        company_id: Uuid,
        title: &str,
        assignee: Option<Uuid>,
    ) -> Uuid {
        store
            .create_issue(
                company_id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: assignee,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue")
            .id
    }

    async fn setup(enabled: bool) -> (Router, paperclip_db::Store, Seed) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let company_a = store
            .create_company("Alpha", "ALA")
            .await
            .expect("company a");
        let company_b = store
            .create_company("Beta", "BET")
            .await
            .expect("company b");
        let agent_a = make_agent(&store, company_a.id, "Worker", "key-a").await;
        let agent_b = make_agent(&store, company_b.id, "Outsider", "key-b").await;
        let project_a = store
            .create_project(company_a.id, None, "Proj", None)
            .await
            .expect("project")
            .id;
        let issue_a = make_issue(&store, company_a.id, "Issue A", Some(agent_a)).await;
        let issue_b = make_issue(&store, company_b.id, "Issue B", Some(agent_b)).await;
        if enabled {
            store
                .set_instance_experimental(&json!({ "enableResponsibilities": true }))
                .await
                .expect("flag on");
        }
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        let router = Router::new()
            .merge(routes())
            .merge(crate::routes_environments::routes())
            .with_state(state);
        (
            router,
            store,
            Seed {
                company_a: company_a.id,
                company_b: company_b.id,
                agent_a,
                key_a: "key-a".to_owned(),
                key_b: "key-b".to_owned(),
                project_a,
                issue_a,
                issue_b,
            },
        )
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
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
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

    fn areas_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/responsibility-areas")
    }

    fn resps_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/responsibilities")
    }

    fn resp_uri(id: &str) -> String {
        format!("/api/responsibilities/{id}")
    }

    fn nil_owner() -> String {
        Uuid::nil().to_string()
    }

    #[tokio::test]
    async fn flag_off_404_then_public_setter_round_trip() {
        let (router, _store, seed) = setup(false).await;
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &areas_uri(seed.company_a), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Responsibilities are not enabled"));

        // Widened setter validation: empty, non-bool, unknown all 422.
        for payload in [
            json!({}),
            json!({ "enableResponsibilities": "yes" }),
            json!({ "bogus": true }),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::PATCH,
                    "/api/instance/settings/experimental",
                    Some(payload),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                "/api/instance/settings/experimental",
                Some(json!({ "enableResponsibilities": true })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enableResponsibilities"], json!(true));

        // The cases key round-trips through the same widened setter
        // without disturbing the responsibilities flag.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                "/api/instance/settings/experimental",
                Some(json!({ "enableCases": true })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enableCases"], json!(true));
        assert_eq!(body["enableResponsibilities"], json!(true));

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &areas_uri(seed.company_a), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]));
    }

    #[tokio::test]
    async fn board_owner_crud_health_shape_and_list_split() {
        let (router, _store, seed) = setup(true).await;
        let (status, area) = send(
            router.clone(),
            board_request(
                Method::POST,
                &areas_uri(seed.company_a),
                Some(json!({ "title": "Ops" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{area}");
        assert_eq!(area["status"], json!("active"));
        assert!(
            area.get("ownerUserId").is_none(),
            "area row drops owner: {area}"
        );
        let area_id = area["id"].as_str().expect("area id").to_owned();

        // Duplicate live title (any case) returns the existing row at 200.
        let (status, dupe) = send(
            router.clone(),
            board_request(
                Method::POST,
                &areas_uri(seed.company_a),
                Some(json!({ "title": "ops" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{dupe}");
        assert_eq!(dupe["id"], json!(area_id));

        let (status, resp) = send(
            router.clone(),
            board_request(
                Method::POST,
                &resps_uri(seed.company_a),
                Some(json!({
                    "title": "Support",
                    "areaId": area_id,
                    "standard": "No ticket waits over a day.",
                    "metricName": "Tickets waiting",
                    "metricKind": "volume",
                    "metricDirection": "at_most",
                    "metricTarget": 2,
                    "metricCurrent": 4,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        assert_eq!(resp["metricKind"], json!("volume"));
        assert_eq!(resp["attainment"], json!(0.5));
        assert_eq!(resp["health"], json!("behind"));
        assert_eq!(resp["status"], json!("active"));
        let resp_id = resp["id"].as_str().expect("resp id").to_owned();

        let (status, proposed) = send(
            router.clone(),
            board_request(
                Method::POST,
                &resps_uri(seed.company_a),
                Some(json!({ "title": "Later", "status": "proposed" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{proposed}");

        let (status, list) = send(
            router.clone(),
            board_request(Method::GET, &resps_uri(seed.company_a), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["ownerUserId"], json!(nil_owner()));
        assert_eq!(list["responsibilities"].as_array().expect("resps").len(), 1);
        assert_eq!(list["proposed"].as_array().expect("proposed").len(), 1);
        assert_eq!(list["areas"].as_array().expect("areas").len(), 1);

        let (status, detail) = send(
            router.clone(),
            board_request(Method::GET, &resp_uri(&resp_id), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["area"]["id"], json!(area_id));
        assert_eq!(detail["area"]["title"], json!("Ops"));
        assert_eq!(detail["links"], json!([]));

        let (status, patched) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &resp_uri(&resp_id),
                Some(json!({ "metricCurrent": 1 })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["metricCurrent"], json!(1.0));
        assert_eq!(patched["health"], json!("on_track"));

        let (status, removed) = send(
            router.clone(),
            board_request(Method::DELETE, &resp_uri(&resp_id), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, &resp_uri(&resp_id), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cross_owner_403_and_cross_company_404_matrix() {
        let (router, store, seed) = setup(true).await;
        let seeded = store
            .create_responsibility(
                seed.company_a,
                "other-user",
                &json!({ "title": "Theirs", "status": "active" }),
            )
            .await
            .expect("seeded foreign-owner row");
        let their_id = seeded["id"].as_str().expect("id").to_owned();

        // Board read of another owner's row: dashboard 404.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &resp_uri(&their_id), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Board writes by a non-owner: pinned 403 message.
        for (method, uri, payload) in [
            (
                Method::PATCH,
                resp_uri(&their_id),
                Some(json!({ "title": "Hijack" })),
            ),
            (Method::DELETE, resp_uri(&their_id), None),
            (
                Method::POST,
                format!("{}/links", resp_uri(&their_id)),
                Some(json!({ "projectId": seed.project_a.to_string() })),
            ),
        ] {
            let (status, body) = send(router.clone(), board_request(method, &uri, payload)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(
                body["error"],
                json!("Only the person who owns this responsibility can change it")
            );
        }

        // An agent that nobody directed reads no dashboard.
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &resp_uri(&their_id), &seed.key_a, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Agent of another company: 404 everywhere.
        let (status, _) = send(
            router.clone(),
            agent_request(Method::GET, &resp_uri(&their_id), &seed.key_b, None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            router.clone(),
            agent_request(Method::GET, &areas_uri(seed.company_a), &seed.key_b, None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Requested owner mismatch on list and create: 404.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}?ownerUserId=other-user", resps_uri(seed.company_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &resps_uri(seed.company_a),
                Some(json!({ "title": "X", "ownerUserId": "other-user" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn agent_writes_403_before_store_and_bounded_reads() {
        let (router, _store, seed) = setup(true).await;
        let (status, resp) = send(
            router.clone(),
            board_request(
                Method::POST,
                &resps_uri(seed.company_a),
                Some(json!({ "title": "Owned", "status": "proposed" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        let resp_id = resp["id"].as_str().expect("id").to_owned();

        for (method, uri, payload) in [
            (
                Method::POST,
                areas_uri(seed.company_a),
                Some(json!({ "title": "AgentArea" })),
            ),
            (
                Method::POST,
                resps_uri(seed.company_a),
                Some(json!({ "title": "AgentResp" })),
            ),
            (
                Method::PATCH,
                resp_uri(&resp_id),
                Some(json!({ "metricCurrent": 3 })),
            ),
            (Method::DELETE, resp_uri(&resp_id), None),
            (
                Method::POST,
                format!("{}/links", resp_uri(&resp_id)),
                Some(json!({ "projectId": seed.project_a.to_string() })),
            ),
        ] {
            let (status, body) = send(
                router.clone(),
                agent_request(method, &uri, &seed.key_a, payload),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri} {body}");
        }

        // Nor a list, whoever it names.
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &resps_uri(seed.company_a), &seed.key_a, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("{}?ownerUserId={}", resps_uri(seed.company_a), nil_owner()),
                &seed.key_a,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn bar_validation_and_active_completeness_matrix() {
        let (router, store, seed) = setup(true).await;
        let post = |router: Router, payload: Value| async move {
            send(
                router,
                board_request(Method::POST, &resps_uri(seed.company_a), Some(payload)),
            )
            .await
        };

        // Half a bar on create: whole-bar refine 422.
        let (status, body) = post(
            router.clone(),
            json!({ "title": "Half", "metricName": "M" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Percentage reading out of 0..=100.
        let (status, body) = post(
            router.clone(),
            json!({
                "title": "Pct", "standard": "S", "metricName": "M",
                "metricKind": "percentage", "metricTarget": 90, "metricCurrent": 101,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // An area is named or given by its id, not both; unknown keys 422.
        let (status, first) =
            post(router.clone(), json!({ "title": "T", "areaTitle": "Ops" })).await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        let (status, next) =
            post(router.clone(), json!({ "title": "U", "areaTitle": "ops" })).await;
        assert_eq!(status, StatusCode::CREATED, "{next}");
        assert!(first["areaId"].is_string());
        assert_eq!(first["areaId"], next["areaId"]);
        let both = json!({ "title": "T", "areaTitle": "Ops", "areaId": first["areaId"] });
        let (status, _) = post(router.clone(), both).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = post(router.clone(), json!({ "title": "T", "bogus": 1 })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // yes_no bool reading normalizes to 1.
        let (status, yes) = post(
            router.clone(),
            json!({
                "title": "Pack", "standard": "Board pack sent.", "metricName": "Board pack sent",
                "metricKind": "yes_no", "metricCurrent": true,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{yes}");
        assert_eq!(yes["metricCurrent"], json!(1.0));
        assert_eq!(yes["health"], json!("on_track"));

        // A bare proposed row may activate (bar optional, no metric).
        let (status, bare) = post(
            router.clone(),
            json!({ "title": "Bare", "status": "proposed" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{bare}");
        let bare_id = bare["id"].as_str().expect("id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &resp_uri(&bare_id),
                Some(json!({ "status": "active" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // A partial metric seeded directly cannot activate.
        let partial = store
            .create_responsibility(
                seed.company_a,
                &nil_owner(),
                &json!({ "title": "Partial", "status": "proposed", "metricName": "M" }),
            )
            .await
            .expect("partial seed");
        let partial_id = partial["id"].as_str().expect("id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &resp_uri(&partial_id),
                Some(json!({ "status": "active" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("before it can be active"),
            "{body}"
        );

        // Kind change clears unused inputs and the reading.
        let (status, vol) = post(
            router.clone(),
            json!({
                "title": "Vol", "standard": "S", "metricName": "M", "metricKind": "volume",
                "metricTarget": 20, "metricCurrent": 5,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{vol}");
        let vol_id = vol["id"].as_str().expect("id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &resp_uri(&vol_id),
                Some(json!({ "metricKind": "range", "metricLow": 1, "metricHigh": 10 })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["metricKind"], json!("range"));
        assert_eq!(body["metricTarget"], Value::Null);
        assert_eq!(body["metricCurrent"], Value::Null);
        assert_eq!(body["metricLow"], json!(1.0));
    }

    #[tokio::test]
    async fn links_exactly_one_idempotent_and_unlink() {
        let (router, _store, seed) = setup(true).await;
        let (status, resp) = send(
            router.clone(),
            board_request(
                Method::POST,
                &resps_uri(seed.company_a),
                Some(json!({ "title": "Linked", "status": "proposed" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        let resp_id = resp["id"].as_str().expect("id").to_owned();
        let links_uri = format!("{}/links", resp_uri(&resp_id));

        for payload in [
            json!({}),
            json!({
                "projectId": seed.project_a.to_string(),
                "issueId": seed.issue_a.to_string(),
            }),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::POST, &links_uri, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &links_uri,
                Some(json!({ "projectId": seed.project_a.to_string() })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let link_id = body["link"]["id"].as_str().expect("link id").to_owned();
        assert_eq!(body["link"]["projectId"], json!(seed.project_a.to_string()));

        let (status, again) = send(
            router.clone(),
            board_request(
                Method::POST,
                &links_uri,
                Some(json!({ "projectId": seed.project_a.to_string() })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["link"]["id"], json!(link_id));

        // Cross-company target: 404 Task not found.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &links_uri,
                Some(json!({ "issueId": seed.issue_b.to_string() })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, removed) = send(
            router.clone(),
            board_request(Method::DELETE, &format!("{links_uri}/{link_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        let (status, _) = send(
            router.clone(),
            board_request(Method::DELETE, &format!("{links_uri}/{link_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn area_patch_clash_and_delete_moves_responsibilities() {
        let (router, _store, seed) = setup(true).await;
        let create_area = |title: &str| {
            let router = router.clone();
            let cid = seed.company_a;
            let title = title.to_owned();
            async move {
                send(
                    router,
                    board_request(
                        Method::POST,
                        &areas_uri(cid),
                        Some(json!({ "title": title })),
                    ),
                )
                .await
            }
        };
        let (status, a) = create_area("Alpha Area").await;
        assert_eq!(status, StatusCode::CREATED, "{a}");
        let (status, b) = create_area("Beta Area").await;
        assert_eq!(status, StatusCode::CREATED, "{b}");
        let a_id = a["id"].as_str().expect("a").to_owned();
        let b_id = b["id"].as_str().expect("b").to_owned();

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("/api/responsibility-areas/{b_id}"),
                Some(json!({ "title": "alpha area" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let (status, resp) = send(
            router.clone(),
            board_request(
                Method::POST,
                &resps_uri(seed.company_a),
                Some(json!({ "title": "Mover", "status": "proposed", "areaId": a_id })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        let resp_id = resp["id"].as_str().expect("id").to_owned();

        let (status, removed) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("/api/responsibility-areas/{a_id}?moveResponsibilitiesTo={b_id}"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert_eq!(removed["movedResponsibilities"], json!(1));

        let (status, detail) = send(
            router.clone(),
            board_request(Method::GET, &resp_uri(&resp_id), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["area"]["id"], json!(b_id));
    }

    #[tokio::test]
    async fn lookup_direct_and_via_project_with_authz_matrix() {
        let (router, store, seed) = setup(true).await;
        let lookup_uri = format!(
            "/api/companies/{}/responsibility-links/lookup",
            seed.company_a
        );

        // Issue inside project_a (seed issues carry no project).
        let issue_in_project = store
            .create_issue(
                seed.company_a,
                NewIssue {
                    project_id: Some(seed.project_a),
                    goal_id: None,
                    parent_id: None,
                    title: "Project issue".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: Some(seed.agent_a),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("project issue")
            .id;

        // Responsibility A filed directly under the issue;
        // B filed under the project (via leg for the issue).
        for (title, link) in [
            ("Direct", json!({ "issueId": issue_in_project.to_string() })),
            (
                "ViaProject",
                json!({ "projectId": seed.project_a.to_string() }),
            ),
        ] {
            let (status, resp) = send(
                router.clone(),
                board_request(
                    Method::POST,
                    &resps_uri(seed.company_a),
                    Some(json!({ "title": title, "status": "proposed" })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{resp}");
            let resp_id = resp["id"].as_str().expect("id").to_owned();
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::POST,
                    &format!("{}/links", resp_uri(&resp_id)),
                    Some(link),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }

        // Board lookup by issue: direct + via-project, title order.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{lookup_uri}?issueId={issue_in_project}"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entries = body["responsibilities"].as_array().expect("entries");
        assert_eq!(entries.len(), 2, "{body}");
        assert_eq!(entries[0]["title"], json!("Direct"));
        assert_eq!(entries[0]["via"], json!("direct"));
        assert_eq!(entries[0]["ownerUserId"], json!(nil_owner()));
        assert_eq!(entries[1]["title"], json!("ViaProject"));
        assert_eq!(entries[1]["via"], json!("project"));

        // Lookup by project sees only the project-filed one, direct.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{lookup_uri}?projectId={}", seed.project_a),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entries = body["responsibilities"].as_array().expect("entries");
        assert_eq!(entries.len(), 1, "{body}");
        assert_eq!(entries[0]["via"], json!("direct"));

        // Exactly-one refine: zero or two ids -> 422.
        for suffix in [
            "",
            &format!("?issueId={issue_in_project}&projectId={}", seed.project_a),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::GET, &format!("{lookup_uri}{suffix}"), None),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        // Cross-company target -> 404 Task not found.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{lookup_uri}?issueId={}", seed.issue_b),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Task not found"));

        // Agent without a directed run -> 403 dashboard message.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("{lookup_uri}?issueId={issue_in_project}"),
                &seed.key_a,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!("A personal dashboard requires a user or a run directed by that user")
        );
    }

    #[tokio::test]
    async fn lookup_flag_off_404_first() {
        let (router, _store, seed) = setup(false).await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!(
                    "/api/companies/{}/responsibility-links/lookup?issueId={}",
                    seed.company_a, seed.issue_a
                ),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Responsibilities are not enabled"));
    }
}

#[cfg(test)]
mod rollup_tests {
    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::{World, id_in};

    async fn body_of(answer: HandlerResult) -> Value {
        let body = answer.unwrap().into_body();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    impl World {
        async fn dashboard(&self, of: &Actor) -> Value {
            let (state, company) = (State(self.state.clone()), Path(self.company.to_string()));
            body_of(list_responsibilities(state, of.clone(), company, Query(HashMap::new())).await)
                .await
        }

        async fn whole(&self, duty: Uuid) -> Value {
            let (state, id) = (State(self.state.clone()), Path(duty.to_string()));
            body_of(get_responsibility(state, self.ann.clone(), id).await).await
        }

        async fn files(&self, duty: Uuid, kind: &str, id: Uuid) {
            let body = json!({ "items": [{ "kind": kind, "id": id }] });
            let _ = self.put_under(&self.ann, duty, body).await.unwrap();
        }
    }

    /// Two that are active and one that is proposed, all of Ann, with three
    /// tasks and a routine that she sees under them.
    async fn office() -> (World, [Uuid; 3], [Uuid; 3]) {
        let w = World::new().await;
        w.duties_on().await;
        let one = w.duty(&w.ann, "Ship", "active").await;
        let two = w.duty(&w.ann, "Answer", "active").await;
        let later = w.duty(&w.ann, "Later", "proposed").await;
        let given = w.task("Given", "todo", &w.ann, false).await;
        let stuck = w.task("Stuck", "blocked", &w.ann, false).await;
        let done = w.task("Done", "done", &w.ann, false).await;
        let _ = w.task("Secret", "todo", &w.ben, true).await;
        let (writer, id) = (w.writer.to_string(), given.to_string());
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&writer, &id],
        )
        .await;
        let now = paperclip_db::fmt_time(paperclip_domain::now());
        w.run(
            "UPDATE issues SET completed_at = ? WHERE status = 'done'",
            &[&now],
        )
        .await;
        w.run("UPDATE projects SET target_date = '2020-01-01'", &[])
            .await;
        let (routine, project) = (w.routine().await.to_string(), w.project.to_string());
        w.run(
            "UPDATE routines SET project_id = ? WHERE id = ?",
            &[&project, &routine],
        )
        .await;
        for (id, status, at) in [
            ("a", "completed", "2026-01-01T09:00:00.000Z"),
            ("b", "skipped", "2026-01-02T09:00:00.000Z"),
        ] {
            w.run(
                "INSERT INTO routine_runs (id, company_id, routine_id, source, status, \
                   triggered_at, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, 'manual', ?4, ?5, ?5, ?5)",
                &[id, &w.company.to_string(), &routine, status, at],
            )
            .await;
        }
        w.files(one, "project", w.project).await;
        w.files(two, "task", given).await;
        (w, [one, two, later], [given, stuck, done])
    }

    #[tokio::test]
    async fn a_dashboard_says_how_each_stands_and_what_is_loose() {
        let (w, [one, two, _], _) = office().await;
        let loose = w.task("Loose", "todo", &w.ann, false).await;
        let id = loose.to_string();
        w.run("UPDATE issues SET project_id = NULL WHERE id = ?", &[&id])
            .await;
        let _ = w.routine().await;
        let store = &w.state.store;
        let side = store.create_project(w.company, None, "Side", None);
        side.await.unwrap();

        let shown = w.dashboard(&w.ann).await;
        let row = |duty: Uuid| {
            let mut rows = shown["responsibilities"].as_array().unwrap().iter();
            rows.find(|row| id_in(&row["id"]) == duty).unwrap()["rollup"].clone()
        };
        let first = row(one);
        for (name, count) in [
            ("openTasks", 2),
            ("agentTasks", 1),
            ("userTasks", 1),
            ("blockedTasks", 1),
            ("doneTasks", 1),
            ("projects", 1),
            ("routines", 1),
        ] {
            assert_eq!(first[name], count, "{name}");
        }
        assert_eq!(first["overdueProjects"][0]["name"], "Rocket");
        let kinds = first["workSummary"].as_array().unwrap().iter();
        let kinds: Vec<_> = kinds.map(|one| one["kind"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            [
                "project_late",
                "task_blocked",
                "tasks_open_agent",
                "tasks_open_unassigned",
                "tasks_completed_recently",
                "routine_active",
            ]
        );
        let says = |at: usize| first["workSummary"][at]["text"].as_str().unwrap();
        assert_eq!(says(2), "1 open task with Summarizer");
        assert_eq!(
            says(5),
            "Weekly is active, last run was skipped on 2026-01-02"
        );
        assert_eq!(row(two)["openTasks"], 1);
        assert_eq!(shown["proposed"][0]["rollup"]["openTasks"], 0);

        // The task that is under both counts once.
        let totals = &shown["totals"];
        for (name, count) in [
            ("openTasks", 2),
            ("agentTasks", 1),
            ("userTasks", 1),
            ("blockedTasks", 1),
            ("projects", 1),
            ("lateProjects", 1),
        ] {
            assert_eq!(totals[name], count, "{name}");
        }
        let healths = json!({ "behind": 0, "at_risk": 0, "on_track": 0, "not_measured": 2 });
        assert_eq!(totals["byHealth"], healths);

        let left = &shown["loose"];
        assert_eq!(left["openTaskCount"], 1);
        assert_eq!(left["tasks"][0]["id"], json!(loose));
        assert_eq!(left["projectCount"], 1);
        assert_eq!(left["projects"][0]["name"], "Side");
        assert_eq!(left["routineCount"], 1);
        // Ben is responsible for nothing, and sees his own task too.
        let shown = w.dashboard(&w.ben).await;
        assert_eq!(shown["responsibilities"], json!([]));
        assert_eq!(shown["loose"]["openTaskCount"], 4);
        assert_eq!(shown["loose"]["projectCount"], 2);
        assert_eq!(shown["loose"]["routineCount"], 2);
    }

    #[tokio::test]
    async fn the_work_under_one_is_listed() {
        let (w, [one, two, _], [given, _, done]) = office().await;
        let shown = w.whole(one).await;
        let tasks = shown["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 3);
        // Open ones come first.
        assert_eq!(tasks[2]["id"], json!(done));
        assert_eq!(tasks[0]["membership"], "project");
        assert_eq!(tasks[0]["linkId"], Value::Null);
        assert_eq!(shown["tasksTruncated"], false);
        let project = &shown["projects"][0];
        assert_eq!(project["targetDate"], "2020-01-01");
        assert_eq!(project["progress"], json!({ "done": 1, "total": 3 }));
        assert_eq!(project["linkId"], shown["links"][0]["id"]);
        let routine = &shown["routines"][0];
        assert_eq!(routine["membership"], "project");
        // What was skipped never ran.
        let ran = json!({ "outcome": "succeeded", "at": "2026-01-01T09:00:00.000Z" });
        assert_eq!(routine["lastRun"], ran);
        assert_eq!(shown["rollup"]["openTasks"], 2);

        let shown = w.whole(two).await;
        assert_eq!(shown["tasks"][0]["id"], json!(given));
        assert_eq!(shown["tasks"][0]["membership"], "direct");
        assert_eq!(shown["tasks"][0]["linkId"], shown["links"][0]["id"]);
        assert_eq!(shown["projects"], json!([]));
    }

    #[tokio::test]
    async fn what_somebody_cannot_open_is_neither_named_nor_counted() {
        let (w, [one, _, _], _) = office().await;
        w.run("UPDATE projects SET visibility = 'private'", &[])
            .await;
        w.run("DELETE FROM project_access_members", &[]).await;
        let shown = w.whole(one).await;
        assert_eq!(shown["projects"], json!([]));
        assert_eq!(shown["routines"], json!([]));
        assert_eq!(shown["rollup"]["projects"], 0);
        assert_eq!(shown["rollup"]["routines"], 0);
        assert_eq!(shown["rollup"]["overdueProjects"], json!([]));
        assert_eq!(shown["tasks"].as_array().unwrap().len(), 3);
        for task in shown["tasks"].as_array().unwrap() {
            assert_eq!(task["projectId"], Value::Null);
            assert_ne!(task["title"], "Secret");
        }
        let shown = w.dashboard(&w.ann).await;
        assert_eq!(shown["totals"]["projects"], 0);
        assert_eq!(shown["loose"]["projectCount"], 0);
        assert_eq!(shown["loose"]["routineCount"], 0);
    }

    #[tokio::test]
    async fn an_area_is_shown_while_it_is_used() {
        let (w, [one, _, _], _) = office().await;
        let (owner, company) = (board_user_id(&w.ann), w.company.to_string());
        for (id, status) in [
            ("00000000-0000-7000-8000-00000000000a", "active"),
            ("00000000-0000-7000-8000-00000000000b", "archived"),
            ("00000000-0000-7000-8000-00000000000c", "proposed"),
        ] {
            w.run(
                "INSERT INTO responsibility_areas (id, company_id, owner_user_id, title, status, \
                   created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4, '2026-01-01', '2026-01-01')",
                &[id, &company, &owner, status],
            )
            .await;
        }
        let id = one.to_string();
        w.run(
            "UPDATE responsibilities SET health_override = 'behind', \
               area_id = '00000000-0000-7000-8000-00000000000b' WHERE id = ?",
            &[&id],
        )
        .await;
        let shown = w.dashboard(&w.ann).await;
        let areas = shown["areas"].as_array().unwrap();
        let titles: Vec<_> = areas.iter().map(|area| area["title"].clone()).collect();
        assert_eq!(titles, ["active", "archived"]);
        assert_eq!(areas[0]["activeResponsibilities"], 0);
        assert_eq!(areas[1]["activeResponsibilities"], 1);
        assert_eq!(areas[1]["byHealth"]["behind"], 1);
    }
}
