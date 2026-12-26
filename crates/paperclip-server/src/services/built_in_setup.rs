//! Setting up the agents that Paperclip brings along, and delivering what
//! comes with them (W4-19 step 2). What somebody changed is not
//! overwritten, unless they ask for what was delivered.

use paperclip_db::IssueCreator;
use paperclip_db::agent_file_history::{FileSaved, FileWriter};
use paperclip_db::agent_settings::SettingsChange;
use paperclip_db::built_in_agents::{BuiltInAgent, MARKER, NewBuiltIn};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::routine_changes::{NewRoutine, RoutineChange, RoutineChangeError};
use paperclip_db::routine_revisions::{NewRoutineTrigger, RoutineTriggerUpdate};
use paperclip_db::{ByServer, SetAgentGrantOutcome};
use paperclip_domain::{Agent, AgentStatus, Approval, Company};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_adapter_switches::require_offered;
use crate::routes_agent_instructions::{owner_of, require_host_right};
use crate::routes_agent_settings::settings_as_read;
use crate::routes_core::{
    fetch_agent, hire, reject_credential_adapter_config, save_settings_with, unmask_settings,
};
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_skills::deliver_catalog_skill;
use crate::services::agent_file_edits::{Before, is_taken, put};
use crate::services::agent_files::blocking;
use crate::services::agent_instructions::{self as instructions, Mode, Place, synced};
use crate::services::authorization::issue_creator;
use crate::services::built_in_agents::{
    Belongings, Bundle, Compared, Definition, ENTRY, SETUP_REQUIRED, Stock, belongings, definition,
    definitions, instructions_hash, is_complete, is_set_up, routine_origin,
};
use crate::services::routines::next_fire_after;

/// One at a time, so that nothing is delivered twice.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const SKILLS: &str = "paperclipSkillSync";
const CONFIGURE: &str = "agents:configure";

/// The rights that come with an agent, once.
fn rights(key: &str) -> &'static [&'static str] {
    match key {
        "reflection-coach" => &["agents:suggest-changes", "skills:suggest-changes"],
        _ => &[],
    }
}

/// What somebody says when setting up an agent.
#[derive(Debug, Default)]
pub(crate) struct Asked {
    pub adapter_type: Option<String>,
    pub adapter_config: Option<Value>,
    pub budget: Option<i64>,
}

impl Asked {
    fn has_adapter(&self) -> bool {
        self.adapter_type.is_some() || self.adapter_config.is_some()
    }

    fn is_empty(&self) -> bool {
        !self.has_adapter() && self.budget.is_none()
    }
}

/// What is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum How {
    /// Newer versions of what nobody changed, and what never came.
    Update,
    /// Also what was removed.
    Complete,
    /// Everything as it is delivered, whatever is there.
    Reset,
}

impl How {
    fn writes(self, one: &Compared) -> bool {
        match (self, one.stock()) {
            (Self::Reset, _) | (_, Stock::Behind) | (Self::Complete, Stock::Missing) => true,
            (Self::Update, Stock::Missing) => one.delivered.is_none(),
            (_, Stock::Current | Stock::Changed) => false,
        }
    }
}

/// What of an agent is put back.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Parts {
    pub agent: bool,
    pub instructions: bool,
    pub skill: bool,
    pub routine: bool,
}

impl Parts {
    pub(crate) const ALL: Self = Self {
        agent: true,
        instructions: true,
        skill: true,
        routine: true,
    };
}

fn require_allowed(definition: &Definition, adapter: &str) -> Result<(), ApiError> {
    let allowed = &definition.allowed_adapter_types;
    if allowed.iter().any(|one| one == adapter) {
        return Ok(());
    }
    Err(ApiError::validation(format!(
        "Adapter type {adapter} is not allowed for built-in agent {}. Allowed are: {}",
        definition.key,
        allowed.join(", ")
    )))
}

/// Give a company a built-in agent, or finish setting up the one it has.
/// Whoever calls has checked that `actor` may make agents. Returns the
/// approval that it waits for.
pub(crate) async fn set_up(
    state: &AppState,
    actor: &Actor,
    company: &Company,
    definition: &'static Definition,
    asked: Asked,
) -> Result<Option<Approval>, ApiError> {
    let _turn = TURN.lock().await;
    let store = &state.store;
    let Some(found) = store.built_in_agent(company.id, &definition.key).await? else {
        let agent = make(state, actor, company, definition, asked).await?;
        if agent.status == AgentStatus::PendingApproval {
            return Ok(store.open_hire_approval(company.id, agent.id).await?);
        }
        deliver(
            state,
            Some(actor),
            definition,
            agent.id,
            How::Complete,
            Parts::ALL,
        )
        .await?;
        return Ok(None);
    };
    let agent = &found.agent;
    if agent.status == AgentStatus::PendingApproval {
        if !asked.is_empty() {
            return Err(ApiError::conflict(
                "Built-in agent setup is already pending board approval.",
            ));
        }
        return Ok(store.open_hire_approval(company.id, agent.id).await?);
    }
    if !asked.is_empty() {
        // As for the settings of any other agent.
        assert_company_permission(state, actor, company.id, CONFIGURE).await?;
    }
    if asked.has_adapter() && company.require_board_approval_for_new_agents && is_set_up(&found) {
        return Err(ApiError::conflict(
            "Built-in agent adapter changes require board approval before they can be applied.",
        ));
    }
    change(state, actor, definition, &found, asked).await?;
    let parts = Parts::ALL;
    deliver(
        state,
        Some(actor),
        definition,
        agent.id,
        How::Complete,
        parts,
    )
    .await?;
    Ok(None)
}

/// The adapter for an agent when nobody says one: its own, or for one that
/// comes with a bundle the one that works for others in the company.
async fn usual_adapter(
    state: &AppState,
    company: Uuid,
    definition: &Definition,
) -> Result<(String, Value), ApiError> {
    let allowed = &definition.allowed_adapter_types;
    let config = definition.default_adapter_config.clone();
    let first = definition
        .default_adapter_type
        .clone()
        .or_else(|| allowed.first().cloned())
        .unwrap_or_else(|| "process".to_owned());
    if definition.default_adapter_type.is_none() && config.is_none() && definition.bundle.is_some()
    {
        let agents = state.store.list_agents(company).await?;
        let works = agents.iter().find(|agent| {
            let kind = agent.adapter_type.as_str();
            agent.status != AgentStatus::Terminated
                && allowed.iter().any(|one| one == kind)
                && is_complete(kind, &agent.adapter_config)
        });
        if let Some(agent) = works {
            return Ok((agent.adapter_type.as_str().to_owned(), json!({})));
        }
    }
    Ok((first, config.unwrap_or_else(|| json!({}))))
}

async fn make(
    state: &AppState,
    actor: &Actor,
    company: &Company,
    definition: &Definition,
    asked: Asked,
) -> Result<Agent, ApiError> {
    let (adapter, config) = if asked.has_adapter() {
        let (usual, _) = usual_adapter(state, company.id, definition).await?;
        let config = asked.adapter_config.unwrap_or_else(|| json!({}));
        (asked.adapter_type.unwrap_or(usual), config)
    } else {
        usual_adapter(state, company.id, definition).await?
    };
    require_allowed(definition, &adapter)?;
    let budget = asked
        .budget
        .unwrap_or(definition.default_budget_monthly_cents);
    let above = manager(state, company.id, definition).await?;
    let mut body = json!({
        "name": definition.display_name,
        "role": definition.default_role,
        "title": definition.default_title,
        "capabilities": definition.short_purpose,
        "adapterType": adapter,
        "adapterConfig": config,
        "budgetMonthlyCents": budget,
        "reportsTo": above,
    });
    let named = config.get("instructionsFilePath").is_some();
    if !named {
        body["instructionsBundle"] = json!({
            "entryFile": ENTRY,
            "files": { ENTRY: definition.default_instructions },
        });
    }
    let new = NewBuiltIn {
        key: definition.key.clone(),
        metadata: json!({
            MARKER: { "key": definition.key, "featureKeys": definition.feature_keys },
            SETUP_REQUIRED: !is_complete(&adapter, &config),
        }),
        icon: definition.default_icon.clone(),
        permissions: definition
            .default_permissions
            .clone()
            .unwrap_or_else(|| json!({})),
        runtime_config: definition
            .default_runtime_config
            .clone()
            .unwrap_or_else(|| json!({})),
        paused_for: (definition.default_status.as_deref() == Some("paused")).then(|| {
            format!(
                "Built-in {} is disabled until explicitly configured.",
                definition.display_name
            )
        }),
    };
    Box::pin(hire(state, actor, company, body, Some(&new))).await
}

/// Whom a built-in agent reports to.
async fn manager(
    state: &AppState,
    company: Uuid,
    definition: &Definition,
) -> Result<Option<Uuid>, ApiError> {
    if definition.default_manager.is_none() {
        return Ok(None);
    }
    Ok(state.store.single_root_agent(company).await?)
}

/// Give an agent that is there the settings somebody says.
async fn change(
    state: &AppState,
    actor: &Actor,
    definition: &Definition,
    found: &BuiltInAgent,
    asked: Asked,
) -> Result<(), ApiError> {
    let agent = &found.agent;
    let mut body = json!({});
    let mut by_server = ByServer::default();
    if asked.has_adapter() {
        let adapter = asked
            .adapter_type
            .unwrap_or_else(|| agent.adapter_type.as_str().to_owned());
        require_allowed(definition, &adapter)?;
        // One that has it already goes on with it.
        if adapter != agent.adapter_type.as_str() || found.metadata[SETUP_REQUIRED] == true {
            require_offered(state, &adapter).await?;
        }
        let next = match asked.adapter_config {
            Some(config) => {
                let sent = unmask_settings(json!({ "adapterConfig": config }), Some(agent))?;
                let mut next =
                    instructions::with_place_of(&agent.adapter_config, &sent["adapterConfig"]);
                if next.get(SKILLS).is_none()
                    && let Some(skills) = agent.adapter_config.get(SKILLS)
                {
                    next[SKILLS] = skills.clone();
                }
                next
            }
            None => agent.adapter_config.clone(),
        };
        reject_credential_adapter_config(&next)?;
        let owner = owner_of(state, agent);
        let next = synced(&owner, &agent.adapter_config, &next)?;
        for config in [&agent.adapter_config, &next] {
            require_host_right(actor, &owner, config)?;
        }
        if is_complete(&adapter, &next) {
            let mut metadata = found.metadata.clone();
            metadata[SETUP_REQUIRED] = json!(false);
            by_server.metadata = Some(metadata);
        }
        if adapter != agent.adapter_type.as_str() {
            let kind = adapter.parse();
            by_server.adapter_type =
                Some(kind.map_err(|err| ApiError::validation(format!("adapterType: {err}")))?);
        }
        body["adapterConfig"] = next;
    }
    if let Some(cents) = asked.budget {
        body["budgetMonthlyCents"] = json!(cents);
    }
    if agent.reports_to.is_none()
        && let Some(above) = manager(state, agent.company_id, definition).await?
    {
        body["reportsTo"] = json!(above);
    }
    if body == json!({}) {
        return Ok(());
    }
    save(state, Some(actor), agent, &body, by_server).await?;
    Ok(())
}

/// Save settings of an agent, unless somebody else did meanwhile.
async fn save(
    state: &AppState,
    actor: Option<&Actor>,
    agent: &Agent,
    body: &Value,
    by_server: ByServer,
) -> Result<Agent, ApiError> {
    let change = SettingsChange {
        by: creator(actor),
        source: Some("built-in-agent"),
        from: Some(settings_as_read(state, agent).await?),
        ..SettingsChange::default()
    };
    save_settings_with(state, agent, body, by_server, change).await
}

fn creator(actor: Option<&Actor>) -> IssueCreator {
    actor.map(issue_creator).unwrap_or_default()
}

/// Deliver what comes with an agent whose hire was approved.
pub(crate) async fn finish_hire(state: &AppState, agent: Uuid) -> Result<(), ApiError> {
    let Some(key) = state.store.built_in_key(agent).await? else {
        return Ok(());
    };
    let definition = definition(&key)?;
    let Some(bundle) = &definition.bundle else {
        return Ok(());
    };
    let _turn = TURN.lock().await;
    let found = fetch_agent(&state.store, agent).await?;
    if matches!(
        found.status,
        AgentStatus::PendingApproval | AgentStatus::Terminated
    ) {
        return Ok(());
    }
    // An approval can be given again. What was removed since stays removed.
    if !belongings(state, definition, bundle, &found).await?.is_new {
        return Ok(());
    }
    deliver(state, None, definition, agent, How::Complete, Parts::ALL).await
}

/// When the server starts it may bring newer versions of what comes with
/// the agents that companies have.
pub async fn update_all(state: AppState) {
    let companies = match state.store.list_companies().await {
        Ok(companies) => companies,
        Err(err) => {
            tracing::error!(%err, "could not look for built-in agents");
            return;
        }
    };
    for company in companies {
        for definition in definitions().iter().filter(|one| one.bundle.is_some()) {
            // One that fails does not keep the others from it.
            if let Err(err) = Box::pin(update(&state, company.id, definition)).await {
                let key = &definition.key;
                tracing::error!(?err, company = %company.id, key, "built-in agent not updated");
            }
        }
    }
}

async fn update(
    state: &AppState,
    company: Uuid,
    definition: &'static Definition,
) -> Result<(), ApiError> {
    let _turn = TURN.lock().await;
    let found = state.store.built_in_agent(company, &definition.key).await?;
    match found {
        Some(found) if found.agent.status != AgentStatus::PendingApproval => {
            let agent = found.agent.id;
            deliver(state, None, definition, agent, How::Update, Parts::ALL).await
        }
        _ => Ok(()),
    }
}

/// Put back what was delivered. Whoever calls has checked that `actor` may
/// make agents.
pub(crate) async fn reset(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    definition: &'static Definition,
    parts: Parts,
) -> Result<(), ApiError> {
    let _turn = TURN.lock().await;
    let found = state.store.built_in_agent(company, &definition.key).await?;
    let Some(BuiltInAgent { agent, .. }) = found else {
        return Ok(());
    };
    if agent.status == AgentStatus::PendingApproval {
        return Err(ApiError::conflict(
            "The agent waits for its approval; approve or terminate it",
        ));
    }
    let mut needed = vec![CONFIGURE];
    needed.extend(parts.skill.then_some("skills:create"));
    needed.extend(parts.routine.then_some("tasks:assign"));
    for right in needed {
        assert_company_permission(state, actor, company, right).await?;
    }
    if parts.instructions {
        // They may be in a folder of the host now.
        require_host_right(actor, &owner_of(state, &agent), &agent.adapter_config)?;
    }
    if parts.agent {
        let body = json!({
            "name": definition.display_name,
            "role": definition.default_role,
            "title": definition.default_title,
            "capabilities": definition.short_purpose,
        });
        let by_server = ByServer {
            icon: Some(definition.default_icon.clone()),
            ..ByServer::default()
        };
        save(state, Some(actor), &agent, &body, by_server).await?;
    }
    let how = How::Reset;
    deliver(state, Some(actor), definition, agent.id, how, parts).await
}

/// Bring what comes with an agent to it. The caller has the turn.
pub(crate) async fn deliver(
    state: &AppState,
    actor: Option<&Actor>,
    definition: &'static Definition,
    agent: Uuid,
    how: How,
    parts: Parts,
) -> Result<(), ApiError> {
    let Some(bundle) = &definition.bundle else {
        return Ok(());
    };
    let agent = fetch_agent(&state.store, agent).await?;
    let has = belongings(state, definition, bundle, &agent).await?;
    // What is missing was removed from the agent before this one, if any.
    let how = match how {
        How::Update if has.is_new => How::Complete,
        how => how,
    };
    let work = Work {
        state,
        actor,
        definition,
        bundle,
        agent: agent.id,
        company: agent.company_id,
        how,
        is_new: has.is_new,
    };
    // Whoever takes a right away later does not find it given again.
    if has.is_new {
        work.give_rights().await?;
    }
    if parts.instructions {
        Box::pin(work.instructions(&has.instructions)).await?;
    }
    if parts.skill {
        Box::pin(work.skill(&has.skill)).await?;
    }
    if parts.routine {
        Box::pin(work.routine(&has)).await?;
    }
    if has.is_new && parts.instructions && parts.skill && parts.routine {
        let (store, key) = (&state.store, &definition.key);
        store
            .note_built_in_delivery(work.company, key, &bundle.whole(work.agent), &json!({}))
            .await?;
    }
    Ok(())
}

struct Work<'a> {
    state: &'a AppState,
    /// Nobody when the server does it by itself.
    actor: Option<&'a Actor>,
    definition: &'static Definition,
    bundle: &'static Bundle,
    agent: Uuid,
    company: Uuid,
    how: How,
    /// The agent never got everything yet. What there is may be from one
    /// before it.
    is_new: bool,
}

impl Work<'_> {
    async fn give_rights(&self) -> Result<(), ApiError> {
        let store = &self.state.store;
        let keys = rights(&self.definition.key);
        if keys.is_empty() {
            return Ok(());
        }
        let id = self.agent.to_string();
        store
            .ensure_membership(self.company, "agent", &id, Some("member"))
            .await?;
        for key in keys {
            let by = "built-in-agents";
            let done = store
                .set_agent_permission_grant(
                    self.company,
                    self.agent,
                    key,
                    true,
                    None,
                    by,
                    &rfc3339_now(),
                )
                .await?;
            if !matches!(done, SetAgentGrantOutcome::Updated) {
                return Err(ApiError::conflict(
                    "The agent cannot be given the rights it comes with",
                ));
            }
        }
        Ok(())
    }

    /// File what was delivered to `id`.
    async fn note(&self, one: &Compared, id: Uuid, defaults: Value) -> Result<(), ApiError> {
        let key = &self.definition.key;
        self.state
            .store
            .note_built_in_delivery(self.company, key, &one.delivery_to(id), &defaults)
            .await?;
        Ok(())
    }

    /// File what is there now, if that is not what is filed.
    async fn keep_up(&self, one: &Compared, id: Uuid, defaults: Value) -> Result<(), ApiError> {
        let mut now = one.delivery_to(id);
        if let Some(last) = &one.delivered {
            if one.stock() == Stock::Changed && !self.how.writes(one) {
                // Somebody's own, which was not delivered.
                now.version.clone_from(&last.version);
                now.hash.clone_from(&last.hash);
            }
            if now == *last {
                return Ok(());
            }
        }
        let (store, key) = (&self.state.store, &self.definition.key);
        store
            .note_built_in_delivery(self.company, key, &now, &defaults)
            .await?;
        Ok(())
    }

    async fn instructions(&self, one: &Compared) -> Result<(), ApiError> {
        let state = self.state;
        let files = json!({ "entryFile": ENTRY, "files": [ENTRY] });
        let is_noted = one
            .delivered
            .as_ref()
            .is_some_and(|last| last.hash == one.hash);
        if !self.how.writes(one) {
            // It may have been written before the server stopped.
            if one.stock() == Stock::Current && !is_noted {
                self.note(one, self.agent, files).await?;
            }
            return Ok(());
        }
        let agent = fetch_agent(&state.store, self.agent).await?;
        let owner = owner_of(state, &agent);
        let _turn = owner.turn().await;
        let agent = fetch_agent(&state.store, self.agent).await?;
        let config = agent.adapter_config.clone();
        let at = owner.clone();
        let place = blocking(move || Ok(Place::of(&at, &config).found(&at, &config)?)).await?;
        let resets = self.how == How::Reset;
        // Somebody has them elsewhere.
        if !resets && (place.is_external(&owner) || place.entry != ENTRY) {
            return Ok(());
        }

        let root = owner.managed_root();
        let text = self.definition.default_instructions.as_bytes();
        let (at, to) = (owner.clone(), root.clone());
        let as_delivered = one.delivered.as_ref().map(|last| last.hash.clone());
        let written = blocking(move || {
            let folder = at.make(&to)?;
            let before = Before::read(&folder, ENTRY)?;
            let now = before.bytes.as_deref().map(String::from_utf8_lossy);
            let now = now.map(|text| instructions_hash(&text));
            // There, but changed just now, or not to be read before.
            if !resets && before.hash.is_some() && (now.is_none() || now != as_delivered) {
                return Ok(None);
            }
            if before.hash.is_none() && is_taken(&folder, ENTRY)? {
                return Err(ApiError::conflict(format!(
                    "The agent has another file whose name differs from {ENTRY} only in case"
                )));
            }
            put(&folder, ENTRY, text, &before)?;
            Ok(Some(before))
        })
        .await?;
        let Some(before) = written else { return Ok(()) };
        let config = instructions::without_prompt(&agent.adapter_config);
        let config = instructions::placed(&config, Mode::Managed, &root, ENTRY);
        let saved = if config == agent.adapter_config {
            Ok(())
        } else {
            let body = json!({ "adapterConfig": config });
            let saved = save(state, self.actor, &agent, &body, ByServer::default()).await;
            saved.map(|_| ())
        };
        let hash = {
            let (at, to) = (owner.clone(), root.clone());
            let read = blocking(move || Before::read(&at.make(&to)?, ENTRY)).await?;
            read.hash.unwrap_or_default()
        };
        let created = before.hash.is_none();
        if let Err(err) = saved {
            blocking(move || before.put_back(&owner.make(&root)?, ENTRY)).await?;
            return Err(err);
        }
        let by = creator(self.actor);
        let writer = FileWriter {
            agent_id: by.agent_id,
            run_id: by.run_id,
            responsible_user_id: by.responsible_user_id.or_else(|| by.user_id.clone()),
            user_id: by.user_id,
            is_server: self.actor.is_none(),
        };
        let saved = FileSaved {
            company_id: self.company,
            agent_id: self.agent,
            path: ENTRY,
            hash: Some(&hash),
            size: text.len() as u64,
            created,
            source: "api",
            renamed_to: None,
            renamed_from: None,
        };
        state.store.note_file_saved(&saved, &writer).await?;
        self.note(one, self.agent, files).await
    }

    async fn skill(&self, one: &Compared) -> Result<(), ApiError> {
        let skill = &self.bundle.skill;
        let defaults = json!({
            "canonicalKey": skill.canonical_key,
            "slug": skill.slug,
            "files": [format!("{}/SKILL.md", skill.slug)],
        });
        let is_first = self.is_new || one.delivered.is_none();
        let was_missing = one.stock() == Stock::Missing;
        let id = if self.how.writes(one) {
            let key = &skill.canonical_key;
            let saved = match deliver_catalog_skill(self.state, self.company, key).await {
                Ok(saved) => saved,
                // The agent works without it, and is shown to miss it.
                Err(err) if self.how != How::Reset && err.status().is_client_error() => {
                    tracing::warn!(company = %self.company, %err, "skill of a built-in agent not delivered");
                    return Ok(());
                }
                Err(err) => return Err(err),
            };
            let id = saved["id"].as_str().and_then(|id| id.parse().ok());
            id.ok_or_else(|| ApiError::internal("The skill has no id"))?
        } else {
            match one.id {
                Some(id) => id,
                None => return Ok(()),
            }
        };
        if is_first || was_missing || self.how == How::Reset {
            self.assign_skill().await?;
        }
        self.keep_up(one, id, defaults).await
    }

    /// Let the agent have its skill.
    async fn assign_skill(&self) -> Result<(), ApiError> {
        let key = &self.bundle.skill.canonical_key;
        let agent = fetch_agent(&self.state.store, self.agent).await?;
        let mut config = agent.adapter_config.clone();
        let mut skills = config[SKILLS]["desiredSkills"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let is_it = |one: &Value| *one == json!(key) || one["key"] == json!(key);
        if skills.iter().any(is_it) {
            return Ok(());
        }
        // The newest version, whichever that is.
        skills.push(json!({ "key": key, "versionId": null }));
        if !config[SKILLS].is_object() {
            config[SKILLS] = json!({});
        }
        config[SKILLS]["desiredSkills"] = Value::Array(skills);
        let body = json!({ "adapterConfig": config });
        save(self.state, self.actor, &agent, &body, ByServer::default()).await?;
        Ok(())
    }

    async fn routine(&self, has: &Belongings) -> Result<(), ApiError> {
        let one = &has.routine;
        let stock = &self.bundle.routine;
        let defaults = json!({ "title": stock.title, "status": stock.status, "triggerCount": 1 });
        // Made just before the server stopped, without its schedule.
        let is_half = one.delivered.is_none() && has.triggers.is_empty();
        let id = match one.id {
            Some(id) if !self.how.writes(one) && !is_half => {
                self.keep_up(one, id, defaults).await?;
                if self.is_new {
                    let change = RoutineChange {
                        assignee_agent_id: Some(Some(self.agent)),
                        ..RoutineChange::default()
                    };
                    self.change_routine(id, &change).await?;
                }
                return Ok(());
            }
            None if !self.how.writes(one) => return Ok(()),
            Some(id) => {
                self.renew_routine(id).await?;
                id
            }
            None => self.make_routine().await?,
        };
        self.schedule(id, &has.triggers).await?;
        self.note(one, id, defaults).await
    }

    fn priority(&self) -> Result<paperclip_domain::IssuePriority, ApiError> {
        let priority = self.bundle.routine.priority.parse();
        priority.map_err(|_| ApiError::internal("The routine has no known priority"))
    }

    async fn make_routine(&self) -> Result<Uuid, ApiError> {
        let stock = &self.bundle.routine;
        let new = NewRoutine {
            company_id: self.company,
            title: &stock.title,
            description: Some(stock.description),
            project_id: None,
            goal_id: None,
            parent_issue_id: None,
            assignee_agent_id: Some(self.agent),
            priority: self.priority()?,
            status: &stock.status,
            folder_id: None,
            concurrency_policy: &stock.concurrency_policy,
            catch_up_policy: &stock.catch_up_policy,
            activity_gate_policy: "always",
            activity_gate_scope: "company",
            variables: &stock.variables,
            env: None,
        };
        let origin = routine_origin(self.definition, self.bundle);
        let by = creator(self.actor);
        let store = &self.state.store;
        Ok(store.add_built_in_routine(&new, &origin, &by).await?)
    }

    /// Bring a routine up to date. A person who turned it on, or gave it to
    /// another agent, finds it so, unless they ask for it as delivered.
    async fn renew_routine(&self, id: Uuid) -> Result<(), ApiError> {
        let stock = &self.bundle.routine;
        let resets = self.how == How::Reset;
        let change = RoutineChange {
            title: Some(stock.title.clone()),
            description: Some(Some(stock.description.to_owned())),
            assignee_agent_id: (resets || self.is_new).then_some(Some(self.agent)),
            priority: Some(self.priority()?),
            status: resets.then(|| stock.status.clone()),
            concurrency_policy: Some(stock.concurrency_policy.clone()),
            catch_up_policy: Some(stock.catch_up_policy.clone()),
            variables: Some(stock.variables.clone()),
            ..RoutineChange::default()
        };
        self.change_routine(id, &change).await
    }

    async fn change_routine(&self, id: Uuid, change: &RoutineChange) -> Result<(), ApiError> {
        let by = creator(self.actor);
        let done = self
            .state
            .store
            .update_routine(id, change, next_fire_after, &ReadScope::System, &by)
            .await;
        done.map(|_| ()).map_err(|err| match err {
            RoutineChangeError::Invalid(why) => ApiError::validation(why),
            RoutineChangeError::Store(err) => err.into(),
        })
    }

    async fn schedule(&self, routine: Uuid, triggers: &[Value]) -> Result<(), ApiError> {
        let stock = &self.bundle.routine.schedule;
        let (cron, zone) = (&stock.cron_expression, &stock.timezone);
        let next = next_fire_after(cron, zone, paperclip_domain::now());
        let by = creator(self.actor);
        let store = &self.state.store;
        let resets = self.how == How::Reset;
        let mut schedules = triggers
            .iter()
            .filter(|trigger| trigger["kind"] == "schedule")
            .filter_map(|trigger| trigger["id"].as_str()?.parse().ok());
        if let Some(first) = schedules.next() {
            let change = RoutineTriggerUpdate {
                label: Some(Some(stock.label.clone())),
                enabled: resets.then_some(false),
                cron_expression: Some(cron.clone()),
                timezone: Some(zone.clone()),
                next_run_at: next,
                ..RoutineTriggerUpdate::default()
            };
            store.update_routine_trigger(first, &change, &by).await?;
            for more in schedules.filter(|_| resets) {
                let change = RoutineTriggerUpdate {
                    archived: Some(true),
                    ..RoutineTriggerUpdate::default()
                };
                store.update_routine_trigger(more, &change, &by).await?;
            }
            return Ok(());
        }
        let new = NewRoutineTrigger {
            kind: "schedule",
            label: Some(&stock.label),
            disabled: true,
            cron_expression: Some(cron),
            timezone: Some(zone),
            next_run_at: next,
            ..NewRoutineTrigger::default()
        };
        store
            .add_routine_trigger(self.company, routine, &new, &by)
            .await?;
        Ok(())
    }
}
