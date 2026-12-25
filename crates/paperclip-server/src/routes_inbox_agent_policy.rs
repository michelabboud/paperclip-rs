//! Which agents a person lets tidy their inbox (W4-37, W4-02; TS
//! `routes/inbox-agent-policy.ts`, and `inbox:manage` of
//! `services/authorization.ts`).

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use paperclip_db::StoreError;
use paperclip_db::inbox_agents::{InboxKeeper, InboxMode, InboxPolicy, PolicyWriter};
use paperclip_domain::{AgentStatus, Issue};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, EVERYBODY};
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_cases::actor_values;
use crate::routes_issues::p13_presence_user;
use crate::services::trust_preset::agent_has_standard_trust;

const MANAGE: &str = "inbox:manage";
const ADMINISTER: &str = "users:manage_permissions";
const MOST_AGENTS: usize = 100;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/users/me/inbox-agent-policy",
            get(read_own).put(write_own),
        )
        .route(
            "/api/companies/{cid}/users/{userId}/inbox-agent-policy",
            get(read_of).put(write_of),
        )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PolicyBody {
    mode: String,
    #[serde(default)]
    allowed_agent_ids: Vec<Uuid>,
}

impl PolicyBody {
    /// What it allows, each agent once.
    fn check(self) -> Result<(InboxMode, Vec<Uuid>), ApiError> {
        let mode = InboxMode::parse(&self.mode)
            .ok_or_else(|| ApiError::validation("mode must be open, allowlist or disabled"))?;
        if self.allowed_agent_ids.len() > MOST_AGENTS {
            return Err(ApiError::validation(format!(
                "allowedAgentIds must have at most {MOST_AGENTS} entries"
            )));
        }
        if mode != InboxMode::Allowlist && !self.allowed_agent_ids.is_empty() {
            return Err(ApiError::validation(
                "allowedAgentIds must be empty when mode is not \"allowlist\"",
            ));
        }
        let mut agents = self.allowed_agent_ids;
        let mut known = BTreeSet::new();
        agents.retain(|agent| known.insert(*agent));
        Ok((mode, agents))
    }
}

async fn company_of(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company = Uuid::parse_str(cid).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    state.store.get_company(company).await?;
    Ok(company)
}

/// The company, and the person whose own inbox it is.
async fn own(state: &AppState, actor: &Actor, cid: &str) -> Result<(Uuid, String), ApiError> {
    let company = company_of(state, actor, cid).await?;
    if !actor.is_board() {
        return Err(ApiError::unauthorized("Board user context required"));
    }
    Ok((company, p13_presence_user(actor)?))
}

/// The company, when `actor` may decide for this member of it.
async fn of_member(
    state: &AppState,
    actor: &Actor,
    cid: &str,
    user: &str,
) -> Result<Uuid, ApiError> {
    let company = company_of(state, actor, cid).await?;
    assert_company_permission(state, actor, company, ADMINISTER).await?;
    match is_member(state, company, user).await? {
        true => Ok(company),
        false => Err(ApiError::not_found(
            "Active company user membership not found",
        )),
    }
}

async fn is_member(state: &AppState, company: Uuid, user: &str) -> Result<bool, StoreError> {
    let found = state.store.find_membership(company, "user", user).await?;
    Ok(found.is_some_and(|found| found["status"] == "active"))
}

/// The policy of a person. Nothing is saved for one that has none.
async fn shown(state: &AppState, company: Uuid, user: &str) -> Answer {
    let saved = state.store.inbox_policy(company, user).await?;
    Ok(Json(match saved {
        Some(policy) => policy.shown,
        None => json!({
            "id": null,
            "companyId": company,
            "userId": user,
            "mode": InboxMode::Open.as_str(),
            "allowedAgentIds": [],
            "materialized": false,
            "createdAt": null,
            "updatedAt": null,
        }),
    }))
}

async fn save(state: &AppState, actor: &Actor, company: Uuid, user: &str, body: Value) -> Answer {
    let body: PolicyBody =
        serde_json::from_value(body).map_err(|err| ApiError::validation(err.to_string()))?;
    let (mode, agents) = body.check()?;
    let (kind, person, agent) = actor_values(actor);
    let by = PolicyWriter {
        kind,
        id: person
            .or(agent.map(|id| id.to_string()))
            .unwrap_or_default(),
        agent,
        run: actor.run_id(),
    };
    let saved = state
        .store
        .save_inbox_policy(company, user, mode, &agents, &by);
    match saved.await? {
        Ok(policy) => Ok(Json(policy.shown)),
        Err(unknown) => Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Inbox agent policy contains agents outside the company",
            "inbox_agent_policy_invalid_agents",
            json!({ "invalidAgentIds": unknown }),
        )),
    }
}

async fn read_own(State(state): State<AppState>, actor: Actor, Path(cid): Path<String>) -> Answer {
    let (company, user) = own(&state, &actor, &cid).await?;
    shown(&state, company, &user).await
}

async fn write_own(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let (company, user) = own(&state, &actor, &cid).await?;
    save(&state, &actor, company, &user, body).await
}

async fn read_of(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, user)): Path<(String, String)>,
) -> Answer {
    let company = of_member(&state, &actor, &cid, &user).await?;
    shown(&state, company, &user).await
}

async fn write_of(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, user)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Answer {
    let company = of_member(&state, &actor, &cid, &user).await?;
    save(&state, &actor, company, &user, body).await
}

/// Why an agent is kept out of an inbox.
fn refuse(code: &str, why: &str) -> ApiError {
    ApiError::detailed(StatusCode::FORBIDDEN, why, code, json!({}))
}

/// Whether a grant of an administrator lets an agent into the inbox of
/// `user`, who it does not work for. Limits that mean nothing here keep it
/// out.
fn grant_covers(grant: &Value, user: &str) -> bool {
    let Some(limits) = grant["scope"].as_object() else {
        return grant["scope"].is_null();
    };
    limits.iter().all(|(key, value)| match key.as_str() {
        "userId" => value == user,
        "userIds" => value
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == user)),
        "responsibleUserOnly" => value == false,
        _ => false,
    })
}

/// Whose inbox `actor` puts a task away in, and as whom. A person has their
/// own, whomever they name. An agent has that of the person it works for,
/// unless it names another one.
pub(crate) async fn inbox_target(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    named: Option<String>,
) -> Result<(String, InboxKeeper), ApiError> {
    let Actor::Agent {
        agent_id,
        responsible_user_id,
        run_id,
        ..
    } = actor
    else {
        return Ok((p13_presence_user(actor)?, InboxKeeper::default()));
    };
    let (store, company) = (&state.store, issue.company_id);
    let trimmed = responsible_user_id.trim();
    let nobody = ["", "unknown", EVERYBODY].contains(&trimmed);
    let responsible = (!nobody).then_some(trimmed);
    let user = named.or_else(|| responsible.map(str::to_owned));
    let Some(user) = user else {
        return Err(refuse(
            "inbox_target_user_unresolved",
            "Inbox target user could not be resolved",
        ));
    };
    let is_own = responsible == Some(user.as_str());
    let missing = match is_own {
        true => "inbox_agent_not_allowed",
        false => "inbox_cross_user_grant_required",
    };

    if !agent_has_standard_trust(store, company, *agent_id, *run_id).await? {
        return Err(refuse(
            "inbox_agent_not_allowed",
            "Low-trust work cannot manage an inbox.",
        ));
    }
    let agent = store.get_agent(*agent_id).await?;
    if [AgentStatus::PendingApproval, AgentStatus::Terminated].contains(&agent.status) {
        return Err(refuse(
            missing,
            "Actor agent is not active in the target company.",
        ));
    }
    // The person at an installation without sign-in has no membership.
    let is_local = is_own && user == "local-board";
    if !is_local && !is_member(state, company, &user).await? {
        return Err(refuse(
            missing,
            "The person whose inbox was requested is not an active member of this company.",
        ));
    }

    let policy = store.inbox_policy(company, &user).await?;
    let keeper = |allowed_by: &str| InboxKeeper {
        agent: Some(*agent_id),
        run: *run_id,
        allowed_by: Some(allowed_by.to_owned()),
    };
    if !is_own {
        // An administrator can let an agent in whatever the person says.
        let grants = store
            .list_principal_grants(company, "agent", &agent_id.to_string())
            .await?;
        let mut grants = grants
            .iter()
            .filter(|grant| grant["permissionKey"] == MANAGE);
        if grants.any(|grant| grant_covers(grant, &user)) {
            return Ok((user, keeper("grant_override")));
        }
    }
    if let Some(policy) = &policy
        && !policy.allows(*agent_id)
    {
        return Err(kept_out_by(policy));
    }
    match policy {
        Some(policy) => Ok((user, keeper(policy.mode.as_str()))),
        None if is_own => Ok((user, keeper(InboxMode::Open.as_str()))),
        // Nobody asked them yet.
        None => Err(refuse(missing, "Missing permission: inbox:manage.")),
    }
}

fn kept_out_by(policy: &InboxPolicy) -> ApiError {
    match policy.mode {
        InboxMode::Disabled => refuse(
            "inbox_management_disabled",
            "This person has turned off agent management of their inbox.",
        ),
        _ => refuse(
            "inbox_agent_not_allowed",
            "This agent is not on the list of agents this person allows to manage their inbox.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    fn code_of<T: std::fmt::Debug>(answer: Result<T, ApiError>) -> String {
        match answer.unwrap_err() {
            ApiError::Detailed { code, .. } => code,
            other => panic!("{other}"),
        }
    }

    impl World {
        async fn own_policy(&self, by: &Actor) -> Answer {
            let company = Path(self.company.to_string());
            read_own(State(self.state.clone()), by.clone(), company).await
        }

        async fn allow(&self, by: &Actor, body: Value) -> Answer {
            let company = Path(self.company.to_string());
            write_own(State(self.state.clone()), by.clone(), company, Json(body)).await
        }

        fn agent_for(&self, person: &str) -> Actor {
            Actor::Agent {
                agent_id: self.writer,
                company_id: self.company,
                responsible_user_id: person.to_owned(),
                run_id: None,
                relayed_human_user_id: None,
            }
        }

        async fn enter(
            &self,
            by: &Actor,
            named: Option<&str>,
        ) -> Result<(String, InboxKeeper), ApiError> {
            let task = self.task("Read me", "todo", &self.ann, false).await;
            let task = self.state.store.get_issue(task).await.unwrap();
            inbox_target(&self.state, by, &task, named.map(str::to_owned)).await
        }

        async fn grant(&self, scope: Option<Value>) {
            let (store, agent) = (&self.state.store, self.writer.to_string());
            let grants = [(MANAGE.to_owned(), scope)];
            store
                .set_principal_grants(self.company, "agent", &agent, &grants, None)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn everybody_has_a_policy_of_their_own() {
        let w = World::new().await;
        for _ in 0..2 {
            let open = w.own_policy(&w.ann).await.unwrap();
            assert_eq!(open["mode"], "open");
            assert_eq!(open["materialized"], false);
            assert_eq!(open["id"], json!(null));
        }
        let some = json!({ "mode": "allowlist", "allowedAgentIds": [w.writer, w.writer] });
        let saved = w.allow(&w.ann, some).await.unwrap();
        assert_eq!(saved["allowedAgentIds"], json!([w.writer]));
        assert_eq!(saved["materialized"], true);
        assert_eq!(w.own_policy(&w.ann).await.unwrap().0, saved.0);
        assert_eq!(w.own_policy(&w.ben).await.unwrap()["materialized"], false);

        // Saving it again keeps the row.
        let open = json!({ "mode": "open" });
        let again = w.allow(&w.ann, open).await.unwrap();
        assert_eq!(id_in(&again["id"]), id_in(&saved["id"]));
        assert_eq!(again["allowedAgentIds"], json!([]));
        assert_eq!(status_of(w.own_policy(&w.agent_for("")).await), 401);
        assert_eq!(status_of(w.own_policy(&Actor::None).await), 401);
    }

    #[tokio::test]
    async fn a_policy_that_makes_no_sense_is_refused() {
        let w = World::new().await;
        let other = w.state.store.create_company("Other", "OTH").await.unwrap();
        for bad in [
            json!({}),
            json!({ "mode": "closed" }),
            json!({ "mode": "open", "allowedAgentIds": [w.writer] }),
            json!({ "mode": "allowlist", "allowedAgentIds": ["me"] }),
            json!({ "mode": "allowlist", "allowedAgentIds": vec![w.writer; 101] }),
            json!({ "mode": "open", "userId": other.id }),
        ] {
            assert_eq!(status_of(w.allow(&w.ann, bad).await), 422);
        }
        let foreign = json!({ "mode": "allowlist", "allowedAgentIds": [Uuid::now_v7()] });
        let refused = w.allow(&w.ann, foreign).await;
        assert_eq!(code_of(refused), "inbox_agent_policy_invalid_agents");
        assert_eq!(w.own_policy(&w.ann).await.unwrap()["materialized"], false);
    }

    #[tokio::test]
    async fn only_who_manages_members_decides_for_them() {
        let w = World::new().await;
        let ben = p13_presence_user(&w.ben).unwrap();
        let of = |user: &str| Path((w.company.to_string(), user.to_owned()));
        let read = |by: &Actor, user: &str| read_of(State(w.state.clone()), by.clone(), of(user));
        assert_eq!(status_of(read(&w.ann, &ben).await), 403);
        w.run(
            "UPDATE company_memberships SET membership_role = 'owner' WHERE principal_id <> ?",
            &[&ben],
        )
        .await;
        assert_eq!(read(&w.ann, &ben).await.unwrap()["userId"], json!(ben));
        let off = Json(json!({ "mode": "disabled" }));
        let saved = write_of(State(w.state.clone()), w.ann.clone(), of(&ben), off);
        assert_eq!(saved.await.unwrap()["mode"], "disabled");
        assert_eq!(w.own_policy(&w.ben).await.unwrap()["mode"], "disabled");
        for nobody in ["me too", &Uuid::now_v7().to_string()] {
            assert_eq!(status_of(read(&w.ann, nobody).await), 404);
        }
        w.run(
            "UPDATE company_memberships SET status = 'suspended' WHERE principal_id = ?",
            &[&ben],
        )
        .await;
        assert_eq!(status_of(read(&w.ann, &ben).await), 404);
    }

    #[tokio::test]
    async fn an_agent_is_let_in_by_the_person_it_works_for() {
        let w = World::new().await;
        let ann = p13_presence_user(&w.ann).unwrap();
        let agent = w.agent_for(&ann);
        let (user, by) = w.enter(&agent, None).await.unwrap();
        assert_eq!((user.as_str(), by.agent), (ann.as_str(), Some(w.writer)));
        assert_eq!(by.allowed_by.as_deref(), Some("open"));
        for nobody in ["", "unknown", EVERYBODY] {
            let refused = w.enter(&w.agent_for(nobody), None).await;
            assert_eq!(code_of(refused), "inbox_target_user_unresolved");
        }

        let none = json!({ "mode": "allowlist", "allowedAgentIds": [] });
        let _ = w.allow(&w.ann, none).await.unwrap();
        let refused = w.enter(&agent, None).await;
        assert_eq!(code_of(refused), "inbox_agent_not_allowed");
        let this = json!({ "mode": "allowlist", "allowedAgentIds": [w.writer] });
        let _ = w.allow(&w.ann, this).await.unwrap();
        assert!(w.enter(&agent, None).await.is_ok());
        let _ = w
            .allow(&w.ann, json!({ "mode": "disabled" }))
            .await
            .unwrap();
        // A grant does not overrule the person it works for.
        w.grant(None).await;
        let refused = w.enter(&agent, None).await;
        assert_eq!(code_of(refused), "inbox_management_disabled");
    }

    #[tokio::test]
    async fn neither_viewers_nor_low_trust_agents_change_anything() {
        let w = World::new().await;
        let open = json!({ "mode": "open" });
        assert_eq!(status_of(w.allow(&w.viewer(), open).await), 403);
        let agent = w.agent_for(&p13_presence_user(&w.ann).unwrap());
        assert!(w.enter(&agent, None).await.is_ok());
        w.distrust().await;
        assert_eq!(status_of(w.enter(&agent, None).await), 403);
        assert_eq!(w.own_policy(&w.ben).await.unwrap()["materialized"], false);
    }

    #[tokio::test]
    async fn an_agent_needs_leave_for_the_inbox_of_another() {
        let w = World::new().await;
        let ben = p13_presence_user(&w.ben).unwrap();
        let agent = w.agent_for(&p13_presence_user(&w.ann).unwrap());
        // Nothing saved is not leave.
        let refused = w.enter(&agent, Some(&ben)).await;
        assert_eq!(code_of(refused), "inbox_cross_user_grant_required");
        let _ = w.allow(&w.ben, json!({ "mode": "open" })).await.unwrap();
        assert_eq!(w.enter(&agent, Some(&ben)).await.unwrap().0, ben);
        let _ = w
            .allow(&w.ben, json!({ "mode": "disabled" }))
            .await
            .unwrap();
        for useless in [
            json!({ "responsibleUserOnly": true }),
            json!({ "userId": "somebody" }),
            json!({ "projectId": w.project }),
        ] {
            w.grant(Some(useless)).await;
            let refused = w.enter(&agent, Some(&ben)).await;
            assert_eq!(code_of(refused), "inbox_management_disabled");
        }
        w.grant(Some(json!({ "userIds": [ben] }))).await;
        let (_, by) = w.enter(&agent, Some(&ben)).await.unwrap();
        assert_eq!(by.allowed_by.as_deref(), Some("grant_override"));
        let refused = w.enter(&agent, Some("somebody")).await;
        assert_eq!(code_of(refused), "inbox_cross_user_grant_required");

        // People stay in their own.
        let (user, by) = w.enter(&w.ann, Some(&ben)).await.unwrap();
        assert_ne!(user, ben);
        assert_eq!(by.agent, None);
    }
}
