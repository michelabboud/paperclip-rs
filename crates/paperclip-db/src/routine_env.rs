//! The environment variables of a routine (P10 S5d): the secrets they name
//! are bound to the routine, and a run may use only what is bound. Mirrors
//! TS `syncEnvBindingsForTarget` and `readRoutineExecutionEnvironment`.
//!
//! An environment is kept in one form, which the server checks before it is
//! saved: each name has `plain`, `secret_ref` or `user_secret_ref`.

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
pub(crate) async fn words_mark_on(conn: &mut AnyConnection, issue_id: Uuid) -> StoreResult<String> {
    let row = sqlx::query("SELECT title, description, assignee_agent_id FROM issues WHERE id = ?")
        .bind(issue_id.to_string())
        .fetch_one(&mut *conn)
        .await?;
    let field = |name: &str| -> StoreResult<Option<String>> { Ok(row.try_get(name)?) };
    Ok(p10_sha256_hex(&p10_canonical(&json!({
        "title": field("title")?,
        "description": field("description")?,
        "assigneeAgentId": field("assignee_agent_id")?,
    }))))
}

/// Whether the task still says what it was made with, and nobody but this
/// person and its own agent has written under it.
async fn says_the_same_on(
    conn: &mut AnyConnection,
    issue_id: Uuid,
    mark: &str,
    person: &str,
) -> StoreResult<bool> {
    if words_mark_on(conn, issue_id).await? != mark {
        return Ok(false);
    }
    let other: Option<String> = sqlx::query_scalar(
        "SELECT c.id FROM issue_comments c JOIN issues i ON i.id = c.issue_id \
         WHERE c.issue_id = ? AND ((c.author_user_id IS NOT NULL AND c.author_user_id <> ?) \
           OR (c.author_agent_id IS NOT NULL \
             AND c.author_agent_id <> COALESCE(i.assignee_agent_id, ''))) \
         LIMIT 1",
    )
    .bind(issue_id.to_string())
    .bind(person.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(other.is_none())
}

impl Store {
    /// The environment for a run on this task, when a routine made it: as
    /// it was when the routine fired. For a secret that is deleted since, it
    /// has what the routine has under that name now, or nothing, as in TS.
    pub async fn routine_run_env(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<Option<RoutineRunEnv>> {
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
            let mut conn = self.pool().acquire().await?;
            let same = match mark {
                Some(mark) => says_the_same_on(&mut conn, issue_id, &mark, theirs).await?,
                None => false,
            };
            if !same {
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

    /// The company secret this name of a routine's environment stands for,
    /// if it is bound there. `allowed` holds the only bindings that may be
    /// used, for a run that is not trusted.
    pub async fn routine_secret(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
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
        .bind(ROUTINE)
        .bind(routine_id.to_string())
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
        let wanted = binding["version"].as_i64();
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
