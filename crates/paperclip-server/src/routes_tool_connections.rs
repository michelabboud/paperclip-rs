//! Phase 33 C connection READ routes (contract
//! `docs/plans/2026-12-09-phase33-contract.md` E33-11/E33-12):
//! `GET /api/companies/{companyId}/tools/connections` and
//! `GET /api/tool-connections/{connectionId}` over the
//! 0052 `tool_connections` substrate (reads landed in the
//! DB lane, E33-10). Connection writes stay deferred
//! loud with their parent substrates (contract section 6).
//!
//! Gates are board-only reads (bounded divergence
//! E33-11): upstream allows agents capability-filtered
//! reads under `connections:read`; Rust has no
//! connection-capability substrate, so same-company
//! agents answer 403 `board access required` (house
//! `require_company_board` composition) — fail-closed,
//! never unfiltered agent reads. The projection carries
//! exactly the six 0052-backed keys (E33-12); every
//! other upstream `ToolConnection` field is absent
//! (no such columns; no null-stuffing). Credential REFS
//! are returned parsed; secret values never appear.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use serde_json::{Value, json};
use uuid::Uuid;

use paperclip_db::ToolConnectionRow;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{companyId}/tools/connections",
            get(list_tool_connections),
        )
        .route(
            "/api/tool-connections/{connectionId}",
            get(get_tool_connection),
        )
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

/// Malformed company segment answers 404 (no oracle
/// about the id shape; `routes_skill_sources`
/// precedent, verbatim message).
fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

/// Board after the company gate: cross-company answers
/// 404 from `require_company`; same-company agents 403.
fn require_company_board(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    actor.require_board()
}

/// Stored refs TEXT parsed leniently (E33-12): malformed
/// or non-array JSON answers `[]` (fail-closed — fewer
/// refs shown, never invented; `routes_skill_sources`
/// `excludedFolders` precedent).
fn refs_json(text: &str) -> Value {
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(|value| value.is_array())
        .unwrap_or_else(|| json!([]))
}

/// Single route-layer projection (E33-12): exactly the
/// six keys the 0052 columns back. Timestamps echo the
/// stored TEXT verbatim (E33-10).
fn connection_json(row: &ToolConnectionRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "credentialRefs": refs_json(&row.credential_refs),
        "credentialSecretRefs": refs_json(&row.credential_secret_refs),
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

async fn list_tool_connections(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
) -> JsonResult {
    let company_id = parse_company(&company_id)?;
    require_company_board(&actor, company_id)?;
    let rows = state.store.list_tool_connections(company_id).await?;
    let total = state.store.count_tool_connections(company_id).await?;
    let connections: Vec<Value> = rows.iter().map(connection_json).collect();
    // Upstream envelope formula (E33-12): computed from
    // the count query, never hardcoded; 0 today because
    // no hiding filter exists in the read subset.
    let hidden_count = total - connections.len() as i64;
    ok(json!({
        "connections": connections,
        "hiddenCount": hidden_count,
    }))
}

async fn get_tool_connection(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
) -> JsonResult {
    // Malformed id answers the upstream 404 verbatim;
    // uid-form ids are a recorded divergence (UUID
    // only, no uid column in 0052 — E33-11).
    let connection_id = Uuid::parse_str(&connection_id)
        .map_err(|_| ApiError::not_found("Tool connection not found"))?;
    let row = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    // Row-load-before-gate is unavoidable (company
    // unknown until read; E33-11): missing and
    // cross-company both answer 404.
    require_company_board(&actor, row.company_id)?;
    ok(connection_json(&row))
}
