//! The agents that Paperclip brings along: what each is by default, and how
//! the one a company has compares to that (W4-19, plan
//! `docs/plans/parity/w4-19-built-in-agents.md`). Mirrors TS
//! `services/built-in-agents.ts` and `services/managed-resource-drift.ts`.
//! What each is by default is in `assets/built-in-agents`.

use std::sync::LazyLock;

use paperclip_db::StoreError;
use paperclip_db::built_in_agents::{BuiltInAgent, Delivery, MARKER};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::routine_variables;
use paperclip_domain::{Agent, AgentStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::error::ApiError;
use crate::routes_agent_instructions::owner_of;
use crate::services::agent_files::blocking;
use crate::services::agent_instructions as instructions;

/// The file that instructions begin with.
pub(crate) const ENTRY: &str = "AGENTS.md";

/// Set in the metadata of an agent until somebody finished setting it up.
pub(crate) const SETUP_REQUIRED: &str = "paperclipBuiltInSetupRequired";

pub(crate) const INSTRUCTIONS: &str = "instructions";
pub(crate) const SKILL: &str = "skill";
pub(crate) const ROUTINE: &str = "routine";
/// Filed when an agent got everything that comes with it.
const WHOLE: &str = "agent";

/// A built-in agent as it is by default. In JSON it is as the pages show
/// it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Definition {
    pub key: String,
    pub display_name: String,
    pub feature_keys: Vec<String>,
    pub short_purpose: String,
    #[serde(default)]
    pub default_instructions: String,
    pub default_role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_permissions: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_manager: Option<String>,
    pub allowed_adapter_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_adapter_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_adapter_config: Option<Value>,
    pub default_budget_monthly_cents: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_runtime_config: Option<Value>,
    #[serde(default, skip_serializing)]
    pub bundle: Option<Bundle>,
}

/// What comes with an agent.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Bundle {
    pub stock_version: String,
    pub skill: BundledSkill,
    pub routine: BundledRoutine,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BundledSkill {
    pub skill_key: String,
    pub display_name: String,
    pub slug: String,
    pub canonical_key: String,
    #[serde(skip)]
    pub text: &'static str,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BundledRoutine {
    pub routine_key: String,
    pub title: String,
    #[serde(skip)]
    pub description: &'static str,
    pub status: String,
    pub priority: String,
    pub concurrency_policy: String,
    pub catch_up_policy: String,
    pub variables: Vec<Value>,
    /// It is made turned off.
    pub schedule: Schedule,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Schedule {
    pub label: String,
    pub cron_expression: String,
    pub timezone: String,
}

/// The texts of an agent: its instructions, its skill, its routine.
fn texts(key: &str) -> Option<[&'static str; 3]> {
    macro_rules! texts {
        ($agent:literal, $skill:literal) => {
            Some([
                include_str!(concat!(
                    "../../assets/built-in-agents/",
                    $agent,
                    "/AGENTS.md"
                )),
                include_str!(concat!(
                    "../../assets/skills-catalog/catalog/bundled/paperclip-operations/",
                    $skill,
                    "/SKILL.md"
                )),
                include_str!(concat!(
                    "../../assets/built-in-agents/",
                    $agent,
                    "/ROUTINE.md"
                )),
            ])
        };
    }
    match key {
        "reflection-coach" => texts!("reflection-coach", "reflection-coach"),
        "summarizer" => texts!("summarizer", "summarize-status"),
        _ => None,
    }
}

static DEFINITIONS: LazyLock<Vec<Definition>> = LazyLock::new(|| {
    let known = include_str!("../../assets/built-in-agents/definitions.json");
    let mut known: Vec<Definition> =
        serde_json::from_str(known).expect("the built-in agents are described");
    for one in &mut known {
        if let (Some(bundle), Some([agent, skill, routine])) = (&mut one.bundle, texts(&one.key)) {
            one.default_instructions = agent.to_owned();
            bundle.skill.text = skill;
            bundle.routine.description = routine;
        }
    }
    known
});

pub(crate) fn definitions() -> &'static [Definition] {
    &DEFINITIONS
}

pub(crate) fn definition(key: &str) -> Result<&'static Definition, ApiError> {
    let found = definitions().iter().find(|one| one.key == key);
    found.ok_or_else(|| ApiError::not_found(format!("Built-in agent definition not found: {key}")))
}

/// JSON that is the same text whatever the order of its fields.
fn stable(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(stable).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by(|one, other| one.0.cmp(other.0));
            let fields = fields
                .iter()
                .map(|(name, field)| format!("{}:{}", json!(name), stable(field)));
            format!("{{{}}}", fields.collect::<Vec<_>>().join(","))
        }
        plain => plain.to_string(),
    }
}

/// What tells one state of a thing from another (TS `stockHash`).
pub(crate) fn stock_hash(value: &Value) -> String {
    let digest = Sha256::digest(stable(value).as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

impl Bundle {
    fn skill_file(&self) -> String {
        format!("{}/SKILL.md", self.skill.slug)
    }

    /// What the skill is compared by.
    pub(crate) fn skill_hash(&self) -> String {
        stock_hash(&json!({ self.skill_file(): self.skill.text }))
    }

    /// What the routine is compared by.
    pub(crate) fn routine_hash(&self) -> String {
        let routine = &self.routine;
        let schedule = &routine.schedule;
        routine_hash(
            &json!({
                "title": routine.title,
                "description": routine.description,
                "priority": routine.priority,
                "concurrencyPolicy": routine.concurrency_policy,
                "catchUpPolicy": routine.catch_up_policy,
                "variables": routine.variables,
            }),
            &[json!({
                "kind": "schedule",
                "label": schedule.label,
                "cronExpression": schedule.cron_expression,
                "timezone": schedule.timezone,
            })],
        )
    }
}

/// What the instructions of an agent are compared by.
pub(crate) fn instructions_hash(text: &str) -> String {
    stock_hash(&json!({ ENTRY: text }))
}

/// What a routine is compared by: what it does and when, but not whether it
/// is turned on, which is not a change of what was delivered (TS
/// `routineDefaultsHash`).
fn routine_hash(routine: &Value, triggers: &[Value]) -> String {
    let title = routine["title"].as_str().unwrap_or_default();
    let description = routine["description"].as_str().unwrap_or_default();
    let defined = routine["variables"].as_array().cloned().unwrap_or_default();
    let used = routine_variables::in_step(title, Some(description), &defined);
    let or = |value: &Value, other: Value| match value {
        Value::Null => other,
        said => said.clone(),
    };
    let variables = used.unwrap_or(defined).into_iter().map(|variable| {
        json!({
            "name": variable["name"],
            "label": variable["label"],
            "type": or(&variable["type"], json!("text")),
            "defaultValue": variable["defaultValue"],
            "required": or(&variable["required"], json!(true)),
            "options": or(&variable["options"], json!([])),
        })
    });
    let schedules = triggers
        .iter()
        .filter(|trigger| trigger["kind"] == "schedule");
    let mut schedules: Vec<_> = schedules
        .map(|trigger| {
            json!({
                "kind": "schedule",
                "label": trigger["label"],
                "cronExpression": or(&trigger["cronExpression"], json!("")),
                "timezone": or(&trigger["timezone"], json!("UTC")),
            })
        })
        .collect();
    schedules.sort_by_cached_key(stable);
    stock_hash(&json!({
        "title": title,
        "description": description,
        "priority": routine["priority"],
        "concurrencyPolicy": routine["concurrencyPolicy"],
        "catchUpPolicy": routine["catchUpPolicy"],
        "variables": variables.collect::<Vec<_>>(),
        "triggers": schedules,
    }))
}

/// Whether the settings say what the adapter needs to run (TS
/// `hasCompleteAdapterConfig`).
pub(crate) fn is_complete(adapter: &str, config: &Value) -> bool {
    let needed: &[&str] = match adapter {
        "process" | "command" => &["command", "script"],
        "http" => &["url", "endpoint", "webhookUrl"],
        "openclaw_gateway" | "hermes_gateway" => &["baseUrl", "url"],
        _ => &["model"],
    };
    needed.iter().any(|name| {
        config[*name]
            .as_str()
            .is_some_and(|said| !said.trim().is_empty())
    })
}

/// How far a company is with a built-in agent.
pub(crate) fn status(found: Option<&BuiltInAgent>) -> &'static str {
    let Some(found) = found else {
        return "not_provisioned";
    };
    let agent = &found.agent;
    if agent.status == AgentStatus::PendingApproval {
        return "pending_approval";
    }
    if agent.status == AgentStatus::Paused || found.paused_at.is_some() {
        return "paused";
    }
    match is_set_up(found) {
        true => "ready",
        false => "needs_setup",
    }
}

/// Whether somebody finished setting it up.
pub(crate) fn is_set_up(found: &BuiltInAgent) -> bool {
    let agent = &found.agent;
    found.metadata[SETUP_REQUIRED] != true
        && is_complete(agent.adapter_type.as_str(), &agent.adapter_config)
}

/// How a thing compares to what would be delivered now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stock {
    Missing,
    /// As it would be delivered now.
    Current,
    /// As it was delivered earlier.
    Behind,
    /// Somebody changed it.
    Changed,
}

impl Stock {
    fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Current => "stock_current",
            Self::Behind => "stock_update_available",
            Self::Changed => "operator_modified",
        }
    }
}

/// One thing that came with an agent, as it is now.
pub(crate) struct Compared {
    pub kind: &'static str,
    pub key: &'static str,
    pub id: Option<Uuid>,
    version: &'static str,
    /// As it would be delivered now.
    pub hash: String,
    /// As it is. None when it is not there, or not whole.
    now: Option<String>,
    /// As it was delivered last.
    pub delivered: Option<Delivery>,
}

impl Compared {
    pub(crate) fn stock(&self) -> Stock {
        match (self.id, &self.now) {
            (None, _) | (_, None) => Stock::Missing,
            (_, Some(now)) if *now == self.hash => Stock::Current,
            (_, Some(now)) => match &self.delivered {
                Some(last) if last.hash == *now => Stock::Behind,
                _ => Stock::Changed,
            },
        }
    }

    /// Its delivery to `id`, to be filed.
    pub(crate) fn delivery_to(&self, id: Uuid) -> Delivery {
        Delivery {
            kind: self.kind.to_owned(),
            key: self.key.to_owned(),
            resource_id: id,
            version: self.version.to_owned(),
            hash: self.hash.clone(),
        }
    }

    fn shown(&self) -> Value {
        let stock = self.stock();
        json!({
            "resourceKind": self.kind,
            "resourceKey": self.key,
            "resourceId": self.id,
            "stockVersion": self.version,
            "stockHash": self.hash,
            "currentHash": self.now,
            "stockStatus": stock.as_str(),
            "updateAvailable": matches!(stock, Stock::Behind | Stock::Changed),
            "resetAvailable": stock != Stock::Current,
        })
    }

    /// The same for a thing that is one file.
    fn shown_file(&self, file: &str) -> Value {
        let mut shown = self.shown();
        if self.now.as_ref() != Some(&self.hash) {
            shown["changedFiles"] = json!([file]);
        }
        shown
    }
}

/// Everything that came with an agent, as it is now.
pub(crate) struct Belongings {
    pub instructions: Compared,
    pub skill: Compared,
    pub routine: Compared,
    /// The routine itself, with its triggers.
    pub saved_routine: Option<Value>,
    pub triggers: Vec<Value>,
    /// Whether this agent never got everything yet.
    pub is_new: bool,
}

impl Bundle {
    pub(crate) fn whole(&self, agent: Uuid) -> Delivery {
        Delivery {
            kind: WHOLE.to_owned(),
            key: WHOLE.to_owned(),
            resource_id: agent,
            version: self.stock_version.clone(),
            hash: String::new(),
        }
    }
}

/// None for what is not there.
fn if_there<T>(found: Result<T, StoreError>) -> Result<Option<T>, ApiError> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn id_of(row: &Value) -> Option<Uuid> {
    row["id"].as_str()?.parse().ok()
}

/// What the instructions of an agent are compared by, as they are now.
async fn instructions_now(state: &AppState, agent: &Agent) -> Option<String> {
    let owner = owner_of(state, agent);
    let config = agent.adapter_config.clone();
    let file = blocking(move || instructions::file(&owner, &config, ENTRY)).await;
    // Instructions that cannot be read are as good as not there.
    file.ok()?["content"].as_str().map(instructions_hash)
}

/// What the routine of an agent is known by when no delivery names it.
pub(crate) fn routine_origin(definition: &Definition, bundle: &Bundle) -> String {
    format!("{}:{}", definition.key, bundle.routine.routine_key)
}

pub(crate) async fn belongings(
    state: &AppState,
    definition: &'static Definition,
    bundle: &'static Bundle,
    agent: &Agent,
) -> Result<Belongings, ApiError> {
    let (store, company) = (&state.store, agent.company_id);
    let version = &bundle.stock_version;
    let mut delivered = store.built_in_deliveries(company, &definition.key).await?;
    let mut last = |kind: &str, key: &str| {
        let at = delivered
            .iter()
            .position(|one| one.kind == kind && one.key == key)?;
        Some(delivered.swap_remove(at))
    };

    let whole = last(WHOLE, WHOLE);
    let is_new = whole.is_none_or(|last| last.resource_id != agent.id);

    let instructions = Compared {
        kind: INSTRUCTIONS,
        key: ENTRY,
        id: Some(agent.id),
        version,
        hash: instructions_hash(&definition.default_instructions),
        now: instructions_now(state, agent).await,
        // Files belong to one agent, and there may have been another.
        delivered: last(INSTRUCTIONS, ENTRY).filter(|last| last.resource_id == agent.id),
    };

    let key = &bundle.skill.skill_key;
    let delivered_skill = last(SKILL, key);
    let mut skill = match &delivered_skill {
        Some(last) => if_there(store.get_company_skill(company, last.resource_id).await)?,
        None => None,
    };
    if skill.is_none() {
        // Somebody may have installed it, or installed it again.
        let key = &bundle.skill.canonical_key;
        skill = store.get_company_skill_by_key(company, key).await?;
    }
    let skill = skill.as_ref();
    let skill = Compared {
        kind: SKILL,
        key,
        id: skill.and_then(id_of),
        version,
        hash: bundle.skill_hash(),
        now: skill.map(|skill| stock_hash(&json!({ bundle.skill_file(): skill["markdown"] }))),
        delivered: delivered_skill,
    };

    let key = &bundle.routine.routine_key;
    let delivered_routine = last(ROUTINE, key);
    let origin = routine_origin(definition, bundle);
    let id = delivered_routine.as_ref().map(|last| last.resource_id);
    let saved_routine = store.built_in_routine(company, &origin, id).await?;
    let id = saved_routine.as_ref().and_then(id_of);
    let triggers = match id {
        Some(id) => store.list_routine_triggers(id).await?,
        None => Vec::new(),
    };
    let now = saved_routine
        .as_ref()
        .map(|routine| routine_hash(routine, &triggers));
    let routine = Compared {
        kind: ROUTINE,
        key,
        id,
        version,
        hash: bundle.routine_hash(),
        now,
        delivered: delivered_routine,
    };
    Ok(Belongings {
        instructions,
        skill,
        routine,
        saved_routine,
        triggers,
        is_new,
    })
}

/// What came with an agent and how it is now, as it is shown.
async fn resources(
    state: &AppState,
    scope: &ReadScope,
    definition: &'static Definition,
    agent: &Agent,
) -> Result<Vec<Value>, ApiError> {
    let Some(bundle) = &definition.bundle else {
        return Ok(Vec::new());
    };
    let has = belongings(state, definition, bundle, agent).await?;
    let scheduled = has
        .triggers
        .iter()
        .any(|trigger| trigger["kind"] == "schedule" && trigger["enabled"] == true);
    let active = has
        .saved_routine
        .is_some_and(|routine| routine["status"] == "active");
    let question = state
        .store
        .open_question_of(agent.company_id, agent.id, scope)
        .await?;
    let asked = question.as_ref();
    let mut routine = has.routine.shown();
    routine["scheduleEnabled"] = json!(active && scheduled);
    routine["pendingUpdateInteractionId"] = json!(asked.map(|asked| &asked.id));
    routine["pendingUpdateIssueId"] = json!(asked.map(|asked| &asked.issue_id));
    routine["pendingUpdateIssueIdentifier"] = json!(asked.map(|asked| &asked.issue_identifier));
    Ok(vec![
        has.instructions.shown_file(ENTRY),
        has.skill.shown_file(&bundle.skill_file()),
        routine,
    ])
}

/// When a routine runs, in words (TS `formatScheduleLabel`, which calls
/// every schedule weekly).
fn schedule_label(schedule: &Schedule) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let zone = &schedule.timezone;
    let parts: Vec<_> = schedule.cron_expression.split_whitespace().collect();
    if let [minute, hour, _, _, day] = parts[..] {
        let time = (hour.parse::<u8>(), minute.parse::<u8>());
        let day = day.parse().ok().and_then(|day: usize| DAYS.get(day));
        if let ((Ok(hour), Ok(minute)), Some(day)) = (time, day) {
            return format!("Weekly · {day} {hour:02}:{minute:02} {zone}");
        }
    }
    format!("Weekly · {zone}")
}

/// What an agent is by default, without its texts.
fn shown_definition(definition: &Definition) -> Result<Value, ApiError> {
    let mut shown = serde_json::to_value(definition)
        .map_err(|_| ApiError::internal("The built-in agents cannot be shown"))?;
    shown["defaultInstructions"] = json!("[file-backed]");
    if let Some(bundle) = &definition.bundle {
        let (skill, routine) = (&bundle.skill, &bundle.routine);
        shown["bundle"] = json!({
            "stockVersion": bundle.stock_version,
            "instructions": { "entryFile": ENTRY, "files": [ENTRY] },
            "skill": {
                "skillKey": skill.skill_key,
                "displayName": skill.display_name,
                "slug": skill.slug,
                "canonicalKey": skill.canonical_key,
                "files": [bundle.skill_file()],
            },
            "routine": {
                "routineKey": routine.routine_key,
                "title": routine.title,
                "status": routine.status,
                "triggerCount": 1,
                "scheduleLabel": schedule_label(&routine.schedule),
            },
        });
    }
    Ok(shown)
}

/// The agent without its settings, which not everybody may see.
fn shown_agent(found: &BuiltInAgent) -> Result<Value, ApiError> {
    let mut shown = serde_json::to_value(&found.agent)
        .map_err(|_| ApiError::internal("The agent cannot be shown"))?;
    shown["adapterConfig"] = json!({});
    shown["runtimeConfig"] = json!({});
    shown["icon"] = json!(found.icon);
    // Only what says that it is a built-in one.
    let mut metadata = json!({});
    for name in [MARKER, SETUP_REQUIRED] {
        if let Some(said) = found.metadata.get(name) {
            metadata[name] = said.clone();
        }
    }
    shown["metadata"] = metadata;
    shown["permissions"] = found.permissions.clone();
    shown["pauseReason"] = json!(found.pause_reason);
    shown["pausedAt"] = json!(found.paused_at);
    Ok(shown)
}

/// How a company is with one of the built-in agents. `scope` is what
/// whoever asks may read.
pub(crate) async fn shown(
    state: &AppState,
    scope: &ReadScope,
    company: Uuid,
    definition: &'static Definition,
) -> Result<Value, ApiError> {
    let found = state.store.built_in_agent(company, &definition.key).await?;
    let resources = match &found {
        Some(found) => resources(state, scope, definition, &found.agent).await?,
        None => Vec::new(),
    };
    Ok(json!({
        "definition": shown_definition(definition)?,
        "status": status(found.as_ref()),
        "agentId": found.as_ref().map(|found| found.agent.id),
        "agent": found.as_ref().map(shown_agent).transpose()?,
        "pauseReason": found.as_ref().and_then(|found| found.pause_reason.as_ref()),
        "resources": resources,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn each_built_in_agent_is_whole() {
        let mut keys = HashSet::new();
        for one in definitions() {
            assert!(keys.insert(&one.key), "{} is there twice", one.key);
            assert!(!one.default_instructions.trim().is_empty());
            assert!(!one.feature_keys.is_empty());
            if let Some(adapter) = &one.default_adapter_type {
                assert!(one.allowed_adapter_types.contains(adapter));
            }
            let Some(bundle) = &one.bundle else { continue };
            assert!(bundle.skill.text.starts_with("---\n"));
            let routine = &bundle.routine;
            let text = Some(routine.description);
            let used = routine_variables::in_step(&routine.title, text, &routine.variables);
            // No variable is left without a use, or used without being one.
            let sorted = |all: &[Value]| {
                let mut names: Vec<_> = all.iter().map(|one| one["name"].to_string()).collect();
                names.sort();
                names
            };
            assert_eq!(sorted(&used.unwrap()), sorted(&routine.variables));
        }
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn a_hash_is_that_of_the_original() {
        // From `stockHash({ b: [1, "x"], a: { d: null, c: true } })` in TS.
        let value = json!({ "b": [1, "x"], "a": { "d": null, "c": true } });
        assert_eq!(stable(&value), r#"{"a":{"c":true,"d":null},"b":[1,"x"]}"#);
        assert_eq!(
            stock_hash(&value),
            "sha256:582165beb9dc97d37ab12d65c9d5ff785e7a736798669e05ffc7ce355e8b3054"
        );
    }

    #[test]
    fn turning_a_routine_on_does_not_change_it() {
        let bundle = definition("summarizer").unwrap().bundle.as_ref().unwrap();
        let routine = &bundle.routine;
        let mut saved = json!({
            "title": routine.title,
            "description": routine.description,
            "priority": routine.priority,
            "concurrencyPolicy": routine.concurrency_policy,
            "catchUpPolicy": routine.catch_up_policy,
            "variables": routine.variables,
            "status": "active",
        });
        let trigger = |cron: &str| {
            json!({
                "id": "t",
                "kind": "schedule",
                "enabled": true,
                "label": routine.schedule.label,
                "cronExpression": cron,
                "timezone": "UTC",
            })
        };
        let webhook = json!({ "kind": "webhook", "label": "Another" });
        let daily = [webhook, trigger("0 8 * * *")];
        assert_eq!(routine_hash(&saved, &daily), bundle.routine_hash());
        let later = [trigger("0 9 * * *")];
        assert_ne!(routine_hash(&saved, &later), bundle.routine_hash());
        saved["priority"] = json!("high");
        assert_ne!(routine_hash(&saved, &daily), bundle.routine_hash());
    }

    #[test]
    fn a_schedule_is_named() {
        let label = |cron: &str| {
            schedule_label(&Schedule {
                label: String::new(),
                cron_expression: cron.to_owned(),
                timezone: "UTC".to_owned(),
            })
        };
        assert_eq!(label("0 9 * * 1"), "Weekly · Mon 09:00 UTC");
        assert_eq!(label("0 8 * * *"), "Weekly · UTC");
        assert_eq!(label("nonsense"), "Weekly · UTC");
    }

    #[test]
    fn an_adapter_needs_its_settings() {
        assert!(is_complete("process", &json!({ "command": "run" })));
        assert!(!is_complete("process", &json!({ "model": "large" })));
        assert!(is_complete("claude_local", &json!({ "model": "large" })));
        assert!(!is_complete("claude_local", &json!({ "model": " " })));
        assert!(!is_complete("http", &Value::Null));
    }
}
