//! The agents that Paperclip brings along, as a company has them (W4-19).
//! Plan and what differs from TS:
//! `docs/plans/parity/w4-19-built-in-agents.md`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use paperclip_domain::{Agent, AgentStatus, Approval};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_core::{agent_resume, path_uuid, require_agent_manager};
use crate::routes_privacy::note_change;
use crate::routes_routines::{run_routine, switch_schedule};
use crate::services::agent_files::to_the_end;
use crate::services::authorization::read_scope;
use crate::services::built_in_agents::{Definition, belongings, definition, definitions, shown};
use crate::services::built_in_setup::{Asked, Parts, reset, set_up};

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/built-in-agents", get(list))
        .route(
            "/api/companies/{cid}/built-in-agents/{key}/status",
            get(read_status),
        )
        .route(
            "/api/companies/{cid}/built-in-agents/{key}/provision",
            post(provision),
        )
        .route(
            "/api/companies/{cid}/built-in-agents/{key}/reconcile",
            post(reconcile),
        )
        .route(
            "/api/companies/{cid}/built-in-agents/{key}/reset",
            post(put_back),
        )
        .route(
            "/api/companies/{cid}/built-in-agents/{key}/routines/{routine}/enable",
            post(turn_on),
        )
        .route(
            "/api/companies/{cid}/built-in-agents/{key}/routines/{routine}/disable",
            post(turn_off),
        )
        .route(
            "/api/companies/{cid}/built-in-agents/{key}/routines/{routine}/run",
            post(run_now),
        )
}

/// The company, when whoever asks belongs to it and there are built-in
/// agents.
async fn opened(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    let company = path_uuid(cid)?;
    actor.require_company(company)?;
    let settings = state.store.get_instance_settings().await?;
    if settings["experimental"]["enableBuiltInAgents"] != true {
        return Err(ApiError::not_found("Built-in agents are not enabled"));
    }
    state.store.get_company(company).await?;
    Ok(company)
}

async fn list(State(state): State<AppState>, actor: Actor, Path(cid): Path<String>) -> Answer {
    let company = opened(&state, &actor, &cid).await?;
    let mut all = Vec::with_capacity(definitions().len());
    for definition in definitions() {
        all.push(seen_by(&state, &actor, company, &definition.key).await?);
    }
    Ok(Json(Value::Array(all)))
}

async fn read_status(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, key)): Path<(String, String)>,
) -> Answer {
    let company = opened(&state, &actor, &cid).await?;
    Ok(Json(seen_by(&state, &actor, company, &key).await?))
}

async fn seen_by(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    key: &str,
) -> Result<Value, ApiError> {
    let scope =
        read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    shown(state, &scope, company, definition(key)?).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProvisionBody {
    adapter_type: Option<String>,
    /// Which program runs the adapter. There is only the ordinary one.
    runner: Option<String>,
    adapter_config: Option<Value>,
    budget_monthly_cents: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetBody {
    resources: Option<Vec<Resource>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Resource {
    Agent,
    Instructions,
    Skill,
    Routine,
}

/// What was sent, where nothing at all is as good as an empty object.
fn sent<T: DeserializeOwned + Default>(body: Option<Json<Value>>) -> Result<T, ApiError> {
    let Some(Json(body)) = body else {
        return Ok(T::default());
    };
    serde_json::from_value(body).map_err(|err| ApiError::validation(err.to_string()))
}

/// A company and one of the built-in agents, for whoever may make agents.
struct Wanted {
    state: AppState,
    actor: Actor,
    company: Uuid,
    definition: &'static Definition,
}

impl Wanted {
    async fn by(state: AppState, actor: Actor, cid: &str, key: &str) -> Result<Self, ApiError> {
        let company = opened(&state, &actor, cid).await?;
        require_agent_manager(&state, &actor, company).await?;
        Ok(Self {
            definition: definition(key)?,
            state,
            actor,
            company,
        })
    }

    async fn set_up(&self, asked: Asked) -> Result<Option<Approval>, ApiError> {
        let company = self.state.store.get_company(self.company).await?;
        let work = set_up(&self.state, &self.actor, &company, self.definition, asked);
        Box::pin(work).await
    }

    /// How it is after `action`, which is filed with `details`.
    async fn done(&self, action: &str, mut details: Value) -> Result<Value, ApiError> {
        let (state, actor, key) = (&self.state, &self.actor, &self.definition.key);
        let shown = seen_by(state, actor, self.company, key).await?;
        let agent = shown["agentId"].as_str().and_then(|id| id.parse().ok());
        if let Some(agent) = agent {
            details["key"] = json!(key);
            details["status"] = shown["status"].clone();
            let entity = ("agent", agent);
            note_change(state, actor, self.company, action, entity, &details).await;
        }
        Ok(shown)
    }
}

/// The approval that an agent waits for, as it is filed.
fn waits_for(approval: Option<&Approval>) -> Value {
    json!({ "approvalId": approval.map(|approval| approval.id) })
}

type Told = Result<(StatusCode, Json<Value>), ApiError>;

async fn provision(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, key)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Told {
    let wanted = Wanted::by(state, actor, &cid, &key).await?;
    let body: ProvisionBody = sent(body)?;
    match body.runner.as_deref() {
        None | Some("auto" | "legacy") => {}
        Some("paperclip") => {
            return Err(ApiError::validation(
                "The paperclip runner is not supported yet",
            ));
        }
        Some(_) => {
            return Err(ApiError::validation(
                "runner must be auto, paperclip or legacy",
            ));
        }
    }
    let config = body.adapter_config;
    if config.as_ref().is_some_and(|config| !config.is_object()) {
        return Err(ApiError::validation("adapterConfig must be an object"));
    }
    if body.budget_monthly_cents.is_some_and(|cents| cents < 0) {
        return Err(ApiError::validation(
            "budgetMonthlyCents must not be negative",
        ));
    }
    let asked = Asked {
        adapter_type: body.adapter_type,
        adapter_config: config,
        budget: body.budget_monthly_cents,
    };
    to_the_end(async move {
        let approval = wanted.set_up(asked).await?;
        let action = "built_in_agent.provision_requested";
        let mut shown = wanted.done(action, waits_for(approval.as_ref())).await?;
        shown["approval"] = json!(approval);
        let status = match approval {
            Some(_) => StatusCode::ACCEPTED,
            None => StatusCode::OK,
        };
        Ok((status, Json(shown)))
    })
    .await
}

/// Bring what comes with an agent up to date, and what is missing back.
/// Different from TS, an agent that is not there yet waits for the approval
/// that new agents need.
async fn reconcile(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, key)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Answer {
    let wanted = Wanted::by(state, actor, &cid, &key).await?;
    let Nothing {} = sent(body)?;
    to_the_end(async move {
        let approval = wanted.set_up(Asked::default()).await?;
        let action = "built_in_agent.reconcile";
        let details = waits_for(approval.as_ref());
        Ok(Json(wanted.done(action, details).await?))
    })
    .await
}

async fn put_back(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, key)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Answer {
    let wanted = Wanted::by(state, actor, &cid, &key).await?;
    let ResetBody { resources } = sent(body)?;
    let has = |one| resources.as_ref().is_none_or(|all| all.contains(&one));
    let parts = Parts {
        agent: has(Resource::Agent),
        instructions: has(Resource::Instructions),
        skill: has(Resource::Skill),
        routine: has(Resource::Routine),
    };
    to_the_end(async move {
        let (state, actor) = (&wanted.state, &wanted.actor);
        let work = reset(state, actor, wanted.company, wanted.definition, parts);
        Box::pin(work).await?;
        Ok(Json(wanted.done("built_in_agent.reset", json!({})).await?))
    })
    .await
}

/// The routine of a built-in agent, for a person who may assign tasks.
struct Controlled {
    wanted: Wanted,
    agent: Agent,
    routine_key: String,
    routine: Uuid,
    schedule: Option<Uuid>,
    /// Whether it is this agent that does its work.
    is_its_own: bool,
    is_archived: bool,
}

type At = (String, String, String);

impl Controlled {
    async fn by(state: AppState, actor: Actor, at: At) -> Result<Self, ApiError> {
        let (cid, key, routine_key) = at;
        let company = opened(&state, &actor, &cid).await?;
        if !matches!(actor, Actor::Board { .. }) {
            return Err(ApiError::forbidden(
                "Only board operators can control built-in routines.",
            ));
        }
        assert_company_permission(&state, &actor, company, "tasks:assign").await?;
        let missing = || ApiError::not_found("Built-in routine not found");
        let definition = definition(&key)?;
        let bundle = definition.bundle.as_ref().ok_or_else(missing)?;
        if bundle.routine.routine_key != routine_key {
            return Err(missing());
        }
        let found = state.store.built_in_agent(company, &key).await?;
        let Some(found) = found else {
            return Err(ApiError::not_found("Built-in agent is not provisioned"));
        };
        let has = belongings(&state, definition, bundle, &found.agent).await?;
        let saved = has.saved_routine.ok_or_else(missing)?;
        let mut schedules = has
            .triggers
            .iter()
            .filter(|trigger| trigger["kind"] == "schedule")
            .filter_map(|trigger| trigger["id"].as_str()?.parse().ok());
        Ok(Self {
            schedule: schedules.next(),
            routine: has.routine.id.ok_or_else(missing)?,
            is_archived: saved["status"] == "archived",
            is_its_own: saved["assigneeAgentId"] == json!(found.agent.id),
            agent: found.agent,
            routine_key,
            wanted: Wanted {
                state,
                actor,
                company,
                definition,
            },
        })
    }

    /// Let the agent work, if it is paused. That takes the right to it.
    async fn wake(&self) -> Result<(), ApiError> {
        if self.is_archived {
            return Err(ApiError::conflict("Routine is archived"));
        }
        if self.is_its_own && self.agent.status == AgentStatus::Paused {
            let (state, actor) = (State(self.wanted.state.clone()), self.wanted.actor.clone());
            let id = Path(self.agent.id.to_string());
            if let Err(err) = Box::pin(agent_resume(state, actor, id)).await {
                // Somebody may have been faster.
                let now = self.wanted.state.store.get_agent(self.agent.id).await?;
                if now.status == AgentStatus::Paused {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    async fn switch(&self, on: bool) -> Result<Value, ApiError> {
        let schedule = self
            .schedule
            .ok_or_else(|| ApiError::not_found("Built-in routine schedule not found"))?;
        if on {
            self.wake().await?;
        }
        let (state, actor) = (&self.wanted.state, &self.wanted.actor);
        switch_schedule(state, actor, self.routine, schedule, on).await?;
        let action = match on {
            true => "built_in_agent.routine_schedule_enabled",
            false => "built_in_agent.routine_schedule_disabled",
        };
        let more = json!({ "routineKey": self.routine_key });
        self.wanted.done(action, more).await
    }
}

async fn turn_on(
    State(state): State<AppState>,
    actor: Actor,
    Path(at): Path<At>,
    body: Option<Json<Value>>,
) -> Answer {
    let routine = Controlled::by(state, actor, at).await?;
    let Nothing {} = sent(body)?;
    to_the_end(async move { Ok(Json(routine.switch(true).await?)) }).await
}

async fn turn_off(
    State(state): State<AppState>,
    actor: Actor,
    Path(at): Path<At>,
    body: Option<Json<Value>>,
) -> Answer {
    let routine = Controlled::by(state, actor, at).await?;
    let Nothing {} = sent(body)?;
    to_the_end(async move { Ok(Json(routine.switch(false).await?)) }).await
}

async fn run_now(
    State(state): State<AppState>,
    actor: Actor,
    Path(at): Path<At>,
    body: Option<Json<Value>>,
) -> Told {
    let routine = Controlled::by(state, actor, at).await?;
    let Nothing {} = sent(body)?;
    to_the_end(async move {
        routine.wake().await?;
        let (state, actor) = (&routine.wanted.state, &routine.wanted.actor);
        let run = run_routine(
            State(state.clone()),
            actor.clone(),
            Path(routine.routine.to_string()),
            HeaderMap::new(),
            Bytes::new(),
        );
        let (status, Json(run)) = Box::pin(run).await?;
        let action = "built_in_agent.routine_run_triggered";
        let more = json!({ "routineKey": routine.routine_key, "routineRunId": run["id"] });
        routine.wanted.done(action, more).await?;
        Ok((status, Json(run)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use paperclip_db::Store;
    use paperclip_db::built_in_agents::Delivery;
    use paperclip_domain::{Agent, AgentRole};
    use serde_json::json;

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_agent_instructions::owner_of;
    use crate::routes_core::approve_approval;
    use crate::services::agent_first_files::FirstFiles;
    use crate::services::built_in_agents::{INSTRUCTIONS, ROUTINE, SKILL};

    const COACH: &str = "reflection-coach";
    const SKILL_KEY: &str = "paperclipai/bundled/paperclip-operations/reflection-coach";

    struct World {
        state: AppState,
        company: Uuid,
        ann: Actor,
    }

    fn member_of(user_id: Uuid, company: Uuid) -> Actor {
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

    fn status_of(answer: Answer) -> u16 {
        answer.map_or_else(|err| err.status().as_u16(), |_| 200)
    }

    impl World {
        async fn new() -> Self {
            let home = std::env::temp_dir().join(format!("paperclip-w419-{}", Uuid::new_v4()));
            let config = crate::config::Config::from_getter(move |key| match key {
                "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
                _ => None,
            });
            let store = Store::connect_memory().await.unwrap();
            let on = json!({ "enableBuiltInAgents": true });
            store.set_instance_experimental(&on).await.unwrap();
            let company = store.create_company("Company", "BIA").await.unwrap().id;
            let user = store.create_user("ann", "ann@example.test", None).await;
            let user = user.unwrap().id;
            let person = user.to_string();
            store
                .ensure_membership(company, "user", &person, Some("operator"))
                .await
                .unwrap();
            Self {
                state: AppState::new(store, config.unwrap()),
                company,
                ann: member_of(user, company),
            }
        }

        async fn run(&self, sql: &'static str, binds: &[&str]) -> Result<(), sqlx::Error> {
            let mut query = sqlx::query(sql);
            for bind in binds {
                query = query.bind((*bind).to_owned());
            }
            query.execute(self.state.store.pool()).await.map(|_| ())
        }

        async fn agent(&self) -> Agent {
            let kind = "claude_local".parse().unwrap();
            let config = json!({ "model": "large", "env": { "NOTE": "private" } });
            let (store, role) = (&self.state.store, AgentRole::General);
            store
                .create_agent(self.company, "Coach", role, &kind, &config, None, false)
                .await
                .unwrap()
        }

        /// Make the agent a built-in one.
        async fn mark(&self, agent: &Agent, key: &str) -> Result<(), sqlx::Error> {
            let marker = json!({
                "paperclipBuiltInAgent": { "key": key, "featureKeys": [key] },
                "other": "not for everybody",
            });
            let (marker, id) = (marker.to_string(), agent.id.to_string());
            self.run(
                "UPDATE agents SET metadata = ? WHERE id = ?",
                &[&marker, &id],
            )
            .await
        }

        async fn status(&self, key: &str) -> Value {
            let path = Path((self.company.to_string(), key.to_owned()));
            read_status(State(self.state.clone()), self.ann.clone(), path)
                .await
                .unwrap()
                .0
        }

        async fn list_as(&self, actor: &Actor, company: Uuid) -> Answer {
            let path = Path(company.to_string());
            list(State(self.state.clone()), actor.clone(), path).await
        }

        /// How each of what came with the coach is.
        async fn stock(&self) -> [String; 3] {
            let shown = self.status(COACH).await;
            [0, 1, 2].map(|at| {
                let status = &shown["resources"][at]["stockStatus"];
                status.as_str().unwrap().to_owned()
            })
        }

        /// Everything that comes with the coach, as it is delivered.
        async fn deliver(&self, agent: &Agent) -> Value {
            let known = definition(COACH).unwrap();
            let bundle = known.bundle.as_ref().unwrap();
            let store = &self.state.store;
            let files = json!({
                "entryFile": "AGENTS.md",
                "files": { "AGENTS.md": known.default_instructions },
            });
            let files = FirstFiles::asked(&files).unwrap().unwrap();
            let owner = owner_of(&self.state, agent);
            let config = files.write(&owner, &agent.adapter_config).unwrap();
            let (config, id) = (config.to_string(), agent.id.to_string());
            self.run(
                "UPDATE agents SET adapter_config = ? WHERE id = ?",
                &[&config, &id],
            )
            .await
            .unwrap();
            store
                .import_legacy_company_skill(
                    self.company,
                    SKILL_KEY,
                    COACH,
                    &bundle.skill.display_name,
                    None,
                    "bundled",
                    None,
                    None,
                    bundle.skill.text,
                    None,
                )
                .await
                .unwrap();
            let routine = &bundle.routine;
            let priority = routine.priority.parse().unwrap();
            let made = store
                .create_routine(
                    self.company,
                    &routine.title,
                    None,
                    None,
                    Some(agent.id),
                    priority,
                )
                .await
                .unwrap();
            let id = made["id"].as_str().unwrap();
            let variables = Value::Array(routine.variables.clone()).to_string();
            let origin = format!("{COACH}:{}", routine.routine_key);
            self.run(
                "UPDATE routines SET description = ?, variables = ?, status = 'paused', \
                 origin_kind = 'built_in_agent_bundle', origin_id = ? WHERE id = ?",
                &[routine.description, &variables, &origin, id],
            )
            .await
            .unwrap();
            let schedule = &routine.schedule;
            let (cron, zone) = (&schedule.cron_expression, &schedule.timezone);
            let id = id.parse().unwrap();
            store
                .create_routine_trigger(
                    self.company,
                    id,
                    "schedule",
                    Some(cron),
                    Some(zone),
                    None,
                    None,
                )
                .await
                .unwrap();
            self.run("UPDATE routine_triggers SET label = ?", &[&schedule.label])
                .await
                .unwrap();
            made
        }
    }

    #[tokio::test]
    async fn the_list_is_for_the_company_and_only_when_turned_on() {
        let w = World::new().await;
        let all = w.list_as(&w.ann, w.company).await.unwrap().0;
        let all = all.as_array().unwrap();
        let keys: Vec<_> = all.iter().map(|one| &one["definition"]["key"]).collect();
        assert_eq!(keys, ["briefs", "learning", COACH, "summarizer"]);
        for one in all {
            assert_eq!(one["status"], "not_provisioned");
            assert_eq!(one["definition"]["defaultInstructions"], "[file-backed]");
            assert_eq!(
                (&one["agent"], &one["agentId"]),
                (&json!(null), &json!(null))
            );
            assert_eq!(one["resources"], json!([]));
        }
        assert!(all[0]["definition"].get("bundle").is_none());
        let bundle = &all[2]["definition"]["bundle"];
        assert_eq!(bundle["instructions"]["files"], json!(["AGENTS.md"]));
        assert_eq!(
            bundle["skill"]["files"],
            json!(["reflection-coach/SKILL.md"])
        );
        assert_eq!(bundle["routine"]["scheduleLabel"], "Weekly · Mon 09:00 UTC");

        let store = &w.state.store;
        let other = store.create_company("Other", "OTH").await.unwrap().id;
        assert_eq!(status_of(w.list_as(&w.ann, other).await), 404);
        let path = Path((w.company.to_string(), "nobody".to_owned()));
        let unknown = read_status(State(w.state.clone()), w.ann.clone(), path).await;
        assert_eq!(status_of(unknown), 404);
        let off = json!({ "enableBuiltInAgents": false });
        store.set_instance_experimental(&off).await.unwrap();
        assert_eq!(status_of(w.list_as(&w.ann, w.company).await), 404);
    }

    #[tokio::test]
    async fn an_agent_is_shown_without_its_settings() {
        let w = World::new().await;
        let agent = w.agent().await;
        assert_eq!(w.status(COACH).await["status"], "not_provisioned");
        w.mark(&agent, COACH).await.unwrap();
        let shown = w.status(COACH).await;
        assert_eq!(shown["status"], "ready");
        assert_eq!(shown["agentId"], json!(agent.id));
        assert_eq!(shown["agent"]["adapterConfig"], json!({}));
        assert!(!shown.to_string().contains("private"));
        assert!(!shown.to_string().contains("not for everybody"));
        let marker = &shown["agent"]["metadata"]["paperclipBuiltInAgent"];
        assert_eq!(marker["key"], COACH);

        for (change, status) in [
            ("UPDATE agents SET adapter_config = '{}'", "needs_setup"),
            (
                "UPDATE agents SET status = 'paused', pause_reason = 'manual'",
                "paused",
            ),
            (
                "UPDATE agents SET status = 'pending_approval'",
                "pending_approval",
            ),
            ("UPDATE agents SET status = 'terminated'", "not_provisioned"),
        ] {
            w.run(change, &[]).await.unwrap();
            assert_eq!(w.status(COACH).await["status"], status);
        }
    }

    #[tokio::test]
    async fn a_company_has_one_of_each() {
        let w = World::new().await;
        let (first, second) = (w.agent().await, w.agent().await);
        w.mark(&first, COACH).await.unwrap();
        assert!(w.mark(&second, COACH).await.is_err());
        w.mark(&second, "summarizer").await.unwrap();
        // One that left makes room for another.
        let id = first.id.to_string();
        w.run(
            "UPDATE agents SET status = 'terminated' WHERE id = ?",
            &[&id],
        )
        .await
        .unwrap();
        w.mark(&second, COACH).await.unwrap();
    }

    #[tokio::test]
    async fn what_came_with_an_agent_is_compared() {
        let w = World::new().await;
        let agent = w.agent().await;
        w.mark(&agent, COACH).await.unwrap();
        assert_eq!(w.stock().await, ["missing"; 3]);
        let shown = w.status(COACH).await;
        assert_eq!(shown["resources"][0]["changedFiles"], json!(["AGENTS.md"]));
        assert_eq!(shown["resources"][2]["scheduleEnabled"], json!(false));

        let routine = w.deliver(&agent).await;
        assert_eq!(w.stock().await, ["stock_current"; 3]);
        let shown = w.status(COACH).await;
        assert_eq!(shown["resources"][2]["resourceId"], routine["id"]);
        for one in shown["resources"].as_array().unwrap() {
            assert_eq!(one["resetAvailable"], json!(false));
            assert!(one.get("changedFiles").is_none());
        }

        // Turned on it is still as it came.
        w.run("UPDATE routines SET status = 'active'", &[])
            .await
            .unwrap();
        let shown = w.status(COACH).await;
        assert_eq!(shown["resources"][2]["scheduleEnabled"], json!(true));
        assert_eq!(shown["resources"][2]["stockStatus"], "stock_current");

        w.run(
            "UPDATE company_skills SET markdown = 'Do as you like.'",
            &[],
        )
        .await
        .unwrap();
        w.run("UPDATE routines SET priority = 'high'", &[])
            .await
            .unwrap();
        let root = owner_of(&w.state, &agent).managed_root();
        std::fs::write(root.join("AGENTS.md"), "Mine.").unwrap();
        assert_eq!(w.stock().await, ["operator_modified"; 3]);

        // When that is what came with an earlier version, there is a newer.
        let shown = w.status(COACH).await;
        for one in shown["resources"].as_array().unwrap() {
            let text = |name: &str| one[name].as_str().unwrap().to_owned();
            assert!([INSTRUCTIONS, SKILL, ROUTINE].contains(&text("resourceKind").as_str()));
            let earlier = Delivery {
                kind: text("resourceKind"),
                key: text("resourceKey"),
                resource_id: text("resourceId").parse().unwrap(),
                version: "2026-01-01".to_owned(),
                hash: text("currentHash"),
            };
            let store = &w.state.store;
            for _ in 0..2 {
                store
                    .note_built_in_delivery(w.company, COACH, &earlier, &json!({}))
                    .await
                    .unwrap();
            }
        }
        assert_eq!(w.stock().await, ["stock_update_available"; 3]);
    }

    type Post = (u16, Value);

    impl World {
        /// What `provision`, `reconcile` or `reset` answers.
        async fn post_as(&self, actor: &Actor, key: &str, what: &str, body: Value) -> Post {
            let state = State(self.state.clone());
            let path = Path((self.company.to_string(), key.to_owned()));
            let (actor, body) = (actor.clone(), Some(Json(body)));
            let told = match what {
                "provision" => Box::pin(provision(state, actor, path, body)).await,
                "reconcile" => Box::pin(reconcile(state, actor, path, body))
                    .await
                    .map(|body| (StatusCode::OK, body)),
                _ => Box::pin(put_back(state, actor, path, body))
                    .await
                    .map(|body| (StatusCode::OK, body)),
            };
            match told {
                Ok((status, Json(body))) => (status.as_u16(), body),
                Err(err) => (err.status().as_u16(), json!(err.to_string())),
            }
        }

        async fn post(&self, key: &str, what: &str, body: Value) -> Post {
            self.post_as(&self.ann, key, what, body).await
        }

        async fn done(&self, key: &str, what: &str, body: Value) -> Value {
            let (status, body) = self.post(key, what, body).await;
            assert_eq!(status, 200, "{body}");
            body
        }

        async fn agents(&self) -> Vec<Agent> {
            self.state.store.list_agents(self.company).await.unwrap()
        }

        async fn approve_new_agents(&self) {
            let sql = "UPDATE companies SET require_board_approval_for_new_agents = 1";
            self.run(sql, &[]).await.unwrap();
        }

        async fn rights_of(&self, agent: &str) -> Vec<String> {
            sqlx::query_scalar(
                "SELECT permission_key FROM principal_permission_grants \
                 WHERE principal_id = ? ORDER BY permission_key",
            )
            .bind(agent.to_owned())
            .fetch_all(self.state.store.pool())
            .await
            .unwrap()
        }

        fn instructions_of(&self, agent: &Agent) -> std::path::PathBuf {
            let root = owner_of(&self.state, agent).managed_root();
            root.join("AGENTS.md")
        }

        /// Change everything that came with the coach.
        async fn change_all(&self, agent: &Agent) {
            std::fs::write(self.instructions_of(agent), "Mine.").unwrap();
            for sql in [
                "UPDATE company_skills SET markdown = 'Do as you like.'",
                "UPDATE routines SET priority = 'high', status = 'active'",
                "UPDATE routine_triggers SET enabled = 1",
            ] {
                self.run(sql, &[]).await.unwrap();
            }
        }
    }

    fn stock_of(shown: &Value) -> Vec<&str> {
        let all = shown["resources"].as_array().unwrap().iter();
        all.map(|one| one["stockStatus"].as_str().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn setting_one_up_brings_everything_that_comes_with_it() {
        let w = World::new().await;
        let chief = w.agent().await;
        let shown = w.done(COACH, "provision", json!({})).await;
        assert_eq!(shown["approval"], json!(null));
        assert_eq!(stock_of(&shown), ["stock_current"; 3]);
        // It waits to be turned on, and takes the adapter others have.
        assert_eq!(shown["status"], "paused");
        assert_eq!(shown["agent"]["adapterType"], "claude_local");
        assert_eq!(shown["agent"]["reportsTo"], json!(chief.id));
        assert_eq!(shown["agent"]["icon"], "eye");
        assert_eq!(shown["resources"][2]["scheduleEnabled"], json!(false));
        let policy = &shown["agent"]["permissions"]["builtInMutationPolicy"];
        assert_eq!(policy["requiresDisplayedDiff"], json!(true));
        let id = shown["agentId"].as_str().unwrap();
        let rights = ["agents:suggest-changes", "skills:suggest-changes"];
        assert_eq!(w.rights_of(id).await, rights);
        let agent = w.agents().await.into_iter().find(|one| one.id != chief.id);
        let agent = agent.unwrap();
        let skills = &agent.adapter_config["paperclipSkillSync"]["desiredSkills"];
        assert_eq!(skills[0]["key"], SKILL_KEY);
        let text = std::fs::read_to_string(w.instructions_of(&agent)).unwrap();
        assert_eq!(text, definition(COACH).unwrap().default_instructions);

        // Once more changes nothing, nor gives back a right taken away.
        w.run("DELETE FROM principal_permission_grants", &[])
            .await
            .unwrap();
        for what in ["provision", "reconcile"] {
            let again = w.done(COACH, what, json!({})).await;
            assert_eq!(again["agentId"], shown["agentId"]);
            assert_eq!(stock_of(&again), ["stock_current"; 3]);
        }
        assert_eq!(w.agents().await.len(), 2);
        assert!(w.rights_of(id).await.is_empty());
        for (table, count) in [("routines", 1_i64), ("routine_triggers", 1)] {
            let sql = format!("SELECT COUNT(*) FROM {table}");
            let found: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .fetch_one(w.state.store.pool())
                .await
                .unwrap();
            assert_eq!(found, count, "{table}");
        }
    }

    #[tokio::test]
    async fn one_without_a_bundle_needs_only_its_adapter() {
        let w = World::new().await;
        let shown = w.done("briefs", "provision", json!({})).await;
        assert_eq!(shown["status"], "needs_setup");
        assert_eq!(shown["resources"], json!([]));
        let body = json!({
            "adapterType": "claude_local",
            "adapterConfig": { "model": "large" },
            "budgetMonthlyCents": 700,
            "runner": "auto",
        });
        let shown = w.done("briefs", "provision", body).await;
        assert_eq!(shown["status"], "ready");
        assert_eq!(shown["agent"]["adapterType"], "claude_local");
        assert_eq!(shown["agent"]["budgetMonthlyCents"], json!(700));
        // Its instructions stay where they are.
        let agent = w.agents().await.remove(0);
        assert_eq!(agent.adapter_config["model"], "large");
        assert_eq!(agent.adapter_config["instructionsBundleMode"], "managed");
        assert!(w.instructions_of(&agent).exists());
    }

    #[tokio::test]
    async fn setting_one_up_takes_the_rights_for_it() {
        let w = World::new().await;
        let user = w.state.store.create_user("vic", "vic@example.test", None);
        let user = user.await.unwrap().id;
        let person = user.to_string();
        w.state
            .store
            .ensure_membership(w.company, "user", &person, Some("viewer"))
            .await
            .unwrap();
        let vic = member_of(user, w.company);
        let helper = Actor::Agent {
            agent_id: w.agent().await.id,
            company_id: w.company,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        for what in ["provision", "reconcile", "reset"] {
            for actor in [&vic, &helper] {
                let (status, _) = w.post_as(actor, COACH, what, json!({})).await;
                assert_eq!(status, 403, "{what}");
            }
            let (status, _) = w.post(COACH, what, json!({ "other": 1 })).await;
            assert_eq!(status, 422, "{what}");
        }
        for body in [
            json!({ "adapterType": "http" }),
            json!({ "adapterConfig": "large" }),
            json!({ "budgetMonthlyCents": -1 }),
            json!({ "runner": "paperclip" }),
        ] {
            let (status, _) = w.post(COACH, "provision", body).await;
            assert_eq!(status, 422);
        }
        // Whoever sets one up cannot have it read a folder of the host.
        let host = json!({
            "adapterType": "claude_local",
            "adapterConfig": { "model": "large", "instructionsFilePath": "/etc/AGENTS.md" },
        });
        let (status, _) = w.post(COACH, "provision", host.clone()).await;
        assert_eq!(status, 403);
        assert_eq!(w.agents().await.len(), 1);
        w.done(COACH, "provision", json!({})).await;
        let (status, _) = w.post(COACH, "provision", host).await;
        assert_eq!(status, 403);
    }

    #[tokio::test]
    async fn where_new_agents_need_an_approval_so_do_these() {
        let w = World::new().await;
        w.approve_new_agents().await;
        // Asking for an update is no way around it.
        let shown = w.done(COACH, "reconcile", json!({})).await;
        assert_eq!(shown["status"], "pending_approval");
        assert_eq!(stock_of(&shown)[1..], ["missing"; 2]);
        let (status, again) = w.post(COACH, "provision", json!({})).await;
        assert_eq!(status, 202);
        assert_eq!(again["agentId"], shown["agentId"]);
        let approval = again["approval"]["id"].as_str().unwrap().to_owned();
        let id = shown["agentId"].as_str().unwrap();
        assert!(w.rights_of(id).await.is_empty());
        let other = json!({ "adapterType": "codex_local" });
        for (what, body) in [("provision", other.clone()), ("reset", json!({}))] {
            let (status, _) = w.post(COACH, what, body).await;
            assert_eq!(status, 409, "{what}");
        }

        let (state, ann) = (State(w.state.clone()), w.ann.clone());
        let approved = Box::pin(approve_approval(state, ann, Path(approval))).await;
        assert!(approved.is_ok());
        let shown = w.status(COACH).await;
        assert_eq!(shown["status"], "needs_setup");
        assert_eq!(stock_of(&shown), ["stock_current"; 3]);
        assert_eq!(w.rights_of(id).await.len(), 2);

        // To finish setting it up needs no other, to change it then does.
        let adapter = json!({
            "adapterType": "claude_local",
            "adapterConfig": { "model": "large" },
        });
        let shown = w.done(COACH, "provision", adapter).await;
        assert_eq!(shown["status"], "ready");
        assert_eq!(stock_of(&shown), ["stock_current"; 3]);
        let (status, _) = w.post(COACH, "provision", other).await;
        assert_eq!(status, 409);
    }

    #[tokio::test]
    async fn what_somebody_changed_stays_until_they_want_it_back() {
        let w = World::new().await;
        w.done(COACH, "provision", json!({})).await;
        let agent = w.agents().await.remove(0);
        w.change_all(&agent).await;
        let shown = w.done(COACH, "reconcile", json!({})).await;
        assert_eq!(stock_of(&shown), ["operator_modified"; 3]);
        assert_eq!(shown["resources"][2]["scheduleEnabled"], json!(true));

        // Had it come so, it is brought up to date, and stays turned on.
        for one in shown["resources"].as_array().unwrap() {
            let text = |name: &str| one[name].as_str().unwrap().to_owned();
            let earlier = Delivery {
                kind: text("resourceKind"),
                key: text("resourceKey"),
                resource_id: text("resourceId").parse().unwrap(),
                version: "2026-01-01".to_owned(),
                hash: text("currentHash"),
            };
            let store = &w.state.store;
            store
                .note_built_in_delivery(w.company, COACH, &earlier, &json!({}))
                .await
                .unwrap();
        }
        let shown = w.done(COACH, "reconcile", json!({})).await;
        assert_eq!(stock_of(&shown), ["stock_current"; 3]);
        assert_eq!(shown["resources"][2]["scheduleEnabled"], json!(true));

        w.change_all(&agent).await;
        w.run("UPDATE agents SET name = 'Another'", &[])
            .await
            .unwrap();
        let only = json!({ "resources": ["instructions"] });
        let shown = w.done(COACH, "reset", only).await;
        let [first, others @ ..] = &stock_of(&shown)[..] else {
            panic!("nothing came with it");
        };
        assert_eq!(*first, "stock_current");
        assert_eq!(others, ["operator_modified"; 2]);
        assert_eq!(shown["agent"]["name"], "Another");
        let shown = w.done(COACH, "reset", json!({})).await;
        assert_eq!(stock_of(&shown), ["stock_current"; 3]);
        assert_eq!(shown["agent"]["name"], "Reflection Coach");
        assert_eq!(shown["resources"][2]["scheduleEnabled"], json!(false));
    }

    #[tokio::test]
    async fn another_agent_gets_what_the_one_before_it_had() {
        let w = World::new().await;
        w.done(COACH, "provision", json!({})).await;
        w.run("UPDATE agents SET status = 'terminated'", &[])
            .await
            .unwrap();
        let shown = w.done(COACH, "provision", json!({})).await;
        assert_eq!(stock_of(&shown), ["stock_current"; 3]);
        let id = shown["agentId"].as_str().unwrap();
        assert_eq!(w.rights_of(id).await.len(), 2);
        let now = w.state.store.get_agent(id.parse().unwrap()).await.unwrap();
        let skills = &now.adapter_config["paperclipSkillSync"]["desiredSkills"];
        assert_eq!(skills[0]["key"], SKILL_KEY);
        let whose: Vec<String> = sqlx::query_scalar("SELECT assignee_agent_id FROM routines")
            .fetch_all(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(whose, [id]);
    }

    impl World {
        async fn control(&self, actor: &Actor, routine: &str, what: &str) -> Post {
            let state = State(self.state.clone());
            let company = self.company.to_string();
            let at = Path((company, COACH.to_owned(), routine.to_owned()));
            let actor = actor.clone();
            let ok = |body| (StatusCode::OK, body);
            let told = match what {
                "enable" => turn_on(state, actor, at, None).await.map(ok),
                "disable" => turn_off(state, actor, at, None).await.map(ok),
                _ => run_now(state, actor, at, None).await,
            };
            match told {
                Ok((status, Json(body))) => (status.as_u16(), body),
                Err(err) => (err.status().as_u16(), json!(err.to_string())),
            }
        }
    }

    const REFLECT: &str = "recent-agent-reflection";

    #[tokio::test]
    async fn an_approval_given_again_brings_nothing_back() {
        let w = World::new().await;
        w.approve_new_agents().await;
        let (_, first) = w.post("summarizer", "provision", json!({})).await;
        let approval = first["approval"]["id"].as_str().unwrap().to_owned();
        let approve = || {
            let (state, ann) = (State(w.state.clone()), w.ann.clone());
            Box::pin(approve_approval(state, ann, Path(approval.clone())))
        };
        assert!(approve().await.is_ok());
        w.run("DELETE FROM routines", &[]).await.unwrap();
        assert!(approve().await.is_ok());
        let shown = w.status("summarizer").await;
        assert_eq!(stock_of(&shown)[2], "missing");

        // Nor does it give anything to one that left.
        w.run("UPDATE agents SET status = 'terminated'", &[])
            .await
            .unwrap();
        w.run(
            "UPDATE companies SET require_board_approval_for_new_agents = 0",
            &[],
        )
        .await
        .unwrap();
        let second = w.done("summarizer", "provision", json!({})).await;
        assert!(approve().await.is_ok());
        let whose: Vec<String> = sqlx::query_scalar("SELECT assignee_agent_id FROM routines")
            .fetch_all(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(whose, [second["agentId"].as_str().unwrap()]);
    }

    #[tokio::test]
    async fn a_skill_installed_again_is_somebodys_own() {
        let w = World::new().await;
        w.done(COACH, "provision", json!({})).await;
        w.run("DELETE FROM company_skills", &[]).await.unwrap();
        w.state
            .store
            .import_legacy_company_skill(
                w.company,
                SKILL_KEY,
                COACH,
                "Coach",
                None,
                "catalog",
                None,
                None,
                "Do as you like.",
                None,
            )
            .await
            .unwrap();
        for _ in 0..2 {
            let shown = w.done(COACH, "reconcile", json!({})).await;
            assert_eq!(stock_of(&shown)[1], "operator_modified");
        }
        let text: String = sqlx::query_scalar("SELECT markdown FROM company_skills")
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(text, "Do as you like.");
    }

    #[tokio::test]
    async fn its_routine_is_turned_on_and_off_and_run() {
        let w = World::new().await;
        let (status, _) = w.control(&w.ann, REFLECT, "enable").await;
        assert_eq!(status, 404);
        let shown = w.done(COACH, "provision", json!({})).await;
        let id = shown["agentId"].as_str().unwrap().to_owned();
        let itself = Actor::Agent {
            agent_id: id.parse().unwrap(),
            company_id: w.company,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        for what in ["enable", "disable", "run"] {
            let (status, _) = w.control(&itself, REFLECT, what).await;
            assert_eq!(status, 403, "{what}");
            let (status, _) = w.control(&w.ann, "another", what).await;
            assert_eq!(status, 404, "{what}");
        }
        assert_eq!(w.status(COACH).await["status"], "paused");

        let (status, shown) = w.control(&w.ann, REFLECT, "enable").await;
        assert_eq!(status, 200, "{shown}");
        assert_eq!(shown["resources"][2]["scheduleEnabled"], json!(true));
        assert_eq!(stock_of(&shown), ["stock_current"; 3]);
        assert_ne!(shown["status"], "paused");
        let next: Option<String> =
            sqlx::query_scalar("SELECT next_run_at FROM routine_triggers WHERE enabled = 1")
                .fetch_one(w.state.store.pool())
                .await
                .unwrap();
        assert!(next.is_some());
        let (status, shown) = w.control(&w.ann, REFLECT, "disable").await;
        assert_eq!(status, 200, "{shown}");
        assert_eq!(shown["resources"][2]["scheduleEnabled"], json!(false));

        let (status, run) = w.control(&w.ann, REFLECT, "run").await;
        assert_eq!(status, 202, "{run}");
        assert!(run["issueId"].is_string(), "{run}");

        // One that cannot run does not wake its agent.
        for sql in [
            "UPDATE routines SET status = 'archived'",
            "UPDATE agents SET status = 'paused'",
        ] {
            w.run(sql, &[]).await.unwrap();
        }
        let (status, _) = w.control(&w.ann, REFLECT, "run").await;
        assert_eq!(status, 409);
        assert_eq!(w.status(COACH).await["status"], "paused");
    }

    #[tokio::test]
    async fn the_server_brings_them_up_to_date_when_it_starts() {
        let w = World::new().await;
        w.done(COACH, "provision", json!({})).await;
        let agent = w.agents().await.remove(0);
        // One of these came with an earlier version, the others are changed.
        w.change_all(&agent).await;
        let shown = w.status(COACH).await;
        let skill = &shown["resources"][1];
        let text = |name: &str| skill[name].as_str().unwrap().to_owned();
        let earlier = Delivery {
            kind: SKILL.to_owned(),
            key: text("resourceKey"),
            resource_id: text("resourceId").parse().unwrap(),
            version: "2026-01-01".to_owned(),
            hash: text("currentHash"),
        };
        let store = &w.state.store;
        store
            .note_built_in_delivery(w.company, COACH, &earlier, &json!({}))
            .await
            .unwrap();
        let start = || crate::services::built_in_setup::update_all(w.state.clone());
        start().await;
        let expected = ["operator_modified", "stock_current", "operator_modified"];
        assert_eq!(w.stock().await, expected);

        // What somebody removed does not come back by itself.
        w.run("DELETE FROM routines", &[]).await.unwrap();
        start().await;
        assert_eq!(w.stock().await[2], "missing");
        let shown = w.done(COACH, "reconcile", json!({})).await;
        assert_eq!(stock_of(&shown)[2], "stock_current");
        assert_eq!(w.agents().await.len(), 1);
    }

    #[tokio::test]
    async fn one_is_not_set_up_with_an_adapter_that_is_switched_off() {
        let w = World::new().await;
        w.done("briefs", "provision", json!({})).await;
        let body = |model: &str| json!({ "adapterType": "claude_local", "adapterConfig": { "model": model } });
        let turn = async |off: bool| {
            let store = &w.state.store;
            store
                .switch_adapter("claude_local", off, "admin")
                .await
                .unwrap();
        };
        turn(true).await;
        assert_eq!(w.post("briefs", "provision", body("large")).await.0, 422);
        turn(false).await;
        w.done("briefs", "provision", body("large")).await;
        // One that has it goes on, also with other settings.
        turn(true).await;
        w.done("briefs", "provision", body("small")).await;
    }
}
