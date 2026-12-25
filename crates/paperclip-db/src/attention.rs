//! What the attention feed reads (W4-17): everything of a company that waits
//! for a person now, as far as the reader may know of it. The rules for what
//! becomes a card are in the server (`services/attention.rs`). Mirrors TS
//! `services/attention-source-lanes.ts`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use sqlx::Row;
use sqlx::any::AnyRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::decision_queues::Source;
use super::resource_visibility::{
    ReadCondition, ReadScope, approval_read_condition, decision_read_condition,
    issue_read_condition, project_read_condition, run_read_condition,
};
use super::{Store, StoreResult, fmt_time, now, text};

/// How many ids go into one statement.
const CHUNK: usize = 200;
/// So many entries are read to find what others dealt with.
const MOST_HANDLED: usize = 200;
/// How far and how much of the work that a task holds up is counted.
const HELD_UP_STEPS: usize = 8;
const HELD_UP_MOST: usize = 2000;

/// A task that somebody can be asked about, as `i`. Checks of the harness are
/// not, and a chat only when it is one with an agent.
const TASK_SHOWN: &str = "i.hidden_at IS NULL AND i.harness_kind IS NULL \
    AND (i.conversation_agent_id IS NOT NULL OR COALESCE(i.scope, '') <> 'chat')";

/// The tables of the lanes with their columns. The columns are ours.
type Columns = &'static [&'static str];

const TASK: Columns = &[
    "id",
    "identifier",
    "title",
    "status",
    "priority",
    "assignee_agent_id",
    "assignee_user_id",
    "conversation_agent_id",
    "conversation_user_id",
    "created_by_agent_id",
    "created_at",
    "updated_at",
];

/// The columns of a row by their names, all of them texts or nothing.
fn record(row: &AnyRow, columns: Columns) -> StoreResult<Value> {
    let mut map = Map::new();
    for column in columns {
        let value: Option<String> = row.try_get(*column)?;
        map.insert((*column).to_owned(), json!(value));
    }
    Ok(Value::Object(map))
}

fn columns_of(alias: &str, columns: Columns) -> String {
    let all: Vec<_> = columns
        .iter()
        .map(|name| format!("{alias}.{name}"))
        .collect();
    all.join(", ")
}

fn marks(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// Queues, urgency and shelf of the cards of a feed.
#[derive(Debug, Default)]
pub struct SourceMarks {
    /// `source_kind`, `source_id`, `key`, `title`, `retention_days`.
    pub queues: Vec<Value>,
    pub triage: Vec<Value>,
    pub retention: Vec<Value>,
}

impl Store {
    async fn records(
        &self,
        sql: String,
        binds: Vec<String>,
        columns: Columns,
    ) -> StoreResult<Vec<Value>> {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for value in binds {
            query = query.bind(value);
        }
        let rows = query.fetch_all(self.pool()).await?;
        rows.iter().map(|row| record(row, columns)).collect()
    }

    /// Those of these tasks that the reader may read, by id.
    pub async fn attention_tasks(
        &self,
        company: Uuid,
        scope: &ReadScope,
        ids: &[String],
    ) -> StoreResult<BTreeMap<String, Value>> {
        let readable = issue_read_condition("i", scope);
        let mut found = BTreeMap::new();
        for ids in ids.chunks(CHUNK) {
            let sql = format!(
                "SELECT {} FROM issues i WHERE i.company_id = ? AND i.id IN ({}) \
                 AND {TASK_SHOWN} AND {}",
                columns_of("i", TASK),
                marks(ids.len()),
                readable.sql
            );
            let mut binds = vec![company.to_string()];
            binds.extend(ids.iter().cloned());
            binds.extend(readable.binds.iter().cloned());
            for task in self.records(sql, binds, TASK).await? {
                let id = task["id"].as_str().unwrap_or_default().to_owned();
                found.insert(id, task);
            }
        }
        Ok(found)
    }

    /// The tasks with this status that are no chats. One that waits for
    /// somebody outside, in a chat of another service, is left out.
    pub async fn tasks_waiting_as(
        &self,
        company: Uuid,
        scope: &ReadScope,
        status: &str,
    ) -> StoreResult<Vec<Value>> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "SELECT {} FROM issues i WHERE i.company_id = ? AND i.status = ? \
             AND {TASK_SHOWN} AND i.conversation_agent_id IS NULL \
             AND NOT EXISTS (SELECT 1 FROM chat_conversations cc \
               JOIN chat_endpoints ce ON ce.id = cc.endpoint_id AND ce.company_id = cc.company_id \
               WHERE cc.company_id = i.company_id AND cc.issue_id = i.id \
                 AND cc.state = 'waiting' AND ce.provider IN ('slack', 'speko') \
                 AND ce.status IN ('active', 'verifying')) \
             AND {} ORDER BY i.updated_at DESC, i.id DESC",
            columns_of("i", TASK),
            readable.sql
        );
        let mut binds = vec![company.to_string(), status.to_owned()];
        binds.extend(readable.binds);
        self.records(sql, binds, TASK).await
    }

    pub async fn waiting_approvals(
        &self,
        company: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        let readable = approval_read_condition("a", scope);
        let sql = format!(
            "SELECT a.id, a.type, a.status, a.requested_by_agent_id, a.requested_by_user_id, \
             a.payload, a.created_at, a.updated_at, \
             (SELECT l.issue_id FROM issue_approvals l WHERE l.approval_id = a.id \
               AND l.company_id = a.company_id ORDER BY l.created_at, l.issue_id LIMIT 1) \
             AS issue_id FROM approvals a \
             WHERE a.company_id = ? AND a.status = 'pending' AND {}",
            readable.sql
        );
        self.records(
            sql,
            bound(company, readable),
            &[
                "id",
                "type",
                "status",
                "requested_by_agent_id",
                "requested_by_user_id",
                "payload",
                "created_at",
                "updated_at",
                "issue_id",
            ],
        )
        .await
    }

    /// The approvals that tasks wait for, as pairs of task and approval, the
    /// oldest first.
    pub async fn approvals_of_reviews(&self, company: Uuid) -> StoreResult<Vec<(String, String)>> {
        Ok(sqlx::query_as(
            "SELECT l.issue_id, a.id FROM issue_approvals l \
             JOIN approvals a ON a.id = l.approval_id AND a.company_id = l.company_id \
             JOIN issues i ON i.id = l.issue_id AND i.company_id = l.company_id \
             WHERE l.company_id = ? AND a.status = 'pending' AND i.status = 'in_review' \
             ORDER BY a.created_at, a.id",
        )
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?)
    }

    /// Open questions on tasks. `answered` is set when a person wrote on the
    /// task after it was asked.
    pub async fn waiting_interactions(
        &self,
        company: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        let readable = issue_read_condition("i", scope);
        let columns: Columns = &[
            "id",
            "issue_id",
            "kind",
            "status",
            "title",
            "summary",
            "payload",
            "addressee_agent_id",
            "addressee_user_id",
            "created_by_agent_id",
            "created_by_user_id",
            "requested_resolver_policy",
            "effective_resolver_policy",
            "resolver_policy_provenance",
            "effective_resolver_policy_source",
            "dismissed_at",
            "created_at",
            "updated_at",
        ];
        let sql = format!(
            "SELECT {}, CASE WHEN EXISTS (SELECT 1 FROM issue_comments ic \
               WHERE ic.company_id = t.company_id AND ic.issue_id = t.issue_id \
                 AND ic.created_at > t.created_at AND ic.deleted_at IS NULL \
                 AND ic.author_user_id IS NOT NULL AND ic.author_agent_id IS NULL \
                 AND ic.created_by_run_id IS NULL) THEN 'yes' END AS answered \
             FROM issue_thread_interactions t \
             JOIN issues i ON i.id = t.issue_id AND i.company_id = t.company_id \
             WHERE t.company_id = ? AND t.status = 'pending' \
               AND t.kind NOT IN ('suggest_routine', 'propose_responsibility_bar', \
                 'propose_automation', 'propose_dashboard_changes') \
               AND COALESCE(i.origin_kind, '') <> 'responsibility_dashboard' \
               AND {TASK_SHOWN} AND {} ORDER BY t.updated_at DESC, t.id DESC",
            columns_of("t", columns),
            readable.sql
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for value in bound(company, readable) {
            query = query.bind(value);
        }
        let rows = query.fetch_all(self.pool()).await?;
        let with_answer = |row: &AnyRow| {
            let mut found = record(row, columns)?;
            let answered: Option<String> = row.try_get("answered")?;
            found["answered"] = json!(answered.is_some());
            Ok(found)
        };
        rows.iter().map(with_answer).collect()
    }

    /// Confirmations that were answered or ran out, on tasks where another
    /// one is open.
    pub async fn settled_confirmations(&self, company: Uuid) -> StoreResult<Vec<Value>> {
        self.records(
            "SELECT s.issue_id, s.addressee_agent_id, s.addressee_user_id, s.payload, \
             s.created_at FROM issue_thread_interactions s WHERE s.company_id = ? \
             AND s.kind = 'request_confirmation' \
             AND s.status IN ('accepted', 'rejected', 'answered', 'expired') \
             AND EXISTS (SELECT 1 FROM issue_thread_interactions t WHERE t.issue_id = s.issue_id \
               AND t.kind = 'request_confirmation' AND t.status = 'pending')"
                .to_owned(),
            vec![company.to_string()],
            &[
                "issue_id",
                "addressee_agent_id",
                "addressee_user_id",
                "payload",
                "created_at",
            ],
        )
        .await
    }

    /// What stopped and was given to a person to mend.
    pub async fn waiting_recoveries(&self, company: Uuid) -> StoreResult<Vec<Value>> {
        let columns: Columns = &[
            "id",
            "source_issue_id",
            "recovery_issue_id",
            "kind",
            "status",
            "owner_type",
            "owner_user_id",
            "cause",
            "fingerprint",
            "next_action",
            "created_at",
            "updated_at",
        ];
        let sql = format!(
            "SELECT {} FROM issue_recovery_actions r WHERE r.company_id = ? \
             AND r.status IN ('active', 'escalated') AND r.owner_type IN ('user', 'board')",
            columns_of("r", columns)
        );
        self.records(sql, vec![company.to_string()], columns).await
    }

    /// The tasks that somebody mends, whoever it is.
    pub async fn tasks_in_recovery(&self, company: Uuid) -> StoreResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT source_issue_id FROM issue_recovery_actions \
             WHERE company_id = ? AND status IN ('active', 'escalated')",
        )
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?)
    }

    pub async fn open_decisions(
        &self,
        company: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        let readable = decision_read_condition("d", scope);
        let sql = format!(
            "SELECT d.id, d.bundle_id, d.origin_agent_id, d.origin_issue_id, d.rule_key, \
             d.title, d.body, d.options_json, d.status, d.expires_at, d.created_at, \
             d.updated_at, b.title AS bundle_title FROM decisions d \
             LEFT JOIN decision_bundles b ON b.id = d.bundle_id AND b.company_id = d.company_id \
             WHERE d.company_id = ? AND d.status = 'open' AND {}",
            readable.sql
        );
        self.records(
            sql,
            bound(company, readable),
            &[
                "id",
                "bundle_id",
                "origin_agent_id",
                "origin_issue_id",
                "rule_key",
                "title",
                "body",
                "options_json",
                "status",
                "expires_at",
                "created_at",
                "updated_at",
                "bundle_title",
            ],
        )
        .await
    }

    pub async fn waiting_joins(&self, company: Uuid) -> StoreResult<Vec<Value>> {
        let columns: Columns = &[
            "id",
            "request_type",
            "status",
            "requesting_user_id",
            "request_email_snapshot",
            "agent_name",
            "adapter_type",
            "created_at",
            "updated_at",
        ];
        let sql = format!(
            "SELECT {} FROM join_requests j WHERE j.company_id = ? \
             AND j.status = 'pending_approval'",
            columns_of("j", columns)
        );
        self.records(sql, vec![company.to_string()], columns).await
    }

    /// Runs that failed, when their agent did not start again on the same
    /// task, or without one.
    pub async fn failed_runs(&self, company: Uuid, scope: &ReadScope) -> StoreResult<Vec<Value>> {
        let readable = run_read_condition("hr", scope);
        let sql = format!(
            "SELECT hr.id, hr.agent_id, hr.issue_id, hr.status, hr.error, hr.error_code, \
             hr.created_at, hr.updated_at, hr.finished_at, ga.name AS agent_name \
             FROM (SELECT id, ROW_NUMBER() OVER (PARTITION BY agent_id, COALESCE(issue_id, '') \
                 ORDER BY created_at DESC, id DESC) AS nth \
               FROM heartbeat_runs WHERE company_id = ?) latest \
             JOIN heartbeat_runs hr ON hr.id = latest.id \
             JOIN agents ga ON ga.id = hr.agent_id AND ga.company_id = hr.company_id \
             WHERE latest.nth = 1 AND hr.status IN ('failed', 'timed_out') \
               AND ga.status <> 'terminated' AND {}",
            readable.sql
        );
        self.records(
            sql,
            bound(company, readable),
            &[
                "id",
                "agent_id",
                "issue_id",
                "status",
                "error",
                "error_code",
                "created_at",
                "updated_at",
                "finished_at",
                "agent_name",
            ],
        )
        .await
    }

    /// The agents of a company, with what they stand in for a card.
    pub async fn attention_agents(&self, company: Uuid) -> StoreResult<BTreeMap<String, Value>> {
        let columns: Columns = &[
            "id",
            "name",
            "role",
            "status",
            "reports_to",
            "error_reason",
            "created_at",
            "updated_at",
        ];
        let sql = format!(
            "SELECT {} FROM agents g WHERE g.company_id = ?",
            columns_of("g", columns)
        );
        let agents = self
            .records(sql, vec![company.to_string()], columns)
            .await?;
        let by_id = |agent: Value| (agent["id"].as_str().unwrap_or_default().to_owned(), agent);
        Ok(agents.into_iter().map(by_id).collect())
    }

    /// The names of the projects that the reader may read, by id.
    pub async fn project_names(
        &self,
        company: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<BTreeMap<String, String>> {
        let readable = project_read_condition("j", scope);
        let sql = format!(
            "SELECT j.id, j.name FROM projects j WHERE j.company_id = ? AND {}",
            readable.sql
        );
        let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql));
        for value in bound(company, readable) {
            query = query.bind(value);
        }
        let rows: Vec<(String, String)> = query.fetch_all(self.pool()).await?;
        Ok(rows.into_iter().collect())
    }

    /// For each of these tasks the person who began the work: whoever wrote
    /// it, or the nearest one above it that a person wrote.
    pub async fn work_beginners(
        &self,
        company: Uuid,
        ids: &[String],
    ) -> StoreResult<BTreeMap<String, String>> {
        let human = |row: &str| {
            format!(
                "({row}.created_by_agent_id IS NULL AND {row}.created_by_user_id IS NOT NULL \
                 AND COALESCE({row}.origin_kind, 'manual') IN ('manual', 'onboarding_first_task'))"
            )
        };
        let mut found = BTreeMap::new();
        for ids in ids.chunks(CHUNK) {
            let sql = format!(
                "WITH RECURSIVE above (start, id) AS (\
                   SELECT i.id, i.id FROM issues i WHERE i.company_id = ? AND i.id IN ({}) \
                   UNION \
                   SELECT above.start, up.id FROM above JOIN issues c ON c.id = above.id \
                     JOIN issues up ON up.id = c.parent_id AND up.company_id = c.company_id \
                   WHERE NOT {}) \
                 SELECT above.start AS start, h.created_by_user_id AS person FROM above \
                 JOIN issues h ON h.id = above.id WHERE {}",
                marks(ids.len()),
                human("c"),
                human("h")
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
            for id in ids {
                query = query.bind(id.clone());
            }
            for row in &query.fetch_all(self.pool()).await? {
                found.insert(text(row, "start")?, text(row, "person")?);
            }
        }
        Ok(found)
    }

    /// The open work that each of these tasks holds up: what it blocks, what
    /// that blocks, and what is below. As pairs of blocker and task. Not
    /// further than some steps and not more than some tasks for each, as this
    /// is asked again for every page.
    pub async fn work_held_up(
        &self,
        company: Uuid,
        ids: &[String],
    ) -> StoreResult<Vec<(String, String)>> {
        let mut found: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        // Where to go on, and for which of the blockers.
        let mut edge: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
        for id in ids {
            edge.entry(id.clone()).or_default().insert(id);
        }
        for step in 0..HELD_UP_STEPS {
            let from: Vec<_> = edge.keys().cloned().collect();
            let steps = self.held_up_by(company, &from, step > 0).await?;
            let mut next: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
            for (from, id) in steps {
                for &root in edge.get(&from).into_iter().flatten() {
                    let seen = found.entry(root).or_default();
                    if id == root || seen.len() >= HELD_UP_MOST || !seen.insert(id.clone()) {
                        continue;
                    }
                    next.entry(id.clone()).or_default().insert(root);
                }
            }
            if next.is_empty() {
                break;
            }
            edge = next;
        }
        let pairs = found.into_iter().flat_map(|(root, held)| {
            let pair = move |id| (root.to_owned(), id);
            held.into_iter().map(pair)
        });
        Ok(pairs.collect())
    }

    /// The open tasks that these block, and those below them, one step on.
    async fn held_up_by(
        &self,
        company: Uuid,
        from: &[String],
        with_below: bool,
    ) -> StoreResult<Vec<(String, String)>> {
        let is_open = "d.company_id = ? AND d.hidden_at IS NULL \
            AND d.status NOT IN ('done', 'cancelled')";
        let mut found = Vec::new();
        for ids in from.chunks(CHUNK) {
            let marks = marks(ids.len());
            let blocked = format!(
                "SELECT r.issue_id, d.id FROM issue_relations r \
                 JOIN issues d ON d.id = r.related_issue_id \
                 WHERE r.company_id = ? AND r.issue_id IN ({marks}) AND r.type = 'blocks' \
                   AND {is_open}"
            );
            let below = format!(
                "SELECT d.parent_id, d.id FROM issues d \
                 WHERE {is_open} AND d.parent_id IN ({marks})"
            );
            let company = company.to_string();
            let mut query = sqlx::query_as(sqlx::AssertSqlSafe(blocked)).bind(company.clone());
            for id in ids {
                query = query.bind(id.clone());
            }
            let rows: Vec<(String, String)> =
                query.bind(company.clone()).fetch_all(self.pool()).await?;
            found.extend(rows);
            if with_below {
                let mut query = sqlx::query_as(sqlx::AssertSqlSafe(below)).bind(company);
                for id in ids {
                    query = query.bind(id.clone());
                }
                let rows: Vec<(String, String)> = query.fetch_all(self.pool()).await?;
                found.extend(rows);
            }
        }
        Ok(found)
    }

    /// In which queues these sources are, by when to decide on them, and
    /// whether they were laid aside.
    pub async fn source_marks(
        &self,
        company: Uuid,
        sources: &[Source],
    ) -> StoreResult<SourceMarks> {
        let mut found = SourceMarks::default();
        for sources in sources.chunks(CHUNK) {
            let binds = || {
                let mut binds = vec![company.to_string()];
                binds.extend(sources.iter().map(|source| source.id.clone()));
                binds
            };
            let ids = marks(sources.len());
            let queues = format!(
                "SELECT x.source_kind, x.source_id, q.key, q.title, \
                 CAST(q.retention_days AS TEXT) AS retention_days \
                 FROM decision_queue_items x JOIN decision_queues q ON q.id = x.queue_id \
                 WHERE x.company_id = ? AND x.source_id IN ({ids}) ORDER BY q.title, q.key"
            );
            let columns: Columns = &["source_kind", "source_id", "key", "title", "retention_days"];
            found
                .queues
                .extend(self.records(queues, binds(), columns).await?);
            let columns: Columns = &[
                "source_kind",
                "source_id",
                "decide_by",
                "snoozed_until",
                "set_by_type",
                "set_by_agent_id",
                "set_by_user_id",
                "set_by_run_id",
                "responsible_user_id",
                "updated_at",
            ];
            let triage = format!(
                "SELECT {} FROM decision_triage y WHERE y.company_id = ? \
                 AND y.source_id IN ({ids})",
                columns_of("y", columns)
            );
            found
                .triage
                .extend(self.records(triage, binds(), columns).await?);
            let retention = format!(
                "SELECT z.source_kind, z.source_id, z.archived_at, \
                 CAST(z.version AS TEXT) AS version, \
                 CASE WHEN z.keep <> 0 THEN 'yes' END AS keep \
                 FROM decision_retention z WHERE z.company_id = ? AND z.source_id IN ({ids})"
            );
            let columns: Columns = &["source_kind", "source_id", "archived_at", "version", "keep"];
            found
                .retention
                .extend(self.records(retention, binds(), columns).await?);
        }
        Ok(found)
    }

    /// What is shown beside the cards of a page: the project and the
    /// workspace of these tasks, their plans and their pictures.
    pub async fn card_context(
        &self,
        company: Uuid,
        scope: &ReadScope,
        ids: &[String],
    ) -> StoreResult<CardContext> {
        let mut found = CardContext::default();
        if ids.is_empty() {
            return Ok(found);
        }
        let readable = issue_read_condition("i", scope);
        let ids_in = marks(ids.len());
        let binds = || {
            let mut binds = vec![company.to_string()];
            binds.extend(ids.iter().cloned());
            binds.extend(readable.binds.iter().cloned());
            binds
        };
        let tasks = "i.company_id = ? AND i.id IN";
        let columns: Columns = &[
            "issue_id",
            "project_id",
            "project_name",
            "color",
            "icon",
            "workspace_id",
            "workspace_name",
        ];
        // Who may read a task may not always read its project.
        let project = project_read_condition("pr", scope);
        let places = format!(
            "SELECT i.id AS issue_id, pr.id AS project_id, pr.name AS project_name, pr.color, \
             pr.icon, pw.id AS workspace_id, pw.name AS workspace_name FROM issues i \
             LEFT JOIN projects pr ON pr.id = i.project_id AND pr.company_id = i.company_id \
               AND {} \
             LEFT JOIN project_workspaces pw ON pw.id = i.project_workspace_id \
               AND pw.company_id = i.company_id AND pw.project_id = pr.id \
             WHERE {tasks} ({ids_in}) AND {}",
            project.sql, readable.sql
        );
        let mut of_places = project.binds;
        of_places.extend(binds());
        found.places = self.records(places, of_places, columns).await?;
        let plans = format!(
            "SELECT i.id AS issue_id, dc.title, dc.latest_body FROM issues i \
             JOIN issue_documents idoc ON idoc.issue_id = i.id AND idoc.key = 'plan' \
               AND idoc.company_id = i.company_id \
             JOIN documents dc ON dc.id = idoc.document_id AND dc.company_id = i.company_id \
             WHERE {tasks} ({ids_in}) AND {}",
            readable.sql
        );
        let columns: Columns = &["issue_id", "title", "latest_body"];
        found.plans = self.records(plans, binds(), columns).await?;
        let pictures = format!(
            "SELECT i.id AS issue_id, ia.asset_id, fa.original_filename FROM issues i \
             JOIN issue_attachments ia ON ia.issue_id = i.id AND ia.company_id = i.company_id \
             JOIN assets fa ON fa.id = ia.asset_id AND fa.company_id = i.company_id \
             WHERE {tasks} ({ids_in}) AND fa.content_type LIKE 'image/%' AND {} \
             ORDER BY ia.created_at, ia.id",
            readable.sql
        );
        let columns: Columns = &["issue_id", "asset_id", "original_filename"];
        found.pictures = self.records(pictures, binds(), columns).await?;
        Ok(found)
    }

    /// The task on which this question was asked.
    pub async fn task_of_question(
        &self,
        company: Uuid,
        question: Uuid,
    ) -> StoreResult<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT issue_id FROM issue_thread_interactions WHERE company_id = ? AND id = ?",
        )
        .bind(company.to_string())
        .bind(question.to_string())
        .fetch_optional(self.pool())
        .await?)
    }

    /// The person who asked for this approval, and the first task it is for.
    pub async fn origin_of_approval(
        &self,
        company: Uuid,
        approval: Uuid,
    ) -> StoreResult<(Option<String>, Option<String>)> {
        let found = sqlx::query_as(
            "SELECT a.requested_by_user_id, (SELECT l.issue_id FROM issue_approvals l \
               WHERE l.approval_id = a.id AND l.company_id = a.company_id \
               ORDER BY l.created_at, l.issue_id LIMIT 1) \
             FROM approvals a WHERE a.company_id = ? AND a.id = ?",
        )
        .bind(company.to_string())
        .bind(approval.to_string())
        .fetch_optional(self.pool())
        .await?;
        Ok(found.unwrap_or_default())
    }

    /// Give an open question to a person, if it is still for whom it was when
    /// the caller looked (`seen`: a person, an agent). Says whether it did.
    pub async fn give_question(
        &self,
        company: Uuid,
        question: Uuid,
        seen: (Option<&str>, Option<&str>),
        person: &str,
    ) -> StoreResult<bool> {
        let given = sqlx::query(
            "UPDATE issue_thread_interactions SET addressee_user_id = ?, \
               addressee_agent_id = NULL, updated_at = ? \
             WHERE company_id = ? AND id = ? AND status = 'pending' \
               AND COALESCE(addressee_user_id, '') = ? AND COALESCE(addressee_agent_id, '') = ? \
               AND EXISTS (SELECT 1 FROM issues i \
                 WHERE i.id = issue_thread_interactions.issue_id \
                   AND i.status NOT IN ('done', 'cancelled'))",
        )
        .bind(person.to_owned())
        .bind(fmt_time(now()))
        .bind(company.to_string())
        .bind(question.to_string())
        .bind(seen.0.unwrap_or_default().to_owned())
        .bind(seen.1.unwrap_or_default().to_owned())
        .execute(self.pool())
        .await?;
        Ok(given.rows_affected() > 0)
    }

    /// Who last gave questions of these tasks to somebody, the oldest first.
    pub async fn questions_given(
        &self,
        company: Uuid,
        tasks: &[String],
    ) -> StoreResult<Vec<Value>> {
        let mut found = Vec::new();
        for tasks in tasks.chunks(CHUNK) {
            let sql = format!(
                "SELECT e.details FROM activity_log e WHERE e.company_id = ? \
                 AND e.entity_type = 'issue' AND e.action = 'attention.transferred' \
                 AND e.entity_id IN ({}) ORDER BY e.created_at, e.id",
                marks(tasks.len())
            );
            let mut binds = vec![company.to_string()];
            binds.extend(tasks.iter().cloned());
            found.extend(self.records(sql, binds, &["details"]).await?);
        }
        Ok(found)
    }

    /// The entries since then that say somebody else dealt with a card that
    /// was for this person, the newest first.
    pub async fn handled_for(
        &self,
        company: Uuid,
        person: &str,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<Value>> {
        // The quotes in what people write are escaped, so this is the field.
        let named = format!("%\"handledForUserId\":{}%", json!(person));
        let sql = format!(
            "SELECT e.id, e.created_at, e.details FROM activity_log e \
             WHERE e.company_id = ? AND e.created_at >= ? AND e.details LIKE ? \
             ORDER BY e.created_at DESC, e.id DESC LIMIT {MOST_HANDLED}"
        );
        let binds = vec![company.to_string(), fmt_time(since), named];
        self.records(sql, binds, &["id", "created_at", "details"])
            .await
    }

    /// The tasks that have a pull request.
    pub async fn tasks_with_pull_requests(&self, company: Uuid) -> StoreResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT issue_id FROM issue_work_products \
             WHERE company_id = ? AND type = 'pull_request' AND issue_id IS NOT NULL",
        )
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?)
    }
}

/// See [`Store::card_context`].
#[derive(Debug, Default)]
pub struct CardContext {
    pub places: Vec<Value>,
    pub plans: Vec<Value>,
    pub pictures: Vec<Value>,
}

/// The company, then what the condition needs.
fn bound(company: Uuid, readable: ReadCondition) -> Vec<String> {
    let mut binds = vec![company.to_string()];
    binds.extend(readable.binds);
    binds
}
