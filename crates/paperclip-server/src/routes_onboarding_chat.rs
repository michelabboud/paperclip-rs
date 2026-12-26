//! Onboarding chat (W4-33): open the personal conversation with
//! the seeded CEO agent and prepare the one-shot welcome
//! greeting. Substrate slice over the W4-34 seed row — no
//! migration (greeting eligibility is derived: onboarding origin,
//! generation 0, zero live comments).
//!
//! Real here: find-or-create conversation (unnumbered issue row +
//! seed-context description + `issue.conversation_opened`
//! activity), and the greeting transaction (one system welcome
//! comment + one human-only welcome-choice interaction +
//! activities), exactly once.
//!
//! Deferred loudly: the model-voiced greeting run and its
//! claim/settle fences (W4-33b); `wake_assignee` delivery when the
//! human answers the card (interaction substrate — neither POST
//! here enqueues anything); the interview work-lookup and
//! `suggest_tasks` acceptance flows; the legacy greeting-run
//! dedupe read (unreachable in v1: Rust never dispatches greeting
//! runs, `runId` is always null); realtime `publishActivity`.
//! The TS `enableAgentChat` feature gate is omitted (unreachable
//! in current TS: hardcoded true; named divergence). `agentRef`
//! resolution is UUID-only in v1 (slug/ambiguous is a follow-up).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;

type HandlerResult = Result<Response, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/chats/{agent_ref}/onboarding",
            post(open_onboarding_chat),
        )
        .route(
            "/api/companies/{cid}/chats/{agent_ref}/onboarding/greeting",
            post(prepare_greeting),
        )
}

/// TS `assertCompanyAccess` + board-user gate, frozen order:
/// anon 401 → agent-foreign 403 → scoped-key denials → company
/// access 403s (access / active / viewer) → board-user 403.
async fn gate(state: &AppState, actor: &Actor, raw_cid: &str) -> Result<(Uuid, String), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("Unauthorized"));
    }
    let cid = Uuid::parse_str(raw_cid.trim()).map_err(|_| ApiError::resource_not_found())?;

    match actor {
        Actor::Agent {
            company_id: own, ..
        } => {
            if *own != cid {
                return Err(ApiError::forbidden(
                    "Agent key cannot access another company",
                ));
            }
        }
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => {}
        Actor::Board {
            source,
            company_scope,
            restricted_key,
            instance_admin,
            user_id,
            ..
        } => {
            if *source == BoardSource::BoardKey {
                if let Some(scope) = company_scope
                    && *scope != cid
                {
                    return Err(ApiError::detailed(
                        StatusCode::FORBIDDEN,
                        "Board API key is scoped to another company",
                        "company_scope_denied",
                        json!({}),
                    ));
                }
                if *restricted_key {
                    return Err(ApiError::detailed(
                        StatusCode::FORBIDDEN,
                        "Scoped board API key cannot access unrestricted company routes",
                        "scope_denied",
                        json!({}),
                    ));
                }
            }
            if !actor.can_access_company(cid) {
                return Err(ApiError::forbidden(
                    "User does not have access to this company",
                ));
            }
            if !*instance_admin {
                match state
                    .store
                    .get_active_user_company_role(cid, *user_id)
                    .await?
                {
                    Some(Some(role)) if role == "viewer" => {
                        return Err(ApiError::forbidden("Viewer access is read-only"));
                    }
                    Some(_) => {}
                    None => {
                        return Err(ApiError::forbidden(
                            "User does not have active company access",
                        ));
                    }
                }
            }
        }
        Actor::None => unreachable!("anon handled above"),
    }

    let identity = match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => "local-board".to_owned(),
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => return Err(ApiError::forbidden("Board user access required")),
    };
    Ok((cid, identity))
}

pub(crate) async fn resolve_agent(
    state: &AppState,
    cid: Uuid,
    raw_ref: &str,
) -> Result<(Uuid, String), ApiError> {
    let agent_id =
        Uuid::parse_str(raw_ref.trim()).map_err(|_| ApiError::not_found("Agent not found"))?;
    let agent = match state.store.get_agent(agent_id).await {
        Ok(agent) => agent,
        Err(paperclip_db::StoreError::NotFound(_)) => {
            return Err(ApiError::not_found("Agent not found"));
        }
        Err(e) => return Err(e.into()),
    };
    if agent.company_id != cid {
        return Err(ApiError::not_found("Agent not found"));
    }
    Ok((agent.id, agent.name))
}

async fn open_onboarding_chat(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_cid, raw_ref)): Path<(String, String)>,
) -> HandlerResult {
    let (cid, identity) = gate(&state, &actor, &raw_cid).await?;
    let (agent_id, agent_name) = resolve_agent(&state, cid, &raw_ref).await?;
    let issue = state
        .store
        .ensure_onboarding_chat(cid, agent_id, &agent_name, &identity)
        .await?;
    let body: Value =
        serde_json::to_value(&issue).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(body).into_response())
}

async fn prepare_greeting(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_cid, raw_ref)): Path<(String, String)>,
) -> HandlerResult {
    let (cid, identity) = gate(&state, &actor, &raw_cid).await?;
    let (agent_id, agent_name) = resolve_agent(&state, cid, &raw_ref).await?;
    let Some(issue) = state
        .store
        .get_onboarding_conversation(cid, agent_id, &identity)
        .await?
    else {
        return Err(ApiError::not_found("Conversation not found"));
    };
    let started = state
        .store
        .prepare_onboarding_greeting(issue.id, &agent_name)
        .await?;
    Ok(Json(json!({ "started": started, "runId": Value::Null })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use axum::body::to_bytes;
    use paperclip_db::Store;
    use paperclip_domain::{AdapterType, AgentRole};

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-chat-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn fresh_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
    }

    async fn finish(result: Result<Response, ApiError>) -> (StatusCode, Value) {
        let response = result.unwrap_or_else(ApiError::into_response);
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn local_board() -> Actor {
        Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: false,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(company_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id: Uuid::new_v4(),
            company_id,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn member_with_role(state: &AppState, cid: Uuid, role: &str, tag: &str) -> Uuid {
        let user = state
            .store
            .create_user(
                tag,
                &format!("{}-{}@x.io", tag.to_lowercase(), Uuid::new_v4()),
                None,
            )
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
        user.id
    }

    async fn seed_agent(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                name,
                AgentRole::Ceo,
                &AdapterType::new("claude_local").expect("adapter"),
                &json!({}),
                Some("system"),
                false,
            )
            .await
            .expect("agent")
            .id
    }

    fn path(cid: Uuid, agent: Uuid) -> Path<(String, String)> {
        Path((cid.to_string(), agent.to_string()))
    }

    #[tokio::test]
    async fn gate_matrix_exact_strings() {
        let state = fresh_state().await;
        let cid = state
            .store
            .create_company("Gate Co", "GT33")
            .await
            .expect("company")
            .id;
        let other_cid = state
            .store
            .create_company("Other Co", "GO33")
            .await
            .expect("company")
            .id;
        let agent_id = seed_agent(&state, cid, "Ada").await;

        // Anon → 401 "Unauthorized".
        let (status, body) = finish(
            open_onboarding_chat(State(state.clone()), Actor::None, path(cid, agent_id)).await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "Unauthorized");

        // Foreign agent → agent-company 403.
        let (status, body) = finish(
            open_onboarding_chat(
                State(state.clone()),
                agent_actor(other_cid),
                path(cid, agent_id),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "Agent key cannot access another company");

        // Same-company agent → board-user 403.
        let (status, body) = finish(
            open_onboarding_chat(State(state.clone()), agent_actor(cid), path(cid, agent_id)).await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "Board user access required");

        // Stranger board user → access 403.
        let stranger = session_board(Uuid::new_v4(), vec![]);
        let (status, body) =
            finish(open_onboarding_chat(State(state.clone()), stranger, path(cid, agent_id)).await)
                .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "User does not have access to this company");

        // Viewer member → read-only 403.
        let viewer = session_board(
            member_with_role(&state, cid, "viewer", "Viewer").await,
            vec![cid],
        );
        let (status, body) =
            finish(open_onboarding_chat(State(state.clone()), viewer, path(cid, agent_id)).await)
                .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "Viewer access is read-only");

        // Non-UUID agentRef → 404 Agent not found.
        let (status, body) = finish(
            open_onboarding_chat(
                State(state.clone()),
                local_board(),
                Path((cid.to_string(), "ada".to_owned())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Agent not found");

        // Foreign-company agent → identical 404.
        let foreign_agent = seed_agent(&state, other_cid, "Eve").await;
        let (status, body) = finish(
            open_onboarding_chat(
                State(state.clone()),
                local_board(),
                path(cid, foreign_agent),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Agent not found");
    }

    #[tokio::test]
    async fn open_replay_greeting_and_privacy() {
        let state = fresh_state().await;
        let cid = state
            .store
            .create_company("Flow Co", "FL33")
            .await
            .expect("company")
            .id;
        let agent_id = seed_agent(&state, cid, "Ada").await;
        let owner_id = member_with_role(&state, cid, "owner", "Owner").await;
        let owner = session_board(owner_id, vec![cid]);

        // Greeting before open: conversation missing → 404.
        let (status, body) = finish(
            prepare_greeting(State(state.clone()), owner.clone(), path(cid, agent_id)).await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Conversation not found");

        // Open: 200 full row, owner stamped.
        let (status, body) = finish(
            open_onboarding_chat(State(state.clone()), owner.clone(), path(cid, agent_id)).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["title"], "Chat with Ada");
        assert_eq!(body["conversationUserId"], owner_id.to_string());
        let issue_id = body["id"].as_str().expect("issue id").to_owned();

        // Replay: same id.
        let (status, again) = finish(
            open_onboarding_chat(State(state.clone()), owner.clone(), path(cid, agent_id)).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["id"], issue_id);

        // Greeting: started once, then false; runId always null.
        let (status, body) = finish(
            prepare_greeting(State(state.clone()), owner.clone(), path(cid, agent_id)).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "started": true, "runId": Value::Null }));
        let (status, body) = finish(
            prepare_greeting(State(state.clone()), owner.clone(), path(cid, agent_id)).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "started": false, "runId": Value::Null }));

        // Another member has no conversation: 404 (privacy gate).
        let colleague = session_board(
            member_with_role(&state, cid, "member", "Colleague").await,
            vec![cid],
        );
        let (status, body) =
            finish(prepare_greeting(State(state.clone()), colleague, path(cid, agent_id)).await)
                .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Conversation not found");

        // Zero wakeups across open + greeting.
        let wakeups: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM agent_wakeup_requests WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("wakeups");
        assert_eq!(wakeups, 0);
    }

    #[tokio::test]
    async fn local_implicit_board_stamps_local_board_identity() {
        let state = fresh_state().await;
        let cid = state
            .store
            .create_company("Local Co", "LC33")
            .await
            .expect("company")
            .id;
        let agent_id = seed_agent(&state, cid, "Ada").await;

        let (status, body) = finish(
            open_onboarding_chat(State(state.clone()), local_board(), path(cid, agent_id)).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["conversationUserId"], "local-board");

        let (status, body) = finish(
            prepare_greeting(State(state.clone()), local_board(), path(cid, agent_id)).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["started"], true);
    }
}
