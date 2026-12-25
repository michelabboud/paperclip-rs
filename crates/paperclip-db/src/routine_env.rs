//! The environment variables of a routine (P10 S5d): the secrets they name
//! are bound to the routine, and a run may use only what is bound. Mirrors
//! TS `syncEnvBindingsForTarget` and `readRoutineExecutionEnvironment`.
//!
//! An environment is kept in one form, which the server checks before it is
//! saved: each name has `plain`, `secret_ref` or `user_secret_ref`.

use paperclip_domain::Issue;
use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::{
    IssueCreator, SecretRef, Store, StoreError, StoreResult, UserSecretDeclarationRef,
    p10_canonical, p10_sha256_hex, parse_uuid,
};

/// What secrets are bound to.
pub const ROUTINE: &str = "routine";

/// What a run of a routine's task finds in its environment.
#[derive(Debug, Clone)]
pub struct RoutineRunEnv {
    pub routine_id: Uuid,
    pub env: Value,
    /// Whose own secrets this run may use. Nobody's when somebody else had
    /// a say in what the run does.
    pub person: Option<String>,
}

/// A company secret as bound to a routine. No `Debug`: it holds the value,
/// encrypted.
pub struct BoundSecret {
    pub id: Uuid,
    pub version: i64,
    pub provider: String,
    pub ciphertext: String,
}

/// Why a secret may not be used, as access events name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretRefused {
    NotBound,
    NotAllowed,
    Missing,
    NoSuchVersion,
}

fn entries(env: &Value) -> impl Iterator<Item = (&String, &Value)> {
    env.as_object().into_iter().flatten()
}

fn names_own_secrets(env: &Value) -> bool {
    entries(env).any(|(_, binding)| binding["type"] == "user_secret_ref")
}

/// A version selector as stored: "latest" or a number.
fn selector(binding: &Value) -> String {
    match &binding["version"] {
        Value::Number(version) => version.to_string(),
        _ => "latest".to_owned(),
    }
}

/// Whoever says what a routine does could have a person's own secrets
/// handed out. So while its environment names those, only that person
/// changes what it does (different from TS). Others may take them out, or
/// make it work for themselves: it then uses theirs. The operator of a local
/// installation has no name, and may.
pub(crate) fn check_own_secrets(
    before: &Value,
    after: &Value,
    by: &IssueCreator,
) -> StoreResult<()> {
    const SAYS: [&str; 9] = [
        "title",
        "description",
        "assigneeAgentId",
        "projectId",
        "goalId",
        "parentIssueId",
        "variables",
        "env",
        "responsibleUserId",
    ];
    if !names_own_secrets(&after["env"]) || SAYS.iter().all(|key| before[*key] == after[*key]) {
        return Ok(());
    }
    let person = after["responsibleUserId"].as_str();
    let theirs = match &by.user_id {
        Some(user) => person == Some(user.as_str()),
        None => by.agent_id.is_none(),
    };
    if theirs {
        return Ok(());
    }
    Err(StoreError::Conflict(
        "This routine uses its responsible person's own secrets, so only they can change what it \
         does"
            .to_owned(),
    ))
}

/// Bind the secrets this environment names to the routine, and no others.
pub(crate) async fn bind_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    routine_id: Uuid,
    env: &Value,
) -> StoreResult<()> {
    let (mut secrets, mut own) = (Vec::new(), Vec::new());
    for (name, binding) in entries(env) {
        let config_path = format!("env.{name}");
        let version_selector = Some(selector(binding));
        if binding["type"] == "secret_ref" {
            let id = binding["secretId"].as_str().unwrap_or_default();
            secrets.push(SecretRef {
                secret_id: parse_uuid("secretId", id)?,
                config_path,
                version_selector,
                required: None,
                label: None,
                projection_class: binding["projectionClass"].as_str().map(str::to_owned),
                projection_allowlist_key: None,
            });
        } else if binding["type"] == "user_secret_ref" {
            let found: Option<String> = sqlx::query_scalar(
                "SELECT id FROM user_secret_definitions \
                 WHERE company_id = ? AND key = ? AND deleted_at IS NULL",
            )
            .bind(company_id.to_string())
            .bind(binding["key"].as_str().unwrap_or_default().to_owned())
            .fetch_optional(&mut *conn)
            .await?;
            let found = found.ok_or_else(|| {
                StoreError::NotFound(format!("User secret definition not found for {name}"))
            })?;
            own.push(UserSecretDeclarationRef {
                definition_id: parse_uuid("id", &found)?,
                config_path,
                env_key: name.clone(),
                version_selector,
                required: binding["required"].as_bool(),
                allow_missing_override: binding["allowMissingOverride"].as_bool(),
                label: None,
            });
        }
    }
    let target = routine_id.to_string();
    Store::sync_secret_refs_on(conn, company_id, ROUTINE, &target, &secrets, true).await?;
    Store::sync_user_secret_declarations_on(conn, company_id, ROUTINE, &target, &own, true, None)
        .await?;
    Ok(())
}

/// What a task tells its agent to do, and which agent.
fn words_mark(title: &str, description: Option<&str>, assignee: Option<&str>) -> String {
    p10_sha256_hex(&p10_canonical(&json!({
        "title": title,
        "description": description,
        "assigneeAgentId": assignee,
    })))
}

/// The mark of a task that was just made.
pub(crate) async fn words_mark_on(conn: &mut AnyConnection, issue_id: Uuid) -> StoreResult<String> {
    let row = sqlx::query("SELECT title, description, assignee_agent_id FROM issues WHERE id = ?")
        .bind(issue_id.to_string())
        .fetch_one(&mut *conn)
        .await?;
    let title: String = row.try_get("title")?;
    let description: Option<String> = row.try_get("description")?;
    let assignee: Option<String> = row.try_get("assignee_agent_id")?;
    Ok(words_mark(
        &title,
        description.as_deref(),
        assignee.as_deref(),
    ))
}

/// Whether anybody but this person has said something on the task: in a
/// comment, a question or its answer, a decision, or an approval. Also when
/// it is deleted since. The task's agent may, where it is known to have
/// worked for this person then. For approvals that is not recorded; they
/// start no run. An acknowledgement in its name does not count: a model
/// without tools wrote it, from comments that are counted here themselves.
async fn others_spoke_on(
    conn: &mut AnyConnection,
    issue: &Issue,
    agent: &str,
    person: &str,
) -> StoreResult<bool> {
    let found: Option<i64> = sqlx::query_scalar(
        "WITH said (person, agent, works_for, run) AS ( \
           SELECT author_user_id, author_agent_id, on_behalf_of_user_id, created_by_run_id \
             FROM issue_comments WHERE issue_id = ?1 AND origin <> 'fast_response' \
           UNION ALL SELECT created_by_user_id, created_by_agent_id, NULL, source_run_id \
             FROM issue_thread_interactions WHERE company_id = ?4 AND issue_id = ?1 \
           UNION ALL SELECT resolved_by_user_id, resolved_by_agent_id, NULL, resolved_by_run_id \
             FROM issue_thread_interactions WHERE company_id = ?4 AND issue_id = ?1 \
           UNION ALL SELECT json_extract(q.result, item.fullkey || '.resolvedByUserId'), \
               json_extract(q.result, item.fullkey || '.resolvedByAgentId'), NULL, \
               json_extract(q.result, item.fullkey || '.resolvedByRunId') \
             FROM issue_thread_interactions q, json_each(q.result, '$.items') item \
             WHERE q.company_id = ?4 AND q.issue_id = ?1 \
           UNION ALL SELECT decided_by_user_id, origin_agent_id, NULL, origin_run_id \
             FROM decisions WHERE origin_issue_id = ?1 \
               OR id IN (SELECT decision_id FROM decision_target_issues WHERE issue_id = ?1) \
           UNION ALL SELECT created_by_user_id, created_by_agent_id, ?2, NULL \
             FROM issue_approvals WHERE issue_id = ?1 \
           UNION ALL SELECT a.requested_by_user_id, a.requested_by_agent_id, ?2, NULL \
             FROM approvals a JOIN issue_approvals l ON l.approval_id = a.id \
             WHERE l.issue_id = ?1 \
           UNION ALL SELECT a.decided_by_user_id, NULL, NULL, NULL \
             FROM approvals a JOIN issue_approvals l ON l.approval_id = a.id \
             WHERE l.issue_id = ?1 \
           UNION ALL SELECT c.author_user_id, c.author_agent_id, ?2, NULL \
             FROM approval_comments c JOIN issue_approvals l ON l.approval_id = c.approval_id \
             WHERE l.issue_id = ?1) \
         SELECT 1 FROM said LEFT JOIN heartbeat_runs h ON h.id = said.run \
         WHERE said.person <> ?2 OR said.works_for <> ?2 OR h.responsible_user_id <> ?2 \
           OR said.agent <> ?3 OR (said.agent IS NOT NULL \
             AND COALESCE(said.works_for, h.responsible_user_id) IS NULL) \
         LIMIT 1",
    )
    .bind(issue.id.to_string())
    .bind(person.to_owned())
    .bind(agent.to_owned())
    .bind(issue.company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

/// The number of a version, however it was written.
fn version_in(said: &Value) -> Option<i64> {
    let whole = |number: f64| (number.fract() == 0.0).then_some(number as i64);
    let number = said.as_i64().or_else(|| said.as_f64().and_then(whole));
    number.or_else(|| said.as_str()?.parse().ok())
}

impl Store {
    /// The environment for a run on this task, when a routine made it: as
    /// it was when the routine fired. For a secret that is deleted since, it
    /// has what the routine has under that name now, or nothing, as in TS.
    /// `issue` is the task as the run is told it: were it read again here,
    /// it could have changed in between.
    pub async fn routine_run_env(&self, issue: &Issue) -> StoreResult<Option<RoutineRunEnv>> {
        let (company_id, issue_id) = (issue.company_id, issue.id);
        let row = sqlx::query(
            "SELECT r.id, r.env, r.responsible_user_id, f.own_words_mark, v.snapshot FROM issues i \
             JOIN routines r ON r.id = i.origin_id AND r.company_id = i.company_id \
             LEFT JOIN routine_runs f ON f.id = i.origin_run_id AND f.routine_id = r.id \
             LEFT JOIN routine_revisions v ON v.id = f.routine_revision_id \
               AND v.routine_id = r.id \
             WHERE i.id = ? AND i.company_id = ? AND i.origin_kind = 'routine_execution'",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let stored = |column: &str| -> StoreResult<Value> {
            let raw: Option<String> = row.try_get(column)?;
            raw.map_or(Ok(Value::Null), |raw| {
                serde_json::from_str(&raw)
                    .map_err(|err| StoreError::InvalidJson(column.to_owned(), err.to_string()))
            })
        };
        let current = stored("env")?;
        let fired = stored("snapshot")?["routine"].take();
        let now_for: Option<String> = row.try_get("responsible_user_id")?;
        let (mut env, mut person) = if fired.is_object() {
            let person = fired["responsibleUserId"].as_str().map(str::to_owned);
            (fired["env"].clone(), person)
        } else {
            (current.clone(), now_for.clone())
        };
        let mut gone = Vec::new();
        for (name, binding) in entries(&env) {
            if binding["type"] != "secret_ref" || current[name]["secretId"] == binding["secretId"] {
                continue;
            }
            let there: Option<String> = sqlx::query_scalar(
                "SELECT id FROM company_secrets WHERE id = ? AND company_id = ? \
                 AND deleted_at IS NULL AND status <> 'deleted'",
            )
            .bind(binding["secretId"].as_str().unwrap_or_default().to_owned())
            .bind(company_id.to_string())
            .fetch_optional(self.pool())
            .await?;
            if there.is_none() {
                gone.push(name.clone());
            }
        }
        for name in gone {
            let now = current[&name].clone();
            if now["type"] == "user_secret_ref" && now_for != person {
                person = None;
            }
            if let Some(env) = env.as_object_mut() {
                if now.is_null() {
                    env.remove(&name);
                } else {
                    env.insert(name, now);
                }
            }
        }
        if entries(&env).next().is_none() {
            return Ok(None);
        }
        if names_own_secrets(&env)
            && let Some(theirs) = &person
        {
            let mark: Option<String> = row.try_get("own_words_mark")?;
            let agent = issue.assignee_agent_id.map(|id| id.to_string());
            let agent = agent.as_deref();
            let told = words_mark(&issue.title, issue.description.as_deref(), agent);
            let mut conn = self.pool().acquire().await?;
            if mark != Some(told)
                || others_spoke_on(&mut conn, issue, agent.unwrap_or_default(), theirs).await?
            {
                person = None;
            }
        }
        let routine_id = parse_uuid("id", &row.try_get::<String, _>("id")?)?;
        Ok(Some(RoutineRunEnv {
            routine_id,
            env,
            person,
        }))
    }

    /// The company secret this name of an environment stands for, if it is
    /// bound there: that of a routine or an agent, which `target` says. `allowed` holds the only bindings that may be
    /// used, for a run that is not trusted.
    pub async fn bound_secret(
        &self,
        company_id: Uuid,
        target: (&str, Uuid),
        name: &str,
        binding: &Value,
        allowed: Option<&[Uuid]>,
    ) -> StoreResult<Result<BoundSecret, SecretRefused>> {
        let secret_id = binding["secretId"].as_str().unwrap_or_default().to_owned();
        let bound: Option<String> = sqlx::query_scalar(
            "SELECT id FROM company_secret_bindings WHERE company_id = ? AND target_type = ? \
             AND target_id = ? AND config_path = ? AND secret_id = ?",
        )
        .bind(company_id.to_string())
        .bind(target.0)
        .bind(target.1.to_string())
        .bind(format!("env.{name}"))
        .bind(secret_id.clone())
        .fetch_optional(self.pool())
        .await?;
        let id = parse_uuid("secretId", &secret_id)?;
        // First, as a deleted secret takes its bindings along.
        let Some(secret) = self.get_active_company_secret(company_id, id).await? else {
            return Ok(Err(SecretRefused::Missing));
        };
        let Some(bound) = bound else {
            return Ok(Err(SecretRefused::NotBound));
        };
        let bound = parse_uuid("id", &bound)?;
        if allowed.is_some_and(|allowed| !allowed.contains(&bound)) {
            return Ok(Err(SecretRefused::NotAllowed));
        }
        let mut found = BoundSecret {
            id,
            version: secret.version,
            provider: secret.provider,
            ciphertext: secret.ciphertext,
        };
        let wanted = match &binding["version"] {
            Value::Null => None,
            Value::String(newest) if newest == "latest" => None,
            said => match version_in(said) {
                Some(wanted) => Some(wanted),
                None => return Ok(Err(SecretRefused::NoSuchVersion)),
            },
        };
        if let Some(wanted) = wanted.filter(|wanted| *wanted != found.version) {
            let material: Option<String> = sqlx::query_scalar(
                "SELECT material FROM company_secret_versions WHERE secret_id = ? \
                 AND version = ? AND revoked_at IS NULL \
                 AND status IN ('current', 'superseded')",
            )
            .bind(secret_id)
            .bind(wanted)
            .fetch_optional(self.pool())
            .await?;
            let Some(material) = material else {
                return Ok(Err(SecretRefused::NoSuchVersion));
            };
            let material: Value = serde_json::from_str(&material)
                .map_err(|err| StoreError::InvalidJson("material".to_owned(), err.to_string()))?;
            let Some(ciphertext) = material["ciphertext"].as_str() else {
                return Ok(Err(SecretRefused::NoSuchVersion));
            };
            (found.version, found.ciphertext) = (wanted, ciphertext.to_owned());
        }
        Ok(Ok(found))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_a_whole_number() {
        for (said, version) in [
            (json!(2), Some(2)),
            (json!(2.0), Some(2)),
            (json!("2"), Some(2)),
            (json!(2.5), None),
            (json!("newest"), None),
            (json!(true), None),
        ] {
            assert_eq!(version_in(&said), version, "{said}");
        }
    }
}
