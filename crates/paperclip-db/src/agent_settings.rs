//! The settings of an agent, their history, and what it is allowed (P15,
//! plan `docs/plans/parity/p15-agent-settings-history.md`). Whoever writes
//! settings notes the change in the same transaction. Mirrors TS
//! `lib/agent-records.ts`, `services/agent-configuration.ts` and
//! `lib/agent-permissions.ts`.

use paperclip_domain::appearance::Appearance;
use paperclip_domain::redaction::REDACTED;
use serde_json::{Map, Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::used_up::Waiting;
use super::{
    IssueCreator, Store, StoreError, StoreResult, fmt_time, int, json_text, new_id, now, opt_json,
    opt_text, parse_uuid, text,
};

/// Hides what may be a secret in settings.
pub type SettingsMask = fn(&Value) -> Value;

/// Until the server says how to mask, nothing of the settings is kept.
pub(super) fn hide_all(_: &Value) -> Value {
    json!(REDACTED)
}

/// The newest revisions that a list shows.
const MOST_LISTED: i64 = 100;

/// What a revision compares (TS `CONFIG_REVISION_FIELDS`).
const FIELDS: [&str; 13] = [
    "name",
    "role",
    "title",
    "icon",
    "appearance",
    "reportsTo",
    "capabilities",
    "adapterType",
    "adapterConfig",
    "runtimeConfig",
    "defaultEnvironmentId",
    "budgetMonthlyCents",
    "metadata",
];

/// Those of them that may hold secrets.
pub const MASKED_FIELDS: [&str; 3] = ["adapterConfig", "runtimeConfig", "metadata"];

const SETTINGS_CHANGED: &str = "Agent configuration changed while you were editing. Reload the \
     saved configuration and apply your changes again.";

/// Who changes settings, and how.
#[derive(Debug, Clone, Default)]
pub struct SettingsChange {
    pub by: IssueCreator,
    /// Where the change comes from, as history shows it.
    pub source: Option<&'static str>,
    pub rolled_back_from: Option<Uuid>,
    /// The settings the change was made from. Others have changed them when
    /// they are not these any more.
    pub from: Option<Value>,
}

impl SettingsChange {
    pub(super) fn of(source: &'static str, by: &IssueCreator) -> Self {
        Self {
            by: by.clone(),
            source: Some(source),
            ..Self::default()
        }
    }
}

/// An agent's settings as they are saved, secrets included.
#[derive(Debug, Clone)]
pub struct AgentSettings {
    pub id: Uuid,
    pub company_id: Uuid,
    pub status: String,
    pub settings: Value,
    /// Normalized, see [`normal_permissions`].
    pub permissions: Value,
    pub updated_at: String,
}

const COLUMNS: &str = "id, company_id, name, role, title, icon, status, reports_to, \
     capabilities, adapter_type, adapter_config, runtime_config, default_environment_id, \
     budget_monthly_cents, metadata, permissions, updated_at, appearance";

fn settings_from(row: &AnyRow) -> StoreResult<AgentSettings> {
    let role = text(row, "role")?;
    let id = parse_uuid("id", &text(row, "id")?)?;
    Ok(AgentSettings {
        id,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        status: text(row, "status")?,
        settings: json!({
            "name": text(row, "name")?,
            "role": role,
            "title": opt_text(row, "title")?,
            "icon": opt_text(row, "icon")?,
            "appearance": Appearance::of(opt_text(row, "appearance")?.as_deref(), id),
            "reportsTo": opt_text(row, "reports_to")?,
            "capabilities": opt_text(row, "capabilities")?,
            "adapterType": text(row, "adapter_type")?,
            "adapterConfig": json_text(row, "adapter_config")?,
            "runtimeConfig": json_text(row, "runtime_config")?,
            "defaultEnvironmentId": opt_text(row, "default_environment_id")?,
            "budgetMonthlyCents": int(row, "budget_monthly_cents")?,
            "metadata": opt_json(row, "metadata")?,
        }),
        permissions: normal_permissions(&json_text(row, "permissions")?, &role),
        updated_at: text(row, "updated_at")?,
    })
}

pub(super) async fn settings_on(conn: &mut AnyConnection, id: Uuid) -> StoreResult<AgentSettings> {
    let sql = format!("SELECT {COLUMNS} FROM agents WHERE id = ?");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("agent {id}")))?;
    settings_from(&row)
}

/// Whether the settings are still those a change was made from.
pub(super) fn require_unchanged(now: &AgentSettings, change: &SettingsChange) -> StoreResult<()> {
    match &change.from {
        Some(from) if *from != now.settings => {
            Err(StoreError::Conflict(SETTINGS_CHANGED.to_owned()))
        }
        _ => Ok(()),
    }
}

/// Refuse a manager who reports to this agent (TS `assertNoCycle`).
pub(super) async fn require_no_cycle(
    conn: &mut AnyConnection,
    id: Uuid,
    manager: Uuid,
) -> StoreResult<()> {
    let mut seen = std::collections::BTreeSet::new();
    let mut next = Some(manager.to_string());
    while let Some(at) = next {
        if at == id.to_string() {
            let why = if manager == id {
                "Agent cannot report to itself"
            } else {
                "Reporting relationship would create cycle"
            };
            return Err(StoreError::Conflict(why.to_owned()));
        }
        next = sqlx::query_scalar("SELECT reports_to FROM agents WHERE id = ?")
            .bind(&at)
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
        if !seen.insert(at) {
            break;
        }
    }
    Ok(())
}

fn revision_from(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "agentId": text(row, "agent_id")?,
        "createdByAgentId": opt_text(row, "created_by_agent_id")?,
        "createdByUserId": opt_text(row, "created_by_user_id")?,
        "source": text(row, "source")?,
        "rolledBackFromRevisionId": opt_text(row, "rolled_back_from_revision_id")?,
        "changedKeys": json_text(row, "changed_keys")?,
        "beforeConfig": json_text(row, "before_config")?,
        "afterConfig": json_text(row, "after_config")?,
        "createdAt": text(row, "created_at")?,
    }))
}

/// Whether what an agent is allowed marks it as one of low trust (TS
/// `permissionsImplyLowTrust`).
fn implies_low_trust(permissions: &Value) -> bool {
    const LOW: &str = "low_trust_review";
    let policy = &permissions["authorizationPolicy"];
    [permissions, policy]
        .iter()
        .any(|at| at["trustPreset"] == LOW || at["reviewPreset"]["id"] == LOW)
        || policy["trustBoundary"].is_object()
}

/// Who turned off that a CEO hires. Other writes save a `false` without
/// meaning it, so that one counts only together with this.
const HIRING_DENIED: &str = "ceoHiringDeniedBy";

fn hiring_denial(permissions: &Value) -> Option<Value> {
    let denial = &permissions[HIRING_DENIED];
    let by = denial["actorType"].as_str();
    (matches!(by, Some("user" | "agent")) && denial["at"].is_string()).then(|| {
        json!({
            "actorType": denial["actorType"],
            "actorId": denial["actorId"].as_str(),
            "at": denial["at"],
        })
    })
}

/// What an agent is allowed, with what is not said filled in (TS
/// `normalizeAgentPermissions` for stored rows).
pub fn normal_permissions(stored: &Value, role: &str) -> Value {
    let low = implies_low_trust(stored);
    let is_ceo = role == "ceo";
    let denial = hiring_denial(stored);
    let mut all: Map<String, Value> = stored.as_object().cloned().unwrap_or_default();
    all.remove(HIRING_DENIED);
    let hires = match all.get("canCreateAgents").and_then(Value::as_bool) {
        Some(false) if is_ceo && denial.is_none() => !low,
        Some(said) => said,
        None => is_ceo && !low,
    };
    if let Some(denial) = denial.filter(|_| !hires) {
        all.insert(HIRING_DENIED.to_owned(), denial);
    }
    let skills = all.get("canCreateSkills").and_then(Value::as_bool);
    all.insert("canCreateAgents".to_owned(), json!(hires));
    all.insert("canCreateSkills".to_owned(), json!(skills.unwrap_or(true)));
    Value::Object(all)
}

/// A change to what an agent is allowed.
#[derive(Debug, Clone, Default)]
pub struct PermissionsChange {
    pub can_create_agents: bool,
    pub can_create_skills: Option<bool>,
    pub can_assign_tasks: bool,
    pub trust_preset: Option<String>,
    pub authorization_policy: Option<Value>,
    /// Whoever changes it may assign tasks, so may let others.
    pub may_give_assigning: bool,
    /// The person who changes it.
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionsOutcome {
    /// Whether it may assign tasks now.
    Saved(bool),
    /// It waits for its approval, or has left.
    WrongStatus,
    /// It is no active member of the company.
    NoMember,
    /// Nobody gives what they do not have.
    NotTheirsToGive,
}

const ASSIGN: &str = "tasks:assign";

impl Store {
    /// The same store, which keeps settings in history as `mask` shows them.
    pub fn with_settings_mask(mut self, mask: SettingsMask) -> Self {
        self.settings_mask = mask;
        self
    }

    /// Note what a change did to the settings of an agent. Whether it did
    /// anything.
    pub(super) async fn note_settings_on(
        &self,
        conn: &mut AnyConnection,
        before: &AgentSettings,
        change: &SettingsChange,
    ) -> StoreResult<bool> {
        let after = settings_on(conn, before.id).await?;
        let changed: Vec<&str> = FIELDS
            .into_iter()
            .filter(|field| before.settings[field] != after.settings[field])
            .collect();
        if changed.is_empty() {
            return Ok(false);
        }
        let kept = |settings: &Value| {
            let mut kept = settings.clone();
            for field in MASKED_FIELDS {
                kept[field] = match &settings[field] {
                    Value::Null => Value::Null,
                    said => (self.settings_mask)(said),
                };
            }
            kept.to_string()
        };
        sqlx::query(
            "INSERT INTO agent_config_revisions (id, company_id, agent_id, created_by_agent_id, \
             created_by_user_id, source, rolled_back_from_revision_id, changed_keys, \
             before_config, after_config, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(before.company_id.to_string())
        .bind(before.id.to_string())
        .bind(change.by.agent_id.map(|id| id.to_string()))
        .bind(change.by.user_id.as_deref())
        .bind(change.source.unwrap_or("patch"))
        .bind(change.rolled_back_from.map(|id| id.to_string()))
        .bind(json!(changed).to_string())
        .bind(kept(&before.settings))
        .bind(kept(&after.settings))
        .bind(fmt_time(now()))
        .execute(&mut *conn)
        .await?;
        // The sign-in of the host is another one for each program.
        let account = |settings: &Value| {
            let named = settings["runtimeConfig"]["aiConnection"].clone();
            (named, settings["adapterType"].clone())
        };
        if account(&before.settings) != account(&after.settings) {
            // What waits for the account it had goes by the new one.
            let agent = change.by.agent_id.map(|id| id.to_string());
            let (kind, who) = match (&agent, change.by.user_id.as_deref()) {
                (Some(agent), _) => ("agent", agent.as_str()),
                (None, Some(user)) => ("user", user),
                (None, None) => ("system", "provider-limit-wait"),
            };
            let by = (kind, who, "ai_connection_changed");
            self.let_go_on(conn, before.company_id, Waiting::Of(before.id), by)
                .await?;
        }
        Ok(true)
    }

    pub async fn agent_settings(&self, id: Uuid) -> StoreResult<AgentSettings> {
        let mut conn = self.pool.acquire().await?;
        settings_on(&mut conn, id).await
    }

    /// Those of all agents of a company that have not left.
    pub async fn company_agent_settings(&self, company: Uuid) -> StoreResult<Vec<AgentSettings>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM agents WHERE company_id = ? AND status <> 'terminated' \
             ORDER BY created_at, id"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(settings_from).collect()
    }

    /// The newest changes to the settings of an agent, the latest first.
    pub async fn agent_revisions(&self, agent: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT * FROM agent_config_revisions WHERE agent_id = ? \
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(agent.to_string())
        .bind(MOST_LISTED)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(revision_from).collect()
    }

    pub async fn agent_revision(&self, agent: Uuid, id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT * FROM agent_config_revisions WHERE agent_id = ? AND id = ?")
            .bind(agent.to_string())
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(revision_from).transpose()
    }

    /// Change what an agent is allowed, and its right to assign tasks with
    /// it (TS `updatePermissions` and what its route does after it).
    pub async fn set_agent_permissions(
        &self,
        id: Uuid,
        change: &PermissionsChange,
    ) -> StoreResult<PermissionsOutcome> {
        let mut tx = self.begin_write().await?;
        let row =
            sqlx::query("SELECT company_id, role, status, permissions FROM agents WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| StoreError::NotFound(format!("agent {id}")))?;
        let (company, role) = (text(&row, "company_id")?, text(&row, "role")?);
        let status = text(&row, "status")?;
        if status == "pending_approval" || status == "terminated" {
            return Ok(PermissionsOutcome::WrongStatus);
        }
        let mut saved = json_text(&row, "permissions")?;
        if !saved.is_object() {
            saved = json!({});
        }
        let stamp = fmt_time(now());
        let hires = change.can_create_agents;
        saved["canCreateAgents"] = json!(hires);
        if role == "ceo" && !hires && hiring_denial(&saved).is_none() {
            saved[HIRING_DENIED] = json!({
                "actorType": "user", "actorId": change.user_id, "at": stamp,
            });
        }
        if let Some(skills) = change.can_create_skills {
            saved["canCreateSkills"] = json!(skills);
        }
        if let Some(preset) = &change.trust_preset {
            saved["trustPreset"] = json!(preset);
        }
        if let Some(policy) = &change.authorization_policy {
            saved["authorizationPolicy"] = policy.clone();
        }
        let saved = normal_permissions(&saved, &role);
        sqlx::query("UPDATE agents SET permissions = ?, updated_at = ? WHERE id = ?")
            .bind(saved.to_string())
            .bind(&stamp)
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;

        let member: Option<String> = sqlx::query_scalar(
            "SELECT status FROM company_memberships \
             WHERE company_id = ? AND principal_type = 'agent' AND principal_id = ?",
        )
        .bind(&company)
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        match member.as_deref() {
            Some("active") => {}
            // Somebody took it out of the company. That is changed there.
            Some(_) => return Ok(PermissionsOutcome::NoMember),
            None => {
                sqlx::query(
                    "INSERT INTO company_memberships (id, company_id, principal_type, \
                     principal_id, status, membership_role, created_at, updated_at) \
                     VALUES (?, ?, 'agent', ?, 'active', 'member', ?, ?)",
                )
                .bind(new_id().to_string())
                .bind(&company)
                .bind(id.to_string())
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
            }
        }
        let assigns = role == "ceo" || hires || change.can_assign_tasks;
        let had: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM principal_permission_grants WHERE company_id = ? \
             AND principal_type = 'agent' AND principal_id = ? AND permission_key = ? \
             AND scope IS NULL",
        )
        .bind(&company)
        .bind(id.to_string())
        .bind(ASSIGN)
        .fetch_one(&mut *tx)
        .await?;
        let mut gives = assigns && had == 0;
        if gives && !change.may_give_assigning {
            if hires || change.can_assign_tasks {
                return Ok(PermissionsOutcome::NotTheirsToGive);
            }
            // Nobody asked for it: it goes with being the CEO.
            gives = false;
        }
        let assigns = gives || (had > 0 && assigns);
        // Turned off, no right that was given by name keeps either going.
        for (key, taken) in [("agents:create", !hires), (ASSIGN, !assigns || gives)] {
            if taken {
                sqlx::query(
                    "DELETE FROM principal_permission_grants WHERE company_id = ? \
                     AND principal_type = 'agent' AND principal_id = ? AND permission_key = ?",
                )
                .bind(&company)
                .bind(id.to_string())
                .bind(key)
                .execute(&mut *tx)
                .await?;
            }
        }
        if gives {
            sqlx::query(
                "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
                 principal_id, permission_key, scope, granted_by_user_id, created_at, updated_at) \
                 VALUES (?, ?, 'agent', ?, ?, NULL, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(&company)
            .bind(id.to_string())
            .bind(ASSIGN)
            .bind(change.user_id.as_deref())
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(PermissionsOutcome::Saved(assigns))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_not_said_about_an_agent_is_filled_in() {
        let denial = json!({ "actorType": "user", "actorId": "u", "at": "t" });
        for (stored, role, hires) in [
            (json!({}), "general", false),
            (json!({}), "ceo", true),
            (json!({ "canCreateAgents": true }), "general", true),
            // Without a note of who meant it, that holds back no CEO.
            (json!({ "canCreateAgents": false }), "ceo", true),
            (
                json!({ "canCreateAgents": false, "ceoHiringDeniedBy": denial }),
                "ceo",
                false,
            ),
            (json!({ "trustPreset": "low_trust_review" }), "ceo", false),
            (
                json!({ "authorizationPolicy": { "trustBoundary": {} } }),
                "ceo",
                false,
            ),
            (json!(null), "general", false),
        ] {
            let all = normal_permissions(&stored, role);
            assert_eq!(all["canCreateAgents"], hires, "{stored} {role}");
            assert_eq!(all["canCreateSkills"], true);
            let kept = !hires && stored.get("ceoHiringDeniedBy").is_some();
            assert_eq!(all.get("ceoHiringDeniedBy").is_some(), kept, "{stored}");
        }
    }
}
