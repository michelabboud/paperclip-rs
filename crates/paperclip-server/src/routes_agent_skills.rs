//! The skills of an agent, and choosing them (P17 b; TS `/agents/:id/skills` in
//! `routes/agents.ts`). Plan: `docs/plans/parity/p17b-agent-skills.md`.

use std::path::PathBuf;

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::{get, post};
use paperclip_db::StoreError;
use paperclip_db::agent_settings::SettingsChange;
use paperclip_domain::Agent;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_agent_instructions::{owner_of, require_host_right};
use crate::routes_agent_settings::{require_reader, settings_as_read};
use crate::routes_core::{fetch_agent, path_uuid, save_settings};
use crate::routes_privacy::note_change;
use crate::routes_skills::build_skill_runtime_name;
use crate::services::agent_files::blocking;
use crate::services::agent_skills::{
    Choice, Library, Mode, asked, choices, chosen, field, has_skills, may_pin,
};
use crate::services::authorization::issue_creator;
use crate::services::run_skills::cannot_read;

type Answer = Result<Json<Value>, ApiError>;

/// How often a change is made again when somebody else changed the settings
/// meanwhile.
const TRIES: usize = 3;
/// Of what somebody has in the home folder of the server.
const MOST_OUTSIDE: usize = 200;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/agents/{id}/skills", get(shown))
        .route("/api/agents/{id}/skills/sync", post(change))
}

async fn shown(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Answer {
    let agent = fetch_agent(&state.store, path_uuid(&id)?).await?;
    require_reader(&state, &actor, agent.company_id, Some(agent.id)).await?;
    Ok(Json(snapshot(&state, &actor, &agent).await?))
}

fn entry(key: &str, fields: Value) -> Value {
    let mut entry = json!({
        "key": key, "runtimeName": null, "desired": false, "managed": true, "state": "available",
        "origin": "company_managed", "originLabel": "Managed by Paperclip", "readOnly": false,
        // Each run has a copy of its own.
        "sourcePath": null, "targetPath": null, "detail": null,
    });
    if let (Some(entry), Value::Object(fields)) = (entry.as_object_mut(), fields) {
        entry.extend(fields);
    }
    entry
}

async fn snapshot(state: &AppState, actor: &Actor, agent: &Agent) -> Result<Value, ApiError> {
    let adapter = agent.adapter_type.as_str();
    let is_supported = has_skills(adapter);
    let library = Library::seen_by(&state.store, actor, agent.company_id).await?;
    let desired = match is_supported {
        true => library.choices(&agent.adapter_config),
        // They are kept for when the agent gets another adapter.
        false => choices(&agent.adapter_config),
    };
    let mut answer = json!({
        "adapterType": adapter,
        "supported": is_supported,
        "mode": if is_supported { "ephemeral" } else { "unsupported" },
        "desiredSkills": desired.iter().map(|one| &one.key).collect::<Vec<_>>(),
        "desiredSkillEntries": desired.iter().map(pinned).collect::<Vec<_>>(),
        "entries": [],
        "warnings": [],
    });
    if !is_supported {
        answer["warnings"] = json!(["Agents with this adapter do not get skills."]);
        return Ok(answer);
    }
    let may_pin = may_pin(&state.store).await?;
    let mut entries = Vec::new();
    for skill in &library.0 {
        let key = field(skill, "key");
        let choice = desired.iter().find(|one| one.key == key);
        entries.push(of_library(state, agent.company_id, skill, choice, may_pin).await?);
    }
    let mut warnings = Vec::new();
    if let Some(why) = cannot_read(agent).filter(|_| !desired.is_empty()) {
        warnings.push(why.to_owned());
    }
    for one in desired
        .iter()
        .filter(|one| library.of_key(&one.key).is_none())
    {
        let why = library.why_not(&one.key);
        warnings.push(format!("{}: {why}", one.key));
        entries.push(entry(
            &one.key,
            json!({
                "desired": true, "state": "missing", "detail": why,
                "origin": "external_unknown", "originLabel": "External or unavailable",
            }),
        ));
    }
    for name in outside(actor, agent).await? {
        if entries.iter().all(|entry| entry["runtimeName"] != *name) {
            entries.push(entry(
                &name,
                json!({
                    "runtimeName": name, "managed": false, "state": "external", "readOnly": true,
                    "origin": "user_installed", "originLabel": "User-installed",
                    "locationLabel": "~/.claude/skills",
                    "detail": "Installed outside Paperclip in the home folder of the server.",
                }),
            ));
        }
    }
    entries.sort_by(|a, b| field(a, "key").cmp(field(b, "key")));
    answer["entries"] = Value::Array(entries);
    answer["warnings"] = json!(warnings);
    Ok(answer)
}

fn pinned(one: &Choice) -> Value {
    json!({ "key": one.key, "versionId": one.version })
}

async fn of_library(
    state: &AppState,
    company: Uuid,
    skill: &Value,
    choice: Option<&Choice>,
    may_pin: bool,
) -> Result<Value, ApiError> {
    let key = field(skill, "key");
    let newest = &skill["currentVersionId"];
    let pin = choice.and_then(|one| one.version.as_deref());
    let pin = pin.filter(|_| may_pin);
    let is_there = match pin {
        Some(pin) => {
            let ids = Uuid::parse_str(field(skill, "id")).ok();
            let ids = ids.zip(Uuid::parse_str(pin).ok());
            match ids {
                Some((id, pin)) => match state.store.get_skill_version(company, id, pin).await {
                    Ok(_) => true,
                    Err(StoreError::NotFound(_)) => false,
                    Err(err) => return Err(err.into()),
                },
                None => false,
            }
        }
        None => true,
    };
    let (status, detail) = match (is_there, choice) {
        (false, _) => (
            "missing",
            Some("The chosen version of the skill is not there any more."),
        ),
        (true, Some(_)) => ("configured", Some("The agent has it from its next run on.")),
        (true, None) => ("available", None),
    };
    Ok(entry(
        key,
        json!({
            "runtimeName": build_skill_runtime_name(key, field(skill, "slug")),
            "versionId": pin.map_or_else(|| newest.clone(), |pin| json!(pin)),
            "currentVersionId": newest,
            "desired": choice.is_some(),
            "state": status,
            "detail": detail,
        }),
    ))
}

/// The skills that Claude Code finds by itself in the home folder of the
/// server. That is about the host, so only administrators see it.
async fn outside(actor: &Actor, agent: &Agent) -> Result<Vec<String>, ApiError> {
    if agent.adapter_type.as_str() != "claude_local" || actor.require_instance_admin().is_err() {
        return Ok(Vec::new());
    }
    let home = agent.adapter_config["env"]["HOME"].as_str();
    let home = home.map(PathBuf::from);
    let Some(home) = home.or_else(|| std::env::var_os("HOME").map(PathBuf::from)) else {
        return Ok(Vec::new());
    };
    blocking(move || {
        // None is the usual case.
        let Ok(all) = std::fs::read_dir(home.join(".claude/skills")) else {
            return Ok(Vec::new());
        };
        let names = all.flatten().take(MOST_OUTSIDE);
        let names = names.map(|one| one.file_name().to_string_lossy().into_owned());
        Ok(names.filter(|name| !name.starts_with('.')).collect())
    })
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Change {
    mode: Option<Value>,
    #[serde(default)]
    desired_skills: Value,
}

async fn change(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Change>,
) -> Answer {
    let id = path_uuid(&id)?;
    let mut agent = fetch_agent(&state.store, id).await?;
    let company = agent.company_id;
    actor.require_company(company)?;
    // A skill can have the agent run anything, so it takes the same right as
    // its command does.
    actor.require_board()?;
    assert_company_permission(&state, &actor, company, "agents:configure").await?;
    require_host_right(&actor, &owner_of(&state, &agent), &agent.adapter_config)?;
    let mode = body.mode.unwrap_or_default();
    let mode = serde_json::from_value::<Mode>(mode.clone()).map_err(|_| {
        ApiError::validation(
            "Skill sync requires mode: \"add\", \"remove\", or \"replace\". Use \"replace\" only \
             to overwrite the complete desired skill set.",
        )
    })?;
    let asked = asked(&body.desired_skills)?;
    let mut tries = TRIES;
    let (agent, now) = loop {
        let what = (mode, asked.as_slice());
        let config = &agent.adapter_config;
        let (next, now) = chosen(&state.store, &actor, company, config, what, false).await?;
        match save(&state, &actor, &agent, next).await {
            Ok(saved) => break (saved, now),
            // What was asked for fits what is there now as well.
            Err(ApiError::Conflict(_)) if tries > 1 => {
                tries -= 1;
                agent = fetch_agent(&state.store, id).await?;
            }
            Err(err) => return Err(err),
        }
    };
    let answer = snapshot(&state, &actor, &agent).await?;
    let count = |of: &str| answer[of].as_array().map(Vec::len);
    let mode = match mode {
        Mode::Add => "add",
        Mode::Remove => "remove",
        Mode::Replace => "replace",
    };
    let details = json!({
        "adapterType": agent.adapter_type,
        // Not which: not everyone who reads the feed may see them.
        "desiredCount": now.len(),
        "assignmentMode": mode,
        "mode": answer["mode"],
        "supported": answer["supported"],
        "entryCount": count("entries"),
        "warningCount": count("warnings"),
    });
    let on = ("agent", agent.id);
    note_change(&state, &actor, company, "agent.skills_synced", on, &details).await;
    Ok(Json(answer))
}

async fn save(
    state: &AppState,
    actor: &Actor,
    agent: &Agent,
    next: Value,
) -> Result<Agent, ApiError> {
    let from = settings_as_read(state, agent).await?;
    if next == agent.adapter_config {
        return Ok(agent.clone());
    }
    let change = SettingsChange {
        by: issue_creator(actor),
        source: Some("skill-sync"),
        from: Some(from),
        ..SettingsChange::default()
    };
    let body = json!({ "adapterConfig": next });
    save_settings(state, agent, &body, change).await
}

#[cfg(test)]
mod tests {
    use paperclip_domain::{AdapterType, AgentRole};

    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        /// An agent that runs with this, and a library to choose from.
        async fn learns(&self, kind: &str, skills: &[&str]) -> Agent {
            let store = &self.state.store;
            for key in skills {
                let made = store.insert_company_skill(self.company, key, key, "# A");
                made.await.unwrap();
            }
            let short = "UPDATE company_skills SET slug = REPLACE(slug, 'us/', '')";
            self.run(short, &[]).await;
            let kind = AdapterType::new(kind).unwrap();
            let config = json!({ "model": "a", "env": { "HOME": "/nowhere" } });
            let role = AgentRole::General;
            store
                .create_agent(self.company, "Ada", role, &kind, &config, None, false)
                .await
                .unwrap()
        }

        async fn skilled(&self, by: &Actor, agent: Uuid) -> Answer {
            shown(
                State(self.state.clone()),
                by.clone(),
                Path(agent.to_string()),
            )
            .await
        }

        async fn skills(&self, by: &Actor, agent: Uuid, mode: &str, all: Value) -> Answer {
            let body = json!({ "mode": mode, "desiredSkills": all });
            let body = Json(serde_json::from_value(body).unwrap());
            let state = State(self.state.clone());
            change(state, by.clone(), Path(agent.to_string()), body).await
        }
    }

    fn of(answer: &Value) -> Vec<(String, String, bool)> {
        let entries = answer["entries"].as_array().unwrap().iter();
        let text = |entry: &Value, name: &str| field(entry, name).to_owned();
        entries
            .map(|entry| {
                let desired = entry["desired"] == true;
                (text(entry, "key"), text(entry, "state"), desired)
            })
            .collect()
    }

    #[tokio::test]
    async fn skills_are_added_taken_away_and_replaced() {
        let w = World::new().await;
        let agent = w.learns("claude_local", &["us/plan", "us/review"]).await;
        let id = agent.id;
        let before = w.skilled(&w.viewer(), id).await.unwrap().0;
        assert_eq!(before["mode"], "ephemeral");
        assert_eq!(before["desiredSkills"], json!([]));
        let state = |key: &str, state: &str, on| (key.to_owned(), state.to_owned(), on);
        let none = [
            state("us/plan", "available", false),
            state("us/review", "available", false),
        ];
        assert_eq!(of(&before), none);

        let added = w.skills(&w.ann, id, "add", json!(["review", "gone"])).await;
        let added = added.unwrap().0;
        assert_eq!(
            of(&added),
            [
                state("gone", "missing", true),
                state("us/plan", "available", false),
                state("us/review", "configured", true),
            ]
        );
        assert_eq!(added["warnings"].as_array().unwrap().len(), 1);
        let saved = fetch_agent(&w.state.store, id)
            .await
            .unwrap()
            .adapter_config;
        assert_eq!(
            saved["paperclipSkillSync"]["desiredSkills"],
            json!(["us/review", "gone"])
        );
        assert_eq!(saved["model"], "a");
        let took = w
            .skills(&w.ann, id, "remove", json!(["gone"]))
            .await
            .unwrap()
            .0;
        assert_eq!(took["desiredSkills"], json!(["us/review"]));
        let all = w
            .skills(&w.ann, id, "replace", json!(["us/plan"]))
            .await
            .unwrap()
            .0;
        assert_eq!(all["desiredSkills"], json!(["us/plan"]));

        let changes = w.state.store.agent_revisions(id).await.unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0]["source"], "skill-sync");
        let noted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'agent.skills_synced'",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(noted, 3);

        // A name that several have by now can still be taken away.
        let twice = json!({ "paperclipSkillSync": { "desiredSkills": ["same", "us/plan"] } });
        for key in ["us/x/same", "us/y/same"] {
            let made = w
                .state
                .store
                .insert_company_skill(w.company, key, key, "# A");
            made.await.unwrap();
        }
        w.run(
            "UPDATE company_skills SET slug = 'same' WHERE slug LIKE '%/same'",
            &[],
        )
        .await;
        w.run(
            "UPDATE agents SET adapter_config = ? WHERE id = ?",
            &[&twice.to_string(), &id.to_string()],
        )
        .await;
        let refused = w.skills(&w.ann, id, "add", json!(["same"])).await;
        assert_eq!(status_of(refused), 422);
        let seen = w.skilled(&w.ann, id).await.unwrap().0;
        let warned = seen["warnings"][0].as_str().unwrap();
        assert!(warned.contains("several skills"), "{warned}");
        let left = w.skills(&w.ann, id, "remove", json!(["same"])).await;
        assert_eq!(left.unwrap().0["desiredSkills"], json!(["us/plan"]));
    }

    #[tokio::test]
    async fn who_may_not_configure_agents_may_not_choose() {
        let w = World::new().await;
        let agent = w.learns("claude_local", &["us/plan"]).await.id;
        let mine = w.agent_in(None);
        for (by, status) in [(&w.viewer(), 403), (&mine, 403), (&Actor::None, 401)] {
            let changed = w.skills(by, agent, "add", json!(["us/plan"])).await;
            assert_eq!(status_of(changed), status);
        }
        assert_eq!(status_of(w.skilled(&mine, agent).await), 403);
        assert_eq!(status_of(w.skilled(&Actor::None, agent).await), 401);
        for (mode, all, status) in [
            ("set", json!([]), 422),
            ("add", json!("us/plan"), 422),
            (
                "add",
                json!([{ "key": "us/plan", "versionId": Uuid::new_v4() }]),
                400,
            ),
        ] {
            let changed = w.skills(&w.ann, agent, mode, all.clone()).await;
            assert_eq!(status_of(changed), status, "{mode} {all}");
        }
    }

    #[tokio::test]
    async fn a_version_is_kept_only_where_that_is_turned_on() {
        let w = World::new().await;
        let agent = w.learns("codex_local", &["us/plan"]).await.id;
        let store = &w.state.store;
        let on = json!({ "enableBetaSkills": true });
        store.set_instance_experimental(&on).await.unwrap();
        let skill = store.get_company_skill_by_ref(w.company, "us/plan").await;
        let skill = path_uuid(field(&skill.unwrap().unwrap(), "id")).unwrap();
        let version = store
            .create_skill_version_snapshot(w.company, skill, None, "user", "board")
            .await
            .unwrap();
        let pin = json!([{ "key": "us/plan", "versionId": version["id"] }]);
        let kept = w
            .skills(&w.ann, agent, "replace", pin.clone())
            .await
            .unwrap()
            .0;
        assert_eq!(kept["desiredSkillEntries"], pin);
        assert_eq!(kept["entries"][0]["versionId"], version["id"]);
        let other = json!([{ "key": "us/plan", "versionId": Uuid::new_v4() }]);
        let other = w.skills(&w.ann, agent, "replace", other).await;
        assert_eq!(status_of(other), 422);
        // The choice stays, and counts for nothing.
        let off = json!({ "enableBetaSkills": false });
        store.set_instance_experimental(&off).await.unwrap();
        let now = w.skilled(&w.ann, agent).await.unwrap().0;
        assert_eq!(now["desiredSkillEntries"], pin);
        assert_eq!(now["entries"][0]["state"], "configured");
    }

    #[tokio::test]
    async fn an_agent_begins_with_the_skills_that_were_chosen_for_it() {
        let w = World::new().await;
        w.learns("process", &["us/plan"]).await;
        let company = w.state.store.get_company(w.company).await.unwrap();
        let hire = async |skills: Value| {
            let body = json!({ "name": "Bo", "adapterType": "process", "desiredSkills": skills });
            crate::routes_core::hire(&w.state, &w.ann, &company, body, None).await
        };
        let agent = hire(json!(["plan"])).await.unwrap();
        let sync = &agent.adapter_config["paperclipSkillSync"];
        assert_eq!(sync["desiredSkills"], json!(["us/plan"]));
        assert_eq!(status_of(hire(json!(["gone"])).await), 422);
        // Nothing hears of them there.
        let seen = w.skilled(&w.ann, agent.id).await.unwrap().0;
        assert_eq!(
            (&seen["supported"], &seen["mode"]),
            (&json!(false), &json!("unsupported"))
        );
        assert_eq!(seen["desiredSkills"], json!(["us/plan"]));
    }
}
