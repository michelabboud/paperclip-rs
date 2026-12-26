//! What waits for a person: queues of it, by when to decide, and what was
//! laid aside (W4-14, W4-15). Mirrors TS `services/decision-queues.ts` and
//! `services/decision-retention.ts`.

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use sqlx::{AnyConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use super::resource_visibility::{
    ReadCondition, ReadScope, approval_read_condition, decision_read_condition,
    issue_read_condition, project_read_condition, run_read_condition,
};
use super::{
    Store, StoreError, StoreResult, fmt_time, int, json_text, new_id, now, opt_text, text,
};

/// The kinds of things that wait for a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    Approval,
    Decision,
    Interaction,
    JoinRequest,
    RecoveryAction,
    /// No longer made, but still there to be read.
    ProductivityReview,
    BlockerAttention,
    Review,
    FailedRun,
    BudgetAlert,
    AgentErrorAlert,
}

impl SourceKind {
    pub const ALL: [Self; 11] = [
        Self::Approval,
        Self::Decision,
        Self::Interaction,
        Self::JoinRequest,
        Self::RecoveryAction,
        Self::ProductivityReview,
        Self::BlockerAttention,
        Self::Review,
        Self::FailedRun,
        Self::BudgetAlert,
        Self::AgentErrorAlert,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approval => "approval",
            Self::Decision => "decision",
            Self::Interaction => "issue_thread_interaction",
            Self::JoinRequest => "join_request",
            Self::RecoveryAction => "recovery_action",
            Self::ProductivityReview => "productivity_review",
            Self::BlockerAttention => "blocker_attention",
            Self::Review => "review",
            Self::FailedRun => "failed_run",
            Self::BudgetAlert => "budget_alert",
            Self::AgentErrorAlert => "agent_error_alert",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == word)
    }

    /// When something last happened to it, if it can be laid aside: it is
    /// there, and it waits for somebody unless it was laid aside before.
    fn activity_sql(self) -> &'static str {
        match self {
            Self::Approval => {
                "SELECT updated_at AS at, 1 AS waits FROM approvals WHERE id = ? AND company_id = ?"
            }
            Self::Decision => {
                "SELECT updated_at AS at, 1 AS waits FROM decisions WHERE id = ? AND company_id = ?"
            }
            Self::Interaction => {
                "SELECT updated_at AS at, 1 AS waits FROM issue_thread_interactions \
                 WHERE id = ? AND company_id = ?"
            }
            Self::JoinRequest => {
                "SELECT updated_at AS at, 1 AS waits FROM join_requests \
                 WHERE id = ? AND company_id = ?"
            }
            Self::RecoveryAction => {
                "SELECT updated_at AS at, CASE WHEN status IN ('active', 'escalated') \
                   AND owner_type IN ('user', 'board') THEN 1 ELSE 0 END AS waits \
                 FROM issue_recovery_actions WHERE id = ? AND company_id = ?"
            }
            Self::ProductivityReview => {
                "SELECT updated_at AS at, 0 AS waits FROM issues WHERE id = ? AND company_id = ?"
            }
            Self::BlockerAttention => {
                // It stands for the task where the work hangs, which is often
                // not blocked itself, and can be cancelled.
                "SELECT t.updated_at AS at, CASE WHEN t.status <> 'done' \
                   AND EXISTS (WITH RECURSIVE up (id) AS (\
                     SELECT t.id \
                     UNION SELECT r.related_issue_id FROM up CROSS JOIN issue_relations r \
                       WHERE r.company_id = t.company_id AND r.issue_id = up.id \
                         AND r.type = 'blocks' \
                     UNION SELECT c.parent_id FROM up CROSS JOIN issues c \
                       WHERE c.id = up.id AND c.parent_id IS NOT NULL) \
                   SELECT 1 FROM up CROSS JOIN issues b WHERE b.id = up.id \
                     AND b.status = 'blocked') THEN 1 ELSE 0 END AS waits \
                 FROM issues t WHERE t.id = ? AND t.company_id = ?"
            }
            Self::Review => {
                "SELECT updated_at AS at, CASE WHEN status = 'in_review' THEN 1 ELSE 0 END \
                 AS waits FROM issues WHERE id = ? AND company_id = ?"
            }
            Self::FailedRun => {
                "SELECT COALESCE(finished_at, updated_at, created_at) AS at, 1 AS waits \
                 FROM heartbeat_runs WHERE id = ? AND company_id = ?"
            }
            Self::BudgetAlert => {
                "SELECT updated_at AS at, 1 AS waits FROM budget_incidents \
                 WHERE id = ? AND company_id = ?"
            }
            Self::AgentErrorAlert => {
                "SELECT updated_at AS at, CASE WHEN status = 'error' THEN 1 ELSE 0 END AS waits \
                 FROM agents WHERE id = ? AND company_id = ?"
            }
        }
    }
}

/// One thing that waits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Source {
    pub kind: SourceKind,
    pub id: String,
}

impl Source {
    /// Its kind and its id, as the activity log names it.
    fn name(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.id)
    }
}

/// Who looks at what waits.
#[derive(Debug, Clone)]
pub struct SourceReader {
    pub scope: ReadScope,
    /// The agent that asks. People see what belongs to no task as well.
    pub agent: Option<Uuid>,
    /// Whether they may let others join, and so see who wants to.
    pub sees_joins: bool,
}

/// Who changes something about it.
#[derive(Debug, Clone, Default)]
pub struct SourceWriter {
    pub agent: Option<Uuid>,
    pub user: Option<String>,
    pub run: Option<Uuid>,
    /// The person it is done for.
    pub responsible: Option<String>,
}

impl SourceWriter {
    fn kind(&self) -> &'static str {
        match (self.agent, &self.user) {
            (Some(_), _) => "agent",
            (None, Some(_)) => "user",
            (None, None) => "system",
        }
    }

    fn id(&self) -> String {
        match (self.agent, &self.user) {
            (Some(agent), _) => agent.to_string(),
            (None, Some(user)) => user.clone(),
            (None, None) => "decision_queue_seed".to_owned(),
        }
    }

    fn agent_id(&self) -> Option<String> {
        self.agent.map(|id| id.to_string())
    }

    fn user_id(&self) -> Option<String> {
        self.user.clone().filter(|_| self.agent.is_none())
    }

    fn run_id(&self) -> Option<String> {
        self.run.map(|id| id.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct NewQueue {
    pub key: String,
    pub title: String,
    pub description: Option<String>,
    pub retention_days: Option<i64>,
}

/// What of a queue is changed. The inner nothing takes a value away.
#[derive(Debug, Clone, Default)]
pub struct QueuePatch {
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub retention_days: Option<Option<i64>>,
    pub seed_rules_enabled: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct TriagePatch {
    pub decide_by: Option<Option<String>>,
    pub snoozed_until: Option<Option<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shelf {
    Keep(bool),
    Archive,
    Revive,
}

/// Who may read the source that the row `alias` names by `company_id`,
/// `source_kind` and `source_id`: whoever may read the task it belongs to.
/// What belongs to none is for people, but an agent sees its own failed runs
/// and the agents of the company.
pub(crate) fn source_read_condition(alias: &str, reader: &SourceReader) -> ReadCondition {
    let scope = &reader.scope;
    let named = |table: &str, row: &str| {
        format!(
            "SELECT 1 FROM {table} WHERE {row}.id = {alias}.source_id \
             AND {row}.company_id = {alias}.company_id"
        )
    };
    let for_people = match reader.agent {
        None => "TRUE",
        Some(_) => "FALSE",
    };
    let mut binds = Vec::new();
    let mut arms = String::new();
    let mut arm = |kinds: &[SourceKind], sql: String, values: Vec<String>| {
        let kinds: Vec<_> = kinds
            .iter()
            .map(|kind| format!("'{}'", kind.as_str()))
            .collect();
        arms.push_str(&format!(
            " WHEN {alias}.source_kind IN ({}) THEN {sql}",
            kinds.join(", ")
        ));
        binds.extend(values);
    };

    let approval = approval_read_condition("a", scope);
    arm(
        &[SourceKind::Approval],
        format!(
            "EXISTS ({} AND ({for_people} OR EXISTS (SELECT 1 FROM issue_approvals l \
             WHERE l.approval_id = a.id AND l.company_id = a.company_id)) AND {})",
            named("approvals a", "a"),
            approval.sql
        ),
        approval.binds,
    );
    let decision = decision_read_condition("d", scope);
    arm(
        &[SourceKind::Decision],
        format!(
            "EXISTS ({} AND {})",
            named("decisions d", "d"),
            decision.sql
        ),
        decision.binds,
    );
    let issue = issue_read_condition("i", scope);
    for (kinds, from, row) in [
        (
            vec![SourceKind::Interaction],
            "issue_thread_interactions t JOIN issues i ON i.id = t.issue_id",
            "t",
        ),
        (
            vec![SourceKind::RecoveryAction],
            "issue_recovery_actions t JOIN issues i ON i.id = t.source_issue_id",
            "t",
        ),
        (
            vec![
                SourceKind::ProductivityReview,
                SourceKind::BlockerAttention,
                SourceKind::Review,
            ],
            "issues i",
            "i",
        ),
    ] {
        let sql = format!(
            "EXISTS ({} AND i.hidden_at IS NULL AND {})",
            named(from, row),
            issue.sql
        );
        arm(&kinds, sql, issue.binds.clone());
    }
    let run = run_read_condition("hr", scope);
    let mut values = run.binds;
    let whose = match reader.agent {
        None => "TRUE",
        Some(agent) => {
            values.push(agent.to_string());
            "(hr.issue_id IS NOT NULL OR hr.agent_id = ?)"
        }
    };
    arm(
        &[SourceKind::FailedRun],
        format!(
            "EXISTS ({} AND {} AND {whose})",
            named("heartbeat_runs hr", "hr"),
            run.sql
        ),
        values,
    );
    arm(
        &[SourceKind::AgentErrorAlert],
        format!("EXISTS ({})", named("agents g", "g")),
        Vec::new(),
    );
    let joins = format!(
        "({for_people} AND {} AND EXISTS ({}))",
        if reader.sees_joins { "TRUE" } else { "FALSE" },
        named("join_requests o", "o")
    );
    arm(&[SourceKind::JoinRequest], joins, Vec::new());
    let project = project_read_condition("j", scope);
    let budgets = format!(
        "({for_people} AND EXISTS ({} AND (o.scope_type <> 'project' \
         OR EXISTS (SELECT 1 FROM projects j WHERE j.id = o.scope_id \
           AND j.company_id = o.company_id AND {}))))",
        named("budget_incidents o", "o"),
        project.sql
    );
    arm(&[SourceKind::BudgetAlert], budgets, project.binds);
    ReadCondition {
        sql: format!("(CASE{arms} ELSE FALSE END)"),
        binds,
    }
}

fn queue_from(row: &AnyRow, items: i64) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "key": text(row, "key")?,
        "title": text(row, "title")?,
        "description": opt_text(row, "description")?,
        "createdByType": text(row, "created_by_type")?,
        "createdByAgentId": opt_text(row, "created_by_agent_id")?,
        "createdByUserId": opt_text(row, "created_by_user_id")?,
        "createdByRunId": opt_text(row, "created_by_run_id")?,
        "retentionDays": super::opt_int(row, "retention_days")?,
        "seedRules": json_text(row, "seed_rules")?,
        "seedRulesEnabled": int(row, "seed_rules_enabled")? != 0,
        "itemCount": items,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn item_from(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "queueId": text(row, "queue_id")?,
        "sourceKind": text(row, "source_kind")?,
        "sourceId": text(row, "source_id")?,
        "addedByType": text(row, "added_by_type")?,
        "addedByAgentId": opt_text(row, "added_by_agent_id")?,
        "addedByUserId": opt_text(row, "added_by_user_id")?,
        "addedByRunId": opt_text(row, "added_by_run_id")?,
        "responsibleUserId": opt_text(row, "responsible_user_id")?,
        "createdAt": text(row, "created_at")?,
    }))
}

fn triage_from(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "sourceKind": text(row, "source_kind")?,
        "sourceId": text(row, "source_id")?,
        "decideBy": opt_text(row, "decide_by")?,
        "snoozedUntil": opt_text(row, "snoozed_until")?,
        "setByType": text(row, "set_by_type")?,
        "setByAgentId": opt_text(row, "set_by_agent_id")?,
        "setByUserId": opt_text(row, "set_by_user_id")?,
        "setByRunId": opt_text(row, "set_by_run_id")?,
        "responsibleUserId": opt_text(row, "responsible_user_id")?,
        "version": int(row, "version")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn retention_from(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "sourceKind": text(row, "source_kind")?,
        "sourceId": text(row, "source_id")?,
        "sourceActivityAt": text(row, "source_activity_at")?,
        "keep": int(row, "keep")? != 0,
        "archivedAt": opt_text(row, "archived_at")?,
        "archivedReason": opt_text(row, "archived_reason")?,
        "archivedByType": opt_text(row, "archived_by_type")?,
        "archivedByAgentId": opt_text(row, "archived_by_agent_id")?,
        "archivedByUserId": opt_text(row, "archived_by_user_id")?,
        "archivedByRunId": opt_text(row, "archived_by_run_id")?,
        "version": int(row, "version")?,
        "archiveVersion": int(row, "archive_version")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn no_queue() -> StoreError {
    StoreError::NotFound("Decision queue not found".to_owned())
}

/// An entry of the record of queues.
struct Event<'a> {
    action: &'a str,
    queue: Option<&'a str>,
    source: Option<&'a Source>,
    details: Value,
}

async fn note_on(
    conn: &mut AnyConnection,
    company: Uuid,
    by: &SourceWriter,
    event: &Event<'_>,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO decision_triage_events (id, company_id, queue_id, source_kind, source_id, \
         action, actor_type, actor_agent_id, actor_user_id, actor_run_id, responsible_user_id, \
         details, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(event.queue.map(str::to_owned))
    .bind(event.source.map(|source| source.kind.as_str().to_owned()))
    .bind(event.source.map(|source| source.id.clone()))
    .bind(event.action.to_owned())
    .bind(by.kind())
    .bind(by.agent_id())
    .bind(by.user_id())
    .bind(by.run_id())
    .bind(by.responsible.clone())
    .bind(event.details.to_string())
    .bind(fmt_time(now()))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn queue_on(conn: &mut AnyConnection, company: Uuid, key: &str) -> StoreResult<String> {
    let id: Option<String> =
        sqlx::query_scalar("SELECT id FROM decision_queues WHERE company_id = ? AND key = ?")
            .bind(company.to_string())
            .bind(key.to_owned())
            .fetch_optional(&mut *conn)
            .await?;
    id.ok_or_else(no_queue)
}

async fn touch_on(conn: &mut AnyConnection, queue: &str) -> StoreResult<()> {
    sqlx::query("UPDATE decision_queues SET updated_at = ? WHERE id = ?")
        .bind(fmt_time(now()))
        .bind(queue.to_owned())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

impl Store {
    async fn log_source_on(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        by: &SourceWriter,
        action: &str,
        on: (&str, &str),
        details: &Value,
    ) -> StoreResult<()> {
        self.log_activity_on(
            conn,
            company,
            by.kind(),
            &by.id(),
            action,
            on.0,
            on.1,
            by.agent,
            by.run,
            details,
        )
        .await
    }

    /// Whether the source is there and `reader` may read it.
    pub async fn source_readable(
        &self,
        company: Uuid,
        source: &Source,
        reader: &SourceReader,
    ) -> StoreResult<bool> {
        let readable = source_read_condition("q", reader);
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT q.source_id FROM (SELECT CAST(? AS TEXT) AS company_id, \
             CAST(? AS TEXT) AS source_kind, CAST(? AS TEXT) AS source_id) q WHERE {}",
            readable.sql
        )))
        .bind(company.to_string())
        .bind(source.kind.as_str())
        .bind(source.id.clone());
        for value in readable.binds {
            query = query.bind(value);
        }
        Ok(query.fetch_optional(self.pool()).await?.is_some())
    }

    /// The queues of a company, or the one with this key, with how much of
    /// what is in them `reader` may read.
    pub async fn decision_queues(
        &self,
        company: Uuid,
        key: Option<&str>,
        reader: &SourceReader,
    ) -> StoreResult<Vec<Value>> {
        let readable = source_read_condition("x", reader);
        let only = if key.is_some() { "AND q.key = ?" } else { "" };
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT q.*, (SELECT COUNT(*) FROM decision_queue_items x \
             WHERE x.queue_id = q.id AND {}) AS item_count FROM decision_queues q \
             WHERE q.company_id = ? {only} ORDER BY q.updated_at DESC, q.id DESC",
            readable.sql
        )));
        for value in readable.binds {
            query = query.bind(value);
        }
        query = query.bind(company.to_string());
        if let Some(key) = key {
            query = query.bind(key.to_owned());
        }
        let rows = query.fetch_all(self.pool()).await?;
        rows.iter()
            .map(|row| queue_from(row, int(row, "item_count")?))
            .collect()
    }

    /// Add a queue. False when there is one with this key, which stays as it
    /// is.
    pub async fn add_decision_queue(
        &self,
        company: Uuid,
        new: &NewQueue,
        by: &SourceWriter,
    ) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let id = new_id().to_string();
        let mut tx = self.begin_write().await?;
        let added = sqlx::query(
            "INSERT INTO decision_queues (id, company_id, key, title, description, \
             created_by_type, created_by_agent_id, created_by_user_id, created_by_run_id, \
             retention_days, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, key) DO NOTHING",
        )
        .bind(id.clone())
        .bind(company.to_string())
        .bind(new.key.clone())
        .bind(new.title.clone())
        .bind(new.description.clone())
        .bind(by.kind())
        .bind(by.agent_id())
        .bind(by.user_id())
        .bind(by.run_id())
        .bind(new.retention_days)
        .bind(stamp.clone())
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
        if added.rows_affected() == 0 {
            return Ok(false);
        }
        let details = json!({ "key": new.key });
        let event = Event {
            action: "queue.created",
            queue: Some(&id),
            source: None,
            details: details.clone(),
        };
        note_on(&mut tx, company, by, &event).await?;
        let on = ("decision_queue", id.as_str());
        self.log_source_on(&mut tx, company, by, "decision_queue.created", on, &details)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn change_decision_queue(
        &self,
        company: Uuid,
        key: &str,
        patch: &QueuePatch,
        by: &SourceWriter,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let id = queue_on(&mut tx, company, key).await?;
        let mut fields = Vec::new();
        if let Some(title) = &patch.title {
            sqlx::query("UPDATE decision_queues SET title = ? WHERE id = ?")
                .bind(title.clone())
                .bind(id.clone())
                .execute(&mut *tx)
                .await?;
            fields.push("title");
        }
        if let Some(description) = &patch.description {
            sqlx::query("UPDATE decision_queues SET description = ? WHERE id = ?")
                .bind(description.clone())
                .bind(id.clone())
                .execute(&mut *tx)
                .await?;
            fields.push("description");
        }
        if let Some(days) = patch.retention_days {
            sqlx::query("UPDATE decision_queues SET retention_days = ? WHERE id = ?")
                .bind(days)
                .bind(id.clone())
                .execute(&mut *tx)
                .await?;
            fields.push("retentionDays");
        }
        if let Some(enabled) = patch.seed_rules_enabled {
            sqlx::query("UPDATE decision_queues SET seed_rules_enabled = ? WHERE id = ?")
                .bind(i64::from(enabled))
                .bind(id.clone())
                .execute(&mut *tx)
                .await?;
            fields.push("seedRulesEnabled");
        }
        touch_on(&mut tx, &id).await?;
        let event = Event {
            action: "queue.updated",
            queue: Some(&id),
            source: None,
            details: json!({ "fields": fields }),
        };
        note_on(&mut tx, company, by, &event).await?;
        let details = json!({ "key": key, "fields": fields });
        let on = ("decision_queue", id.as_str());
        self.log_source_on(&mut tx, company, by, "decision_queue.updated", on, &details)
            .await?;
        Ok(tx.commit().await?)
    }

    /// What is in a queue, as far as `reader` may read it, newest first.
    pub async fn decision_queue_items(
        &self,
        company: Uuid,
        key: &str,
        reader: &SourceReader,
    ) -> StoreResult<Vec<Value>> {
        let mut conn = self.pool().acquire().await?;
        let queue = queue_on(&mut conn, company, key).await?;
        let readable = source_read_condition("x", reader);
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT x.* FROM decision_queue_items x WHERE x.queue_id = ? AND {} \
             ORDER BY x.created_at DESC, x.id DESC",
            readable.sql
        )))
        .bind(queue);
        for value in readable.binds {
            query = query.bind(value);
        }
        let rows = query.fetch_all(&mut *conn).await?;
        rows.iter().map(item_from).collect()
    }

    /// Put something in a queue. Returns the entry, and whether it is new.
    pub async fn add_to_decision_queue(
        &self,
        company: Uuid,
        key: &str,
        source: &Source,
        by: &SourceWriter,
    ) -> StoreResult<(Value, bool)> {
        let mut tx = self.begin_write().await?;
        let queue = queue_on(&mut tx, company, key).await?;
        let added = sqlx::query(
            "INSERT INTO decision_queue_items (id, company_id, queue_id, source_kind, source_id, \
             added_by_type, added_by_agent_id, added_by_user_id, added_by_run_id, \
             responsible_user_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (queue_id, source_kind, source_id) DO NOTHING",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(queue.clone())
        .bind(source.kind.as_str())
        .bind(source.id.clone())
        .bind(by.kind())
        .bind(by.agent_id())
        .bind(by.user_id())
        .bind(by.run_id())
        .bind(by.responsible.clone())
        .bind(fmt_time(now()))
        .execute(&mut *tx)
        .await?;
        let is_new = added.rows_affected() == 1;
        if is_new {
            touch_on(&mut tx, &queue).await?;
            let event = Event {
                action: "queue_item.added",
                queue: Some(&queue),
                source: Some(source),
                details: json!({}),
            };
            note_on(&mut tx, company, by, &event).await?;
            let details = json!({ "sourceKind": source.kind.as_str(), "sourceId": source.id });
            let on = ("decision_queue", queue.as_str());
            let action = "decision_queue_item.added";
            self.log_source_on(&mut tx, company, by, action, on, &details)
                .await?;
        }
        let row = sqlx::query(
            "SELECT * FROM decision_queue_items \
             WHERE queue_id = ? AND source_kind = ? AND source_id = ?",
        )
        .bind(queue)
        .bind(source.kind.as_str())
        .bind(source.id.clone())
        .fetch_one(&mut *tx)
        .await?;
        let item = item_from(&row)?;
        tx.commit().await?;
        Ok((item, is_new))
    }

    pub async fn take_from_decision_queue(
        &self,
        company: Uuid,
        key: &str,
        source: &Source,
        reason: Option<&str>,
        by: &SourceWriter,
    ) -> StoreResult<Value> {
        let mut tx = self.begin_write().await?;
        let queue = queue_on(&mut tx, company, key).await?;
        let row = sqlx::query(
            "DELETE FROM decision_queue_items \
             WHERE queue_id = ? AND source_kind = ? AND source_id = ? RETURNING *",
        )
        .bind(queue.clone())
        .bind(source.kind.as_str())
        .bind(source.id.clone())
        .fetch_optional(&mut *tx)
        .await?;
        let gone = || StoreError::NotFound("Decision queue item not found".to_owned());
        let item = item_from(&row.ok_or_else(gone)?)?;
        touch_on(&mut tx, &queue).await?;
        let mut details = json!({ "sourceKind": source.kind.as_str(), "sourceId": source.id });
        let mut said = json!({});
        if let Some(reason) = reason {
            details["reason"] = json!(reason);
            said["reason"] = json!(reason);
        }
        let event = Event {
            action: "queue_item.removed",
            queue: Some(&queue),
            source: Some(source),
            details: said,
        };
        note_on(&mut tx, company, by, &event).await?;
        let on = ("decision_queue", queue.as_str());
        let action = "decision_queue_item.removed";
        self.log_source_on(&mut tx, company, by, action, on, &details)
            .await?;
        tx.commit().await?;
        Ok(item)
    }

    pub async fn decision_triage(
        &self,
        company: Uuid,
        source: &Source,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT * FROM decision_triage \
             WHERE company_id = ? AND source_kind = ? AND source_id = ?",
        )
        .bind(company.to_string())
        .bind(source.kind.as_str())
        .bind(source.id.clone())
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(triage_from).transpose()
    }

    /// Say by when to decide, or put it off.
    pub async fn change_decision_triage(
        &self,
        company: Uuid,
        source: &Source,
        patch: &TriagePatch,
        by: &SourceWriter,
    ) -> StoreResult<Value> {
        let kind = source.kind.as_str();
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT decide_by, snoozed_until FROM decision_triage \
             WHERE company_id = ? AND source_kind = ? AND source_id = ?",
        )
        .bind(company.to_string())
        .bind(kind)
        .bind(source.id.clone())
        .fetch_optional(&mut *tx)
        .await?;
        let (was_by, was_until) = match &row {
            Some(row) => (opt_text(row, "decide_by")?, opt_text(row, "snoozed_until")?),
            None => (None, None),
        };
        let decide_by = patch.decide_by.clone().unwrap_or_else(|| was_by.clone());
        let until = patch.snoozed_until.clone();
        let until = until.unwrap_or_else(|| was_until.clone());
        let row = sqlx::query(
            "INSERT INTO decision_triage (id, company_id, source_kind, source_id, decide_by, \
             snoozed_until, set_by_type, set_by_agent_id, set_by_user_id, set_by_run_id, \
             responsible_user_id, version, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?) \
             ON CONFLICT (company_id, source_kind, source_id) DO UPDATE SET \
             decide_by = excluded.decide_by, snoozed_until = excluded.snoozed_until, \
             set_by_type = excluded.set_by_type, set_by_agent_id = excluded.set_by_agent_id, \
             set_by_user_id = excluded.set_by_user_id, set_by_run_id = excluded.set_by_run_id, \
             responsible_user_id = excluded.responsible_user_id, \
             version = decision_triage.version + 1, updated_at = excluded.updated_at \
             RETURNING *",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(kind)
        .bind(source.id.clone())
        .bind(decide_by.clone())
        .bind(until.clone())
        .bind(by.kind())
        .bind(by.agent_id())
        .bind(by.user_id())
        .bind(by.run_id())
        .bind(by.responsible.clone())
        .bind(stamp.clone())
        .bind(stamp)
        .fetch_one(&mut *tx)
        .await?;
        let saved = triage_from(&row)?;
        let event = Event {
            action: "triage.updated",
            queue: None,
            source: Some(source),
            details: json!({
                "previousDecideBy": was_by,
                "decideBy": decide_by,
                "previousSnoozedUntil": was_until,
                "snoozedUntil": until,
                "version": saved["version"],
            }),
        };
        note_on(&mut tx, company, by, &event).await?;
        let details = json!({
            "sourceKind": kind,
            "sourceId": source.id,
            "version": saved["version"],
        });
        let id = source.name();
        let on = ("attention_source", id.as_str());
        let action = "decision_triage.updated";
        self.log_source_on(&mut tx, company, by, action, on, &details)
            .await?;
        tx.commit().await?;
        Ok(saved)
    }

    /// Put these into a queue that fills itself, which is made when it is not
    /// there. False when somebody turned that off, or all were there.
    pub async fn seed_decision_queue(
        &self,
        company: Uuid,
        seed: &Value,
        sources: &[Source],
    ) -> StoreResult<bool> {
        let key = seed["key"].as_str().unwrap_or_default();
        let by = SourceWriter::default();
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let added = sqlx::query(
            "INSERT INTO decision_queues (id, company_id, key, title, description, \
             created_by_type, seed_rules, seed_rules_enabled, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'system', ?, 1, ?, ?) \
             ON CONFLICT (company_id, key) DO NOTHING",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(key.to_owned())
        .bind(seed["title"].as_str().unwrap_or(key).to_owned())
        .bind(seed["description"].as_str().map(str::to_owned))
        .bind(seed["rules"].to_string())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(
            "SELECT id, seed_rules_enabled FROM decision_queues WHERE company_id = ? AND key = ?",
        )
        .bind(company.to_string())
        .bind(key.to_owned())
        .fetch_one(&mut *tx)
        .await?;
        let queue = text(&row, "id")?;
        if int(&row, "seed_rules_enabled")? == 0 {
            return Ok(false);
        }
        let on = ("decision_queue", queue.as_str());
        if added.rows_affected() == 1 {
            let details = json!({ "key": key });
            let event = Event {
                action: "queue.seeded",
                queue: Some(&queue),
                source: None,
                details: details.clone(),
            };
            note_on(&mut tx, company, &by, &event).await?;
            self.log_source_on(&mut tx, company, &by, "decision_queue.seeded", on, &details)
                .await?;
        }
        let mut is_new = false;
        for source in sources {
            let kind = source.kind.as_str();
            let added = sqlx::query(
                "INSERT INTO decision_queue_items (id, company_id, queue_id, source_kind, \
                 source_id, added_by_type, created_at) VALUES (?, ?, ?, ?, ?, 'system', ?) \
                 ON CONFLICT (queue_id, source_kind, source_id) DO NOTHING",
            )
            .bind(new_id().to_string())
            .bind(company.to_string())
            .bind(queue.clone())
            .bind(kind)
            .bind(source.id.clone())
            .bind(stamp.clone())
            .execute(&mut *tx)
            .await?;
            if added.rows_affected() == 0 {
                continue;
            }
            is_new = true;
            let event = Event {
                action: "queue_item.seeded",
                queue: Some(&queue),
                source: Some(source),
                details: json!({ "seedKey": key }),
            };
            note_on(&mut tx, company, &by, &event).await?;
            let details = json!({ "sourceKind": kind, "sourceId": source.id, "seedKey": key });
            let action = "decision_queue_item.seeded";
            self.log_source_on(&mut tx, company, &by, action, on, &details)
                .await?;
        }
        tx.commit().await?;
        Ok(is_new)
    }

    /// Keep something in sight, lay it aside or take it back. None when it is
    /// gone, or never waited for anybody.
    pub async fn shelve_source(
        &self,
        company: Uuid,
        source: &Source,
        what: Shelf,
        by: &SourceWriter,
    ) -> StoreResult<Option<Value>> {
        let mut tx = self.begin_write().await?;
        let Some(before) = keep_state_on(&mut tx, company, source).await? else {
            return Ok(None);
        };
        let stamp = fmt_time(now());
        let id = text(&before, "id")?;
        let is_archived = opt_text(&before, "archived_at")?.is_some();
        let (row, action) = match what {
            Shelf::Archive if is_archived => (None, ""),
            Shelf::Revive if !is_archived => (None, ""),
            Shelf::Keep(keep) => {
                let row = sqlx::query(
                    "UPDATE decision_retention SET keep = ?, version = version + 1, \
                     updated_at = ? WHERE id = ? RETURNING *",
                )
                .bind(i64::from(keep))
                .bind(stamp)
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
                (Some(row), "decision_retention.keep_updated")
            }
            Shelf::Archive => {
                let row = sqlx::query(
                    "UPDATE decision_retention SET archived_at = ?, archived_reason = 'manual', \
                     archived_by_type = ?, archived_by_agent_id = ?, archived_by_user_id = ?, \
                     archived_by_run_id = ?, archive_version = archive_version + 1, \
                     version = version + 1, updated_at = ? WHERE id = ? RETURNING *",
                )
                .bind(stamp.clone())
                .bind(by.kind())
                .bind(by.agent_id())
                .bind(by.user_id())
                .bind(by.run_id())
                .bind(stamp)
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
                (Some(row), "decision_retention.archived")
            }
            Shelf::Revive => {
                let row = sqlx::query(
                    "UPDATE decision_retention SET archived_at = NULL, archived_reason = NULL, \
                     archived_by_type = NULL, archived_by_agent_id = NULL, \
                     archived_by_user_id = NULL, archived_by_run_id = NULL, \
                     tell_agent_id = NULL, tell_issue_id = NULL, revived_at = ?, \
                     version = version + 1, updated_at = ? WHERE id = ? RETURNING *",
                )
                .bind(stamp.clone())
                .bind(stamp)
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
                (Some(row), "decision_retention.revived")
            }
        };
        let saved = retention_from(row.as_ref().unwrap_or(&before))?;
        if row.is_some() {
            let mut details = json!({ "sourceKind": source.kind.as_str() });
            if let Shelf::Keep(keep) = what {
                details["keep"] = json!(keep);
            }
            let id = source.name();
            let on = ("attention_source", id.as_str());
            self.log_source_on(&mut tx, company, by, action, on, &details)
                .await?;
        }
        tx.commit().await?;
        Ok(Some(saved))
    }
}

/// Something that a person agreed to lay aside, as it was when they were asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reviewed {
    pub source: Source,
    pub version: i64,
    pub activity: String,
}

impl Reviewed {
    /// Whether nothing happened to it since, and it still waits. `at` is when
    /// something last did.
    fn is_as_it_was(&self, row: &AnyRow, at: &str) -> StoreResult<bool> {
        Ok(int(row, "version")? == self.version
            && at == self.activity
            && text(row, "source_activity_at")? == self.activity
            && opt_text(row, "archived_at")?.is_none())
    }
}

const RETENTION_OF: &str = "SELECT * FROM decision_retention \
                            WHERE company_id = ? AND source_kind = ? AND source_id = ?";

impl Store {
    /// How each of these stands: its version and when something last happened.
    /// None for what never waited for anybody or is gone.
    pub async fn shelf_states(
        &self,
        company: Uuid,
        sources: &[Source],
    ) -> StoreResult<Vec<Option<Value>>> {
        let mut tx = self.begin_write().await?;
        let mut states = Vec::with_capacity(sources.len());
        for source in sources {
            let row = keep_state_on(&mut tx, company, source).await?;
            states.push(row.as_ref().map(retention_from).transpose()?);
        }
        tx.commit().await?;
        Ok(states)
    }

    /// Whether something happened to it since a person was asked.
    pub async fn is_reviewed_stale(&self, company: Uuid, one: &Reviewed) -> StoreResult<bool> {
        let mut conn = self.pool().acquire().await?;
        let found = sqlx::query(one.source.kind.activity_sql())
            .bind(one.source.id.clone())
            .bind(company.to_string())
            .fetch_optional(&mut *conn)
            .await?;
        let row = sqlx::query(RETENTION_OF)
            .bind(company.to_string())
            .bind(one.source.kind.as_str())
            .bind(one.source.id.clone())
            .fetch_optional(&mut *conn)
            .await?;
        match (found, row) {
            (Some(found), Some(row)) => Ok(!one.is_as_it_was(&row, &text(&found, "at")?)?),
            _ => Ok(true),
        }
    }

    /// Lay all of these aside, as `person` agreed to. None of them when
    /// something happened to one meanwhile.
    pub async fn shelve_reviewed(
        &self,
        company: Uuid,
        reviewed: &[Reviewed],
        person: &str,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        for one in reviewed {
            let row = keep_state_on(&mut tx, company, &one.source).await?;
            let row = match row {
                Some(row) if one.is_as_it_was(&row, &text(&row, "source_activity_at")?)? => row,
                _ => return Err(StoreError::Conflict("archive_proposal_stale".to_owned())),
            };
            let stamp = fmt_time(now());
            sqlx::query(
                "UPDATE decision_retention SET archived_at = ?, \
                 archived_reason = 'accepted_proposal', archived_by_type = 'user', \
                 archived_by_agent_id = NULL, archived_by_user_id = ?, archived_by_run_id = NULL, \
                 archive_version = archive_version + 1, version = version + 1, updated_at = ? \
                 WHERE id = ?",
            )
            .bind(stamp.clone())
            .bind(person.to_owned())
            .bind(stamp)
            .bind(text(&row, "id")?)
            .execute(&mut *tx)
            .await?;
            self.log_activity_on(
                &mut tx,
                company,
                "system",
                "decision-archive-proposal",
                "decision_retention.archived",
                "attention_source",
                &one.source.name(),
                None,
                None,
                &json!({
                    "sourceKind": one.source.kind.as_str(),
                    "reason": "accepted_proposal",
                    "decidedByUserId": person,
                }),
            )
            .await?;
        }
        Ok(tx.commit().await?)
    }
}

/// Something laid aside of which the agent that asked does not know yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShelfNotice {
    id: String,
    pub agent: Uuid,
    pub issue: Option<Uuid>,
    pub source_kind: String,
    pub source_id: String,
    pub archive_version: i64,
}

impl Store {
    /// Lay something aside on which nothing happened since `before`, and
    /// remember to tell the agent that asked, on which task. False when it is
    /// kept, was laid aside already, or somebody took it back since.
    pub async fn shelve_idle_source(
        &self,
        company: Uuid,
        source: &Source,
        before: OffsetDateTime,
        asked_by: Option<(Uuid, Uuid)>,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let Some(state) = keep_state_on(&mut tx, company, source).await? else {
            return Ok(false);
        };
        let stamp = fmt_time(now());
        let version: Option<i64> = sqlx::query_scalar(
            "UPDATE decision_retention SET archived_at = ?, archived_reason = 'idle_ttl', \
             archived_by_type = 'system', archive_version = archive_version + 1, \
             version = version + 1, tell_agent_id = ?, tell_issue_id = ?, updated_at = ? \
             WHERE id = ? AND keep = 0 AND archived_at IS NULL AND source_activity_at <= ? \
             AND (revived_at IS NULL OR revived_at <= ?) \
             RETURNING archive_version",
        )
        .bind(stamp.clone())
        .bind(asked_by.map(|(agent, _)| agent.to_string()))
        .bind(asked_by.map(|(_, issue)| issue.to_string()))
        .bind(stamp)
        .bind(text(&state, "id")?)
        .bind(fmt_time(before))
        .bind(fmt_time(before))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(version) = version else {
            return Ok(false);
        };
        self.log_activity_on(
            &mut tx,
            company,
            "system",
            "decision-retention-sweeper",
            "decision_retention.auto_archived",
            "attention_source",
            &source.name(),
            None,
            None,
            &json!({ "sourceKind": source.kind.as_str(), "archiveVersion": version }),
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn shelf_notices(&self, company: Uuid) -> StoreResult<Vec<ShelfNotice>> {
        let rows = sqlx::query(
            "SELECT id, tell_agent_id, tell_issue_id, source_kind, source_id, archive_version \
             FROM decision_retention WHERE company_id = ? AND tell_agent_id IS NOT NULL \
             ORDER BY archived_at, id",
        )
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?;
        let notice = |row: &AnyRow| {
            let issue = opt_text(row, "tell_issue_id")?;
            Ok(ShelfNotice {
                id: text(row, "id")?,
                agent: super::parse_uuid("tell_agent_id", &text(row, "tell_agent_id")?)?,
                issue: issue
                    .map(|id| super::parse_uuid("tell_issue_id", &id))
                    .transpose()?,
                source_kind: text(row, "source_kind")?,
                source_id: text(row, "source_id")?,
                archive_version: int(row, "archive_version")?,
            })
        };
        rows.iter().map(notice).collect()
    }

    /// The agents know of these now.
    pub async fn shelf_told(&self, notices: &[ShelfNotice]) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        for notice in notices {
            sqlx::query(
                "UPDATE decision_retention SET tell_agent_id = NULL, tell_issue_id = NULL \
                 WHERE id = ? AND archive_version = ?",
            )
            .bind(notice.id.clone())
            .bind(notice.archive_version)
            .execute(&mut *tx)
            .await?;
        }
        Ok(tx.commit().await?)
    }
}

/// The row for a source, as new as the source is.
async fn keep_state_on(
    conn: &mut AnyConnection,
    company: Uuid,
    source: &Source,
) -> StoreResult<Option<AnyRow>> {
    let kind = source.kind.as_str();
    let found = sqlx::query(source.kind.activity_sql())
        .bind(source.id.clone())
        .bind(company.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    let Some(found) = found else {
        return Ok(None);
    };
    let (at, waits) = (text(&found, "at")?, int(&found, "waits")? != 0);
    let known = sqlx::query(RETENTION_OF)
        .bind(company.to_string())
        .bind(kind)
        .bind(source.id.clone())
        .fetch_optional(&mut *conn)
        .await?;
    let stamp = fmt_time(now());
    match known {
        None if !waits => return Ok(None),
        None => {
            sqlx::query(
                "INSERT INTO decision_retention (id, company_id, source_kind, source_id, \
                 source_activity_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company.to_string())
            .bind(kind)
            .bind(source.id.clone())
            .bind(at)
            .bind(stamp.clone())
            .bind(stamp)
            .execute(&mut *conn)
            .await?;
        }
        Some(row) if row.try_get::<String, _>("source_activity_at")? == at => {
            return Ok(Some(row));
        }
        Some(row) => {
            sqlx::query(
                "UPDATE decision_retention SET source_activity_at = ?, version = version + 1, \
                 updated_at = ? WHERE id = ?",
            )
            .bind(at)
            .bind(stamp)
            .bind(text(&row, "id")?)
            .execute(&mut *conn)
            .await?;
        }
    }
    let row = sqlx::query(RETENTION_OF)
        .bind(company.to_string())
        .bind(kind)
        .bind(source.id.clone())
        .fetch_one(&mut *conn)
        .await?;
    Ok(Some(row))
}
