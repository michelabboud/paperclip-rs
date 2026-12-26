//! What an agent's session is to reach on a task (P114; TS
//! `/issues/:id/runner-goal`, `services/runner-goals.ts`). Only Paperclip's own
//! runner keeps such goals, and this server does not run it, so each agent is
//! told not to have them, and why. Plan:
//! `docs/plans/parity/p114-session-goals.md`.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_domain::{Agent, Issue};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_issues::load_issue_by_ref;
use crate::services::task_giving::may_change;

const LONGEST_GOAL: usize = 4_000;
const LONGEST_KEY: usize = 160;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/issues/{ref}/runner-goal", get(goal))
        .route("/api/issues/{ref}/runner-goal/actions", post(act))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Asked {
    agent_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Create,
    Edit,
    Replace,
    Pause,
    Resume,
    Clear,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActionBody {
    request_id: String,
    agent_id: Uuid,
    #[serde(rename = "expectedRevision")]
    _expected_revision: u64,
    action: Action,
    objective: Option<String>,
    #[serde(default, deserialize_with = "said")]
    token_budget: Option<Option<u64>>,
    confirm_replace: Option<bool>,
}

/// `null` is said too, unlike what is left out.
fn said<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<Option<u64>>, D::Error> {
    Option::deserialize(from).map(Some)
}

impl ActionBody {
    fn check(&self) -> Result<(), ApiError> {
        let wrong = |why: &str| Err(ApiError::validation(why.to_owned()));
        let length = |text: &str| text.trim().chars().count();
        if !(1..=LONGEST_KEY).contains(&length(&self.request_id)) {
            return wrong("requestId must have 1 to 160 characters");
        }
        let objective = self.objective.as_deref().map(length);
        if matches!(self.action, Action::Create | Action::Edit | Action::Replace) {
            if !objective.is_some_and(|length| (1..=LONGEST_GOAL).contains(&length)) {
                return wrong("objective must have 1 to 4000 characters");
            }
        } else if objective.is_some() || self.token_budget.is_some() {
            return wrong("Only a goal that is set has an objective or a token budget");
        }
        if self.token_budget == Some(Some(0)) {
            return wrong("tokenBudget must be more than 0");
        }
        if self.action == Action::Replace && self.confirm_replace != Some(true) {
            return wrong("replace requires explicit confirmation");
        }
        Ok(())
    }
}

/// Why this agent has no goals: a word for programs, and one for people.
fn why_none(agent: &Agent) -> (&'static str, &'static str) {
    match agent.adapter_type.as_str() {
        "paperclip_runner" => (
            "runner_unavailable",
            "This server does not run Paperclip Runner, which session goals need.",
        ),
        "opencode_local" => (
            "opencode_structured_goals_unavailable",
            "Unsupported by OpenCode.",
        ),
        "claude_local" | "codex_local" if agent.adapter_config["engine"] == "acp" => (
            "direct_adapter_goal_controller_unavailable",
            "This direct ACP adapter has no live session goal controller.",
        ),
        _ => (
            "persistent_session_goal_extension_required",
            "This runner does not expose a durable session goal lifecycle.",
        ),
    }
}

/// The agent that is named, or the one that has the task, if it is there.
async fn agent_for(
    state: &AppState,
    task: &Issue,
    named: Option<&str>,
) -> Result<Option<Agent>, ApiError> {
    let id = match named.map(str::trim).filter(|named| !named.is_empty()) {
        Some(named) => Uuid::parse_str(named).ok(),
        None => task.assignee_agent_id,
    };
    let Some(id) = id else {
        return Ok(None);
    };
    match state.store.get_agent(id).await {
        Ok(agent) => Ok(Some(agent).filter(|agent| agent.company_id == task.company_id)),
        Err(paperclip_db::StoreError::NotFound(_)) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

async fn goal(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
    Query(asked): Query<Asked>,
) -> Result<Json<Value>, ApiError> {
    let task = load_issue_by_ref(&state, &actor, &reference).await?;
    let agent = agent_for(&state, &task, asked.agent_id.as_deref()).await?;
    let mut session = None;
    let mut run = None;
    if let Some(agent) = &agent {
        let adapter = agent.adapter_type.as_str();
        let store = &state.store;
        session = store.task_session(agent.id, task.id, adapter).await?;
        run = store.run_ahead_on(agent.id, task.id).await?;
    }
    let (code, why) = agent.as_ref().map_or(
        ("no_agent_selected", "Select an agent to use session goals."),
        why_none,
    );
    Ok(Json(json!({
        "issueId": task.id,
        "agentId": agent.as_ref().map(|agent| agent.id),
        "adapterType": agent.as_ref().map(|agent| agent.adapter_type.as_str()),
        "sessionId": session.map(|session| session.id),
        "capability": {
            "availability": "unsupported",
            "verified": true,
            "actions": [],
            "autonomousUpdates": false,
            "persistentAcrossResume": false,
            "maxObjectiveChars": LONGEST_GOAL,
            "tokenBudgetControl": false,
            "usageReporting": false,
            "reasonCode": code,
            "reason": why,
        },
        "goal": null,
        "workingNow": false,
        "activeRunId": run,
        "pendingAction": null,
        "revision": 0,
        "observedAt": null,
    })))
}

async fn act(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let task = load_issue_by_ref(&state, &actor, &reference).await?;
    actor.require_company(task.company_id)?;
    let body: ActionBody = parsed(body)?;
    body.check()?;
    if matches!(&actor, Actor::Agent { agent_id, .. } if *agent_id != body.agent_id) {
        return Err(ApiError::forbidden(
            "Agent can only control its own assigned session goal",
        ));
    }
    may_change(&state, &actor, &task).await?;
    let named = body.agent_id.to_string();
    let Some(agent) = agent_for(&state, &task, Some(&named)).await? else {
        return Err(ApiError::not_found("Agent not found."));
    };
    let (code, why) = if task.assignee_agent_id == Some(agent.id) {
        why_none(&agent)
    } else {
        (
            "agent_not_assigned",
            "The selected agent is not assigned to this issue.",
        )
    };
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    Err(ApiError::detailed(status, why, code, json!({})))
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;

    use super::*;
    use crate::routes_summary_slots::tests::World;

    impl World {
        async fn goal_of(&self, by: &Actor, task: Uuid, agent: Option<&str>) -> Value {
            let asked = Asked {
                agent_id: agent.map(str::to_owned),
            };
            let at = Path(task.to_string());
            let told = goal(State(self.state.clone()), by.clone(), at, Query(asked)).await;
            told.unwrap().0
        }

        async fn acts_on_goal(&self, by: &Actor, task: Uuid, body: Value) -> (u16, Value) {
            let at = Path(task.to_string());
            let told = act(State(self.state.clone()), by.clone(), at, Json(body)).await;
            let answer = told.unwrap_err().into_response();
            let status = answer.status().as_u16();
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
            (status, serde_json::from_slice(&body.unwrap()).unwrap())
        }
    }

    #[tokio::test]
    async fn an_agent_is_said_to_have_no_goals_and_why() {
        let w = World::new().await;
        let given = json!({ "title": "One", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let by = w.works_for_ann(task).await;
        let told = w.goal_of(&w.ann, task, None).await;
        assert_eq!(told["agentId"], json!(w.writer));
        assert_eq!(told["activeRunId"], json!(by.run_id().unwrap()));
        assert_eq!(told["capability"]["availability"], "unsupported");
        for (adapter, config, code) in [
            ("paperclip_runner", "{}", "runner_unavailable"),
            (
                "claude_local",
                r#"{"engine":"acp"}"#,
                "direct_adapter_goal_controller_unavailable",
            ),
            (
                "codex_local",
                "{}",
                "persistent_session_goal_extension_required",
            ),
        ] {
            let set = "UPDATE agents SET adapter_type = ?, adapter_config = ?";
            w.run(set, &[adapter, config]).await;
            let told = w.goal_of(&w.ann, task, None).await;
            assert_eq!(told["capability"]["reasonCode"], code, "{adapter}");
        }
        let nobody = w.goal_of(&w.ann, task, Some("nobody")).await;
        assert_eq!(nobody["agentId"], Value::Null);
        assert_eq!(nobody["capability"]["reasonCode"], "no_agent_selected");
    }

    #[tokio::test]
    async fn a_goal_is_refused_for_the_right_reason() {
        let w = World::new().await;
        let given = json!({ "title": "One", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let body = |more: Value| {
            let mut body = json!({
                "requestId": "r", "agentId": w.writer, "expectedRevision": 0,
                "action": "create", "objective": "Ship it",
            });
            for (key, value) in more.as_object().unwrap() {
                body[key] = value.clone();
            }
            body
        };
        let (status, told) = w.acts_on_goal(&w.ann, task, body(json!({}))).await;
        assert_eq!(status, 422);
        assert_eq!(told["code"], "persistent_session_goal_extension_required");
        for wrong in [
            json!({ "objective": " " }),
            json!({ "objective": "x".repeat(LONGEST_GOAL + 1) }),
            json!({ "action": "pause" }),
            json!({ "action": "replace" }),
            json!({ "action": "leap" }),
            json!({ "tokenBudget": 0 }),
            json!({ "requestId": "" }),
        ] {
            let (status, told) = w.acts_on_goal(&w.ann, task, body(wrong.clone())).await;
            assert_eq!(status, 422, "{wrong}");
            assert_ne!(told["code"], "persistent_session_goal_extension_required");
        }
        let other = json!({ "agentId": Uuid::now_v7() });
        let (status, _) = w.acts_on_goal(&w.ann, task, body(other.clone())).await;
        assert_eq!(status, 404);
        let by = w.works_for_ann(task).await;
        let (status, _) = w.acts_on_goal(&by, task, body(other)).await;
        assert_eq!(status, 403);
        w.run("UPDATE issues SET assignee_agent_id = NULL", &[])
            .await;
        let (_, told) = w.acts_on_goal(&w.ann, task, body(json!({}))).await;
        assert_eq!(told["code"], "agent_not_assigned");
    }
}
