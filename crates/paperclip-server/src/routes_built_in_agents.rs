//! The agents that Paperclip brings along, as a company has them (W4-19).
//! Plan and what differs from TS:
//! `docs/plans/parity/w4-19-built-in-agents.md`.

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::get;
use serde_json::Value;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_core::path_uuid;
use crate::services::authorization::read_scope;
use crate::services::built_in_agents::{definition, definitions, shown};

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/built-in-agents", get(list))
        .route(
            "/api/companies/{cid}/built-in-agents/{key}/status",
            get(read_status),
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

#[cfg(test)]
mod tests {
    use paperclip_db::Store;
    use paperclip_db::built_in_agents::Delivery;
    use paperclip_domain::{Agent, AgentRole};
    use serde_json::json;

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_agent_instructions::owner_of;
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
        assert_eq!(status_of(w.list_as(&w.ann, other).await), 403);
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
}
