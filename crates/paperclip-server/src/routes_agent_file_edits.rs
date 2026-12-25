//! Saving the instruction files of agents, and their earlier versions (P16
//! step 2). What each version held is not kept: the feed says who saved
//! what, and a version can be read while the file still has its content.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use paperclip_db::agent_file_history::{FileSaved, FileVersion, FileWriter};
use paperclip_domain::Agent;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::{assert_company_permission, effective_grant_keys};
use crate::routes_agent_instructions::{
    owner_of, parsed, readable, require_host_right, said, save_place,
};
use crate::routes_core::{fetch_agent, path_uuid};
use crate::routes_privacy::note_change;
use crate::services::agent_file_copies::may_save_own;
use crate::services::agent_file_edits::{
    Before, difference, is_taken, own_path, put, require_text, token, told,
};
use crate::services::agent_files::{
    Folder, LEGACY_PROMPT, MAX_TEXT_BYTES, blocking, file_path, to_the_end,
};
use crate::services::agent_instructions::{self as instructions, Mode, Move, Owner, Place};
use crate::services::authorization::issue_creator;

type Answer = Result<Json<Value>, ApiError>;

const CONFIGURE: &str = "agents:configure";
const VERSIONS_SHOWN: i64 = 50;

/// Who may change the files of an agent: people who may change its settings;
/// itself its entry file; others with that right, like it its other files.
/// An agent does so only while whom it works for may (TS
/// `authorizeInstructionCommit`).
async fn require_writer(
    state: &AppState,
    actor: &Actor,
    owner: &Owner,
    is_entry: bool,
) -> Result<(), ApiError> {
    let company_id = owner.company_id;
    let Actor::Agent {
        agent_id,
        run_id,
        responsible_user_id,
        ..
    } = actor
    else {
        actor.require_board()?;
        return assert_company_permission(state, actor, company_id, CONFIGURE).await;
    };
    let is_own = *agent_id == owner.agent_id && is_entry;
    let may = is_own || {
        let held = effective_grant_keys(state, actor, company_id).await?;
        held.contains(CONFIGURE)
    };
    let ids = (company_id, *agent_id);
    let is_local = state.config.is_local_trusted();
    if may && may_save_own(&state.store, is_local, ids, *run_id, responsible_user_id).await? {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "You need permission to change this agent's instructions.",
    ))
}

fn writer_of(actor: &Actor) -> FileWriter {
    let by = issue_creator(actor);
    FileWriter {
        agent_id: by.agent_id,
        run_id: by.run_id,
        responsible_user_id: by.responsible_user_id.or_else(|| by.user_id.clone()),
        user_id: by.user_id,
        is_server: false,
    }
}

fn needs_managed() -> ApiError {
    told(
        StatusCode::UNPROCESSABLE_ENTITY,
        "External host instructions do not support revision write-back. Ask an instance \
         administrator to migrate this bundle to managed storage.",
        "INSTRUCTION_MANAGED_BUNDLE_REQUIRED",
        json!({}),
    )
}

/// The agent as it is once it is one's turn, and where its files are.
struct Work {
    agent: Agent,
    owner: Owner,
    place: Place,
    is_external: bool,
    _turn: tokio::sync::OwnedMutexGuard<()>,
}

impl Work {
    async fn begin(state: &AppState, actor: &Actor, id: &str) -> Result<Self, ApiError> {
        let agent = fetch_agent(&state.store, path_uuid(id)?).await?;
        actor.require_company(agent.company_id)?;
        let owner = owner_of(state, &agent);
        let turn = owner.turn().await;
        let agent = fetch_agent(&state.store, agent.id).await?;
        require_host_right(actor, &owner, &agent.adapter_config)?;
        let (at, config) = (owner.clone(), agent.adapter_config.clone());
        let place = blocking(move || Ok(Place::of(&at, &config).found(&at, &config)?)).await?;
        Ok(Self {
            is_external: place.is_external(&owner),
            agent,
            owner,
            place,
            _turn: turn,
        })
    }

    /// The folder of the agent's own files, made when it is not there.
    async fn folder(&self) -> Result<Folder, ApiError> {
        let owner = self.owner.clone();
        let root = match (&self.place.root, self.is_external) {
            (Some(root), true) => root.clone(),
            (None, true) => {
                return Err(ApiError::not_found(
                    "Agent instructions bundle is not configured",
                ));
            }
            (_, false) => owner.managed_root(),
        };
        blocking(move || Ok(owner.make(&root)?)).await
    }

    /// Give an agent without files its own ones, before one is added.
    async fn settle(&mut self, state: &AppState, actor: &Actor) -> Result<(), ApiError> {
        let (at, config) = (self.owner.clone(), self.agent.adapter_config.clone());
        let next = blocking(move || instructions::moved(&at, &config, &Move::default())).await?;
        self.save(state, actor, "instructions_bundle_file_put", next)
            .await
    }

    async fn save(
        &mut self,
        state: &AppState,
        actor: &Actor,
        source: &'static str,
        next: Value,
    ) -> Result<(), ApiError> {
        if next != self.agent.adapter_config {
            self.agent = save_place(state, actor, &self.owner, source, &self.agent, next).await?;
        }
        Ok(())
    }

    /// File a change of a file. A change that cannot be filed is undone.
    async fn note(
        &self,
        state: &AppState,
        actor: &Actor,
        saved: FileSaved<'_>,
    ) -> Result<(), ApiError> {
        let saved = FileSaved {
            company_id: self.owner.company_id,
            agent_id: self.owner.agent_id,
            ..saved
        };
        let by = writer_of(actor);
        Ok(state.store.note_file_saved(&saved, &by).await?)
    }

    async fn shown(&self, state: &AppState, path: &str) -> Result<Value, ApiError> {
        let (at, config) = (self.owner.clone(), self.agent.adapter_config.clone());
        let path = path.to_owned();
        let shown = blocking(move || instructions::file(&at, &config, &path)).await?;
        with_history(state, &self.owner, shown).await
    }
}

fn hash_of(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A version of a file that nobody filed, or that was filed as `saved`.
fn version(owner: &Owner, path: &str, hash: &str, size: u64, saved: Option<FileVersion>) -> Value {
    let mut shown = saved.map_or_else(
        || {
            json!({
                "companyId": owner.company_id, "agentId": owner.agent_id, "entryFile": path,
                "contentHash": hash, "parentRevisionId": null, "baseRevisionId": null,
                "restoredFromRevisionId": null, "source": "api", "actorAgentId": null,
                "actorUserId": null, "responsibleUserId": null, "sourceRunId": null,
                "createdAt": "1970-01-01T00:00:00.000Z",
            })
        },
        |saved| saved.shown,
    );
    shown["id"] = json!(token(hash));
    shown["byteLength"] = json!(size);
    shown
}

/// A file with when it was saved, and the entry file with its version. Files
/// of the host have no history.
pub(crate) async fn with_history(
    state: &AppState,
    owner: &Owner,
    mut shown: Value,
) -> Result<Value, ApiError> {
    let (Some(path), Some(hash)) = (shown["path"].as_str(), shown["contentHash"].as_str()) else {
        return Ok(shown);
    };
    let agent = fetch_agent(&state.store, owner.agent_id).await?;
    if instructions::reads_host(owner, &agent.adapter_config) {
        return Ok(shown);
    }
    let (path, hash) = (path.to_owned(), hash.to_owned());
    let store = &state.store;
    let saved = store
        .last_save_of(owner.company_id, owner.agent_id, &path, &hash)
        .await?;
    if let Some(saved) = &saved {
        let at = saved.shown["createdAt"].clone();
        if saved.created {
            shown["createdAt"] = at;
            if let Some(shown) = shown.as_object_mut() {
                shown.remove("updatedAt");
            }
        } else {
            shown["updatedAt"] = at;
        }
    }
    if shown["isEntryFile"] == true {
        let size = shown["size"].as_u64().unwrap_or_default();
        shown["revision"] = version(owner, &path, &hash, size, saved);
    }
    Ok(shown)
}

/// The entry file with what saving it did.
fn with_receipt(mut shown: Value, changed: bool) -> Value {
    shown["receipt"] = json!({
        "revision": shown["revision"], "content": shown["content"], "changed": changed,
        "materialization": "current",
    });
    shown
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PutBody {
    path: String,
    rename_to: Option<String>,
    content: String,
    // Null is a file that is not there; missing is not having looked.
    #[serde(default, deserialize_with = "said")]
    base_revision_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    base_hash: Option<Option<String>>,
    #[serde(default)]
    clear_legacy_prompt_template: bool,
}

pub(crate) async fn put_file(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    to_the_end(do_put_file(State(state), actor, Path(id), Json(body))).await
}

async fn do_put_file(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let body: PutBody = parsed(body)?;
    require_text(&body.content)?;
    let work = Work::begin(&state, &actor, &id).await?;
    if let Some(to) = body.rename_to.clone() {
        return rename(&state, &actor, work, body, &to).await;
    }
    if body.path == LEGACY_PROMPT {
        return save_prompt(&state, &actor, work, &body.content).await;
    }
    let path = file_path(&body.path)?.to_owned();
    let is_entry = path == work.place.entry;
    if work.is_external {
        return put_on_host(&state, &actor, work, &path, &body).await;
    }
    own_path(&path)?;
    require_writer(&state, &actor, &work.owner, is_entry).await?;
    if body.clear_legacy_prompt_template {
        // That changes the settings, not only a file.
        require_writer(&state, &actor, &work.owner, false).await?;
    }
    let mut work = work;
    if work.place.mode.is_none() && !is_entry {
        work.settle(&state, &actor).await?;
    }
    let folder = work.folder().await?;
    let (before, folder) = look(folder, &path).await?;
    let hash = hash_of(&body.content);
    let changed = before.hash.as_deref() != Some(hash.as_str());
    if changed {
        if is_entry {
            require_base(&state, &work.owner, &path, &body, &before).await?;
        } else {
            let base = body.base_hash.as_ref().ok_or_else(|| {
                ApiError::validation("Read the file and supply baseHash (null for a new file)")
            })?;
            require_same(&path, base.as_deref(), &before, "saving")?;
        }
        let size = body.content.len() as u64;
        let (before, folder) = store_file(folder, &path, body.content.clone(), before).await?;
        let saved = FileSaved {
            path: &path,
            hash: Some(&hash),
            size,
            created: before.hash.is_none(),
            source: source_of(&actor),
            ..FileSaved::default()
        };
        if let Err(err) = work.note(&state, &actor, saved).await {
            undo(folder, vec![(path, before)]).await;
            return Err(err);
        }
    }
    let mut next = work.agent.adapter_config.clone();
    if is_entry && !instructions::is_said(&next) {
        next = instructions::placed(&next, Mode::Managed, &work.owner.managed_root(), &path);
    }
    if body.clear_legacy_prompt_template {
        next = instructions::without_prompt(&next);
    }
    work.save(&state, &actor, "instructions_bundle_file_put", next)
        .await?;
    let shown = work.shown(&state, &path).await?;
    Ok(Json(if is_entry {
        with_receipt(shown, changed)
    } else {
        shown
    }))
}

fn source_of(actor: &Actor) -> &'static str {
    if actor.is_board() { "board" } else { "api" }
}

async fn look(folder: Folder, path: &str) -> Result<(Before, Folder), ApiError> {
    let path = path.to_owned();
    blocking(move || Ok((Before::read(&folder, &path)?, folder))).await
}

async fn store_file(
    folder: Folder,
    path: &str,
    content: String,
    before: Before,
) -> Result<(Before, Folder), ApiError> {
    let path = path.to_owned();
    blocking(move || {
        put(&folder, &path, content.as_bytes(), &before)?;
        Ok((before, folder))
    })
    .await
}

/// Put files back as they were, when a change of them cannot be finished.
async fn undo(folder: Folder, files: Vec<(String, Before)>) {
    let undone = blocking(move || {
        for (path, before) in files {
            before.put_back(&folder, &path)?;
        }
        Ok(())
    });
    if let Err(err) = undone.await {
        tracing::error!(%err, "a change of an agent's files that failed was not undone");
    }
}

fn require_same(
    path: &str,
    base: Option<&str>,
    before: &Before,
    doing: &str,
) -> Result<(), ApiError> {
    if base == before.hash.as_deref() {
        return Ok(());
    }
    Err(told(
        StatusCode::CONFLICT,
        &format!("This file changed since it was read. Reload before {doing}."),
        "AGENT_FILE_CONFLICT",
        json!({ "path": path, "currentHash": before.hash }),
    ))
}

/// Whoever saves the entry file has to have seen the one there is. They name
/// it by its hash, its mark, or the id of the version in the history.
async fn require_base(
    state: &AppState,
    owner: &Owner,
    path: &str,
    body: &PutBody,
    before: &Before,
) -> Result<(), ApiError> {
    let base = match (&body.base_hash, &body.base_revision_id) {
        (Some(hash), _) => hash.as_deref().map(token),
        (None, Some(id)) => id.clone(),
        (None, None) => {
            return Err(told(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Read the entry and supply baseRevisionId (null for a new entry)",
                "INSTRUCTION_BASE_REQUIRED",
                json!({}),
            ));
        }
    };
    let current = before.hash.as_deref().map(token);
    if base == current {
        return Ok(());
    }
    if let (Some(id), Some(hash)) = (&base, &before.hash) {
        let named = state
            .store
            .file_version(owner.company_id, owner.agent_id, path, id)
            .await?;
        if named.is_some_and(|named| named.hash == *hash) {
            return Ok(());
        }
    }
    Err(told(
        StatusCode::CONFLICT,
        "Instructions changed since the base revision. Read the current entry before saving.",
        "INSTRUCTION_REVISION_CONFLICT",
        json!({ "baseRevisionId": base, "currentRevisionId": current }),
    ))
}

/// The text from before instructions were files is one of the settings.
async fn save_prompt(state: &AppState, actor: &Actor, mut work: Work, content: &str) -> Answer {
    actor.require_board()?;
    require_writer(state, actor, &work.owner, false).await?;
    let mut next = work.agent.adapter_config.clone();
    next[instructions::PROMPT] = json!(content);
    work.save(state, actor, "instructions_bundle_file_put", next)
        .await?;
    Ok(Json(work.shown(state, LEGACY_PROMPT).await?))
}

/// An administrator changes a file of the host beside the entry file.
async fn put_on_host(
    state: &AppState,
    actor: &Actor,
    work: Work,
    path: &str,
    body: &PutBody,
) -> Answer {
    actor.require_instance_admin()?;
    if path == work.place.entry {
        return Err(needs_managed());
    }
    let folder = work.folder().await?;
    let (before, folder) = look(folder, path).await?;
    // One who looked is held to it. The original does not ask here.
    if let Some(base) = &body.base_hash {
        require_same(path, base.as_deref(), &before, "saving")?;
    }
    let created = before.hash.is_none();
    store_file(folder, path, body.content.clone(), before).await?;
    let mut shown = work.shown(state, path).await?;
    if created {
        shown["createdAt"] = shown["updatedAt"].take();
    }
    let details = json!({
        "path": path, "contentHash": shown["contentHash"], "created": created,
        "size": shown["size"],
    });
    let on = ("agent", work.owner.agent_id);
    let action = "agent.instructions_file_updated";
    note_change(state, actor, work.owner.company_id, action, on, &details).await;
    Ok(Json(shown))
}

async fn rename(
    state: &AppState,
    actor: &Actor,
    mut work: Work,
    body: PutBody,
    to: &str,
) -> Answer {
    if work.is_external {
        return Err(needs_managed());
    }
    let (from, to) = (own_path(&body.path)?.to_owned(), own_path(to)?.to_owned());
    require_writer(state, actor, &work.owner, false).await?;
    if from == to {
        return Err(ApiError::validation("Choose a different file name"));
    }
    let base = body.base_hash.ok_or_else(|| {
        ApiError::validation("Read the file and supply baseHash before renaming it")
    })?;
    let folder = work.folder().await?;
    let (before, folder) = look(folder, &from).await?;
    let is_entry = from == work.place.entry;
    if before.hash.is_none() && !is_entry {
        return Err(ApiError::not_found("Instructions file not found"));
    }
    require_same(&from, base.as_deref(), &before, "renaming")?;
    if before.size > MAX_TEXT_BYTES {
        return Err(ApiError::validation(
            "This file is too large to rename in the editor",
        ));
    }
    let (hash, size) = (hash_of(&body.content), body.content.len() as u64);
    let (source, target, content) = (from.clone(), to.clone(), body.content);
    let (before, folder) = blocking(move || {
        if is_taken(&folder, &target)? {
            return Err(ApiError::conflict("A file with this name already exists"));
        }
        put(&folder, &target, content.as_bytes(), &Before::default())?;
        if let Err(err) = folder.remove(&source) {
            folder.remove(&target)?;
            return Err(err.into());
        }
        Ok((before, folder))
    })
    .await?;
    if is_entry {
        let root = work.owner.managed_root();
        let config = &work.agent.adapter_config;
        let next = instructions::placed(config, Mode::Managed, &root, &to);
        if let Err(err) = work.save(state, actor, "instructions_rename", next).await {
            undo(folder, vec![(from, before), (to, Before::default())]).await;
            return Err(err);
        }
    }
    // Both names have their part of it in the history.
    let gone = FileSaved {
        path: &from,
        renamed_to: Some(&to),
        source: source_of(actor),
        ..FileSaved::default()
    };
    let new = FileSaved {
        path: &to,
        hash: Some(&hash),
        size,
        created: true,
        renamed_from: Some(&from),
        source: source_of(actor),
        ..FileSaved::default()
    };
    for saved in [gone, new] {
        if let Err(err) = work.note(state, actor, saved).await {
            tracing::error!(%err, "a renamed file is missing in the feed");
        }
    }
    Ok(Json(work.shown(state, &to).await?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeleteQuery {
    path: Option<String>,
    base_hash: Option<String>,
}

pub(crate) async fn delete_file(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<DeleteQuery>,
) -> Answer {
    to_the_end(do_delete_file(State(state), actor, Path(id), Query(query))).await
}

async fn do_delete_file(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<DeleteQuery>,
) -> Answer {
    let path = query.path.unwrap_or_default();
    if path.trim().is_empty() {
        return Err(ApiError::validation("Query parameter 'path' is required"));
    }
    let work = Work::begin(&state, &actor, &id).await?;
    if work.is_external {
        actor.require_instance_admin()?;
        file_path(&path)?;
    } else {
        own_path(&path)?;
        require_writer(&state, &actor, &work.owner, false).await?;
    }
    if path == work.place.entry {
        return Err(ApiError::validation("Cannot delete the bundle entry file"));
    }
    if work.place.root.is_none() {
        return Err(ApiError::not_found(
            "Agent instructions bundle is not configured",
        ));
    }
    let folder = work.folder().await?;
    let (before, folder) = look(folder, &path).await?;
    match (&query.base_hash, work.is_external) {
        (Some(base), _) => require_same(&path, Some(base), &before, "deleting")?,
        (None, true) => {}
        (None, false) => {
            return Err(ApiError::validation(
                "Read the file and supply baseHash before deleting it",
            ));
        }
    }
    let name = path.clone();
    let folder = blocking(move || {
        folder.remove(&name)?;
        Ok(folder)
    })
    .await?;
    if work.is_external {
        let (on, details) = (("agent", work.owner.agent_id), json!({ "path": path }));
        let action = "agent.instructions_file_deleted";
        note_change(&state, &actor, work.owner.company_id, action, on, &details).await;
    } else {
        let gone = FileSaved {
            path: &path,
            source: source_of(&actor),
            ..FileSaved::default()
        };
        if let Err(err) = work.note(&state, &actor, gone).await {
            undo(folder, vec![(path, before)]).await;
            return Err(err);
        }
    }
    let (owner, config) = (work.owner.clone(), work.agent.adapter_config.clone());
    let shown = blocking(move || instructions::bundle(&owner, &config)).await?;
    Ok(Json(shown))
}

#[derive(Debug, Deserialize)]
pub(crate) struct VersionsQuery {
    path: Option<String>,
    cursor: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

/// The file that somebody asks the history of: the entry file, unless they
/// name one.
async fn history_of(
    state: &AppState,
    actor: &Actor,
    id: &str,
    path: Option<String>,
) -> Result<(Owner, Value, String), ApiError> {
    let (agent, owner) = readable(state, actor, id).await?;
    if instructions::reads_host(&owner, &agent.adapter_config) {
        return Err(needs_managed());
    }
    let config = agent.adapter_config;
    let path = match path {
        Some(path) => file_path(&path)?.to_owned(),
        None => {
            let (at, config) = (owner.clone(), config.clone());
            let place = blocking(move || Ok(Place::of(&at, &config).found(&at, &config)?));
            place.await?.entry
        }
    };
    Ok((owner, config, path))
}

pub(crate) async fn list_versions(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<VersionsQuery>,
) -> Answer {
    let (owner, _, path) = history_of(&state, &actor, &id, query.path).await?;
    let cursor = query.cursor.as_deref().filter(|cursor| !cursor.is_empty());
    if cursor.is_some_and(|cursor| Uuid::parse_str(cursor).is_err()) {
        return Err(ApiError::validation("Invalid history cursor"));
    }
    let (company, agent) = (owner.company_id, owner.agent_id);
    let all = state
        .store
        .file_versions(company, agent, &path, cursor, VERSIONS_SHOWN + 1)
        .await?;
    let mut all = all.ok_or_else(|| ApiError::not_found("Instruction revision not found"))?;
    let has_more = all.len() as i64 > VERSIONS_SHOWN;
    all.truncate(VERSIONS_SHOWN as usize);
    let next = all.last().filter(|_| has_more).map(|last| last.id.clone());
    let all: Vec<Value> = all.into_iter().map(|one| one.shown).collect();
    Ok(Json(json!({ "revisions": all, "nextCursor": next })))
}

/// A version with its content, which is there while the file still has it.
async fn version_of(
    state: &AppState,
    owner: &Owner,
    config: &Value,
    path: &str,
    id: &str,
) -> Result<Value, ApiError> {
    if Uuid::parse_str(id).is_err() {
        return Err(ApiError::validation("Invalid instruction revision id"));
    }
    let (at, config, name) = (owner.clone(), config.clone(), path.to_owned());
    let now = blocking(move || match instructions::file(&at, &config, &name) {
        Err(ApiError::NotFound(_)) => Ok(None),
        now => now.map(Some),
    });
    let now = now.await?;
    let (company, agent) = (owner.company_id, owner.agent_id);
    let hash = now.as_ref().and_then(|now| now["contentHash"].as_str());
    if let (Some(now), Some(hash)) = (&now, hash)
        && token(hash) == id
    {
        let saved = state.store.last_save_of(company, agent, path, hash).await?;
        let size = now["size"].as_u64().unwrap_or_default();
        return Ok(json!({
            "revision": version(owner, path, hash, size, saved), "content": now["content"],
        }));
    }
    let saved = state.store.file_version(company, agent, path, id).await?;
    let saved = saved.ok_or_else(|| ApiError::not_found("Instruction revision not found"))?;
    match (&now, hash) {
        (Some(now), Some(hash)) if hash == saved.hash => {
            Ok(json!({ "revision": saved.shown, "content": now["content"] }))
        }
        _ => Err(told(
            StatusCode::NOT_FOUND,
            "This save is in the history, but its content is no longer kept. Only the current \
             content can be read.",
            "INSTRUCTION_REVISION_CONTENT_NOT_RETAINED",
            json!({ "revisionId": id }),
        )),
    }
}

pub(crate) async fn read_version(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, revision)): Path<(String, String)>,
    Query(query): Query<VersionsQuery>,
) -> Answer {
    let (owner, config, path) = history_of(&state, &actor, &id, query.path).await?;
    Ok(Json(
        version_of(&state, &owner, &config, &path, &revision).await?,
    ))
}

pub(crate) async fn compare(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<VersionsQuery>,
) -> Answer {
    let (owner, config, path) = history_of(&state, &actor, &id, query.path).await?;
    let (Some(from), Some(to)) = (query.from, query.to) else {
        return Err(ApiError::validation(
            "Provide valid from and to revision ids",
        ));
    };
    let from = version_of(&state, &owner, &config, &path, &from).await?;
    let to = version_of(&state, &owner, &config, &path, &to).await?;
    let content = |of: &Value| of["content"].as_str().unwrap_or_default().to_owned();
    let mut found = difference(&content(&from), &content(&to));
    found["from"] = from;
    found["to"] = to;
    Ok(Json(found))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestoreBody {
    path: String,
    revision_id: String,
    base_revision_id: String,
}

/// Go back to a version. As only the content there is can be read, there is
/// nothing to change: this says so, or that the content is gone.
pub(crate) async fn restore(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    to_the_end(do_restore(State(state), actor, Path(id), Json(body))).await
}

async fn do_restore(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let body: RestoreBody = parsed(body)?;
    if Uuid::parse_str(&body.base_revision_id).is_err() {
        return Err(ApiError::validation("Invalid instruction revision id"));
    }
    let work = Work::begin(&state, &actor, &id).await?;
    if work.is_external {
        return Err(needs_managed());
    }
    require_writer(&state, &actor, &work.owner, true).await?;
    if body.path != work.place.entry {
        return Err(told(
            StatusCode::CONFLICT,
            "Configured instruction entry changed; read the current entry and retry",
            "INSTRUCTION_ENTRY_CHANGED",
            json!({ "entryFile": work.place.entry }),
        ));
    }
    let config = &work.agent.adapter_config;
    version_of(&state, &work.owner, config, &body.path, &body.revision_id).await?;
    let shown = work.shown(&state, &body.path).await?;
    Ok(Json(with_receipt(shown, false)))
}

#[cfg(test)]
mod tests {
    use paperclip_domain::{AdapterType, AgentRole};

    use super::*;
    use crate::auth::BoardSource;

    struct World {
        state: AppState,
        company: Uuid,
        ann: Actor,
        ann_id: Uuid,
        viewer: Actor,
        admin: Actor,
        agent: Uuid,
        home: std::path::PathBuf,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn status(answer: &Answer) -> u16 {
        match answer {
            Ok(_) => 200,
            Err(err) => err.status().as_u16(),
        }
    }

    fn code(answer: Answer) -> String {
        match answer {
            Err(ApiError::Detailed { code, .. }) => code,
            other => format!("{other:?}"),
        }
    }

    impl World {
        async fn new() -> Self {
            let home = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("paperclip-p16-{}", Uuid::new_v4()));
            let config = crate::config::Config::from_getter(|key| match key {
                "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
                _ => None,
            });
            let store = paperclip_db::Store::connect_memory().await.unwrap();
            let state = AppState::new(store, config.unwrap());
            let store = &state.store;
            let company = store.create_company("Company", "FIL").await.unwrap().id;
            let mut people = Vec::new();
            for (name, role) in [("ann", "operator"), ("vic", "viewer")] {
                let mail = format!("{name}@example.test");
                let user = store.create_user(name, &mail, None).await.unwrap().id;
                store
                    .ensure_membership(company, "user", &user.to_string(), Some(role))
                    .await
                    .unwrap();
                people.push(user);
            }
            let person = |user_id, instance_admin| Actor::Board {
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
            let config = json!({ "promptTemplate": "Old." });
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
                ann: person(people[0], false),
                ann_id: people[0],
                viewer: person(people[1], false),
                admin: person(people[0], true),
                agent: agent.id,
                company,
                home,
                state,
            }
        }

        fn working(&self, agent: Uuid, person: &str) -> Actor {
            Actor::Agent {
                agent_id: agent,
                company_id: self.company,
                responsible_user_id: person.to_owned(),
                run_id: None,
                relayed_human_user_id: None,
            }
        }

        async fn put(&self, actor: &Actor, body: Value) -> Answer {
            let id = Path(self.agent.to_string());
            put_file(State(self.state.clone()), actor.clone(), id, Json(body)).await
        }

        async fn delete(&self, path: &str, base: Option<&str>) -> Answer {
            let query = DeleteQuery {
                path: Some(path.to_owned()),
                base_hash: base.map(str::to_owned),
            };
            let id = Path(self.agent.to_string());
            delete_file(
                State(self.state.clone()),
                self.ann.clone(),
                id,
                Query(query),
            )
            .await
        }

        fn asked(path: &str) -> VersionsQuery {
            VersionsQuery {
                path: Some(path.to_owned()),
                cursor: None,
                from: None,
                to: None,
            }
        }

        async fn versions(&self, query: VersionsQuery) -> Value {
            let id = Path(self.agent.to_string());
            let all = list_versions(
                State(self.state.clone()),
                self.ann.clone(),
                id,
                Query(query),
            );
            all.await.unwrap().0
        }

        async fn version(&self, id: &str) -> Answer {
            let ids = Path((self.agent.to_string(), id.to_owned()));
            let query = Query(Self::asked("AGENTS.md"));
            read_version(State(self.state.clone()), self.viewer.clone(), ids, query).await
        }

        async fn config(&self) -> Value {
            let agent = fetch_agent(&self.state.store, self.agent).await.unwrap();
            agent.adapter_config
        }

        fn at(&self, path: &str) -> std::path::PathBuf {
            Owner::new(&self.home, self.company, self.agent)
                .managed_root()
                .join(path)
        }
    }

    fn entry(content: &str, base: &Value) -> Value {
        json!({ "path": "AGENTS.md", "content": content, "baseRevisionId": base })
    }

    #[tokio::test]
    async fn who_saves_the_entry_file_has_seen_the_one_there_is() {
        let w = World::new().await;
        let blind = json!({ "path": "AGENTS.md", "content": "One" });
        assert_eq!(
            code(w.put(&w.ann, blind).await),
            "INSTRUCTION_BASE_REQUIRED"
        );
        let none = Value::Null;
        let first = w.put(&w.ann, entry("One", &none)).await.unwrap().0;
        assert_eq!(first["receipt"]["changed"], true);
        assert_eq!(first["revision"]["actorUserId"], json!(w.ann_id));
        assert_eq!(first["revision"]["source"], "board");
        assert!(first.get("createdAt").is_some() && first.get("updatedAt").is_none());
        // The settings say where it is from now on.
        assert_eq!(w.config().await["instructionsBundleMode"], "managed");
        let one = first["revision"]["id"].clone();

        let late = w.put(&w.ann, entry("Two", &none)).await;
        assert_eq!(code(late), "INSTRUCTION_REVISION_CONFLICT");
        let second = w.put(&w.ann, entry("Two", &one)).await.unwrap().0;
        assert!(second.get("createdAt").is_none());
        let stale = w.put(&w.ann, entry("Three", &one)).await;
        assert_eq!(code(stale), "INSTRUCTION_REVISION_CONFLICT");
        assert_eq!(std::fs::read(w.at("AGENTS.md")).unwrap(), b"Two");
        // The same content again is no change, whatever it is based on.
        let again = w.put(&w.ann, entry("Two", &one)).await.unwrap().0;
        assert_eq!(again["receipt"]["changed"], false);

        let all = w.versions(World::asked("AGENTS.md")).await;
        let all = all["revisions"].as_array().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["contentHash"], second["contentHash"]);
        // The id in the history names the content as well as its mark does.
        let third = w.put(&w.ann, entry("Three", &all[0]["id"])).await;
        assert_eq!(status(&third), 200);
        // What a version held is there while the file still has it.
        let gone = w.version(all[0]["id"].as_str().unwrap()).await;
        assert_eq!(code(gone), "INSTRUCTION_REVISION_CONTENT_NOT_RETAINED");
        let all = w.versions(World::asked("AGENTS.md")).await;
        let newest = all["revisions"][0]["id"].as_str().unwrap();
        assert_eq!(w.version(newest).await.unwrap().0["content"], "Three");
        assert_eq!(status(&w.version("x").await), 422);
        assert_eq!(status(&w.version(&Uuid::new_v4().to_string()).await), 404);
    }

    #[tokio::test]
    async fn an_agent_writes_only_what_whom_it_works_for_may() {
        let w = World::new().await;
        let Actor::Board { user_id: vic, .. } = &w.viewer else {
            unreachable!()
        };
        let ann = w.ann_id.to_string();
        let body = entry("Mine", &Value::Null);
        assert_eq!(status(&w.put(&w.viewer, body.clone()).await), 403);
        let for_viewer = w.working(w.agent, &vic.to_string());
        assert_eq!(status(&w.put(&for_viewer, body.clone()).await), 403);
        let for_nobody = w.working(w.agent, "somebody");
        assert_eq!(status(&w.put(&for_nobody, body.clone()).await), 403);
        let own = w.working(w.agent, &ann);
        let saved = w.put(&own, body.clone()).await.unwrap().0;
        assert_eq!(saved["revision"]["actorAgentId"], json!(w.agent));
        assert_eq!(saved["revision"]["responsibleUserId"], json!(ann));

        // Its other files, and another agent's, take the right by name.
        let other = json!({ "path": "b.md", "content": "b", "baseHash": null });
        assert_eq!(status(&w.put(&own, other.clone()).await), 403);
        let kind = AdapterType::new("claude_local").unwrap();
        let store = &w.state.store;
        let bob = store
            .create_agent(
                w.company,
                "Bob",
                AgentRole::General,
                &kind,
                &json!({}),
                None,
                false,
            )
            .await
            .unwrap();
        let bob_at_work = w.working(bob.id, &ann);
        let theirs = entry("Bob's", &saved["revision"]["id"]);
        assert_eq!(status(&w.put(&bob_at_work, theirs.clone()).await), 403);
        let grants = [(CONFIGURE.to_owned(), None)];
        store
            .set_principal_grants(w.company, "agent", &bob.id.to_string(), &grants, None)
            .await
            .unwrap();
        assert_eq!(status(&w.put(&bob_at_work, theirs).await), 200);
        assert_eq!(status(&w.put(&bob_at_work, other).await), 200);
        // Work of low trust changes nothing.
        sqlx::query("UPDATE agents SET permissions = '{\"trustPreset\":\"low_trust_review\"}'")
            .execute(store.pool())
            .await
            .unwrap();
        let now = w.put(&own, entry("Low", &Value::Null)).await;
        assert_eq!(status(&now), 403);
    }

    #[tokio::test]
    async fn other_files_are_saved_renamed_and_removed() {
        let w = World::new().await;
        let new = json!({ "path": "docs/a.md", "content": "a", "baseHash": null });
        let saved = w.put(&w.ann, new.clone()).await.unwrap().0;
        assert_eq!(
            (&saved["content"], &saved["isEntryFile"]),
            (&json!("a"), &json!(false))
        );
        // The first file came with an entry file from the text there was.
        assert_eq!(std::fs::read(w.at("AGENTS.md")).unwrap(), b"Old.");
        let hash = saved["contentHash"].as_str().unwrap().to_owned();
        let mut change = new;
        change["content"] = json!("b");
        assert_eq!(
            code(w.put(&w.ann, change.clone()).await),
            "AGENT_FILE_CONFLICT"
        );
        change.as_object_mut().unwrap().remove("baseHash");
        assert_eq!(status(&w.put(&w.ann, change).await), 422);

        let renamed = |to: &str, base: &str| json!({ "path": "docs/a.md", "renameTo": to, "content": "a2", "baseHash": base });
        for (to, base, expected) in [
            ("docs/a.md", hash.as_str(), 422),
            ("agents.MD", &hash, 409),
            ("docs", &hash, 409),
            ("../a.md", &hash, 422),
            ("promptTemplate.legacy.md", &hash, 422),
            ("c.md", "0", 409),
            ("c.md", &hash, 200),
        ] {
            let answer = w.put(&w.ann, renamed(to, base)).await;
            assert_eq!(status(&answer), expected, "{to} {base}");
        }
        assert!(!w.at("docs/a.md").exists());
        let hash = hash_of("a2");
        assert_eq!(status(&w.delete("c.md", None).await), 422);
        assert_eq!(status(&w.delete("c.md", Some("0")).await), 409);
        let entry_hash = hash_of("Old.");
        assert_eq!(status(&w.delete("AGENTS.md", Some(&entry_hash)).await), 422);
        let left = w.delete("c.md", Some(&hash)).await.unwrap().0;
        assert_eq!(
            left["files"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|one| one["virtual"] == false)
                .count(),
            1
        );
        // A renamed entry file is the one from then on.
        let body = json!({
            "path": "AGENTS.md", "renameTo": "GUIDE.md", "content": "New.", "baseHash": entry_hash,
        });
        let guide = w.put(&w.ann, body).await.unwrap().0;
        assert_eq!(guide["isEntryFile"], true);
        assert_eq!(w.config().await["instructionsEntryFile"], "GUIDE.md");
        assert!(!w.at("AGENTS.md").exists());
    }

    #[tokio::test]
    async fn a_link_an_agent_left_is_not_written_through() {
        let w = World::new().await;
        let saved = w.put(&w.ann, entry("One", &Value::Null)).await.unwrap().0;
        let key = w.home.join("key");
        std::fs::write(&key, "secret").unwrap();
        std::fs::remove_file(w.at("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink(&key, w.at("AGENTS.md")).unwrap();
        for base in [&saved["revision"]["id"], &Value::Null] {
            let refused = w.put(&w.ann, entry("Two", base)).await;
            assert_eq!(code(refused), "INSTRUCTION_PATH_INVALID");
        }
        assert_eq!(std::fs::read(&key).unwrap(), b"secret");
    }

    #[tokio::test]
    async fn the_history_comes_in_pages_and_versions_compare() {
        let w = World::new().await;
        let mut base = Value::Null;
        for nth in 0..VERSIONS_SHOWN + 2 {
            let text = format!("Version {nth}.");
            let saved = w.put(&w.ann, entry(&text, &base)).await.unwrap().0;
            base = saved["revision"]["id"].clone();
        }
        let page = w.versions(World::asked("AGENTS.md")).await;
        assert_eq!(page["revisions"].as_array().unwrap().len(), 50);
        let mut next = World::asked("AGENTS.md");
        next.cursor = page["nextCursor"].as_str().map(str::to_owned);
        let rest = w.versions(next).await;
        assert_eq!(rest["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(rest["nextCursor"], Value::Null);
        assert_eq!(rest["revisions"][1]["byteLength"], 10);

        let mut query = World::asked("AGENTS.md");
        query.from = base.as_str().map(str::to_owned);
        query.to = page["revisions"][0]["id"].as_str().map(str::to_owned);
        let id = Path(w.agent.to_string());
        let same = compare(State(w.state.clone()), w.ann.clone(), id, Query(query)).await;
        let same = same.unwrap().0;
        assert_eq!(
            (&same["prefix"], &same["removed"]),
            (&json!("Version 51."), &json!(""))
        );

        let back = |revision: &Value, path: &str| {
            let body = json!({ "path": path, "revisionId": revision, "baseRevisionId": base });
            let id = Path(w.agent.to_string());
            restore(State(w.state.clone()), w.ann.clone(), id, Json(body))
        };
        let now = back(&page["revisions"][0]["id"], "AGENTS.md")
            .await
            .unwrap()
            .0;
        assert_eq!(now["receipt"]["changed"], false);
        let older = back(&page["revisions"][1]["id"], "AGENTS.md").await;
        assert_eq!(code(older), "INSTRUCTION_REVISION_CONTENT_NOT_RETAINED");
        let other = back(&page["revisions"][0]["id"], "B.md").await;
        assert_eq!(code(other), "INSTRUCTION_ENTRY_CHANGED");
    }

    #[tokio::test]
    async fn files_of_the_host_are_changed_by_administrators_without_history() {
        let w = World::new().await;
        let work = w.home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("A.md"), "Host").unwrap();
        let config = json!({ "instructionsFilePath": work.join("A.md").to_str() });
        sqlx::query("UPDATE agents SET adapter_config = ?")
            .bind(config.to_string())
            .execute(w.state.store.pool())
            .await
            .unwrap();
        let body = json!({ "path": "b.md", "content": "b" });
        assert_eq!(status(&w.put(&w.ann, body.clone()).await), 403);
        assert_eq!(status(&w.delete("b.md", None).await), 403);
        let saved = w.put(&w.admin, body).await.unwrap().0;
        assert!(saved["createdAt"].is_string() && saved.get("revision").is_none());
        let mut entry = entry("Mine", &Value::Null);
        entry["path"] = json!("A.md");
        let refused = w.put(&w.admin, entry).await;
        assert_eq!(code(refused), "INSTRUCTION_MANAGED_BUNDLE_REQUIRED");
        assert_eq!(std::fs::read(work.join("A.md")).unwrap(), b"Host");
    }

    #[tokio::test]
    async fn a_large_text_and_unknown_fields_are_refused() {
        let w = World::new().await;
        let large = "x".repeat(MAX_TEXT_BYTES as usize + 1);
        let refused = w.put(&w.ann, entry(&large, &Value::Null)).await;
        assert_eq!(code(refused), "INSTRUCTION_CONTENT_INVALID");
        let mut more = entry("x", &Value::Null);
        more["mode"] = json!("external");
        assert_eq!(status(&w.put(&w.ann, more).await), 422);
        assert!(!w.at("AGENTS.md").exists());
    }

    async fn hired(w: &World, body: Value) -> Answer {
        let company = Path(w.company.to_string());
        let state = State(w.state.clone());
        crate::routes_core::create_agent(state, w.admin.clone(), company, Json(body))
            .await
            .map(|(_, agent)| agent)
    }

    #[tokio::test]
    async fn a_new_agent_has_its_first_files() {
        let w = World::new().await;
        let new = |more: Value| {
            let mut body = json!({ "name": "Bob", "adapterType": "codex_local" });
            for (key, value) in more.as_object().unwrap() {
                body[key] = value.clone();
            }
            body
        };
        let written = |agent: &Value| {
            let path = agent["adapterConfig"]["instructionsFilePath"].as_str();
            let path = path.unwrap().to_owned();
            assert!(path.starts_with(w.home.to_str().unwrap()), "{path}");
            assert!(path.contains(agent["id"].as_str().unwrap()), "{path}");
            std::fs::read_to_string(path).unwrap()
        };
        let plain = hired(&w, new(json!({}))).await.unwrap().0;
        assert!(written(&plain).starts_with("You are an agent"));
        assert_eq!(plain["adapterConfig"]["instructionsBundleMode"], "managed");
        let ceo = hired(&w, new(json!({ "role": "ceo" }))).await.unwrap().0;
        assert!(written(&ceo).starts_with("You are the CEO"));
        let first = new(json!({ "onboardingFirstAgent": true }));
        let first = hired(&w, first).await.unwrap().0;
        assert!(written(&first).starts_with("You are Bob, chief of staff for Company."));
        // And the skills that these speak of.
        let skills = |agent: &Value| {
            let skills = &agent["adapterConfig"]["paperclipSkillSync"]["desiredSkills"];
            skills.as_array().map_or(0, Vec::len)
        };
        assert_eq!([&plain, &ceo, &first].map(skills), [0, 5, 6]);
        let given = json!({ "files": { "G.md": "Go.", "b.md": "b" }, "entryFile": "G.md" });
        let given = new(json!({ "instructionsBundle": given }));
        let given = hired(&w, given).await.unwrap().0;
        assert_eq!(written(&given), "Go.");

        let old = new(json!({ "adapterConfig": { "promptTemplate": "Old." } }));
        assert_eq!(status(&hired(&w, old).await), 422);
        // What starts something else has no such files.
        let other = new(json!({ "adapterType": "process" }));
        let other = hired(&w, other).await.unwrap().0;
        assert_eq!(other["adapterConfig"].get("instructionsFilePath"), None);

        // Files of an agent that is not made do not stay.
        let agents = w.home.join("companies").join(w.company.to_string());
        let agents = agents.join("agents");
        let count = || {
            let folders = std::fs::read_dir(&agents).unwrap();
            let entry = |folder: std::io::Result<std::fs::DirEntry>| {
                folder.unwrap().path().join("instructions/AGENTS.md")
            };
            folders.map(entry).filter(|path| path.exists()).count()
        };
        let before = count();
        let refused = new(json!({ "budgetMonthlyCents": -1 }));
        assert_eq!(status(&hired(&w, refused).await), 409);
        assert_eq!(count(), before);
    }

    #[tokio::test]
    async fn a_person_settles_what_a_run_wrote() {
        use crate::routes_agent_file_candidates::{list, resolve};
        use paperclip_db::agent_file_copies::{CopyEnd, CopyState};

        let w = World::new().await;
        let store = &w.state.store;
        let none = json!({});
        crate::services::heartbeat::wake(
            store, w.company, w.agent, None, "test", &none, None, None, None,
        )
        .await
        .unwrap();
        let run = store.claim_next_run(w.agent).await.unwrap().unwrap().id;
        let first = w.put(&w.ann, entry("Ann's", &Value::Null)).await.unwrap().0;
        store
            .begin_file_copy(run, w.company, w.agent, "AGENTS.md")
            .await
            .unwrap();
        let copy = store.file_copy(run).await.unwrap().unwrap();
        let end = CopyEnd {
            state: CopyState::Conflict,
            candidate: Some(("The run's".to_owned(), hash_of("The run's"))),
            error: Some(("INSTRUCTION_REVISION_CONFLICT", "Changed".to_owned())),
        };
        assert!(store.end_file_copy(&copy, &end).await.unwrap());

        let id = || Path(w.agent.to_string());
        let all = list(State(w.state.clone()), w.viewer.clone(), id()).await;
        let all = all.unwrap().0;
        assert_eq!(all[0]["content"], "The run's");
        assert_eq!(
            (&all[0]["contract"], &all[0]["state"]),
            (&json!("legacy"), &json!("conflict"))
        );

        let settle = |actor: &Actor, run: String, base: &Value| {
            let ids = Path((w.agent.to_string(), run));
            let body = json!({ "content": "Both", "baseRevisionId": base });
            resolve(State(w.state.clone()), actor.clone(), ids, Json(body))
        };
        let base = &first["revision"]["id"];
        let run = run.to_string();
        assert_eq!(status(&settle(&w.ann, "x".into(), base).await), 422);
        let other = Uuid::new_v4().to_string();
        assert_eq!(status(&settle(&w.ann, other, base).await), 404);
        assert_eq!(status(&settle(&w.viewer, run.clone(), base).await), 403);
        let blind = settle(&w.ann, run.clone(), &Value::Null).await;
        assert_eq!(code(blind), "INSTRUCTION_REVISION_CONFLICT");
        let saved = settle(&w.ann, run.clone(), base).await.unwrap().0;
        assert_eq!(saved["content"], "Both");
        let again = settle(&w.ann, run, &saved["revision"]["id"]).await;
        assert_eq!(code(again), "INSTRUCTION_CANDIDATE_SETTLED");
        let all = list(State(w.state.clone()), w.ann.clone(), id()).await;
        assert_eq!(all.unwrap().0, json!([]));
    }
}
