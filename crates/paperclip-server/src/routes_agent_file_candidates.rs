//! Instructions that a run wrote and that were not saved, for a person to
//! settle (P16 step 4). TS `candidates` in `routes/agents.ts`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use paperclip_db::agent_file_copies::{CopyEnd, CopyState, FileCopy};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_file_edits::put_file;
use crate::routes_agent_instructions::{parsed, readable, said};
use crate::services::agent_file_edits::told;
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::agent_instructions::Place;

type Answer = Result<Json<Value>, ApiError>;

/// `legacy` is TS's word for one whose text was kept, and what its page
/// offers to settle.
fn shown(copy: &FileCopy) -> Value {
    let is_kept = copy.state == CopyState::Conflict;
    json!({
        "runId": copy.run_id,
        "entryFile": copy.entry_file,
        "baseRevisionId": null,
        "baseHash": copy.entry_hash.as_deref().unwrap_or_default(),
        "state": copy.state.as_str(),
        "candidateHash": copy.candidate_hash,
        "contract": if is_kept { "legacy" } else { "agent_files" },
        "content": copy.candidate,
        "errorCode": copy.error_code,
        "errorMessage": copy.error_message,
        "createdAt": copy.created_at,
        "updatedAt": copy.updated_at,
    })
}

pub(crate) async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Answer {
    let (agent, _) = readable(&state, &actor, &id).await?;
    let store = &state.store;
    let all = store
        .unsaved_file_copies(agent.company_id, agent.id)
        .await?;
    Ok(Json(all.iter().map(shown).collect()))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolveBody {
    // Null is an entry file that is not there; missing is not having looked.
    #[serde(default, deserialize_with = "said")]
    base_revision_id: Option<Option<String>>,
    content: String,
}

/// Save what a person made of it, as any other change of the instructions.
pub(crate) async fn resolve(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, run_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Answer {
    to_the_end(do_resolve(
        State(state),
        actor,
        Path((id, run_id)),
        Json(body),
    ))
    .await
}

async fn do_resolve(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, run_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Answer {
    let run_id = Uuid::parse_str(&run_id)
        .map_err(|_| ApiError::validation("Invalid instruction candidate run id"))?;
    let body: ResolveBody = parsed(body)?;
    let base = (body.base_revision_id)
        .ok_or_else(|| ApiError::validation("field baseRevisionId is required"))?;
    let (agent, owner) = readable(&state, &actor, &id).await?;
    let copy = state.store.file_copy(run_id).await?;
    let copy = copy.filter(|copy| copy.agent_id == agent.id);
    let copy = copy.ok_or_else(|| ApiError::not_found("Instruction candidate not found"))?;
    if copy.state != CopyState::Conflict {
        return Err(told(
            StatusCode::CONFLICT,
            "There is nothing of this run left to settle",
            "INSTRUCTION_CANDIDATE_SETTLED",
            json!({ "state": copy.state.as_str() }),
        ));
    }
    // The entry file may have another name by now.
    let config = agent.adapter_config;
    let place = blocking(move || Ok(Place::of(&owner, &config).found(&owner, &config)?)).await?;
    let change = json!({
        "path": place.entry, "content": body.content, "baseRevisionId": base,
    });
    let saved = put_file(State(state.clone()), actor, Path(id), Json(change)).await?;
    let end = CopyEnd {
        state: CopyState::Resolved,
        candidate: None,
        error: None,
    };
    state.store.end_file_copy(&copy, &end).await?;
    Ok(saved)
}
