//! What the commands of a workspace did and wrote (W2-40 E4; TS
//! `routes/execution-workspaces.ts:295` and `routes/agents.ts:8008-8043`).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_mcp5::readable_workspace;
use crate::services::agent_config::masked;
use crate::services::authorization::require_readable_run;

const LOG_PART: usize = 256_000;
const LOG_PART_MAX: usize = 1024 * 1024;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/execution-workspaces/{id}/workspace-operations",
            get(of_workspace),
        )
        .route(
            "/api/heartbeat-runs/{run_id}/workspace-operations",
            get(of_run),
        )
        .route("/api/workspace-operations/{id}/log", get(log))
}

/// What can be a secret in a command is masked, as where it is set up.
fn shown(all: Vec<Value>) -> Json<Value> {
    let all = all.into_iter().map(|mut operation| {
        operation["command"] = masked(&operation["command"]);
        operation
    });
    Json(all.collect())
}

async fn of_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (id, ..) = readable_workspace(&state, &actor, &id).await?;
    Ok(shown(state.store.task_workspace_operations(id).await?))
}

async fn of_run(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let run_id = Uuid::parse_str(&run_id).map_err(|_| ApiError::resource_not_found())?;
    require_readable_run(&state.store, &actor, run_id).await?;
    let all = state.store.run_workspace_operations(run_id).await?;
    // Its workspace may be hidden for more tasks than the one of the run.
    let mut readable = Vec::new();
    for operation in all {
        let id = operation["executionWorkspaceId"].as_str();
        if let Some(id) = id
            && readable_workspace(&state, &actor, id).await.is_ok()
        {
            readable.push(operation);
        }
    }
    Ok(shown(readable))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogPart {
    offset: Option<usize>,
    limit_bytes: Option<usize>,
}

/// The part of a text from `offset`, of whole characters, and where the next
/// one begins.
fn part_of(text: &str, offset: usize, limit: usize) -> (&str, Option<usize>) {
    let start = text.ceil_char_boundary(offset.min(text.len()));
    let mut end = text.floor_char_boundary(start.saturating_add(limit).min(text.len()));
    if end == start && start < text.len() {
        // One character at least, or a reader never comes to the end.
        end = text.ceil_char_boundary(start + 1);
    }
    (&text[start..end], (end < text.len()).then_some(end))
}

async fn log(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(part): Query<LogPart>,
) -> Result<Json<Value>, ApiError> {
    let missing = || ApiError::not_found("Workspace operation not found");
    let id = Uuid::parse_str(&id).map_err(|_| missing())?;
    let found = state.store.workspace_operation_log(id).await?;
    let (workspace, text) = found.ok_or_else(missing)?;
    let readable = readable_workspace(&state, &actor, &workspace.to_string()).await;
    readable.map_err(|_| missing())?;
    let text = text.ok_or_else(|| ApiError::not_found("Workspace operation log not found"))?;
    let limit = part.limit_bytes.unwrap_or(LOG_PART).clamp(1, LOG_PART_MAX);
    let (content, next) = part_of(&text, part.offset.unwrap_or(0), limit);
    let mut told = json!({
        "operationId": id, "store": "database", "logRef": id, "content": content,
    });
    if let Some(next) = next {
        told["nextOffset"] = json!(next);
    }
    Ok(Json(told))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_is_read_in_parts_of_whole_characters() {
        for (offset, limit, expected) in [
            (0, 100, ("aéb", None)),
            (0, 2, ("a", Some(1))),
            (1, 1, ("é", Some(3))),
            (2, 5, ("b", None)),
            (9, 5, ("", None)),
        ] {
            assert_eq!(part_of("aéb", offset, limit), expected, "{offset} {limit}");
        }
    }
}
