//! What was asked of people and is settled (W4-17, slice A-3): questions,
//! decisions and approvals. Mirrors TS `services/decision-history.ts`.

use serde_json::{Map, Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use super::decision_queues::{Source, SourceKind};
use super::resource_visibility::{
    ReadCondition, ReadScope, approval_read_condition, decision_read_condition,
    issue_read_condition,
};
use super::{Store, StoreResult, fmt_time, like_escape};

/// The kinds that people settle.
pub const SETTLED_KINDS: [SourceKind; 3] = [
    SourceKind::Interaction,
    SourceKind::Decision,
    SourceKind::Approval,
];

const COLUMNS: [&str; 18] = [
    "source_id",
    "issue_id",
    "issue_identifier",
    "issue_title",
    "agent_id",
    "agent_name",
    "project_id",
    "project_name",
    "title",
    "status",
    "at",
    "by_user",
    "by_agent",
    "kind",
    "payload",
    "result",
    "chosen",
    "note",
];

/// Whose history is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Whose {
    #[default]
    Everybodys,
    /// What the person settled or gave away, and what was for them.
    Mine,
    /// What was for the person and somebody else dealt with.
    HandledForMe,
}

/// Which part of the history is wanted.
#[derive(Debug, Clone, Default)]
pub struct SettledQuery {
    pub person: String,
    pub whose: Whose,
    pub oldest_first: bool,
    /// After the entry with this time and key.
    pub after: Option<(String, String)>,
    pub limit: usize,
    pub since: Option<OffsetDateTime>,
    pub search: Option<String>,
    pub outcome: Option<String>,
    pub agent: Option<Uuid>,
    pub project: Option<Uuid>,
}

/// A condition that is put together, with its values in their order.
#[derive(Default)]
struct Where {
    sql: String,
    binds: Vec<String>,
}

impl Where {
    fn and(&mut self, sql: &str, binds: &[&str]) {
        if !self.sql.is_empty() {
            self.sql.push_str(" AND ");
        }
        self.sql.push_str(&format!("({sql})"));
        self.binds
            .extend(binds.iter().map(|bind| (*bind).to_owned()));
    }

    fn and_read(&mut self, readable: &ReadCondition) {
        let binds: Vec<_> = readable.binds.iter().map(String::as_str).collect();
        self.and(&readable.sql, &binds);
    }
}

/// How one kind is stored, as `q`.
struct Table {
    kind: SourceKind,
    name: &'static str,
    /// When it was settled.
    at: &'static str,
    by: &'static str,
    title: &'static str,
    agent: &'static str,
    task: &'static str,
    /// The person who was asked by name, or who asks.
    whose: Option<&'static str>,
    /// `kind`, `payload`, `result`, `chosen` and `note`, and who else did it.
    more: &'static str,
}

const QUESTIONS: Table = Table {
    kind: SourceKind::Interaction,
    name: "issue_thread_interactions",
    at: "q.resolved_at",
    by: "q.resolved_by_user_id",
    title: "q.title",
    agent: "q.created_by_agent_id",
    task: "q.issue_id",
    whose: Some("q.addressee_user_id"),
    more: "q.resolved_by_agent_id AS by_agent, q.kind AS kind, q.payload AS payload, \
           q.result AS result, NULL AS chosen, NULL AS note",
};

const DECISIONS: Table = Table {
    kind: SourceKind::Decision,
    name: "decisions",
    at: "COALESCE(q.decided_at, q.updated_at)",
    // Decisions have a name of their own for who works without signing in.
    by: "CASE q.decided_by_user_id WHEN 'local-implicit-board' THEN 'local-board' \
         ELSE q.decided_by_user_id END",
    title: "q.title",
    agent: "q.origin_agent_id",
    task: "q.origin_issue_id",
    whose: None,
    more: "NULL AS by_agent, NULL AS kind, q.options_json AS payload, q.metadata_json AS result, \
           q.chosen_option_id AS chosen, NULL AS note",
};

const APPROVALS: Table = Table {
    kind: SourceKind::Approval,
    name: "approvals",
    at: "COALESCE(q.decided_at, q.updated_at)",
    by: "q.decided_by_user_id",
    // As its card is called, so that a search finds what people see.
    title: "COALESCE(NULLIF(TRIM(json_extract(q.payload, '$.title')), ''), \
            NULLIF(TRIM(json_extract(q.payload, '$.summary')), ''), REPLACE(q.type, '_', ' '))",
    agent: "q.requested_by_agent_id",
    task: "(SELECT l.issue_id FROM issue_approvals l WHERE l.approval_id = q.id \
           AND l.company_id = q.company_id ORDER BY l.created_at, l.issue_id LIMIT 1)",
    whose: Some("q.requested_by_user_id"),
    more: "NULL AS by_agent, q.type AS kind, q.payload AS payload, NULL AS result, \
           NULL AS chosen, q.decision_note AS note",
};

const OUTCOME: &str = "json_extract(q.result, '$.outcome')";

/// Restrict to an outcome. Says whether this kind has it at all.
fn with_outcome(found: &mut Where, kind: SourceKind, outcome: &str) -> bool {
    let is_withdrawn = ["withdrawn", "withdrawn_by_user"].contains(&outcome);
    match kind {
        SourceKind::Interaction => match outcome {
            "accepted" | "rejected" => {
                // Of a review of many things, what was said about one counts.
                let verdict = if outcome == "accepted" {
                    "approve"
                } else {
                    "reject"
                };
                found.and(
                    &format!(
                        "q.status = ? OR (q.kind = 'request_item_verdicts' \
                         AND q.status = 'answered' AND {OUTCOME} = 'resolved' \
                         AND EXISTS (SELECT 1 FROM json_each(q.result, '$.items') v \
                           WHERE json_extract(v.value, '$.verdict') = ?))"
                    ),
                    &[outcome, verdict],
                );
            }
            "answered" => found.and(
                "q.status = 'answered' AND q.kind <> 'request_item_verdicts'",
                &[],
            ),
            "withdrawn_by_user" => found.and(
                &format!("{OUTCOME} = 'withdrawn' AND q.resolved_by_user_id IS NOT NULL"),
                &[],
            ),
            "withdrawn" | "skipped" | "issue_closed" => {
                found.and(&format!("{OUTCOME} = ?"), &[outcome]);
            }
            "expired" => found.and(
                &format!("q.status = 'expired' AND COALESCE({OUTCOME}, '') <> 'issue_closed'"),
                &[],
            ),
            other => found.and("q.status = ?", &[other]),
        },
        _ if is_withdrawn => found.and(
            "q.status = 'cancelled' AND q.decided_by_user_id IS NOT NULL",
            &[],
        ),
        _ if ["skipped", "issue_closed"].contains(&outcome) => return false,
        SourceKind::Approval => match outcome {
            "answered" | "decided" | "expired" => return false,
            "accepted" => found.and("q.status = 'approved'", &[]),
            other => found.and("q.status = ?", &[other]),
        },
        _ => found.and("q.status = ?", &[outcome]),
    }
    true
}

/// What the log says of who a card was for. The entry about the answer is
/// filed under the source itself, the ones about giving it away and about a
/// review of many things under its task.
fn handled_condition(table: &Table, person: &str, with_given: bool) -> (String, Vec<String>) {
    let kind = table.kind.as_str();
    let named = |key: &str| format!("%\"{key}\":{}%", json!(person));
    let mut sql = format!(
        "EXISTS (SELECT 1 FROM activity_log e WHERE e.company_id = q.company_id \
         AND e.entity_type = '{kind}' AND e.entity_id = q.id AND e.details LIKE ?)"
    );
    let mut binds = vec![named("handledForUserId")];
    if table.kind == SourceKind::Interaction {
        sql.push_str(
            " OR EXISTS (SELECT 1 FROM activity_log e WHERE e.company_id = q.company_id \
             AND e.entity_type = 'issue' AND e.entity_id = q.issue_id \
             AND e.action IN ('attention.transferred', \
               'issue.thread_interaction_item_verdicts_submitted') \
             AND json_extract(e.details, '$.interactionId') = q.id AND (e.details LIKE ?",
        );
        binds.push(named("handledForUserId"));
        if with_given {
            sql.push_str(" OR e.details LIKE ?");
            binds.push(named("transferredByUserId"));
        }
        sql.push_str("))");
    }
    (sql, binds)
}

/// Whoever began the work: the tasks that a person wrote, and those below
/// that nobody else did. As `begun`.
fn begun_by_a_person() -> String {
    let human = |row: &str| {
        format!(
            "({row}.created_by_agent_id IS NULL AND {row}.created_by_user_id IS NOT NULL \
             AND COALESCE({row}.origin_kind, 'manual') IN ('manual', 'onboarding_first_task'))"
        )
    };
    format!(
        "WITH RECURSIVE begun (id) AS (\
           SELECT h.id FROM issues h WHERE h.company_id = ? AND h.created_by_user_id = ? AND {} \
           UNION \
           SELECT c.id FROM begun JOIN issues c ON c.parent_id = begun.id \
           WHERE c.company_id = ? AND NOT {}) ",
        human("h"),
        human("c")
    )
}

impl Store {
    /// The settled things of one kind that the reader may read, in order, at
    /// most `limit` of them.
    pub async fn settled(
        &self,
        company: Uuid,
        kind: SourceKind,
        scope: &ReadScope,
        wanted: &SettledQuery,
    ) -> StoreResult<Vec<Value>> {
        let table = match kind {
            SourceKind::Interaction => QUESTIONS,
            SourceKind::Decision => DECISIONS,
            SourceKind::Approval => APPROVALS,
            _ => return Ok(Vec::new()),
        };
        let company_id = company.to_string();
        let person = wanted.person.as_str();
        let mut found = Where::default();
        found.and("q.company_id = ?", &[&company_id]);
        match kind {
            SourceKind::Interaction => {
                found.and("q.status <> 'pending' AND q.resolved_at IS NOT NULL", &[]);
                found.and_read(&issue_read_condition("i", scope));
            }
            SourceKind::Decision => {
                found.and("q.status <> 'open'", &[]);
                found.and_read(&decision_read_condition("q", scope));
            }
            _ => {
                found.and("q.status <> 'pending'", &[]);
                found.and_read(&approval_read_condition("q", scope));
            }
        }
        if let Some(outcome) = &wanted.outcome
            && !with_outcome(&mut found, kind, outcome)
        {
            return Ok(Vec::new());
        }

        let mut before = String::new();
        let mut binds = Vec::new();
        match wanted.whose {
            Whose::Everybodys => {}
            Whose::HandledForMe => {
                let (sql, values) = handled_condition(&table, person, false);
                let values: Vec<_> = values.iter().map(String::as_str).collect();
                found.and(&sql, &values);
            }
            Whose::Mine => {
                before = begun_by_a_person();
                binds = [company_id.as_str(), person, company_id.as_str()]
                    .map(str::to_owned)
                    .to_vec();
                let task = "i.conversation_user_id = ? OR (i.conversation_user_id IS NULL \
                    AND (i.assignee_user_id = ? OR (i.assignee_user_id IS NULL \
                      AND i.id IN (SELECT begun.id FROM begun))))";
                let (handled, values) = handled_condition(&table, person, true);
                let mut mine = vec![person];
                let of_whom = match table.whose {
                    Some(named) => {
                        mine.push(person);
                        format!("{named} = ? OR ({named} IS NULL AND ({task}))")
                    }
                    None => task.to_owned(),
                };
                mine.extend([person, person]);
                mine.extend(values.iter().map(String::as_str));
                let by = table.by;
                found.and(&format!("{by} = ? OR {of_whom} OR {handled}"), &mine);
            }
        }

        if let Some(agent) = wanted.agent {
            found.and(&format!("{} = ?", table.agent), &[&agent.to_string()]);
        }
        if let Some(project) = wanted.project {
            found.and("i.project_id = ?", &[&project.to_string()]);
        }
        if let Some(search) = &wanted.search {
            let like = format!("%{}%", like_escape(&search.to_ascii_lowercase()));
            let holds = |text: &str| format!("LOWER({text}) LIKE ? ESCAPE '\\'");
            let any = [table.title, "i.identifier", "i.title"].map(holds);
            found.and(&any.join(" OR "), &[&like, &like, &like]);
        }
        let at = table.at;
        if let Some(since) = wanted.since {
            found.and(&format!("{at} >= ?"), &[&fmt_time(since)]);
        }
        let (order, later) = if wanted.oldest_first {
            ("ASC", ">")
        } else {
            ("DESC", "<")
        };
        if let Some((when, key)) = &wanted.after {
            let own = format!("'{}:' || q.id", kind.as_str());
            found.and(
                &format!("{at} {later} ? OR ({at} = ? AND {own} {later} ?)"),
                &[when, when, key],
            );
        }
        binds.extend(found.binds);
        let sql = format!(
            "{before}SELECT q.id AS source_id, i.id AS issue_id, \
             i.identifier AS issue_identifier, i.title AS issue_title, g.id AS agent_id, \
             g.name AS agent_name, pr.id AS project_id, pr.name AS project_name, \
             {} AS title, q.status AS status, {at} AS at, {} AS by_user, {} \
             FROM {} q \
             LEFT JOIN issues i ON i.id = {} AND i.company_id = q.company_id \
             LEFT JOIN agents g ON g.id = {} AND g.company_id = q.company_id \
             LEFT JOIN projects pr ON pr.id = i.project_id AND pr.company_id = q.company_id \
             WHERE {} ORDER BY at {order}, q.id {order} LIMIT {}",
            table.title,
            table.by,
            table.more,
            table.name,
            table.task,
            table.agent,
            found.sql,
            wanted.limit
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for bind in binds {
            query = query.bind(bind);
        }
        let rows = query.fetch_all(self.pool()).await?;
        rows.iter()
            .map(|row| {
                let mut map = Map::new();
                for column in COLUMNS {
                    let value: Option<String> = row.try_get(column)?;
                    map.insert(column.to_owned(), json!(value));
                }
                Ok(Value::Object(map))
            })
            .collect()
    }

    /// What the log says about how these were settled, where it was somebody
    /// else than for whom they were, the newest first.
    pub async fn settled_for_others(
        &self,
        company: Uuid,
        sources: &[Source],
    ) -> StoreResult<Vec<Value>> {
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; sources.len()].join(", ");
        let kinds = SETTLED_KINDS.map(|kind| format!("'{}'", kind.as_str()));
        let sql = format!(
            "SELECT e.details FROM activity_log e WHERE e.company_id = ? \
             AND (e.entity_type IN ({}) AND e.entity_id IN ({marks}) \
               OR e.entity_type = 'issue' \
                 AND e.action = 'issue.thread_interaction_item_verdicts_submitted' \
                 AND e.entity_id IN (SELECT q.issue_id FROM issue_thread_interactions q \
                   WHERE q.id IN ({marks})) \
                 AND json_extract(e.details, '$.interactionId') IN ({marks})) \
             AND e.details LIKE '%\"handledForUserId\"%' ORDER BY e.created_at DESC, e.id DESC",
            kinds.join(", ")
        );
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        query = query.bind(company.to_string());
        for _ in 0..3 {
            for source in sources {
                query = query.bind(source.id.clone());
            }
        }
        let rows = query.fetch_all(self.pool()).await?;
        Ok(rows
            .iter()
            .filter_map(|text| serde_json::from_str(text).ok())
            .collect())
    }
}
