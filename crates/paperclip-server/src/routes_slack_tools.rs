//! Slack for agents, also without the tools of their program, and what the app
//! of a connection may do (P121, plan `docs/plans/parity/p121-slack-reading.md`;
//! TS `routes/slack-tools.ts`).

use axum::extract::{Path, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_db::chat_slack_reading::RunOnTask;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_chat::{
    admission_open, ingress_plaintext, load_endpoint, obj, path_uuid, reject_unknown_keys,
};
use crate::services::slack_api::Slack;
use crate::services::slack_reading::{capabilities, use_tool};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{cid}/slack/endpoints/{id}/capabilities",
            get(show_capabilities),
        )
        .route(
            "/api/companies/{cid}/slack/tasks/{issueId}/tools",
            post(use_slack),
        )
}

fn unkept(told: Value) -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Json(told))
}

async fn show_capabilities(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    actor.require_board()?;
    let company = path_uuid(&company)?;
    let endpoint = load_endpoint(&state, &actor, path_uuid(&id)?).await?;
    let is_it = endpoint.company_id == company && endpoint.provider == "slack";
    if !is_it || !admission_open(&endpoint.status) {
        return Err(ApiError::not_found("Active Slack connection not found"));
    }
    let token = ingress_plaintext(&state, &endpoint, endpoint.bot_token_secret_id).await;
    let token = token.ok_or_else(|| ApiError::not_found("Slack bot credential is unavailable"))?;
    Ok(unkept(capabilities(&Slack::default(), &token).await?))
}

async fn use_slack(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, task)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<impl IntoResponse, ApiError> {
    let of = run_on(&actor, &company, &task)?;
    let (name, args) = read(&body)?;
    let told = use_tool(&state, of, (&name, args), &Slack::default()).await?;
    Ok(unkept(told))
}

/// The run that asks. Whether it works on that task is looked up with its
/// rights.
fn run_on(actor: &Actor, company: &str, task: &str) -> Result<RunOnTask, ApiError> {
    let (company, task) = (path_uuid(company)?, path_uuid(task)?);
    actor.require_company(company)?;
    match actor {
        Actor::Agent {
            agent_id,
            run_id: Some(run),
            ..
        } => Ok(RunOnTask {
            company,
            run: *run,
            agent: *agent_id,
            task,
        }),
        _ => Err(ApiError::forbidden(
            "Slack tools require an authenticated agent run",
        )),
    }
}

/// Which tool, and with what. The connection can stand beside the arguments.
fn read(body: &Value) -> Result<(String, Value), ApiError> {
    let sent = obj(body)?;
    reject_unknown_keys(sent, &["tool", "endpointId", "arguments"])?;
    let name = sent.get("tool").and_then(Value::as_str);
    let name = name.ok_or_else(|| ApiError::validation("tool is required"))?;
    let mut args = sent.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if let (Some(endpoint), Some(args)) = (sent.get("endpointId"), args.as_object_mut())
        && args
            .insert("endpointId".to_owned(), endpoint.clone())
            .is_some_and(|other| other != *endpoint)
    {
        return Err(ApiError::validation("endpointId is there twice"));
    }
    Ok((name.to_owned(), args))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    #[tokio::test]
    async fn only_runs_use_slack_and_only_board_members_look_at_it() {
        let w = World::new().await;
        let ids = (w.company.to_string(), w.project.to_string());
        let told = run_on(&w.ann, &ids.0, &ids.1);
        assert_eq!(status_of(told), 403);
        let chat = w.slack_chat().await;
        let at = |endpoint: String| Path((ids.0.clone(), endpoint));
        for by in [&w.ann, &w.agent_in(None)] {
            let state = State(w.state.clone());
            let told = show_capabilities(state, by.clone(), at(chat.endpoint.to_string())).await;
            // It is not connected yet, which only people get to know.
            let status = if *by == w.ann { 404 } else { 403 };
            assert_eq!(status_of(told), status);
        }
    }

    #[test]
    fn a_request_names_its_tool_and_one_connection() {
        let (name, args) = read(&json!({
            "tool": "slack_user", "endpointId": "e", "arguments": { "user": "U1" },
        }))
        .unwrap();
        assert_eq!(name, "slack_user");
        assert_eq!(args, json!({ "user": "U1", "endpointId": "e" }));
        for bad in [
            json!({}),
            json!({ "tool": "slack_user", "token": "x" }),
            json!({ "tool": "x", "endpointId": "e", "arguments": { "endpointId": "f" } }),
        ] {
            assert_eq!(status_of(read(&bad)), 422, "{bad}");
        }
    }
}
