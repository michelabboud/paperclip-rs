//! The instruction files of agents (P16). Plan and what differs from TS:
//! `docs/plans/parity/p16-agent-instructions.md`.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use paperclip_db::agent_settings::SettingsChange;
use paperclip_domain::Agent;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_agent_file_candidates;
use crate::routes_agent_file_edits;
use crate::routes_agent_settings::{require_reader, settings_as_read};
use crate::routes_core::{fetch_agent, path_uuid, save_settings};
use crate::routes_privacy::note_change;
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::agent_instructions::{self as instructions, Mode, Move, Owner};
use crate::services::authorization::issue_creator;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/agents/{id}/instructions-path", patch(set_path))
        .route(
            "/api/agents/{id}/instructions-bundle",
            get(read_bundle).patch(move_bundle),
        )
        .route(
            "/api/agents/{id}/instructions-bundle/file",
            get(read_file)
                .put(routes_agent_file_edits::put_file)
                .delete(routes_agent_file_edits::delete_file),
        )
        .route(
            "/api/agents/{id}/instructions-bundle/history",
            get(routes_agent_file_edits::list_versions),
        )
        .route(
            "/api/agents/{id}/instructions-bundle/revision/{revision}",
            get(routes_agent_file_edits::read_version),
        )
        .route(
            "/api/agents/{id}/instructions-bundle/diff",
            get(routes_agent_file_edits::compare),
        )
        .route(
            "/api/agents/{id}/instructions-bundle/restore",
            post(routes_agent_file_edits::restore),
        )
        .route(
            "/api/agents/{id}/instructions-bundle/candidates",
            get(routes_agent_file_candidates::list),
        )
        .route(
            "/api/agents/{id}/instructions-bundle/candidates/{run}/resolve",
            post(routes_agent_file_candidates::resolve),
        )
}

pub(crate) fn owner_of(state: &AppState, agent: &Agent) -> Owner {
    Owner::new(&state.config.paperclip_home, agent.company_id, agent.id)
}

/// Settings that read files of the host are for administrators, to have, to
/// change and to see (TS `assertExternalInstructionsAdmin`).
pub(crate) fn require_host_right(
    actor: &Actor,
    owner: &Owner,
    adapter_config: &Value,
) -> Result<(), ApiError> {
    if instructions::reads_host(owner, adapter_config) {
        actor.require_instance_admin()?;
    }
    Ok(())
}

/// The agent, when whoever asks may read its instructions.
pub(crate) async fn readable(
    state: &AppState,
    actor: &Actor,
    id: &str,
) -> Result<(Agent, Owner), ApiError> {
    let agent = fetch_agent(&state.store, path_uuid(id)?).await?;
    require_reader(state, actor, agent.company_id, Some(agent.id)).await?;
    let owner = owner_of(state, &agent);
    require_host_right(actor, &owner, &agent.adapter_config)?;
    Ok((agent, owner))
}

/// The agent, when whoever asks may say where its instructions are: people
/// who may change its settings.
async fn movable(state: &AppState, actor: &Actor, id: &str) -> Result<(Agent, Owner), ApiError> {
    let agent = fetch_agent(&state.store, path_uuid(id)?).await?;
    actor.require_company(agent.company_id)?;
    actor.require_board()?;
    assert_company_permission(state, actor, agent.company_id, "agents:configure").await?;
    let owner = owner_of(state, &agent);
    require_host_right(actor, &owner, &agent.adapter_config)?;
    Ok((agent, owner))
}

/// Save where the instructions are. Whoever changed the settings meanwhile
/// is not overwritten.
pub(crate) async fn save_place(
    state: &AppState,
    actor: &Actor,
    owner: &Owner,
    source: &'static str,
    agent: &Agent,
    next: Value,
) -> Result<Agent, ApiError> {
    require_host_right(actor, owner, &next)?;
    let change = SettingsChange {
        by: issue_creator(actor),
        source: Some(source),
        from: Some(settings_as_read(state, agent).await?),
        ..SettingsChange::default()
    };
    let body = json!({ "adapterConfig": next });
    save_settings(state, agent, &body, change).await
}

async fn read_bundle(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Answer {
    let (agent, owner) = readable(&state, &actor, &id).await?;
    let shown = blocking(move || instructions::bundle(&owner, &agent.adapter_config));
    Ok(Json(shown.await?))
}

#[derive(Debug, Deserialize)]
pub(crate) struct FileQuery {
    path: Option<String>,
    download: Option<String>,
}

async fn read_file(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<FileQuery>,
) -> Result<Response, ApiError> {
    let (agent, owner) = readable(&state, &actor, &id).await?;
    let path = query.path.unwrap_or_default();
    if path.trim().is_empty() {
        return Err(ApiError::validation("Query parameter 'path' is required"));
    }
    let config = agent.adapter_config;
    if query.download.as_deref() == Some("true") && !instructions::reads_host(&owner, &config) {
        let name = path.clone();
        let file = blocking(move || {
            let (_, folder) = instructions::opened(&owner, &config)?;
            let file = folder.open_file(&path)?;
            let file = file.ok_or_else(|| ApiError::not_found("Agent file not found"))?;
            let size = file
                .metadata()
                .map_err(crate::services::agent_files::FileError::from)?;
            Ok((file, size.len()))
        });
        let (file, size) = file.await?;
        return Ok(download(&name, file, size));
    }
    let at = owner.clone();
    let shown = blocking(move || instructions::file(&at, &config, &path)).await?;
    let shown = routes_agent_file_edits::with_history(&state, &owner, shown).await?;
    Ok(Json(shown).into_response())
}

/// A file to be saved, and never shown by the browser as a page of ours.
fn download(path: &str, file: std::fs::File, size: u64) -> Response {
    const PART: usize = 64 * 1024;
    let file = tokio::fs::File::from_std(file).take(size);
    let parts = futures::stream::try_unfold(file, |mut file| async move {
        let mut part = vec![0; PART];
        let read = file.read(&mut part).await?;
        part.truncate(read);
        Ok::<_, std::io::Error>((read > 0).then(|| (Bytes::from(part), file)))
    });
    let mut answer = Body::from_stream(parts).into_response();
    let headers = answer.headers_mut();
    let fixed = [
        (header::CONTENT_TYPE, "application/octet-stream"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    for (name, value) in fixed {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    let name = path.rsplit('/').next().unwrap_or_default();
    let plain: String = name
        .chars()
        .map(|one| match one {
            '"' | '\\' | '%' => '_',
            one if one.is_ascii_graphic() || one == ' ' => one,
            _ => '_',
        })
        .collect();
    let named = format!("attachment; filename=\"{plain}\"");
    if let Ok(named) = HeaderValue::from_str(&named) {
        headers.insert(header::CONTENT_DISPOSITION, named);
    }
    answer
}

/// Adapters that read instructions from a file, with the setting that names
/// it (TS `DEFAULT_INSTRUCTIONS_PATH_KEYS`).
pub(crate) fn reads_instructions(adapter_type: &str) -> bool {
    const THOSE: [&str; 8] = [
        "claude_local",
        "codex_local",
        "droid_local",
        "gemini_local",
        "kimi_local",
        "opencode_local",
        "cursor",
        "pi_local",
    ];
    THOSE.contains(&adapter_type)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PathBody {
    // Missing is not the same as none.
    #[serde(default, deserialize_with = "said")]
    path: Option<Option<String>>,
    adapter_config_key: Option<String>,
}

pub(crate) fn said<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    from: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(from).map(Some)
}

pub(crate) fn parsed<T: serde::de::DeserializeOwned>(body: Value) -> Result<T, ApiError> {
    serde_json::from_value(body)
        .map_err(|err| ApiError::validation(format!("invalid request body: {err}")))
}

async fn set_path(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    to_the_end(do_set_path(State(state), actor, Path(id), Json(body))).await
}

async fn do_set_path(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let (agent, owner) = movable(&state, &actor, &id).await?;
    let body: PathBody = parsed(body)?;
    let path = body
        .path
        .filter(|path| path.as_ref().is_none_or(|path| !path.trim().is_empty()))
        .ok_or_else(|| ApiError::validation("missing or invalid required field: path"))?;
    let key = match body.adapter_config_key.as_deref().map(str::trim) {
        Some(key @ ("instructionsFilePath" | "agentsMdPath")) => key.to_owned(),
        Some(_) => {
            return Err(ApiError::validation(
                "adapterConfigKey must be instructionsFilePath or agentsMdPath",
            ));
        }
        None if reads_instructions(agent.adapter_type.as_str()) => {
            "instructionsFilePath".to_owned()
        }
        None => {
            return Err(ApiError::validation(format!(
                "No default instructions path key for adapter type '{}'. Provide \
                 adapterConfigKey.",
                agent.adapter_type.as_str()
            )));
        }
    };
    let _turn = owner.turn().await;
    let next = instructions::with_path(&owner, &agent.adapter_config, &key, path.as_deref())?;
    let source = "instructions_path_patch";
    let updated = save_place(&state, &actor, &owner, source, &agent, next).await?;
    let saved = updated.adapter_config[&key].clone();
    let details = json!({ "adapterConfigKey": key, "path": saved, "cleared": path.is_none() });
    let on = ("agent", agent.id);
    let action = "agent.instructions_path_updated";
    note_change(&state, &actor, agent.company_id, action, on, &details).await;
    Ok(Json(json!({
        "agentId": agent.id,
        "adapterType": updated.adapter_type,
        "adapterConfigKey": key,
        "path": saved,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveBody {
    mode: Option<String>,
    root_path: Option<String>,
    entry_file: Option<String>,
    #[serde(default)]
    clear_legacy_prompt_template: bool,
    #[serde(default)]
    require_existing_entry: bool,
}

async fn move_bundle(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    to_the_end(do_move_bundle(State(state), actor, Path(id), Json(body))).await
}

async fn do_move_bundle(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let (agent, owner) = movable(&state, &actor, &id).await?;
    let body: MoveBody = parsed(body)?;
    let mode = match body.mode.as_deref() {
        None => None,
        Some("managed") => Some(Mode::Managed),
        Some("external") => Some(Mode::External),
        Some(_) => return Err(ApiError::validation("mode must be managed or external")),
    };
    // Asked before a file of the host is looked at.
    if mode == Some(Mode::External) {
        actor.require_instance_admin()?;
    }
    let to = Move {
        mode,
        root: body.root_path,
        entry: body.entry_file.map(|entry| entry.trim().to_owned()),
        clear_prompt: body.clear_legacy_prompt_template,
        existing: body.require_existing_entry,
    };
    let _turn = owner.turn().await;
    let (at, config) = (owner.clone(), agent.adapter_config.clone());
    let clears = to.clear_prompt;
    let next = blocking(move || instructions::moved(&at, &config, &to)).await?;
    let source = "instructions_bundle_patch";
    let updated = save_place(&state, &actor, &owner, source, &agent, next).await?;
    let shown = blocking(move || instructions::bundle(&owner, &updated.adapter_config)).await?;
    let details = json!({
        "mode": shown["mode"],
        "rootPath": shown["rootPath"],
        "entryFile": shown["entryFile"],
        "clearLegacyPromptTemplate": clears,
    });
    let on = ("agent", agent.id);
    let action = "agent.instructions_bundle_updated";
    note_change(&state, &actor, agent.company_id, action, on, &details).await;
    Ok(Json(shown))
}

#[cfg(test)]
mod tests {
    use paperclip_domain::{AdapterType, AgentRole};
    use uuid::Uuid;

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core::{create_agent, patch_agent};

    struct World {
        state: AppState,
        company: Uuid,
        ann: Actor,
        admin: Actor,
        agent: Uuid,
        /// A folder of the host.
        work: std::path::PathBuf,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.state.config.paperclip_home);
        }
    }

    fn status<T>(answer: Result<T, ApiError>) -> u16 {
        answer.map_or_else(|err| err.status().as_u16(), |_| 200)
    }

    impl World {
        async fn new() -> Self {
            let home = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("paperclip-p16-{}", Uuid::new_v4()));
            let work = home.join("work");
            std::fs::create_dir_all(&work).unwrap();
            let config = crate::config::Config::from_getter(|key| match key {
                "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
                _ => None,
            });
            let store = paperclip_db::Store::connect_memory().await.unwrap();
            let state = AppState::new(store, config.unwrap());
            let store = &state.store;
            let company = store.create_company("Company", "INS").await.unwrap().id;
            let user = store.create_user("ann", "ann@example.test", None).await;
            let user_id = user.unwrap().id;
            store
                .ensure_membership(company, "user", &user_id.to_string(), Some("operator"))
                .await
                .unwrap();
            let person = |instance_admin| Actor::Board {
                user_id,
                source: BoardSource::Session,
                company_scope: None,
                instance_admin,
                memberships: vec![company],
                read_only_companies: Vec::new(),
                read_only: false,
                restricted_key: false,
            };
            let kind = AdapterType::new("claude_local").unwrap();
            let config = json!({ "model": "m", "promptTemplate": "Be kind." });
            let agent = store
                .create_agent(
                    company,
                    "Ada",
                    AgentRole::General,
                    &kind,
                    &config,
                    None,
                    false,
                )
                .await
                .unwrap();
            Self {
                ann: person(false),
                admin: person(true),
                company,
                agent: agent.id,
                work,
                state,
            }
        }

        fn own(&self) -> Actor {
            Actor::Agent {
                agent_id: self.agent,
                company_id: self.company,
                responsible_user_id: "local-board".to_owned(),
                run_id: None,
                relayed_human_user_id: None,
            }
        }

        async fn move_to(&self, actor: &Actor, body: Value) -> Answer {
            let id = Path(self.agent.to_string());
            move_bundle(State(self.state.clone()), actor.clone(), id, Json(body)).await
        }

        async fn name(&self, actor: &Actor, body: Value) -> Answer {
            let id = Path(self.agent.to_string());
            set_path(State(self.state.clone()), actor.clone(), id, Json(body)).await
        }

        async fn bundle(&self, actor: &Actor) -> Answer {
            let id = Path(self.agent.to_string());
            read_bundle(State(self.state.clone()), actor.clone(), id).await
        }

        async fn file(&self, actor: &Actor, path: &str, save: bool) -> Result<Response, ApiError> {
            let query = FileQuery {
                path: Some(path.to_owned()),
                download: save.then(|| "true".to_owned()),
            };
            let id = Path(self.agent.to_string());
            read_file(State(self.state.clone()), actor.clone(), id, Query(query)).await
        }

        async fn config(&self) -> Value {
            let agent = fetch_agent(&self.state.store, self.agent).await.unwrap();
            agent.adapter_config
        }

        fn work(&self) -> &str {
            self.work.to_str().unwrap()
        }
    }

    async fn body_of(answer: Response) -> Vec<u8> {
        let body = axum::body::to_bytes(answer.into_body(), 1 << 20).await;
        body.unwrap().to_vec()
    }

    #[tokio::test]
    async fn an_agent_gets_a_folder_with_what_it_was_told() {
        let w = World::new().await;
        let first = w.bundle(&w.ann).await.unwrap().0;
        assert_eq!(first["mode"], Value::Null);
        assert_eq!(first["files"][0]["path"], "promptTemplate.legacy.md");

        assert_eq!(status(w.move_to(&w.own(), json!({})).await), 403);
        let body = json!({ "clearLegacyPromptTemplate": true });
        let now = w.move_to(&w.ann, body).await.unwrap().0;
        assert_eq!(
            (&now["mode"], &now["entryFile"]),
            (&json!("managed"), &json!("AGENTS.md"))
        );
        assert_eq!(now["files"].as_array().unwrap().len(), 1);
        let config = w.config().await;
        assert_eq!(config["model"], "m");
        assert_eq!(config.get("promptTemplate"), None);
        assert_eq!(config["instructionsRootPath"], now["managedRootPath"]);
        let revisions = w.state.store.agent_revisions(w.agent).await.unwrap();
        assert_eq!(revisions[0]["source"], "instructions_bundle_patch");

        for actor in [&w.ann, &w.own()] {
            let read = w.file(actor, "AGENTS.md", false).await.unwrap();
            let read: Value = serde_json::from_slice(&body_of(read).await).unwrap();
            assert_eq!(read["content"], "Be kind.");
        }
        let saved = w.file(&w.ann, "AGENTS.md", true).await.unwrap();
        let headers = saved.headers();
        assert_eq!(headers[header::CONTENT_LENGTH], "8");
        assert_eq!(headers[header::CONTENT_TYPE], "application/octet-stream");
        assert_eq!(
            headers[header::CONTENT_DISPOSITION],
            "attachment; filename=\"AGENTS.md\""
        );
        assert_eq!(body_of(saved).await, b"Be kind.");
        for (path, expected) in [("", 422), ("../x", 422), ("none.md", 404)] {
            for save in [false, true] {
                let told = status(w.file(&w.ann, path, save).await);
                assert_eq!(told, expected, "{path:?} {save}");
            }
        }
    }

    #[tokio::test]
    async fn a_folder_of_the_host_is_for_administrators() {
        let w = World::new().await;
        std::fs::write(w.work.join("AGENTS.md"), "Host").unwrap();
        let out = json!({ "mode": "external", "rootPath": w.work(), "requireExistingEntry": true });
        assert_eq!(status(w.move_to(&w.ann, out.clone()).await), 403);
        let file = json!({ "path": format!("{}/AGENTS.md", w.work()) });
        assert_eq!(status(w.name(&w.ann, file.clone()).await), 403);
        // Nor through the settings, of this agent or a new one.
        let config = json!({ "instructionsFilePath": file["path"] });
        for body in [
            json!({ "adapterConfig": config }),
            json!({ "adapterConfig": { "instructionsFilePath": "AGENTS.md", "cwd": w.work() } }),
        ] {
            let (state, actor) = (State(w.state.clone()), w.ann.clone());
            let id = Path(w.agent.to_string());
            let told = body.to_string();
            let refused = patch_agent(state, actor, id, Json(body.clone())).await;
            assert_eq!(status(refused), 403, "{told}");
            let mut new = body;
            new["name"] = json!("New");
            let (state, actor) = (State(w.state.clone()), w.ann.clone());
            let company = Path(w.company.to_string());
            let refused = create_agent(state, actor, company, Json(new)).await;
            assert_eq!(status(refused), 403, "{told}");
        }
        assert!(w.config().await.get("instructionsFilePath").is_none());

        let now = w.move_to(&w.admin, out).await.unwrap().0;
        assert_eq!(
            (&now["mode"], &now["rootPath"]),
            (&json!("external"), &json!(w.work()))
        );
        // From here on nobody else sees or changes it, the agent included.
        for actor in [&w.ann, &w.own()] {
            assert_eq!(status(w.bundle(actor).await), 403);
            assert_eq!(status(w.file(actor, "AGENTS.md", false).await), 403);
            assert_eq!(
                status(w.move_to(actor, json!({ "mode": "managed" })).await),
                403
            );
            assert_eq!(status(w.name(actor, json!({ "path": null })).await), 403);
        }
        // Without its file the agent has no instructions of the host.
        let none = w.name(&w.admin, json!({ "path": null })).await.unwrap().0;
        assert_eq!(none["path"], Value::Null);
        assert!(w.config().await.get("instructionsRootPath").is_none());
        assert_eq!(status(w.bundle(&w.ann).await), 200);
    }

    #[tokio::test]
    async fn a_change_of_other_settings_leaves_the_instructions_alone() {
        let w = World::new().await;
        let now = w.move_to(&w.ann, json!({})).await.unwrap().0;
        let change = async |body: Value| {
            let id = Path(w.agent.to_string());
            let answer = patch_agent(State(w.state.clone()), w.ann.clone(), id, Json(body)).await;
            assert_eq!(status(answer), 200);
            w.config().await
        };
        let config = change(json!({ "adapterConfig": { "model": "n" } })).await;
        assert_eq!(
            (&config["model"], &config["instructionsRootPath"]),
            (&json!("n"), &now["rootPath"])
        );
        let all = json!({ "adapterConfig": { "model": "o" }, "replaceAdapterConfig": true });
        assert_eq!(change(all).await, json!({ "model": "o" }));
    }

    #[tokio::test]
    async fn only_a_setting_for_instructions_gets_their_path() {
        let w = World::new().await;
        let root = w.move_to(&w.ann, json!({})).await.unwrap().0["rootPath"].clone();
        let other = format!("{}/OTHER.md", root.as_str().unwrap());
        for (body, expected) in [
            (json!({}), 422),
            (json!({ "path": " " }), 422),
            (json!({ "path": other, "adapterConfigKey": "command" }), 422),
            (json!({ "path": "OTHER.md" }), 422),
            (json!({ "path": other }), 200),
        ] {
            let told = body.to_string();
            assert_eq!(status(w.name(&w.ann, body).await), expected, "{told}");
        }
        assert_eq!(w.config().await["instructionsEntryFile"], "OTHER.md");
    }
}
