//! The audit of what agents, people and the server did (P29; TS
//! `services/agent-action-audit.ts`, `case-activity-source.ts`). Whoever
//! reads it sees what they may read elsewhere, as in the activity feed.

use std::collections::{BTreeSet, HashMap, HashSet};

use paperclip_domain::redaction::redact_text;
use serde_json::{Value, json};
use uuid::Uuid;

use super::automation::ask;
use super::resource_visibility::{
    ReadScope, activity_read_condition, approval_read_condition, case_read_condition,
    issue_read_condition, project_read_condition, run_read_condition, shown_run_id,
};
use super::{Store, StoreResult, opt_text, text};

const MOST_EXCERPT: usize = 280;
/// So many names are asked for at once.
const MOST_NAMES: usize = 400;
/// For whom it was, unless that was in a run which is not shown.
const PERSON: &str = "CASE WHEN v.in_run IS NULL OR v.run_id IS NOT NULL \
     THEN COALESCE(v.own_person, r.responsible_user_id) END";

/// What happened to a case is kept with it. Of these kinds nothing is in the
/// activity log, and of the others something is.
const EVENTS_OF_CASES: &str = "(SELECT id, company_id, actor_type, \
     COALESCE(actor_agent_id, actor_user_id, 'system') AS actor_id, 'case.' || kind AS action, \
     'case' AS entity_type, case_id AS entity_id, actor_agent_id AS agent_id, run_id, \
     NULL AS responsible_user_id, payload_json AS details, created_at FROM case_events \
   WHERE kind IN ('created', 'updated', 'fields_changed', 'status_changed', 'issue_linked', \
     'issue_unlinked', 'child_linked', 'attachment_added', 'label_added', 'label_removed'))";

/// Which entries are wanted. All that is given has to hold.
#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    /// Also of what no agent did.
    pub is_everybody: bool,
    pub agent: Option<Uuid>,
    pub person: Option<String>,
    pub run: Option<Uuid>,
    pub entity_type: Option<String>,
    /// Of a case its identifier too.
    pub entity: Option<String>,
    /// How the action begins.
    pub action: Option<String>,
    pub actor_type: Option<String>,
    /// The first and the last moment, as stored.
    pub from: Option<String>,
    pub to: Option<String>,
    /// The last entry that was read, by its moment and id.
    pub before: Option<(String, String)>,
}

/// What an entry of the log is about, by its kind and id.
pub type Entities = HashMap<(String, String), Value>;

impl AuditFilter {
    /// The conditions on an entry `a`, and their values.
    fn conditions(&self) -> (String, Vec<String>) {
        let mut sql = String::new();
        let mut values = Vec::new();
        let mut want = |condition: &str, value: &str| {
            sql.push_str(" AND ");
            sql.push_str(condition);
            values.push(value.to_owned());
        };
        if let Some(agent) = &self.agent {
            want("a.agent_id = ?", &agent.to_string());
        }
        let fields = [
            ("a.entity_type = ?", &self.entity_type),
            ("a.actor_type = ?", &self.actor_type),
            ("a.created_at >= ?", &self.from),
            ("a.created_at <= ?", &self.to),
        ];
        for (condition, value) in fields {
            if let Some(value) = value {
                want(condition, value);
            }
        }
        if let Some(action) = &self.action {
            let length = action.chars().count();
            want(&format!("SUBSTR(a.action, 1, {length}) = ?"), action);
        }
        if let Some((at, id)) = &self.before {
            want("(a.created_at, a.id) < (?, ?)", at);
            values.push(id.clone());
        }
        if let Some(id) = &self.entity {
            sql.push_str(
                " AND (a.entity_id = ? OR (a.entity_type = 'case' AND EXISTS (SELECT 1 \
                   FROM cases c WHERE c.id = a.entity_id AND c.company_id = a.company_id \
                     AND c.identifier = ?)))",
            );
            values.extend([id.clone(), id.to_uppercase()]);
        }
        if !self.is_everybody {
            sql.push_str(" AND a.agent_id IS NOT NULL");
        }
        (sql, values)
    }
}

fn excerpt(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = redact_text(&text);
    if text.chars().count() <= MOST_EXCERPT {
        return text;
    }
    let start: String = text.chars().take(MOST_EXCERPT - 1).collect();
    format!("{start}…")
}

impl Store {
    /// The newest `most` of these entries that `scope` may see. A run that it
    /// may not see is left out of them, and with it for whom that was.
    pub async fn audit_entries(
        &self,
        company: Uuid,
        filter: &AuditFilter,
        scope: &ReadScope,
        most: usize,
    ) -> StoreResult<Vec<Value>> {
        let mut found = Vec::new();
        // Each is read for itself, or the union would be sorted as a whole.
        for source in ["activity_log", EVENTS_OF_CASES] {
            let run = shown_run_id("a", scope);
            let readable = activity_read_condition("a", scope);
            let (wanted, values) = filter.conditions();
            let mut sql = format!(
                "SELECT v.id, v.company_id, v.actor_type, v.actor_id, v.action, v.entity_type, \
                   v.entity_id, v.agent_id, v.run_id, v.details, v.created_at, \
                   {PERSON} AS person \
                 FROM (SELECT a.id, a.company_id, a.actor_type, a.actor_id, a.action, \
                     a.entity_type, a.entity_id, a.agent_id, {} AS run_id, a.details, \
                     a.created_at, a.responsible_user_id AS own_person, a.run_id AS in_run \
                   FROM {source} a WHERE a.company_id = ?{wanted} AND {}) v \
                 LEFT JOIN heartbeat_runs r ON r.id = v.run_id AND r.company_id = v.company_id \
                 WHERE TRUE",
                run.sql, readable.sql
            );
            let mut binds = run.binds;
            binds.push(company.to_string());
            binds.extend(values);
            binds.extend(readable.binds);
            if let Some(run) = &filter.run {
                sql.push_str(" AND v.run_id = ?");
                binds.push(run.to_string());
            }
            if let Some(person) = &filter.person {
                sql.push_str(&format!(" AND {PERSON} = ?"));
                binds.push(person.clone());
            }
            sql.push_str(&format!(
                " ORDER BY v.created_at DESC, v.id DESC LIMIT {most}"
            ));
            for row in ask!(sql, binds).fetch_all(self.pool()).await? {
                let details = opt_text(&row, "details")?;
                let details: Option<Value> =
                    details.and_then(|text| serde_json::from_str(&text).ok());
                found.push(json!({
                    "id": text(&row, "id")?,
                    "companyId": text(&row, "company_id")?,
                    "actorType": text(&row, "actor_type")?,
                    "actorId": text(&row, "actor_id")?,
                    "action": text(&row, "action")?,
                    "entityType": text(&row, "entity_type")?,
                    "entityId": text(&row, "entity_id")?,
                    "agentId": opt_text(&row, "agent_id")?,
                    "runId": opt_text(&row, "run_id")?,
                    "responsibleUserId": opt_text(&row, "person")?,
                    "details": details,
                    "createdAt": text(&row, "created_at")?,
                }));
            }
        }
        let place = |entry: &Value| {
            let said = |key: &str| entry[key].as_str().unwrap_or_default().to_owned();
            (said("createdAt"), said("id"))
        };
        found.sort_by_key(|entry| std::cmp::Reverse(place(entry)));
        found.truncate(most);
        Ok(found)
    }

    /// Which of these ids and numbers, as `PAP-7`, stand for something that is
    /// there and that `scope` may not see.
    pub async fn hidden_names(
        &self,
        company: Uuid,
        scope: &ReadScope,
        names: &BTreeSet<String>,
    ) -> StoreResult<HashSet<String>> {
        let kinds = [
            (
                "issues i",
                "i.id",
                "i",
                "i.identifier",
                issue_read_condition("i", scope),
            ),
            (
                "cases c",
                "c.id",
                "c",
                "c.identifier",
                case_read_condition("c", scope),
            ),
            (
                "projects p",
                "p.id",
                "p",
                "NULL",
                project_read_condition("p", scope),
            ),
            (
                "heartbeat_runs hr",
                "hr.id",
                "hr",
                "NULL",
                run_read_condition("hr", scope),
            ),
            (
                "approvals a",
                "a.id",
                "a",
                "NULL",
                approval_read_condition("a", scope),
            ),
            (
                "issue_tree_holds h JOIN issues i ON i.id = h.root_issue_id",
                "h.id",
                "h",
                "NULL",
                issue_read_condition("i", scope),
            ),
        ];
        let names: Vec<&String> = names.iter().collect();
        let mut found = HashSet::new();
        for names in names.chunks(MOST_NAMES) {
            let marks = vec!["?"; names.len()].join(", ");
            for (table, id, of, number, readable) in &kinds {
                let mut wanted = format!("{id} IN ({marks})");
                let mut binds = vec![company.to_string()];
                binds.extend(names.iter().map(|name| (*name).clone()));
                if *number != "NULL" {
                    wanted = format!("({wanted} OR {number} IN ({marks}))");
                    binds.extend(names.iter().map(|name| (*name).clone()));
                }
                binds.extend(readable.binds.iter().cloned());
                let sql = format!(
                    "SELECT {id} AS id, {number} AS number FROM {table} \
                     WHERE {of}.company_id = ? AND {wanted} AND NOT COALESCE({}, FALSE)",
                    readable.sql
                );
                for row in ask!(sql, binds).fetch_all(self.pool()).await? {
                    found.insert(text(&row, "id")?);
                    found.extend(opt_text(&row, "number")?);
                }
            }
        }
        Ok(found)
    }

    /// Names of the tasks, comments, documents and cases that readable entries
    /// are about.
    pub async fn audit_entities(&self, company: Uuid, entries: &[Value]) -> StoreResult<Entities> {
        let mut found = Entities::new();
        let task = "i.id AS task, i.identifier, i.title";
        let queries = [
            (
                "issue",
                format!("SELECT i.id, {task}, NULL AS said FROM issues i WHERE i.id"),
            ),
            (
                "issue_comment",
                format!(
                    "SELECT x.id, {task}, CASE WHEN x.deleted_at IS NULL THEN x.body END AS said \
                     FROM issue_comments x \
                     JOIN issues i ON i.id = x.issue_id WHERE x.id"
                ),
            ),
            (
                "issue_document",
                format!(
                    "SELECT x.id, {task}, x.key AS said FROM issue_documents x \
                     JOIN issues i ON i.id = x.issue_id WHERE x.id"
                ),
            ),
            (
                "issue_document",
                format!(
                    "SELECT x.document_id AS id, {task}, x.key AS said FROM issue_documents x \
                     JOIN issues i ON i.id = x.issue_id WHERE x.document_id"
                ),
            ),
            (
                "case",
                "SELECT i.id, i.id AS task, i.identifier, i.title, NULL AS said \
                 FROM cases i WHERE i.id"
                    .to_owned(),
            ),
        ];
        for (kind, sql) in queries {
            let about = entries.iter().filter(|entry| entry["entityType"] == kind);
            let ids = about.filter_map(|entry| entry["entityId"].as_str());
            let mut ids: Vec<String> = ids.map(str::to_owned).collect();
            ids.sort();
            ids.dedup();
            if ids.is_empty() {
                continue;
            }
            let marks = vec!["?"; ids.len()].join(", ");
            let sql = format!("{sql} IN ({marks}) AND i.company_id = ?");
            ids.push(company.to_string());
            for row in ask!(sql, ids).fetch_all(self.pool()).await? {
                let id = text(&row, "id")?;
                let said = opt_text(&row, "said")?;
                let named = json!({
                    "id": text(&row, "task")?,
                    "identifier": opt_text(&row, "identifier")?,
                    "title": redact_text(&text(&row, "title")?),
                });
                let mut entity = json!({ "issue": named, "comment": null, "document": null });
                match kind {
                    "case" => entity = json!({ "case": named }),
                    // The words of a comment that was deleted are still there.
                    "issue_comment" => {
                        let start = said.map(|said| excerpt(&said));
                        let comment = start.map(|start| json!({ "id": id, "excerpt": start }));
                        entity["comment"] = comment.unwrap_or_default();
                    }
                    "issue_document" => entity["document"] = json!({ "id": id, "key": said }),
                    _ => {}
                }
                found.insert((kind.to_owned(), id), entity);
            }
        }
        Ok(found)
    }
}
