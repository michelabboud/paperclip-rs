//! Secrets and provider vaults under the addresses the TS app uses (W2-34;
//! TS `routes/secrets.ts`). These name no company: it is the one the row
//! belongs to. The work is that of the company addresses.

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_secrets as secrets;

type HandlerResult = Result<Response, ApiError>;
type InCompany = Path<(String, String)>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/secret-provider-configs/{id}",
            get(get_vault).patch(patch_vault).delete(delete_vault),
        )
        .route(
            "/api/secret-provider-configs/{id}/default",
            post(set_default_vault),
        )
        .route(
            "/api/secret-provider-configs/{id}/health",
            post(check_vault),
        )
        .route(
            "/api/secrets/{id}",
            patch(patch_secret).delete(delete_secret),
        )
        .route("/api/secrets/{id}/usage", get(secret_usage))
        .route("/api/secrets/{id}/rotate", post(rotate_secret))
}

/// Where the row is, for people who may open that company. To all others it
/// is missing.
fn place(
    actor: &Actor,
    found: Option<(Uuid, Uuid)>,
    missing: ApiError,
) -> Result<InCompany, ApiError> {
    match found {
        Some((company, id)) if actor.can_access_company(company) => {
            Ok(Path((company.to_string(), id.to_string())))
        }
        _ => Err(missing),
    }
}

async fn vault(state: &AppState, actor: &Actor, raw: &str) -> Result<InCompany, ApiError> {
    actor.require_board()?;
    let row = match Uuid::parse_str(raw) {
        Ok(id) => state.store.get_provider_config(id).await?,
        Err(_) => None,
    };
    let found = row.map(|row| (row.company_id, row.id));
    place(actor, found, secrets::not_found_provider_config())
}

/// Personal secrets are not known here, not even to their owners.
async fn secret(state: &AppState, actor: &Actor, raw: &str) -> Result<InCompany, ApiError> {
    actor.require_board()?;
    let row = match Uuid::parse_str(raw) {
        Ok(id) => state.store.get_secret(id).await?,
        Err(_) => None,
    };
    let row = row.filter(|row| row.scope == "company" && row.deleted_at.is_none());
    let found = row.map(|row| (row.company_id, row.id));
    place(actor, found, ApiError::not_found("secret not found"))
}

async fn get_vault(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let at = vault(&state, &actor, &id).await?;
    secrets::get_provider_config(State(state), actor, at).await
}

async fn patch_vault(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Json<Value>,
) -> HandlerResult {
    let at = vault(&state, &actor, &id).await?;
    secrets::patch_provider_config(State(state), actor, at, body).await
}

async fn delete_vault(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let at = vault(&state, &actor, &id).await?;
    secrets::delete_provider_config(State(state), actor, at).await
}

async fn set_default_vault(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let at = vault(&state, &actor, &id).await?;
    secrets::set_default_provider_config(State(state), actor, at).await
}

async fn check_vault(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let at = vault(&state, &actor, &id).await?;
    secrets::provider_config_health_check(State(state), actor, at).await
}

async fn patch_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Json<Value>,
) -> HandlerResult {
    let at = secret(&state, &actor, &id).await?;
    secrets::patch_secret(State(state), actor, at, body).await
}

/// Says so in words, where the company address answers with nothing.
async fn delete_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let at = secret(&state, &actor, &id).await?;
    secrets::delete_secret(State(state), actor, at).await?;
    Ok(Json(json!({ "ok": true })).into_response())
}

async fn secret_usage(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let at = secret(&state, &actor, &id).await?;
    secrets::secret_usage(State(state), actor, at).await
}

async fn rotate_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Json<Value>,
) -> HandlerResult {
    let at = secret(&state, &actor, &id).await?;
    secrets::rotate_secret_value(State(state), actor, at, body).await
}
