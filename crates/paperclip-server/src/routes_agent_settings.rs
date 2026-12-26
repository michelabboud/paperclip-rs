//! The settings of agents with their history, going back to earlier ones,
//! and what an agent is allowed (P15). Plan and what differs from TS:
//! `docs/plans/parity/p15-agent-settings-history.md`.

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::{get, patch, post};
use hmac::{Hmac, KeyInit, Mac};
use paperclip_db::agent_settings::{
    AgentSettings, MASKED_FIELDS, PermissionsChange, PermissionsOutcome, SettingsChange,
};
use paperclip_domain::Agent;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::{assert_company_permission, effective_grant_keys, permission_held};
use crate::routes_agent_instructions::{owner_of, require_host_right};
use crate::routes_core::{
    agent_value, changed_keys, check_account, check_named_secrets, fetch_agent, path_uuid,
    require_agent_manager, save_settings,
};
use crate::routes_privacy::note_change;
use crate::services::agent_config::{masked, masked_places, unmasked};
use crate::services::authorization::issue_creator;
use crate::services::trust_preset::{agent_has_standard_trust, validate_trust_policy};

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/agent-configurations",
            get(list_configurations),
        )
        .route("/api/agents/{id}/configuration", get(get_configuration))
        .route("/api/agents/{id}/config-revisions", get(list_revisions))
        .route(
            "/api/agents/{id}/config-revisions/{revision}",
            get(get_revision),
        )
        .route(
            "/api/agents/{id}/config-revisions/{revision}/rollback",
            post(roll_back),
        )
        .route("/api/agents/{id}/permissions", patch(change_permissions))
}

/// What changes with every change to the settings, secrets included, and
/// tells nothing about them.
pub(crate) fn fingerprint(state: &AppState, of: &AgentSettings) -> Result<String, ApiError> {
    let secret = state.decision_signing_secret.as_bytes();
    let mut mac = Hmac::<Sha256>::new_from_slice(secret)
        .map_err(|_| ApiError::internal("the settings cannot be marked"))?;
    mac.update(b"agent-configuration-v1:");
    mac.update(
        json!([of.id, of.settings, of.permissions])
            .to_string()
            .as_bytes(),
    );
    let mark = mac.finalize().into_bytes();
    Ok(mark.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Settings without the secrets in them.
fn shown_settings(settings: &Value) -> Value {
    let mut shown = settings.clone();
    for field in MASKED_FIELDS {
        shown[field] = masked(&settings[field]);
    }
    shown
}

fn shown(state: &AppState, of: &AgentSettings) -> Result<Value, ApiError> {
    let mut shown = shown_settings(&of.settings);
    shown["id"] = json!(of.id);
    shown["companyId"] = json!(of.company_id);
    shown["status"] = json!(of.status);
    shown["permissions"] = of.permissions.clone();
    shown["updatedAt"] = json!(of.updated_at);
    shown["configurationRevision"] = json!(fingerprint(state, of)?);
    Ok(shown)
}

fn shown_revision(mut revision: Value) -> Value {
    for side in ["beforeConfig", "afterConfig"] {
        revision[side] = shown_settings(&revision[side]);
    }
    revision
}

/// People see the settings of their company's agents, and an agent its own.
/// Those of others take a right to it, and work of standard trust.
pub(crate) async fn require_reader(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    of: Option<Uuid>,
) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    let Actor::Agent {
        agent_id, run_id, ..
    } = actor
    else {
        return actor.require_board();
    };
    if of == Some(*agent_id) {
        return Ok(());
    }
    let held = effective_grant_keys(state, actor, company_id).await?;
    let may = ["agents:read", "agents:configure", "agents:suggest-changes"]
        .iter()
        .any(|key| held.contains(*key));
    if may && agent_has_standard_trust(&state.store, company_id, *agent_id, *run_id).await? {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "You need permission to view this agent's settings.",
    ))
}

async fn readable(state: &AppState, actor: &Actor, id: &str) -> Result<Agent, ApiError> {
    let agent = fetch_agent(&state.store, path_uuid(id)?).await?;
    require_reader(state, actor, agent.company_id, Some(agent.id)).await?;
    Ok(agent)
}

async fn list_configurations(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Answer {
    let company_id = path_uuid(&cid)?;
    require_reader(&state, &actor, company_id, None).await?;
    let all = state.store.company_agent_settings(company_id).await?;
    let all: Vec<Value> = all
        .iter()
        .map(|one| shown(&state, one))
        .collect::<Result<_, _>>()?;
    Ok(Json(json!(all)))
}

async fn get_configuration(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Answer {
    let agent = readable(&state, &actor, &id).await?;
    let settings = state.store.agent_settings(agent.id).await?;
    Ok(Json(shown(&state, &settings)?))
}

async fn list_revisions(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Answer {
    let agent = readable(&state, &actor, &id).await?;
    let all = state.store.agent_revisions(agent.id).await?;
    let all: Vec<Value> = all.into_iter().map(shown_revision).collect();
    Ok(Json(json!(all)))
}

async fn revision_of(state: &AppState, agent: &Agent, revision: &str) -> Result<Value, ApiError> {
    let none = || ApiError::not_found("Revision not found");
    let id = Uuid::parse_str(revision).map_err(|_| none())?;
    let found = state.store.agent_revision(agent.id, id).await?;
    found.ok_or_else(none)
}

async fn get_revision(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, revision)): Path<(String, String)>,
) -> Answer {
    let agent = readable(&state, &actor, &id).await?;
    let revision = revision_of(&state, &agent, &revision).await?;
    Ok(Json(shown_revision(revision)))
}

/// All settings of an agent, unless they are others by now than when the
/// agent was read.
pub(crate) async fn settings_as_read(state: &AppState, agent: &Agent) -> Result<Value, ApiError> {
    let now = state.store.agent_settings(agent.id).await?.settings;
    if now["adapterConfig"] != agent.adapter_config || now["runtimeConfig"] != agent.runtime_config
    {
        return Err(ApiError::conflict(
            "Agent configuration changed meanwhile. Reload it and try again.",
        ));
    }
    Ok(now)
}

/// Give an agent the settings it had after a change. A secret in them is
/// not kept in history, so the one that is there now stays, and the answer
/// says where: a whole command or address with a secret in it is one.
pub(crate) async fn roll_back(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, revision)): Path<(String, String)>,
) -> Answer {
    let agent = fetch_agent(&state.store, path_uuid(&id)?).await?;
    actor.require_company(agent.company_id)?;
    actor.require_board()?;
    assert_company_permission(&state, &actor, agent.company_id, "agents:configure").await?;
    let revision = revision_of(&state, &agent, &revision).await?;
    let to = &revision["afterConfig"];
    let now = state.store.agent_settings(agent.id).await?;
    if to["adapterType"] != now.settings["adapterType"] {
        return Err(ApiError::validation(
            "This revision is for another kind of adapter than the agent has now.",
        ));
    }
    let owner = owner_of(&state, &agent);
    for settings in [to, &now.settings] {
        require_host_right(&actor, &owner, &settings["adapterConfig"])?;
    }
    let mut body = json!({});
    for field in ["name", "role", "title", "reportsTo", "capabilities"] {
        body[field] = to[field].clone();
    }
    for field in ["adapterConfig", "runtimeConfig"] {
        body[field] = unmasked(&to[field], &now.settings[field]).map_err(|_| {
            ApiError::validation(
                "This revision has secrets that are not kept in history, and the agent does not \
                 have them any more. Change its settings by hand.",
            )
        })?;
    }
    // History from before agents had one says nothing about it.
    if !to["appearance"].is_null() {
        body["appearance"] = to["appearance"].clone();
    }
    if to["budgetMonthlyCents"] != now.settings["budgetMonthlyCents"] {
        body["budgetMonthlyCents"] = to["budgetMonthlyCents"].clone();
    }
    let kept = masked_places(&json!({
        "adapterConfig": to["adapterConfig"], "runtimeConfig": to["runtimeConfig"],
    }));
    let revision_id = revision["id"].as_str().unwrap_or_default();
    let change = SettingsChange {
        by: issue_creator(&actor),
        source: Some("rollback"),
        rolled_back_from: Uuid::parse_str(revision_id).ok(),
        from: Some(now.settings),
    };
    check_account(&state, &actor, &agent, &body).await?;
    check_named_secrets(&state, &actor, &agent, &body).await?;
    let updated = save_settings(&state, &agent, &body, change).await?;
    let details = json!({ "revisionId": revision_id, "keptAsTheyWere": kept });
    note_change(
        &state,
        &actor,
        agent.company_id,
        "agent.config_rolled_back",
        ("agent", agent.id),
        &details,
    )
    .await;
    let mut value = agent_value(&actor, &updated)?;
    if !kept.is_empty() {
        let kept = kept.iter().map(|field| {
            json!({
                "code": "secret_kept", "field": field,
                "message": "History does not keep secrets. This setting stayed as it was before.",
            })
        });
        value["configurationWarnings"] = kept.collect();
    }
    Ok(Json(value))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionsBody {
    can_create_agents: bool,
    can_create_skills: Option<bool>,
    can_assign_tasks: bool,
    trust_preset: Option<String>,
    authorization_policy: Option<Value>,
    interactions: Option<Value>,
}

async fn change_permissions(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let agent = fetch_agent(&state.store, path_uuid(&id)?).await?;
    let company_id = agent.company_id;
    require_agent_manager(&state, &actor, company_id).await?;
    let sent: PermissionsBody =
        serde_json::from_value(body.clone()).map_err(|_| ApiError::validation("invalid body"))?;
    if sent.interactions.is_some() {
        return Err(ApiError::validation(
            "Use /api/agents/:id/interaction-permissions to change interaction permissions",
        ));
    }
    validate_trust_policy(&body)
        .map_err(|why| ApiError::validation(format!("invalid trust settings: {why}")))?;
    let change = PermissionsChange {
        can_create_agents: sent.can_create_agents,
        can_create_skills: sent.can_create_skills,
        can_assign_tasks: sent.can_assign_tasks,
        trust_preset: sent.trust_preset,
        authorization_policy: sent.authorization_policy,
        may_give_assigning: permission_held(&state, &actor, company_id, "tasks:assign").await?,
        user_id: issue_creator(&actor).user_id,
    };
    let assigns = match state.store.set_agent_permissions(agent.id, &change).await? {
        PermissionsOutcome::Saved(assigns) => assigns,
        PermissionsOutcome::WrongStatus => {
            return Err(ApiError::conflict(
                "Permissions of an agent that waits for approval or has left cannot be changed",
            ));
        }
        PermissionsOutcome::NoMember => {
            return Err(ApiError::conflict("Agent company membership is not active"));
        }
        PermissionsOutcome::NotTheirsToGive => {
            return Err(ApiError::forbidden("Missing permission: tasks:assign"));
        }
    };
    let now = state.store.agent_settings(agent.id).await?;
    let allowed = &now.permissions;
    let details = json!({
        "changedKeys": changed_keys(&body)["changedKeys"],
        "canCreateAgents": allowed["canCreateAgents"],
        "canCreateSkills": allowed["canCreateSkills"],
        "canAssignTasks": assigns,
        "trustPreset": allowed["trustPreset"].as_str().unwrap_or("standard"),
    });
    note_change(
        &state,
        &actor,
        company_id,
        "agent.permissions_updated",
        ("agent", agent.id),
        &details,
    )
    .await;
    let agent = fetch_agent(&state.store, agent.id).await?;
    let mut value = agent_value(&actor, &agent)?;
    value["permissions"] = allowed.clone();
    value["access"] = access_of(&state, &agent, allowed).await?;
    Ok(Json(value))
}

/// The rights an agent has by name, and whether it may assign tasks.
async fn access_of(state: &AppState, agent: &Agent, allowed: &Value) -> Result<Value, ApiError> {
    let (company_id, id) = (agent.company_id, agent.id.to_string());
    let store = &state.store;
    let membership = store.find_membership(company_id, "agent", &id).await?;
    let grants = store
        .list_principal_grants(company_id, "agent", &id)
        .await?;
    let assigns = grants
        .iter()
        .any(|grant| grant["permissionKey"] == "tasks:assign");
    let source = match assigns {
        false => "none",
        true if agent.role == paperclip_domain::AgentRole::Ceo => "ceo_role",
        true if allowed["canCreateAgents"] == true => "agent_creator",
        true => "explicit_grant",
    };
    Ok(json!({
        "canAssignTasks": assigns, "taskAssignSource": source, "membership": membership,
        "grants": grants,
    }))
}

#[cfg(test)]
mod tests {
    use paperclip_db::Store;
    use paperclip_db::secret_removal::SecretUse;
    use paperclip_domain::{AdapterType, AgentRole};

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core::{create_agent, patch_agent};

    struct World {
        state: AppState,
        company: Uuid,
        ann: Actor,
        viewer: Actor,
        agent: Agent,
    }

    fn signed_in(user_id: Uuid, company: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn as_agent(id: Uuid, company_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id: id,
            company_id,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    fn status(answer: Answer) -> u16 {
        answer.map_or_else(|err| err.status().as_u16(), |_| 200)
    }

    impl World {
        async fn new() -> Self {
            let home = std::env::temp_dir().join(format!("paperclip-p15-{}", Uuid::new_v4()));
            let config = crate::config::Config::from_getter(move |key| match key {
                "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
                _ => None,
            });
            let store = Store::connect_memory().await.unwrap();
            let state = AppState::new(store, config.unwrap());
            let company = state.store.create_company("Company", "SET").await.unwrap();
            let mut people = Vec::new();
            for (name, role) in [("ann", "operator"), ("vic", "viewer")] {
                let mail = format!("{name}@example.test");
                let user = state.store.create_user(name, &mail, None).await.unwrap();
                state
                    .store
                    .ensure_membership(company.id, "user", &user.id.to_string(), Some(role))
                    .await
                    .unwrap();
                people.push(signed_in(user.id, company.id));
            }
            let mut world = Self {
                company: company.id,
                viewer: people.pop().unwrap(),
                ann: people.pop().unwrap(),
                agent: hire(&state, company.id, "Ada", AgentRole::General, false).await,
                state,
            };
            world.change(json!({ "title": "First" })).await;
            world.agent = fetch_agent(&world.state.store, world.agent.id)
                .await
                .unwrap();
            world
        }

        async fn patch_as(&self, actor: &Actor, id: Uuid, body: Value) -> Answer {
            let (state, actor) = (State(self.state.clone()), actor.clone());
            let answer = patch_agent(state, actor, Path(id.to_string()), Json(body)).await;
            answer.map(|(_, body)| body)
        }

        /// The adapter gets these settings and no others.
        async fn patch(&self, mut body: Value) -> Answer {
            body["replaceAdapterConfig"] = json!(true);
            self.patch_as(&self.ann, self.agent.id, body).await
        }

        async fn change(&self, body: Value) {
            assert_eq!(status(self.patch(body).await), 200);
        }

        async fn configuration(&self, actor: &Actor) -> Answer {
            let id = Path(self.agent.id.to_string());
            get_configuration(State(self.state.clone()), actor.clone(), id).await
        }

        async fn revisions(&self) -> Vec<Value> {
            let id = Path(self.agent.id.to_string());
            let all = list_revisions(State(self.state.clone()), self.ann.clone(), id).await;
            all.unwrap().0.as_array().unwrap().clone()
        }

        async fn back_to(&self, actor: &Actor, revision: &Value) -> Answer {
            let ids = (
                self.agent.id.to_string(),
                revision["id"].as_str().unwrap().to_owned(),
            );
            roll_back(State(self.state.clone()), actor.clone(), Path(ids)).await
        }

        async fn allow(&self, actor: &Actor, id: Uuid, body: Value) -> Answer {
            let (state, actor) = (State(self.state.clone()), actor.clone());
            change_permissions(state, actor, Path(id.to_string()), Json(body)).await
        }

        async fn saved_config(&self) -> Value {
            let agent = fetch_agent(&self.state.store, self.agent.id).await;
            agent.unwrap().adapter_config
        }
    }

    async fn hire(
        state: &AppState,
        company: Uuid,
        name: &str,
        role: AgentRole,
        pending: bool,
    ) -> Agent {
        let kind = AdapterType::new("process").unwrap();
        let config = json!({ "command": "run", "env": { "MODE": "value-one" } });
        state
            .store
            .create_agent(company, name, role, &kind, &config, None, pending)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn each_change_of_the_settings_is_kept_without_its_secrets() {
        let w = World::new().await;
        let env = |mode: &str| json!({ "command": "run", "env": { "MODE": mode } });
        w.change(json!({ "adapterConfig": env("value-two") })).await;
        // The same once more, and another status, change no settings.
        w.change(json!({ "adapterConfig": env("value-two") })).await;
        w.change(json!({ "status": "idle" })).await;
        w.change(json!({ "title": null, "budgetMonthlyCents": 500 }))
            .await;

        let all = w.revisions().await;
        let keys: Vec<_> = all.iter().map(|one| one["changedKeys"].clone()).collect();
        let expected = [
            json!(["title", "budgetMonthlyCents"]),
            json!(["adapterConfig"]),
            json!(["title"]),
        ];
        assert_eq!(keys, expected);
        assert_eq!(all[0]["beforeConfig"]["title"], "First");
        assert_eq!(all[0]["afterConfig"]["title"], Value::Null);
        let Actor::Board { user_id, .. } = &w.ann else {
            unreachable!()
        };
        assert_eq!(all[0]["createdByUserId"], json!(user_id));
        assert_eq!(all[0]["source"], "patch");
        // A new secret is noted, and neither value is there, nor in the row.
        let raw: Vec<(String, String)> =
            sqlx::query_as("SELECT before_config, after_config FROM agent_config_revisions")
                .fetch_all(w.state.store.pool())
                .await
                .unwrap();
        let told = format!("{raw:?}{all:?}");
        assert!(!told.contains("value-one") && !told.contains("value-two"));
        assert!(told.contains("MODE"));
        // One revision is what the list has of it.
        let ids = (
            w.agent.id.to_string(),
            all[1]["id"].as_str().unwrap().to_owned(),
        );
        let one = get_revision(State(w.state.clone()), w.viewer.clone(), Path(ids)).await;
        assert_eq!(one.unwrap().0, all[1]);
    }

    #[tokio::test]
    async fn going_back_keeps_the_secrets_of_today() {
        let w = World::new().await;
        w.change(json!({ "adapterConfig": {
            "command": "other", "env": { "MODE": "value-two" },
        }, "title": "Second" }))
            .await;
        let all = w.revisions().await;
        assert_eq!(status(w.back_to(&w.viewer, &all[1]).await), 403);
        let own = as_agent(w.agent.id, w.company);
        assert_eq!(status(w.back_to(&own, &all[1]).await), 403);

        let back = w.back_to(&w.ann, &all[1]).await.unwrap().0;
        assert_eq!(back["title"], "First");
        let told = &back["configurationWarnings"];
        assert_eq!(told[0]["field"], "adapterConfig.env.MODE.value");
        assert_eq!(told.as_array().unwrap().len(), 1);
        let expected = json!({ "command": "run", "env": { "MODE": "value-two" } });
        assert_eq!(w.saved_config().await, expected);
        let newest = &w.revisions().await[0];
        assert_eq!(newest["source"], "rollback");
        assert_eq!(newest["rolledBackFromRevisionId"], all[1]["id"]);

        // A secret that is not there any more cannot come back.
        w.change(json!({ "adapterConfig": { "command": "bare" } }))
            .await;
        assert_eq!(status(w.back_to(&w.ann, &all[1]).await), 422);
        assert_eq!(w.saved_config().await, json!({ "command": "bare" }));
    }

    #[tokio::test]
    async fn instructions_of_a_host_folder_take_an_administrator_to_go_back() {
        let w = World::new().await;
        let mut admin = w.ann.clone();
        if let Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        let whole =
            |config: Value| json!({ "adapterConfig": config, "replaceAdapterConfig": true });
        let outside = json!({ "command": "run", "instructionsFilePath": "/work/A.md" });
        let inside = json!({ "command": "run" });
        let id = w.agent.id;
        for (config, title) in [(&inside, "In"), (&outside, "Out"), (&inside, "In again")] {
            let mut body = whole(config.clone());
            body["title"] = json!(title);
            assert_eq!(status(w.patch_as(&admin, id, body).await), 200);
        }
        let all = w.revisions().await;
        // To it.
        assert_eq!(status(w.back_to(&w.ann, &all[1]).await), 403);
        assert_eq!(status(w.back_to(&admin, &all[1]).await), 200);
        // And from it, also by an ordinary change.
        assert_eq!(status(w.back_to(&w.ann, &all[0]).await), 403);
        assert_eq!(status(w.patch(whole(inside)).await), 403);
        assert_eq!(status(w.patch(whole(outside)).await), 403);
        assert_eq!(status(w.patch(json!({ "title": "Mine" })).await), 200);
    }

    #[tokio::test]
    async fn an_older_form_does_not_undo_a_newer_change() {
        let w = World::new().await;
        let opened = w.configuration(&w.ann).await.unwrap().0;
        let version = opened["configurationRevision"].clone();
        // Only a secret changes, which the form cannot show.
        let env = json!({ "command": "run", "env": { "MODE": "value-two" } });
        w.change(json!({ "adapterConfig": env })).await;
        let stale = json!({ "title": "Mine", "expectedConfigurationRevision": version });
        assert_eq!(status(w.patch(stale).await), 409);
        let now = w.configuration(&w.ann).await.unwrap().0;
        assert_ne!(now["configurationRevision"], version);
        let version = &now["configurationRevision"];
        let fresh = json!({ "title": "Mine", "expectedConfigurationRevision": version });
        assert_eq!(w.patch(fresh).await.unwrap().0["title"], "Mine");
    }

    #[tokio::test]
    async fn agents_see_settings_of_others_only_with_a_right_to_it() {
        let w = World::new().await;
        let seen = w.configuration(&w.viewer).await.unwrap().0;
        assert_eq!(seen["adapterConfig"]["command"], "run");
        assert!(!seen.to_string().contains("value-one"));
        let own = as_agent(w.agent.id, w.company);
        assert_eq!(status(w.configuration(&own).await), 200);

        let bob = hire(&w.state, w.company, "Bob", AgentRole::General, false).await;
        let peer = as_agent(bob.id, w.company);
        let list = |actor: Actor| {
            list_configurations(State(w.state.clone()), actor, Path(w.company.to_string()))
        };
        assert_eq!(status(w.configuration(&peer).await), 403);
        assert_eq!(status(list(peer.clone()).await), 403);
        let grants = [("agents:read".to_owned(), None)];
        w.state
            .store
            .set_principal_grants(w.company, "agent", &bob.id.to_string(), &grants, None)
            .await
            .unwrap();
        assert_eq!(status(w.configuration(&peer).await), 200);
        let all = list(peer.clone()).await.unwrap().0;
        assert_eq!(all.as_array().unwrap().len(), 2);
        // Work that is not trusted does not see them.
        sqlx::query(
            "UPDATE agents SET permissions = '{\"trustPreset\":\"low_trust_review\"}' WHERE id = ?",
        )
        .bind(bob.id.to_string())
        .execute(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(status(w.configuration(&peer).await), 403);
        // Another company does not learn that the agent exists.
        let stranger = signed_in(Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(status(w.configuration(&stranger).await), 404);
    }

    #[tokio::test]
    async fn an_agent_that_waits_for_approval_stays_what_was_asked_about() {
        let w = World::new().await;
        let new = hire(&w.state, w.company, "New", AgentRole::General, true).await;
        let refused = w
            .patch_as(
                &w.ann,
                new.id,
                json!({ "adapterConfig": { "command": "x" } }),
            )
            .await;
        assert_eq!(status(refused), 409);
        let saved = fetch_agent(&w.state.store, new.id).await.unwrap();
        assert_eq!(saved.adapter_config["command"], "run");
        let allow = json!({ "canCreateAgents": true, "canAssignTasks": true });
        assert_eq!(status(w.allow(&w.ann, new.id, allow).await), 409);
        // No other state is a way out of waiting.
        let idle = json!({ "status": "idle" });
        assert_eq!(status(w.patch_as(&w.ann, new.id, idle).await), 409);
        // It can wait in the place it is to have.
        let boss = w.agent.id;
        sqlx::query("UPDATE companies SET require_board_approval_for_new_agents = 1")
            .execute(w.state.store.pool())
            .await
            .unwrap();
        let body = json!({ "name": "Placed", "title": "Writer", "reportsTo": boss });
        let company = Path(w.company.to_string());
        let hired = create_agent(State(w.state.clone()), w.ann.clone(), company, Json(body)).await;
        let hired = hired.unwrap().1.0;
        assert_eq!(hired["status"], "pending_approval");
        assert_eq!(hired["title"], "Writer");
    }

    #[tokio::test]
    async fn nobody_reports_to_who_reports_to_them() {
        let w = World::new().await;
        let bob = hire(&w.state, w.company, "Bob", AgentRole::General, false).await;
        assert_eq!(
            status(w.patch(json!({ "reportsTo": w.agent.id })).await),
            409
        );
        w.change(json!({ "reportsTo": bob.id })).await;
        let back = json!({ "reportsTo": w.agent.id });
        assert_eq!(status(w.patch_as(&w.ann, bob.id, back).await), 409);
    }

    #[tokio::test]
    async fn a_deleted_secret_is_a_change_of_the_settings() {
        let w = World::new().await;
        let store = &w.state.store;
        let secret = store
            .create_secret(w.company, "KEY", "company", "sealed", None)
            .await
            .unwrap();
        let env = json!({ "KEY": { "type": "secret_ref", "secretId": secret } });
        w.change(json!({ "adapterConfig": { "env": env } })).await;
        let uses: Vec<SecretUse> = store.secret_uses(w.company, secret).await.unwrap();
        assert_eq!(uses.len(), 1);
        store
            .remove_company_secret(w.company, secret, &uses, &issue_creator(&w.ann))
            .await
            .unwrap();
        let newest = &w.revisions().await[0];
        assert_eq!(newest["source"], "secret_deleted");
        let was = &newest["beforeConfig"]["adapterConfig"]["env"]["KEY"];
        assert_eq!(was["secretId"], json!(secret));
        assert_eq!(newest["afterConfig"]["adapterConfig"]["env"], json!({}));
    }

    #[tokio::test]
    async fn what_an_agent_is_allowed_goes_with_its_rights() {
        let w = World::new().await;
        let id = w.agent.id;
        let body = |hires: bool, assigns: bool| json!({ "canCreateAgents": hires, "canAssignTasks": assigns });
        assert_eq!(status(w.allow(&w.viewer, id, body(true, true)).await), 403);
        let own = as_agent(id, w.company);
        assert_eq!(status(w.allow(&own, id, body(true, true)).await), 403);

        let now = w.allow(&w.ann, id, body(true, false)).await.unwrap().0;
        assert_eq!(now["permissions"]["canCreateAgents"], true);
        assert_eq!(now["access"]["taskAssignSource"], "agent_creator");
        let mut low = body(false, true);
        low["trustPreset"] = json!("low_trust_review");
        let now = w.allow(&w.ann, id, low).await.unwrap().0;
        assert_eq!(now["permissions"]["trustPreset"], "low_trust_review");
        assert_eq!(now["access"]["taskAssignSource"], "explicit_grant");
        // What is not sent stays.
        let now = w.allow(&w.ann, id, body(false, false)).await.unwrap().0;
        assert_eq!(now["permissions"]["trustPreset"], "low_trust_review");
        assert_eq!(now["access"]["canAssignTasks"], false);
        assert_eq!(now["access"]["grants"], json!([]));

        for wrong in [
            json!({ "canCreateAgents": true }),
            json!({ "canCreateAgents": true, "canAssignTasks": true, "interactions": {} }),
            json!({ "canCreateAgents": true, "canAssignTasks": true, "trustPreset": "all" }),
            json!({ "canCreateAgents": true, "canAssignTasks": true,
                "authorizationPolicy": { "trustPreset": "all" } }),
        ] {
            let told = wrong.to_string();
            assert_eq!(status(w.allow(&w.ann, id, wrong).await), 422, "{told}");
        }
        // Whoever took it out of the company decides whether it comes back.
        sqlx::query(
            "UPDATE company_memberships SET status = 'suspended' WHERE principal_type = 'agent'",
        )
        .execute(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(status(w.allow(&w.ann, id, body(true, true)).await), 409);
        assert_eq!(
            w.state.store.agent_settings(id).await.unwrap().permissions["canCreateAgents"],
            false
        );
    }

    #[tokio::test]
    async fn a_revision_is_one_of_its_agent_and_its_adapter() {
        let w = World::new().await;
        let bob = hire(&w.state, w.company, "Bob", AgentRole::General, false).await;
        let revision = w.revisions().await[0]["id"].as_str().unwrap().to_owned();
        let ids = |agent: Uuid| Path((agent.to_string(), revision.clone()));
        let state = || State(w.state.clone());
        assert_eq!(
            status(get_revision(state(), w.ann.clone(), ids(bob.id)).await),
            404
        );
        assert_eq!(
            status(roll_back(state(), w.ann.clone(), ids(bob.id)).await),
            404
        );
        let stranger = signed_in(Uuid::new_v4(), Uuid::new_v4());
        let theirs = roll_back(state(), stranger.clone(), ids(w.agent.id)).await;
        assert_eq!(status(theirs), 404);
        assert_eq!(status(w.allow(&stranger, w.agent.id, json!({})).await), 404);
        sqlx::query("UPDATE agents SET adapter_type = 'claude_local'")
            .execute(w.state.store.pool())
            .await
            .unwrap();
        let other = roll_back(state(), w.ann.clone(), ids(w.agent.id)).await;
        assert_eq!(status(other), 422);
    }

    #[tokio::test]
    async fn a_monthly_budget_limits_what_is_spent() {
        let w = World::new().await;
        let limit = async || {
            let all = w.state.store.list_budget_policies(w.company).await.unwrap();
            let of = |one: &&Value| one["scopeId"] == json!(w.agent.id);
            all.iter().find(of).map(|one| one["amountCents"].clone())
        };
        w.change(json!({ "budgetMonthlyCents": 500 })).await;
        assert_eq!(limit().await, Some(json!(500)));
        sqlx::query("DELETE FROM budget_policies")
            .execute(w.state.store.pool())
            .await
            .unwrap();
        // Saved again, a limit that is missing is there again.
        w.change(json!({ "budgetMonthlyCents": 500 })).await;
        assert_eq!(limit().await, Some(json!(500)));
    }

    #[tokio::test]
    async fn settings_that_changed_since_they_were_read_are_not_replaced() {
        let w = World::new().await;
        let from = w.state.store.agent_settings(w.agent.id).await.unwrap();
        let save = async || {
            let change = SettingsChange {
                from: Some(from.settings.clone()),
                ..SettingsChange::default()
            };
            let body = json!({ "title": "Late" });
            save_settings(&w.state, &w.agent, &body, change).await
        };
        w.change(json!({ "title": "Early" })).await;
        assert!(matches!(save().await, Err(ApiError::Conflict(_))));
        w.change(json!({ "title": "First" })).await;
        assert!(save().await.is_ok());
    }

    #[tokio::test]
    async fn a_ceo_hires_until_a_person_turns_it_off() {
        let w = World::new().await;
        let ceo = hire(&w.state, w.company, "Boss", AgentRole::Ceo, false).await;
        let allowed = async || {
            let all = w.state.store.agent_settings(ceo.id).await.unwrap();
            all.permissions["canCreateAgents"].clone()
        };
        assert_eq!(allowed().await, true);
        let off = json!({ "canCreateAgents": false, "canAssignTasks": false });
        let now = w.allow(&w.ann, ceo.id, off).await.unwrap().0;
        assert_eq!(allowed().await, false);
        assert_eq!(now["access"]["taskAssignSource"], "ceo_role");
        let Actor::Board { user_id, .. } = &w.ann else {
            unreachable!()
        };
        let by = &now["permissions"]["ceoHiringDeniedBy"];
        assert_eq!(by["actorId"], json!(user_id));
        let on = json!({ "canCreateAgents": true, "canAssignTasks": true });
        assert_eq!(status(w.allow(&w.ann, ceo.id, on).await), 200);
        assert_eq!(allowed().await, true);
    }

    #[tokio::test]
    async fn who_may_not_assign_tasks_cannot_let_an_agent_do_it() {
        let w = World::new().await;
        let Actor::Board { user_id, .. } = &w.viewer else {
            unreachable!()
        };
        let grants = [("agents:create".to_owned(), None)];
        w.state
            .store
            .set_principal_grants(w.company, "user", &user_id.to_string(), &grants, None)
            .await
            .unwrap();
        let id = w.agent.id;
        let gives = json!({ "canCreateAgents": false, "canAssignTasks": true });
        assert_eq!(status(w.allow(&w.viewer, id, gives).await), 403);
        let none = json!({ "canCreateAgents": false, "canAssignTasks": false });
        assert_eq!(status(w.allow(&w.viewer, id, none.clone()).await), 200);
        // They can hold back a CEO without giving it the right on the way.
        let ceo = hire(&w.state, w.company, "Boss", AgentRole::Ceo, false).await;
        let now = w.allow(&w.viewer, ceo.id, none).await.unwrap().0;
        assert_eq!(now["permissions"]["canCreateAgents"], false);
        assert_eq!(now["access"]["grants"], json!([]));
    }
}
