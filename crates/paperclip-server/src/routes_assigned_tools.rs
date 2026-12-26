//! The tools of connected apps for the program of a run (P127; TS
//! `buildPaperclipRuntimeMcpServers`). A run signs in with its own token, and what it
//! may use is looked at for each request. Plan:
//! `docs/plans/parity/p127-assigned-tools.md`.

use std::collections::HashSet;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use paperclip_db::{Store, StoreResult, ToolConnectionRow};
use paperclip_domain::Agent;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_project_tools::run_at_work;
use crate::routes_tool_gateway_execution::{
    ExecOutcome, ExecutionSession, SessionSource, execute_recorded, visible_tools,
};
use crate::services::tool_servers::not_here;

const PROTOCOL: &str = "2025-03-26";
/// Where somebody has to look first (TS `isToolConnectionAttentionHealth`).
const NEEDS_CARE: [&str; 4] = ["degraded", "failed", "error", "missing_secret"];

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/mcp/assigned-tools", post(serve))
}

/// Whether a connection that somebody gave to an agent works for it now.
fn is_ready(connection: &ToolConnectionRow) -> bool {
    // The health of a personal one is that of whoever used it last.
    let is_personal = connection.credential_policy == "per_user";
    connection.enabled
        && connection.status == "active"
        && not_here(connection).is_none()
        && (is_personal || !NEEDS_CARE.contains(&connection.health_status.as_str()))
}

/// The connections that an agent was given and that work.
async fn given_to(store: &Store, company: Uuid, agent: Uuid) -> StoreResult<HashSet<Uuid>> {
    let given = store.list_installs_for_agent_scope(company, agent).await?;
    let given: HashSet<_> = given.into_iter().map(|one| one.connection_id).collect();
    if given.is_empty() {
        return Ok(given);
    }
    let all = store.list_tool_connections(company).await?;
    let ready = all.iter().filter(|one| is_ready(one)).map(|one| one.id);
    Ok(ready.filter(|id| given.contains(id)).collect())
}

/// Whether the program of an agent is told of these tools at all.
pub(crate) async fn may_have_some(store: &Store, agent: &Agent) -> StoreResult<bool> {
    let given = given_to(store, agent.company_id, agent.id).await?;
    Ok(!given.is_empty())
}

async fn session_of(state: &AppState, actor: &Actor) -> Result<ExecutionSession, ApiError> {
    let refused = || ApiError::forbidden("These tools are for an agent's run while it works");
    let run = run_at_work(state, actor).await?.ok_or_else(refused)?;
    let mut project = None;
    if let Some(task) = run.issue_id {
        if !state.store.run_may_use_work(run.id, task).await? {
            return Err(refused());
        }
        project = state.store.get_issue(task).await?.project_id;
    }
    Ok(ExecutionSession {
        company_id: run.company_id,
        agent_id: Some(run.agent_id),
        run_id: Some(run.id),
        issue_id: run.issue_id,
        project_id: project,
        gateway_id: None,
        gateway_token_id: None,
        gateway_public_id: None,
        client_subject_type: None,
        client_subject_id: None,
        client_name: None,
        correlation_id: None,
        mcp_session_id: None,
        originating_agent_id: None,
        responsible_user_id: run.responsible_user_id,
        created_by_user_id: None,
        actor_type: "agent".to_owned(),
        actor_id: run.agent_id.to_string(),
        source: SessionSource::Named,
    })
}

async fn list(state: &AppState, session: &ExecutionSession) -> Result<Value, ApiError> {
    let given = match session.agent_id {
        Some(agent) => given_to(&state.store, session.company_id, agent).await?,
        None => HashSet::new(),
    };
    let tools = visible_tools(state, session, |tool| {
        tool.connection_id.is_some_and(|id| given.contains(&id))
    });
    let tools: Vec<Value> = tools
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .map(|(tool, what)| {
            let mut told = json!({
                "name": tool.name,
                "title": tool.display_name,
                "description": what,
                "inputSchema": tool.parameters_schema
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
            });
            if let Some(hints) = tool.annotations {
                told["annotations"] = hints;
            }
            told
        })
        .collect();
    Ok(json!({ "tools": tools }))
}

fn says(words: &str, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": words }], "isError": is_error })
}

async fn call(
    state: &AppState,
    session: &ExecutionSession,
    params: &Value,
) -> Result<Value, ApiError> {
    let name = params["name"].as_str().unwrap_or("");
    let given = match session.agent_id {
        Some(agent) => given_to(&state.store, session.company_id, agent).await?,
        None => HashSet::new(),
    };
    // What the rules say about it is looked at, and filed, where it is used.
    let all = crate::routes_tool_gateways::build_descriptors(state, session.company_id).await?;
    let tool = all
        .iter()
        .find(|tool| tool.name == name && tool.connection_id.is_some_and(|id| given.contains(&id)));
    let Some(tool) = tool else {
        return Ok(says("There is no such tool for you now", true));
    };
    let input = match &params["arguments"] {
        Value::Null => json!({}),
        input => input.clone(),
    };
    let done = Box::pin(execute_recorded(state, session, tool, input, None, None)).await;
    Ok(match done {
        Ok(ExecOutcome::Completed {
            result_content,
            result_data,
            ..
        }) => {
            let mut told = says(&result_content, false);
            // Programs expect an object there.
            if result_data.is_object() {
                told["structuredContent"] = result_data;
            }
            told
        }
        Ok(ExecOutcome::Failed { error, .. }) | Err(error) => {
            if error.status.is_server_error() {
                tracing::warn!(tool = name, code = %error.reason_code, "a connected tool failed");
            }
            says(&error.message, true)
        }
        Ok(ExecOutcome::Replay { invocation }) => {
            let before = invocation.result_summary.as_ref().map(ToString::to_string);
            says(&before.unwrap_or_default(), false)
        }
    })
}

async fn serve(
    State(state): State<AppState>,
    actor: Actor,
    Json(message): Json<Value>,
) -> Result<Response, ApiError> {
    let session = session_of(&state, &actor).await?;
    let method = message["method"].as_str().unwrap_or_default();
    let id = &message["id"];
    if method.starts_with("notifications/") {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let result = match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "paperclip-assigned-tools", "version": "1" },
        }),
        "ping" => json!({}),
        "tools/list" => list(&state, &session).await?,
        "tools/call" => call(&state, &session, &message["params"]).await?,
        _ => {
            let error = json!({ "code": -32601, "message": "Method not found" });
            let told = json!({ "jsonrpc": "2.0", "id": id, "error": error });
            return Ok(Json(told).into_response());
        }
    };
    Ok(Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response())
}

#[cfg(test)]
mod tests {
    use axum::extract::Path;

    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::routes_tool_onboarding::finish_handler;
    use crate::services::tool_servers::fake::Server;

    impl World {
        async fn asks_assigned(
            &self,
            by: &Actor,
            method: &str,
            params: Value,
        ) -> Result<Value, ApiError> {
            let message = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
            let told = serve(State(self.state.clone()), by.clone(), Json(message)).await?;
            let told = axum::body::to_bytes(told.into_body(), usize::MAX).await;
            Ok(serde_json::from_slice(&told.unwrap()).unwrap())
        }

        async fn assigned(&self, by: &Actor) -> Vec<Value> {
            let told = self.asks_assigned(by, "tools/list", json!({})).await;
            told.unwrap()["result"]["tools"].as_array().unwrap().clone()
        }

        /// Whether a run of the writer is told of these tools.
        async fn has_assigned(&self) -> bool {
            let writer = self.state.store.get_agent(self.writer).await.unwrap();
            may_have_some(&self.state.store, &writer).await.unwrap()
        }
    }

    #[tokio::test]
    async fn a_run_uses_the_connected_apps_that_its_agent_was_given() {
        let (w, server) = (World::new().await, Server::start().await);
        let wanted = json!({
            "link": server.address, "name": "Mail", "authMode": "bearer",
            "credentialValues": { "credentials.authorization": "company-key-one" },
        });
        let (status, made) = w.connects_app(&w.ann, wanted).await;
        assert_eq!(status, 201, "{made}");
        let given = json!({ "title": "One", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let by = w.works_for_ann(task).await;
        // Nobody said yet who may use it.
        assert!(!w.has_assigned().await);
        assert!(w.assigned(&by).await.is_empty());

        let connection = made["connectionId"].as_str().unwrap().to_owned();
        let finish = json!({
            "enabledCatalogEntryIds": [made["catalog"][0]["id"]],
            "askFirstCatalogEntryIds": [], "access": { "agentIds": [w.writer] },
        });
        let at = Path((w.company.to_string(), connection.clone()));
        let state = State(w.state.clone());
        let finished = finish_handler(state, w.ann.clone(), at, Some(Json(finish))).await;
        assert_eq!(status_of(finished), 200);
        assert!(w.has_assigned().await);
        let tools = w.assigned(&by).await;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["title"], "look");
        let call = json!({ "name": tools[0]["name"], "arguments": {} });
        let told = w.asks_assigned(&by, "tools/call", call.clone()).await;
        let told = told.unwrap();
        assert_eq!(told["result"]["isError"], false, "{told}");
        // The fake one says who called. We take our own keys out of what comes back.
        assert_eq!(server.calls()[0].0, "Bearer company-key-one");
        assert!(
            !told.to_string().contains("Bearer company-key-one"),
            "{told}"
        );

        // It is looked at for each call.
        w.run(
            "DELETE FROM tool_connection_installs WHERE connection_id = ?",
            &[&connection],
        )
        .await;
        assert!(w.assigned(&by).await.is_empty());
        let told = w.asks_assigned(&by, "tools/call", call).await.unwrap();
        assert_eq!(told["result"]["isError"], true);
        assert_eq!(server.calls().len(), 1);
        for by in [&w.ann, &w.agent_in(None)] {
            let told = w.asks_assigned(by, "tools/list", json!({})).await;
            assert_eq!(status_of(told), 403);
        }
        w.end_runs().await;
        let told = w.asks_assigned(&by, "tools/list", json!({})).await;
        assert_eq!(status_of(told), 403);
    }
}
