//! The one rule for who may read a task (W2-17, plan
//! `docs/plans/parity/w2-17-task-privacy.md`). Mirrors TS
//! `issuePrivacyCondition` (`authorization.ts:668-803`).
//!
//! Every reader uses [`issue_read_condition`]: single reads, batches
//! and lists. It answers only the privacy question; the company fence
//! and the personal-conversation owner check belong to the caller.

use std::collections::BTreeSet;

use sqlx::AnyConnection;
use uuid::Uuid;

use super::{NewIssue, Store, StoreResult, parse_uuid};

/// SQLite's bind limit is far above this, with room for the rule's own.
const ID_CHUNK: usize = 500;

/// Who is reading, resolved from verified credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadScope {
    /// Trusted local board or an effective instance administrator.
    Unrestricted,
    /// A signed-in person whose company membership is already checked.
    User(String),
    /// An agent. With a person behind it, both must be allowed.
    Agent {
        agent_id: Uuid,
        on_behalf_of: Option<String>,
    },
}

/// A boolean SQL expression and its bound values, in order.
#[derive(Debug, Clone)]
pub struct ReadCondition {
    pub sql: String,
    pub binds: Vec<String>,
}

fn private_project(alias: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM projects pp WHERE pp.id = {alias}.project_id \
         AND pp.company_id = {alias}.company_id AND pp.visibility <> 'open')"
    )
}

/// Rule for one principal. Two-valued, so it is safe under `NOT`.
fn principal_condition(alias: &str, kind: &'static str, id: &str, out: &mut Vec<String>) -> String {
    let own = |node: &str| {
        if kind == "agent" {
            format!("COALESCE({node}.assignee_agent_id = ?, FALSE)")
        } else {
            format!(
                "(COALESCE({node}.responsible_user_id = ?, FALSE) \
                  OR COALESCE({node}.created_by_user_id = ?, FALSE) \
                  OR COALESCE({node}.assignee_user_id = ?, FALSE))"
            )
        }
    };
    let own_binds = if kind == "agent" { 1 } else { 3 };
    // Own rights on the row, then on a visited node, then its grant and
    // its private project's member row.
    out.extend(std::iter::repeat_n(id.to_owned(), own_binds * 2 + 2));
    let row_private = private_project(alias);
    let next_private = private_project("p");
    let node_private = private_project("r");
    let (own_row, own_node) = (own(alias), own("n"));
    format!(
        "(({alias}.visibility = 'open' AND {alias}.privacy_parent_issue_id IS NULL \
           AND NOT {row_private}) \
         OR {own_row} \
         OR EXISTS (\
           WITH RECURSIVE walk (id) AS (\
             SELECT {alias}.id \
             UNION \
             SELECT p.id FROM walk w JOIN issues c ON c.id = w.id \
               JOIN issues p ON p.id = c.privacy_parent_issue_id \
                 AND p.company_id = c.company_id \
             WHERE p.visibility <> 'open' OR {next_private}) \
           SELECT 1 FROM walk JOIN issues n ON n.id = walk.id \
           WHERE {own_node} \
             OR EXISTS (SELECT 1 FROM issue_access_grants g \
                  WHERE g.issue_id = n.id AND g.subject_type = '{kind}' \
                    AND g.subject_id = ? AND g.revoked_at IS NULL) \
             OR EXISTS (SELECT 1 FROM project_access_members m \
                  JOIN projects mp ON mp.id = m.project_id AND mp.company_id = m.company_id \
                  WHERE mp.id = n.project_id AND mp.company_id = n.company_id \
                    AND mp.visibility <> 'open' \
                    AND m.subject_type = '{kind}' AND m.subject_id = ?) \
             OR NOT EXISTS (SELECT 1 FROM walk rw JOIN issues r ON r.id = rw.id \
                  WHERE r.visibility <> 'open' OR {node_private})))"
    )
}

/// The rule as SQL over an `issues` row named `alias`. The alias is
/// ours, never input; everything else is bound.
pub fn issue_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    let mut binds = Vec::new();
    let sql = match scope {
        ReadScope::Unrestricted => "TRUE".to_owned(),
        ReadScope::User(id) => principal_condition(alias, "user", id, &mut binds),
        ReadScope::Agent {
            agent_id,
            on_behalf_of,
        } => {
            let mut sql = principal_condition(alias, "agent", &agent_id.to_string(), &mut binds);
            if let Some(person) = on_behalf_of {
                let both = principal_condition(alias, "user", person, &mut binds);
                binds.push(person.clone());
                sql = format!(
                    "({sql} AND {both} AND EXISTS (SELECT 1 FROM company_memberships cm \
                     WHERE cm.company_id = {alias}.company_id AND cm.principal_type = 'user' \
                       AND cm.principal_id = ? AND cm.status = 'active'))"
                );
            }
            sql
        }
    };
    ReadCondition { sql, binds }
}

pub(crate) async fn readable_issue_ids_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    scope: &ReadScope,
    ids: &BTreeSet<Uuid>,
) -> StoreResult<BTreeSet<Uuid>> {
    let condition = issue_read_condition("i", scope);
    let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    let mut readable = BTreeSet::new();
    for chunk in ids.chunks(ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT i.id FROM issues i WHERE i.company_id = ? \
             AND i.id IN ({placeholders}) AND {}",
            condition.sql
        );
        let mut query =
            sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql)).bind(company_id.to_string());
        for value in chunk.iter().chain(&condition.binds) {
            query = query.bind(value.clone());
        }
        for id in query.fetch_all(&mut *conn).await? {
            readable.insert(parse_uuid("id", &id)?);
        }
    }
    Ok(readable)
}

/// The privacy root a new task starts under, or `None` when it is
/// open: its parent's root when the parent is private or in a private
/// project, else itself when its own project is private (TS
/// `issues.ts:11000-11036`).
pub(crate) async fn inherited_privacy_root_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    id: Uuid,
    new: &NewIssue,
) -> StoreResult<Option<String>> {
    if let Some(parent) = new.parent_id {
        let root: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(i.privacy_root_issue_id, i.id) FROM issues i \
             WHERE i.id = ? AND i.company_id = ? AND (i.visibility <> 'open' OR {})",
            private_project("i")
        )))
        .bind(parent.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        if root.is_some() {
            return Ok(root);
        }
    }
    let Some(project) = new.project_id else {
        return Ok(None);
    };
    let private: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM projects WHERE id = ? AND company_id = ? AND visibility <> 'open'",
    )
    .bind(project.to_string())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(private.map(|_| id.to_string()))
}

impl Store {
    /// The subset of `ids` in this company that `scope` may read.
    /// Missing, foreign and private tasks are all simply absent.
    pub async fn readable_issue_ids(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        if ids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut conn = self.pool.acquire().await?;
        readable_issue_ids_on(&mut conn, company_id, scope, ids).await
    }
}
