//! Copy the database now (P68; TS `routes/instance-database-backups.ts`).

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::agent_files::to_the_end;
use crate::services::database_backups::{Trigger, copy};

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/instance/database-backups", post(copy_now))
}

pub(crate) async fn copy_now(
    State(state): State<AppState>,
    actor: Actor,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    actor.require_instance_admin()?;
    if state.config.cloud_managed {
        return Err(ApiError::detailed(
            StatusCode::FORBIDDEN,
            "Database backups are platform-managed on cloud-managed instances",
            "database_backups_platform_managed",
            json!({}),
        ));
    }
    // Else half a copy would stay there when they do not wait for it.
    let told = to_the_end(async move { copy(&state, Trigger::Manual).await }).await?;
    Ok((StatusCode::CREATED, Json(told)))
}
