//! Making work private and sharing it (W2-17 S5, plan
//! `docs/plans/parity/w2-17-task-privacy.md`). Mirrors TS
//! `issues.ts:12104-12163`, `:12375-12397`, `projects.ts:115-151`,
//! `:1093-1118` and the grant routes in `routes/issues.ts:14930-15073`.
//! Who may read the result is decided in [`crate::resource_visibility`].

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;
use sqlx::any::AnyRow;
use sqlx::{AnyConnection, FromRow, Row};
use uuid::Uuid;

use super::resource_visibility::{ReadScope, privacy_root_under, readable_issue_ids_on};
use super::{
    IssueCreator, Store, StoreError, StoreResult, fmt_time, identity_stampable, new_id, now,
    parse_uuid,
};

/// The local operator, who has no user record (D74).
const LOCAL_BOARD: &str = "local-board";

/// What decides who manages a task's privacy, and what holds it private.
#[derive(Debug, Clone)]
pub struct IssuePrivacy {
    pub visibility: String,
    pub privacy_root_issue_id: Option<String>,
    pub privacy_parent_issue_id: Option<String>,
    pub project_id: Option<String>,
    pub responsible_user_id: Option<String>,
    pub created_by_user_id: Option<String>,
    pub assignee_user_id: Option<String>,
}

/// What stands in the way of making a task public (D71).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuePrivacyConstraints {
    pub public_blocked_by: Option<&'static str>,
    pub leaves_personal_project: bool,
}

/// Who owns a project's privacy.
#[derive(Debug, Clone)]
pub struct ProjectPrivacy {
    pub visibility: String,
    pub privacy_owner_user_id: Option<String>,
    pub personal_owner_user_id: Option<String>,
}

impl<'r> FromRow<'r, AnyRow> for IssuePrivacy {
    fn from_row(row: &'r AnyRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            visibility: row.try_get("visibility")?,
            privacy_root_issue_id: row.try_get("privacy_root_issue_id")?,
            privacy_parent_issue_id: row.try_get("privacy_parent_issue_id")?,
            project_id: row.try_get("project_id")?,
            responsible_user_id: row.try_get("responsible_user_id")?,
            created_by_user_id: row.try_get("created_by_user_id")?,
            assignee_user_id: row.try_get("assignee_user_id")?,
        })
    }
}

impl<'r> FromRow<'r, AnyRow> for ProjectPrivacy {
    fn from_row(row: &'r AnyRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            visibility: row.try_get("visibility")?,
            privacy_owner_user_id: row.try_get("privacy_owner_user_id")?,
            personal_owner_user_id: row.try_get("personal_owner_user_id")?,
        })
    }
}

/// Why someone may open a task: a grant, a project membership, or being
/// its owner.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueAccessEntry {
    pub id: String,
    pub issue_id: String,
    pub subject_type: String,
    pub subject_id: String,
    pub source: String,
    pub granted_by_user_id: Option<String>,
    pub granted_by_agent_id: Option<String>,
    pub created_at: String,
    pub revoked_at: Option<String>,
    pub inherited: bool,
    #[serde(flatten)]
    pub subject: AccessSubject,
}

/// How a person or agent with access is shown.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessSubject {
    pub subject_display_name: Option<String>,
    pub subject_avatar_url: Option<String>,
    pub subject_initials: Option<String>,
    /// An agent's own setting for who may find it, if it has one.
    pub agent_visibility: Option<String>,
}

/// A member of a private project.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectAccessEntry {
    pub id: String,
    pub company_id: Uuid,
    pub project_id: Uuid,
    pub subject_type: String,
    pub subject_id: String,
    pub created_at: String,
    #[serde(flatten)]
    pub subject: AccessSubject,
}

type GrantRow = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);

const GRANT_COLUMNS: &str = "id, issue_id, subject_type, subject_id, source, \
     granted_by_user_id, granted_by_agent_id, created_at, revoked_at";

fn grant_entry(row: GrantRow) -> IssueAccessEntry {
    IssueAccessEntry {
        id: row.0,
        issue_id: row.1,
        subject_type: row.2,
        subject_id: row.3,
        source: row.4,
        granted_by_user_id: row.5,
        granted_by_agent_id: row.6,
        created_at: row.7,
        revoked_at: row.8,
        inherited: false,
        subject: AccessSubject::default(),
    }
}

fn invalid<T>(message: &str) -> StoreResult<T> {
    Err(StoreError::TreeControlInvalid(message.to_owned()))
}

/// Give access unless the subject has it. Access that came with a project
/// becomes the task's own. Returns whether anything was given.
async fn grant_on(
    conn: &mut AnyConnection,
    issue_id: &str,
    (kind, subject): (&str, &str),
    source: &str,
    by: &IssueCreator,
) -> StoreResult<bool> {
    let person = by.user_id.as_deref().filter(|id| identity_stampable(id));
    let done = sqlx::query(
        "INSERT INTO issue_access_grants (id, issue_id, subject_type, subject_id, source, \
         granted_by_user_id, granted_by_agent_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT DO NOTHING",
    )
    .bind(new_id().to_string())
    .bind(issue_id.to_owned())
    .bind(kind.to_owned())
    .bind(subject.to_owned())
    .bind(source.to_owned())
    .bind(person.map(str::to_owned))
    .bind(by.agent_id.map(|id| id.to_string()))
    .bind(fmt_time(now()))
    .execute(&mut *conn)
    .await?;
    if done.rows_affected() > 0 || source == "project" {
        return Ok(done.rows_affected() > 0);
    }
    let done = sqlx::query(
        "UPDATE issue_access_grants SET source = ?, granted_by_user_id = ?, \
         granted_by_agent_id = ? WHERE issue_id = ? AND subject_type = ? AND subject_id = ? \
         AND revoked_at IS NULL AND source = 'project'",
    )
    .bind(source.to_owned())
    .bind(person.map(str::to_owned))
    .bind(by.agent_id.map(|id| id.to_string()))
    .bind(issue_id.to_owned())
    .bind(kind.to_owned())
    .bind(subject.to_owned())
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

pub(crate) fn subject_scope(kind: &str, subject: &str) -> StoreResult<ReadScope> {
    Ok(if kind == "agent" {
        ReadScope::Agent {
            agent_id: parse_uuid("subject_id", subject)?,
            on_behalf_of: None,
        }
    } else {
        ReadScope::User(subject.to_owned())
    })
}

/// Give the subject those of these tasks it may not read.
async fn keep_readable_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    (kind, subject): (&str, &str),
    ids: &BTreeSet<Uuid>,
    source: &str,
    by: &IssueCreator,
) -> StoreResult<()> {
    let scope = subject_scope(kind, subject)?;
    let readable = readable_issue_ids_on(conn, company_id, &scope, ids).await?;
    for id in ids.difference(&readable) {
        grant_on(conn, &id.to_string(), (kind, subject), source, by).await?;
    }
    Ok(())
}

/// Whoever is assigned a private task may open it, and still may after
/// the task is given to someone else, until that is revoked.
pub(crate) async fn share_with_assignee_on(
    conn: &mut AnyConnection,
    issue_id: Uuid,
    by: &IssueCreator,
) -> StoreResult<()> {
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT assignee_agent_id, assignee_user_id FROM issues \
         WHERE id = ? AND visibility = 'private'",
    )
    .bind(issue_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((agent, user)) = row else {
        return Ok(());
    };
    for (kind, subject) in [("agent", agent), ("user", user)] {
        if let Some(subject) = subject {
            let id = issue_id.to_string();
            grant_on(conn, &id, (kind, &subject), "assignment", by).await?;
        }
    }
    Ok(())
}

/// A new private task: its agent keeps access to what it started, and
/// its assignee gets it.
pub(crate) async fn share_new_issue_on(
    conn: &mut AnyConnection,
    issue_id: Uuid,
    inherited: bool,
    by: &IssueCreator,
) -> StoreResult<()> {
    if let Some(agent) = by.agent_id.filter(|_| !inherited) {
        let (id, agent) = (issue_id.to_string(), agent.to_string());
        grant_on(conn, &id, ("agent", &agent), "explicit", by).await?;
    }
    share_with_assignee_on(conn, issue_id, by).await
}

async fn add_member_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    project_id: &str,
    (kind, subject): (&str, &str),
) -> StoreResult<bool> {
    let done = sqlx::query(
        "INSERT INTO project_access_members \
         (id, company_id, project_id, subject_type, subject_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
    )
    .bind(new_id().to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_owned())
    .bind(kind.to_owned())
    .bind(subject.to_owned())
    .bind(fmt_time(now()))
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// The private project of the person a task without a project belongs
/// to, made on first use (TS `ensurePersonalPrivateProject`).
pub(crate) async fn personal_project_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    responsible: Option<&str>,
    by: &IssueCreator,
) -> StoreResult<Uuid> {
    let known = [
        responsible,
        by.user_id.as_deref(),
        by.responsible_user_id.as_deref(),
    ];
    let person = known
        .into_iter()
        .flatten()
        .find(|id| identity_stampable(id));
    let local = by.agent_id.is_none() || by.responsible_user_id.as_deref() == Some(LOCAL_BOARD);
    let person = match person {
        Some(person) => person,
        None if local => LOCAL_BOARD,
        None => return invalid("Private tasks require a responsible user"),
    };
    let stamp = fmt_time(now());
    sqlx::query(
        "INSERT INTO projects (id, company_id, name, description, status, visibility, \
         personal_owner_user_id, privacy_owner_user_id, created_at, updated_at) \
         VALUES (?, ?, 'My private tasks', \
           'Private tasks visible only to people and agents explicitly granted access.', \
           'in_progress', 'private', ?, ?, ?, ?) ON CONFLICT DO NOTHING",
    )
    .bind(new_id().to_string())
    .bind(company_id.to_string())
    .bind(person.to_owned())
    .bind(person.to_owned())
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *conn)
    .await?;
    let id: String = sqlx::query_scalar(
        "SELECT id FROM projects WHERE company_id = ? AND personal_owner_user_id = ?",
    )
    .bind(company_id.to_string())
    .bind(person.to_owned())
    .fetch_one(&mut *conn)
    .await?;
    add_member_on(conn, company_id, &id, ("user", person)).await?;
    parse_uuid("id", &id)
}

/// Not private, by itself or by its project.
fn unrestricted(alias: &str) -> String {
    format!(
        "({alias}.visibility = 'open' AND NOT EXISTS (SELECT 1 FROM projects q \
         WHERE q.id = {alias}.project_id AND q.company_id = {alias}.company_id \
           AND q.visibility <> 'open'))"
    )
}

/// A task about to be made private, and the task it is filed under.
type Closing = (String, Option<String>);

/// The tasks that become private along with `first`, a condition on `i`
/// with one bound value: those and all below them, by either parent link,
/// down to work that is private already. That work keeps exactly the
/// readers it had, so it is cut loose from what is closed above it: its
/// readers would otherwise come to include theirs.
async fn closing_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    (first, value): (&str, Uuid),
) -> StoreResult<Vec<Closing>> {
    // Each side of the OR has an index that starts with the company.
    let below = format!(
        "WITH RECURSIVE below (id) AS (\
           SELECT i.id FROM issues i WHERE i.company_id = ? AND {first} \
           UNION SELECT c.id FROM below b CROSS JOIN issues c \
           WHERE ((c.company_id = ? AND c.parent_id = b.id) \
              OR (c.company_id = ? AND c.privacy_parent_issue_id = b.id)) AND {})",
        unrestricted("c")
    );
    let company = company_id.to_string();
    let closing: Vec<Closing> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{below} SELECT i.id, i.parent_id FROM below b CROSS JOIN issues i WHERE i.id = b.id"
    )))
    .bind(company.clone())
    .bind(value.to_string())
    .bind(company.clone())
    .bind(company.clone())
    .fetch_all(&mut *conn)
    .await?;
    let apart: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "{below} SELECT c.id FROM below b CROSS JOIN issues p CROSS JOIN issues c \
         WHERE p.id = b.id AND c.company_id = ? AND c.privacy_parent_issue_id = p.id \
           AND {} AND NOT {}",
        unrestricted("p"),
        unrestricted("c")
    )))
    .bind(company.clone())
    .bind(value.to_string())
    .bind(company.clone())
    .bind(company.clone())
    .bind(company)
    .fetch_all(&mut *conn)
    .await?;
    for id in apart {
        sqlx::query("UPDATE issues SET privacy_parent_issue_id = NULL WHERE id = ?")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(closing)
}

/// Make tasks private and give their assignees access. `root` is the
/// privacy root for all of them; without one each keeps its own. One that
/// was cut loose before is joined again only to a task closed with it.
async fn protect_on(
    conn: &mut AnyConnection,
    closing: &[Closing],
    root: Option<&str>,
    by: &IssueCreator,
) -> StoreResult<()> {
    let ids: BTreeSet<&String> = closing.iter().map(|(id, _)| id).collect();
    for (id, parent) in closing {
        sqlx::query(
            "UPDATE issues SET visibility = 'private', \
             privacy_root_issue_id = COALESCE(?, privacy_root_issue_id, id), \
             privacy_parent_issue_id = COALESCE(privacy_parent_issue_id, ?), \
             updated_at = ? WHERE id = ?",
        )
        .bind(root.map(str::to_owned))
        .bind(parent.clone().filter(|parent| ids.contains(parent)))
        .bind(fmt_time(now()))
        .bind(id.clone())
        .execute(&mut *conn)
        .await?;
        share_with_assignee_on(conn, parse_uuid("id", id)?, by).await?;
    }
    Ok(())
}

async fn issue_privacy_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
) -> StoreResult<IssuePrivacy> {
    sqlx::query_as(
        "SELECT visibility, privacy_root_issue_id, privacy_parent_issue_id, project_id, \
         responsible_user_id, created_by_user_id, assignee_user_id \
         FROM issues WHERE id = ? AND company_id = ?",
    )
    .bind(issue_id.to_string())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| StoreError::NotFound(format!("issue {issue_id}")))
}

/// The private project the task is in, and the root of what is private
/// above it.
async fn held_private_by_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue: &IssuePrivacy,
) -> StoreResult<(Option<ProjectPrivacy>, Option<String>)> {
    let project: Option<ProjectPrivacy> = sqlx::query_as(
        "SELECT visibility, privacy_owner_user_id, personal_owner_user_id FROM projects \
         WHERE id = ? AND company_id = ? AND visibility <> 'open'",
    )
    .bind(issue.project_id.clone().unwrap_or_default())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let above = match issue.privacy_parent_issue_id.as_deref() {
        Some(parent) => {
            let parent = parse_uuid("privacy_parent_issue_id", parent)?;
            privacy_root_under(conn, company_id, parent).await?
        }
        None => None,
    };
    Ok((project, above))
}

/// Everyone who may open this task by its own rights, grants or private
/// project.
async fn audience_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
) -> StoreResult<BTreeSet<(String, String)>> {
    let own = |kind: &str, column: &str| {
        format!(
            "SELECT '{kind}', i.{column} FROM issues i \
             WHERE i.id = ? AND i.company_id = ? AND i.{column} IS NOT NULL"
        )
    };
    let sql = [
        own("user", "responsible_user_id"),
        own("user", "created_by_user_id"),
        own("user", "assignee_user_id"),
        own("agent", "assignee_agent_id"),
        "SELECT g.subject_type, g.subject_id FROM issue_access_grants g \
           JOIN issues i ON i.id = g.issue_id \
         WHERE i.id = ? AND i.company_id = ? AND g.revoked_at IS NULL"
            .to_owned(),
        "SELECT m.subject_type, m.subject_id FROM issues i \
           JOIN projects p ON p.id = i.project_id AND p.company_id = i.company_id \
           JOIN project_access_members m ON m.project_id = p.id \
         WHERE i.id = ? AND i.company_id = ? AND p.visibility <> 'open'"
            .to_owned(),
    ];
    let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql.join(" UNION ")));
    for _ in &sql {
        query = query
            .bind(issue_id.to_string())
            .bind(company_id.to_string());
    }
    let found: Vec<(String, String)> = query.fetch_all(&mut *conn).await?;
    Ok(found.into_iter().collect())
}

/// Open one task. What is below it stays private, and stays readable to
/// those who could read it through this task.
async fn open_issue_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    by: &IssueCreator,
) -> StoreResult<()> {
    let audience = audience_on(conn, company_id, issue_id).await?;
    // Its personal project, the only private one left, stays behind.
    sqlx::query(
        "UPDATE issues SET visibility = 'open', privacy_root_issue_id = NULL, \
         closed_by_channel = 0, \
         project_id = CASE WHEN EXISTS (SELECT 1 FROM projects p \
           WHERE p.id = issues.project_id AND p.visibility <> 'open') \
           THEN NULL ELSE project_id END, updated_at = ? WHERE id = ?",
    )
    .bind(fmt_time(now()))
    .bind(issue_id.to_string())
    .execute(&mut *conn)
    .await?;
    let children: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM issues WHERE company_id = ? AND privacy_parent_issue_id = ? \
         AND visibility <> 'open'",
    )
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let children = uuids(&children)?;
    for (kind, id) in &audience {
        keep_readable_on(conn, company_id, (kind, id), &children, "explicit", by).await?;
    }
    Ok(())
}

fn uuids(ids: &[String]) -> StoreResult<BTreeSet<Uuid>> {
    ids.iter().map(|id| parse_uuid("id", id)).collect()
}

/// Make a task private with everything below it, or open the task alone.
/// The caller holds the company's tree lock.
pub(crate) async fn set_issue_privacy_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    private: bool,
    by: &IssueCreator,
) -> StoreResult<()> {
    let issue = issue_privacy_on(conn, company_id, issue_id).await?;
    let (project, above) = held_private_by_on(conn, company_id, &issue).await?;
    if !private {
        if project
            .as_ref()
            .is_some_and(|project| project.personal_owner_user_id.is_none())
        {
            return invalid("Move this task out of its private project before making it public");
        }
        if above.is_some() {
            return invalid("A task cannot be made public while it inherits private access");
        }
        if in_private_channel_on(conn, issue_id).await? {
            return invalid("Move this task out of its private channel before making it public");
        }
        if issue.visibility == "open" && project.is_none() {
            return Ok(());
        }
        return open_issue_on(conn, company_id, issue_id, by).await;
    }
    if issue.visibility != "open" {
        return Ok(());
    }
    let closing = closing_on(conn, company_id, ("i.id = ?", issue_id)).await?;
    let ids: BTreeSet<Uuid> = closing
        .iter()
        .map(|(id, _)| parse_uuid("id", id))
        .collect::<StoreResult<_>>()?;
    let mut readers = Vec::new();
    let people: BTreeSet<&String> = [&by.user_id, &by.responsible_user_id]
        .into_iter()
        .flatten()
        .filter(|id| identity_stampable(id))
        .collect();
    for person in people {
        let scope = ReadScope::User(person.clone());
        let readable = readable_issue_ids_on(conn, company_id, &scope, &ids).await?;
        readers.push((person, readable));
    }
    if issue.project_id.is_none() && above.is_none() {
        let responsible = issue.responsible_user_id.as_deref();
        let project = personal_project_on(conn, company_id, responsible, by).await?;
        sqlx::query("UPDATE issues SET project_id = ? WHERE id = ?")
            .bind(project.to_string())
            .bind(issue_id.to_string())
            .execute(&mut *conn)
            .await?;
    }
    let root = above
        .or(issue.privacy_root_issue_id)
        .unwrap_or_else(|| issue_id.to_string());
    protect_on(conn, &closing, Some(&root), by).await?;
    // Whoever closes a task keeps it: first the task, which brings most
    // of the rest along, then what is left.
    let first = BTreeSet::from([issue_id]);
    for (person, had) in &readers {
        for ids in [&(had & &first), had] {
            keep_readable_on(conn, company_id, ("user", person), ids, "explicit", by).await?;
        }
    }
    Ok(())
}

/// Open a project, or make it private with every task in it and below
/// those. Work made private this way stays so when the project is opened
/// again, and its members keep it. The caller holds the tree lock.
pub(crate) async fn set_project_privacy_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    project_id: Uuid,
    private: bool,
    by: &IssueCreator,
) -> StoreResult<()> {
    let project: ProjectPrivacy = sqlx::query_as(
        "SELECT visibility, privacy_owner_user_id, personal_owner_user_id FROM projects \
         WHERE id = ? AND company_id = ?",
    )
    .bind(project_id.to_string())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| StoreError::NotFound(format!("project {project_id}")))?;
    if private == (project.visibility != "open") {
        return Ok(());
    }
    // It is where its person's private tasks go.
    if !private && project.personal_owner_user_id.is_some() {
        return invalid("A personal project of private tasks stays private");
    }
    if private {
        drop_departed_on(conn, company_id, project_id, &project, by).await?;
        let people: BTreeSet<&String> = [
            &project.privacy_owner_user_id,
            &project.personal_owner_user_id,
            &by.user_id,
            &by.responsible_user_id,
        ]
        .into_iter()
        .flatten()
        .filter(|id| identity_stampable(id))
        .collect();
        let project = project_id.to_string();
        for person in people {
            if is_member_on(conn, company_id, person).await? {
                add_member_on(conn, company_id, &project, ("user", person)).await?;
            }
        }
        if let Some(agent) = by.agent_id {
            let agent = agent.to_string();
            add_member_on(conn, company_id, &project, ("agent", &agent)).await?;
        }
        refuse_unshared_on(conn, company_id, project_id).await?;
        let first = ("i.project_id = ? AND i.visibility = 'open'", project_id);
        let closing = closing_on(conn, company_id, first).await?;
        protect_on(conn, &closing, None, by).await?;
        // Being a member counts again.
        revoke_project_grants_on(conn, company_id, project_id, None).await?;
    }
    sqlx::query("UPDATE projects SET visibility = ?, updated_at = ? WHERE id = ?")
        .bind(if private { "private" } else { "open" })
        .bind(fmt_time(now()))
        .bind(project_id.to_string())
        .execute(&mut *conn)
        .await?;
    if !private {
        keep_members_on(conn, company_id, project_id, by).await?;
    }
    Ok(())
}

/// Whether this person has an active membership of the company. Being an
/// instance administrator does not count: it depends on the key used, and
/// can be taken away, while a place in a project stays.
pub(crate) async fn is_member_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    person: &str,
) -> StoreResult<bool> {
    let member: Option<String> = sqlx::query_scalar(
        "SELECT id FROM company_memberships WHERE company_id = ? AND principal_id = ? \
         AND principal_type = 'user' AND status = 'active'",
    )
    .bind(company_id.to_string())
    .bind(person.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(member.is_some())
}

/// People who left the company are no members of a project being closed,
/// and one who owned its privacy is followed by whoever closes it. They
/// could neither be given access to what is in it nor be removed.
async fn drop_departed_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    project_id: Uuid,
    project: &ProjectPrivacy,
    by: &IssueCreator,
) -> StoreResult<()> {
    for (kind, id) in members_on(conn, company_id, project_id).await? {
        if kind == "user" && !is_member_on(conn, company_id, &id).await? {
            sqlx::query(
                "DELETE FROM project_access_members \
                 WHERE company_id = ? AND project_id = ? AND subject_type = 'user' \
                   AND subject_id = ?",
            )
            .bind(company_id.to_string())
            .bind(project_id.to_string())
            .bind(id)
            .execute(&mut *conn)
            .await?;
        }
    }
    let Some(owner) = project.privacy_owner_user_id.as_deref() else {
        return Ok(());
    };
    if !is_member_on(conn, company_id, owner).await? {
        let next = by.user_id.as_ref().or(by.responsible_user_id.as_ref());
        sqlx::query("UPDATE projects SET privacy_owner_user_id = ? WHERE id = ?")
            .bind(next.filter(|id| identity_stampable(id)).cloned())
            .bind(project_id.to_string())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

async fn members_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    project_id: Uuid,
) -> StoreResult<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "SELECT subject_type, subject_id FROM project_access_members \
         WHERE company_id = ? AND project_id = ?",
    )
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .fetch_all(&mut *conn)
    .await?)
}

/// Members of a private project may open every task in it, so it is not
/// closed over a private task that one of them may not open yet. Says how
/// many there are, not which. Personal chats stay closed either way.
async fn refuse_unshared_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    project_id: Uuid,
) -> StoreResult<()> {
    let tasks: Vec<String> = sqlx::query_scalar(
        // Those that wrote a text for others are closed to members anyway.
        "SELECT id FROM issues WHERE company_id = ? AND project_id = ? \
         AND visibility <> 'open' AND conversation_user_id IS NULL AND reads_open_only = 0",
    )
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let tasks = uuids(&tasks)?;
    let mut unshared = BTreeSet::new();
    for (kind, id) in members_on(conn, company_id, project_id).await? {
        let scope = subject_scope(&kind, &id)?;
        let readable = readable_issue_ids_on(conn, company_id, &scope, &tasks).await?;
        unshared.extend(tasks.difference(&readable).copied());
    }
    if unshared.is_empty() {
        return Ok(());
    }
    invalid(&format!(
        "Private tasks in this project that not all of its members can open: {}. \
         Share them with the members, or let the members into their private channels, \
         before making the project private",
        unshared.len()
    ))
}

/// Being a member of an open project opens nothing, so its members get
/// the private tasks in it: the topmost ones, which reach the rest.
async fn keep_members_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    project_id: Uuid,
    by: &IssueCreator,
) -> StoreResult<()> {
    let tasks: Vec<String> = sqlx::query_scalar(
        "SELECT i.id FROM issues i WHERE i.company_id = ? AND i.project_id = ? \
         AND i.visibility <> 'open' AND i.reads_open_only = 0 \
         AND NOT EXISTS (SELECT 1 FROM issues p \
           WHERE p.id = i.privacy_parent_issue_id AND p.company_id = i.company_id \
             AND p.project_id = i.project_id AND p.visibility <> 'open' \
             AND p.reads_open_only = 0)",
    )
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let tasks = uuids(&tasks)?;
    let members = members_on(conn, company_id, project_id).await?;
    for (kind, id) in &members {
        keep_readable_on(conn, company_id, (kind, id), &tasks, "project", by).await?;
    }
    Ok(())
}

async fn in_private_channel_on(conn: &mut AnyConnection, issue: Uuid) -> StoreResult<bool> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM issues i JOIN channels c ON c.id = i.channel_id \
         WHERE i.id = ? AND c.visibility <> 'open'",
    )
    .bind(issue.to_string())
    .fetch_optional(conn)
    .await?;
    Ok(found.is_some())
}

/// Channels were made private: so are the tasks in them with all below those.
/// Members may read what is private by that, but nothing that was before.
pub(crate) async fn close_channel_tasks_on(
    conn: &mut AnyConnection,
    company: Uuid,
    channels: &[Uuid],
    by: &IssueCreator,
) -> StoreResult<()> {
    // All of them first, as one can be below another.
    for channel in channels {
        sqlx::query(
            "UPDATE issues SET closed_by_channel = 1 WHERE company_id = ? AND channel_id = ? \
             AND visibility = 'open'",
        )
        .bind(company.to_string())
        .bind(channel.to_string())
        .execute(&mut *conn)
        .await?;
    }
    // In one go, else a task of the second would cut loose one of the first.
    let first = (
        "i.company_id = ? AND i.closed_by_channel = 1 AND i.visibility = 'open'",
        company,
    );
    let closing = closing_on(conn, company, first).await?;
    protect_on(conn, &closing, None, by).await
}

/// A new task is filed in a private channel. One that is private for another
/// reason stays with those who can read it for that.
pub(crate) async fn private_by_channel_on(
    conn: &mut AnyConnection,
    task: Uuid,
    by: &IssueCreator,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id, \
         closed_by_channel = 1 WHERE id = ? AND visibility = 'open'",
    )
    .bind(task.to_string())
    .execute(&mut *conn)
    .await?;
    share_with_assignee_on(conn, task, by).await
}

/// What the members of a private channel can read there, before it is opened.
#[derive(Debug, Default)]
pub(crate) struct KeptReadable(Vec<((String, String), BTreeSet<Uuid>)>);

pub(crate) async fn open_channel_tasks_on(
    conn: &mut AnyConnection,
    company: Uuid,
    channel: Uuid,
    readers: &BTreeSet<(String, String)>,
) -> StoreResult<KeptReadable> {
    let tasks: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM issues WHERE company_id = ? AND channel_id = ? AND closed_by_channel = 1",
    )
    .bind(company.to_string())
    .bind(channel.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let tasks = uuids(&tasks)?;
    let mut kept = Vec::new();
    for reader in readers {
        let scope = subject_scope(&reader.0, &reader.1)?;
        let had = readable_issue_ids_on(conn, company, &scope, &tasks).await?;
        kept.push((reader.clone(), had));
    }
    // From now on nothing is private by this channel.
    sqlx::query("UPDATE issues SET closed_by_channel = 0 WHERE company_id = ? AND channel_id = ?")
        .bind(company.to_string())
        .bind(channel.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(KeptReadable(kept))
}

impl KeptReadable {
    /// Those tasks stay private, so each reader is let into them.
    pub(crate) async fn give_on(
        self,
        conn: &mut AnyConnection,
        company: Uuid,
        by: &IssueCreator,
    ) -> StoreResult<()> {
        for ((kind, id), had) in &self.0 {
            keep_readable_on(conn, company, (kind, id), had, "explicit", by).await?;
        }
        Ok(())
    }
}

/// Take back what [`keep_members_on`] gave, to one member or to all.
async fn revoke_project_grants_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    project_id: Uuid,
    member: Option<(&str, &str)>,
) -> StoreResult<()> {
    let only = if member.is_some() {
        " AND subject_type = ? AND subject_id = ?"
    } else {
        ""
    };
    let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE issue_access_grants SET revoked_at = ? \
         WHERE source = 'project' AND revoked_at IS NULL AND issue_id IN (\
           SELECT id FROM issues WHERE company_id = ? AND project_id = ?){only}"
    )))
    .bind(fmt_time(now()))
    .bind(company_id.to_string())
    .bind(project_id.to_string());
    if let Some((kind, id)) = member {
        query = query.bind(kind.to_owned()).bind(id.to_owned());
    }
    query.execute(&mut *conn).await?;
    Ok(())
}

/// TS `issueGrantAgentVisibility`.
fn agent_visibility(permissions: &str) -> Option<String> {
    let permissions: Value = serde_json::from_str(permissions).ok()?;
    let mode = permissions.pointer("/authorizationPolicy/agentVisibility/mode")?;
    let mode = mode.as_str()?;
    ["private", "discoverable"]
        .contains(&mode)
        .then(|| mode.to_owned())
}

/// How these people and agents are shown.
async fn subjects_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    wanted: BTreeSet<(String, String)>,
) -> StoreResult<BTreeMap<(String, String), AccessSubject>> {
    let mut shown = BTreeMap::new();
    for (kind, id) in wanted {
        let row: Option<(String, Option<String>)> = if kind == "agent" {
            sqlx::query_as("SELECT name, permissions FROM agents WHERE id = ? AND company_id = ?")
                .bind(id.clone())
                .bind(company_id.to_string())
                .fetch_optional(&mut *conn)
                .await?
        } else {
            sqlx::query_as("SELECT name, image FROM \"user\" WHERE id = ?")
                .bind(id.clone())
                .fetch_optional(&mut *conn)
                .await?
        };
        let subject = row.map_or_else(AccessSubject::default, |(name, detail)| {
            let initials: String = name
                .split_whitespace()
                .take(2)
                .filter_map(|part| part.chars().next())
                .flat_map(char::to_uppercase)
                .collect();
            AccessSubject {
                subject_initials: Some(initials).filter(|text| !text.is_empty()),
                subject_display_name: Some(name),
                agent_visibility: detail
                    .as_deref()
                    .filter(|_| kind == "agent")
                    .and_then(agent_visibility),
                subject_avatar_url: detail.filter(|_| kind != "agent"),
            }
        });
        shown.insert((kind, id), subject);
    }
    Ok(shown)
}

async fn name_entries_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    entries: &mut [IssueAccessEntry],
) -> StoreResult<()> {
    let key = |entry: &IssueAccessEntry| (entry.subject_type.clone(), entry.subject_id.clone());
    let wanted = entries.iter().map(key).collect();
    let shown = subjects_on(conn, company_id, wanted).await?;
    for entry in entries {
        entry.subject = shown.get(&key(entry)).cloned().unwrap_or_default();
    }
    Ok(())
}

impl Store {
    pub async fn issue_privacy(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<IssuePrivacy> {
        let mut conn = self.pool.acquire().await?;
        issue_privacy_on(&mut conn, company_id, issue_id).await
    }

    pub async fn issue_privacy_constraints(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<IssuePrivacyConstraints> {
        let mut conn = self.pool.acquire().await?;
        let issue = issue_privacy_on(&mut conn, company_id, issue_id).await?;
        let (project, above) = held_private_by_on(&mut conn, company_id, &issue).await?;
        let personal = project
            .as_ref()
            .is_some_and(|project| project.personal_owner_user_id.is_some());
        Ok(IssuePrivacyConstraints {
            public_blocked_by: if project.is_some() && !personal {
                Some("project")
            } else if above.is_some() {
                Some("parent")
            } else {
                let is_in = in_private_channel_on(&mut conn, issue_id).await?;
                is_in.then_some("channel")
            },
            leaves_personal_project: personal,
        })
    }

    /// Everyone who may open a task and why, revoked grants included.
    /// Access that comes from a task above which `scope` may not read is
    /// shown as inherited, without naming that task.
    pub async fn issue_access(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Vec<IssueAccessEntry>> {
        let mut conn = self.pool.acquire().await?;
        let conn = &mut *conn;
        type Above = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        );
        let chain: Vec<Above> = sqlx::query_as(
            "WITH RECURSIVE above (id) AS (\
               SELECT i.id FROM issues i WHERE i.id = ? AND i.company_id = ? \
               UNION \
               SELECT p.id FROM above a JOIN issues c ON c.id = a.id \
                 JOIN issues p ON p.id = c.privacy_parent_issue_id \
                   AND p.company_id = c.company_id \
               WHERE p.visibility <> 'open' OR EXISTS (SELECT 1 FROM projects j \
                 WHERE j.id = p.project_id AND j.visibility <> 'open')) \
             SELECT i.id, i.project_id, i.responsible_user_id, i.created_by_user_id, i.created_at \
             FROM above a JOIN issues i ON i.id = a.id",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
        let ids = chain
            .iter()
            .map(|row| parse_uuid("id", &row.0))
            .collect::<StoreResult<BTreeSet<_>>>()?;
        let readable = readable_issue_ids_on(conn, company_id, scope, &ids).await?;
        let here = issue_id.to_string();
        let shown = |id: &str| {
            let named = Uuid::parse_str(id).is_ok_and(|id| readable.contains(&id));
            if named { id.to_owned() } else { here.clone() }
        };
        let mut entries = Vec::new();
        for row in &chain {
            let grants: Vec<GrantRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT {GRANT_COLUMNS} FROM issue_access_grants WHERE issue_id = ?"
            )))
            .bind(row.0.clone())
            .fetch_all(&mut *conn)
            .await?;
            entries.extend(grants.into_iter().map(|grant| IssueAccessEntry {
                inherited: row.0 != here,
                issue_id: shown(&row.0),
                ..grant_entry(grant)
            }));
        }
        entries.sort_by(|a, b| (&b.created_at, &b.id).cmp(&(&a.created_at, &a.id)));
        let projects: BTreeSet<&String> = chain.iter().filter_map(|row| row.1.as_ref()).collect();
        for project in projects {
            let members: Vec<(String, String, String, String)> = sqlx::query_as(
                "SELECT m.id, m.subject_type, m.subject_id, m.created_at \
                 FROM project_access_members m JOIN projects p ON p.id = m.project_id \
                 WHERE m.project_id = ? AND p.company_id = ? AND p.visibility <> 'open' \
                 ORDER BY m.created_at, m.id",
            )
            .bind(project.clone())
            .bind(company_id.to_string())
            .fetch_all(&mut *conn)
            .await?;
            entries.extend(members.into_iter().map(|member| IssueAccessEntry {
                id: format!("project:{}", member.0),
                issue_id: here.clone(),
                subject_type: member.1,
                subject_id: member.2,
                source: "project".to_owned(),
                granted_by_user_id: None,
                granted_by_agent_id: None,
                created_at: member.3,
                revoked_at: None,
                inherited: true,
                subject: AccessSubject::default(),
            }));
        }
        for (id, _, responsible, created_by, created_at) in &chain {
            let owners: BTreeSet<&String> =
                [responsible, created_by].into_iter().flatten().collect();
            entries.extend(owners.into_iter().map(|person| IssueAccessEntry {
                id: format!("owner:{}:{person}", shown(id)),
                issue_id: shown(id),
                subject_type: "user".to_owned(),
                subject_id: person.clone(),
                source: "owner".to_owned(),
                granted_by_user_id: None,
                granted_by_agent_id: None,
                created_at: created_at.clone(),
                revoked_at: None,
                inherited: *id != here,
                subject: AccessSubject::default(),
            }));
        }
        name_entries_on(conn, company_id, &mut entries).await?;
        Ok(entries)
    }

    /// Whether this is an agent, or an active person, of the company.
    pub async fn is_access_subject(
        &self,
        company_id: Uuid,
        kind: &str,
        id: &str,
    ) -> StoreResult<bool> {
        let sql = if kind == "agent" {
            "SELECT id FROM agents WHERE company_id = ? AND id = ?"
        } else {
            "SELECT id FROM company_memberships WHERE company_id = ? AND principal_id = ? \
             AND principal_type = 'user' AND status = 'active'"
        };
        let found: Option<String> = sqlx::query_scalar(sql)
            .bind(company_id.to_string())
            .bind(id.to_owned())
            .fetch_optional(&self.pool)
            .await?;
        Ok(found.is_some())
    }

    /// Give a person or agent access to a task and what is below it.
    /// Returns the grant and whether it is new.
    pub async fn grant_issue_access(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        subject: (&str, &str),
        by: &IssueCreator,
    ) -> StoreResult<(IssueAccessEntry, bool)> {
        let mut tx = self.begin_tree_write(company_id).await?;
        let issue = issue_privacy_on(&mut tx, company_id, issue_id).await?;
        if issue.privacy_root_issue_id.is_none() {
            return Err(StoreError::Conflict(
                "Open issues do not require access grants".to_owned(),
            ));
        }
        let created = grant_on(&mut tx, &issue_id.to_string(), subject, "explicit", by).await?;
        let grant: GrantRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {GRANT_COLUMNS} FROM issue_access_grants \
             WHERE issue_id = ? AND subject_type = ? AND subject_id = ? AND revoked_at IS NULL"
        )))
        .bind(issue_id.to_string())
        .bind(subject.0.to_owned())
        .bind(subject.1.to_owned())
        .fetch_one(&mut *tx)
        .await?;
        let mut grant = [grant_entry(grant)];
        name_entries_on(&mut tx, company_id, &mut grant).await?;
        tx.commit().await?;
        let [grant] = grant;
        Ok((grant, created))
    }

    /// Take back one of the task's own grants, if it is still active.
    pub async fn revoke_issue_access(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        grant_id: Uuid,
    ) -> StoreResult<Option<IssueAccessEntry>> {
        let mut tx = self.begin_tree_write(company_id).await?;
        let done = sqlx::query(
            "UPDATE issue_access_grants SET revoked_at = ? \
             WHERE id = ? AND issue_id = ? AND revoked_at IS NULL",
        )
        .bind(fmt_time(now()))
        .bind(grant_id.to_string())
        .bind(issue_id.to_string())
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(None);
        }
        let grant: GrantRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {GRANT_COLUMNS} FROM issue_access_grants WHERE id = ?"
        )))
        .bind(grant_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        let mut grant = [grant_entry(grant)];
        name_entries_on(&mut tx, company_id, &mut grant).await?;
        tx.commit().await?;
        let [grant] = grant;
        Ok(Some(grant))
    }

    pub async fn project_privacy(
        &self,
        company_id: Uuid,
        project_id: Uuid,
    ) -> StoreResult<ProjectPrivacy> {
        sqlx::query_as(
            "SELECT visibility, privacy_owner_user_id, personal_owner_user_id \
             FROM projects WHERE id = ? AND company_id = ?",
        )
        .bind(project_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("project {project_id}")))
    }

    pub async fn set_project_privacy(
        &self,
        company_id: Uuid,
        project_id: Uuid,
        private: bool,
        by: &IssueCreator,
    ) -> StoreResult<()> {
        let mut tx = self.begin_tree_write(company_id).await?;
        set_project_privacy_on(&mut tx, company_id, project_id, private, by).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Who may open a private project.
    pub async fn project_access(
        &self,
        company_id: Uuid,
        project_id: Uuid,
    ) -> StoreResult<Vec<ProjectAccessEntry>> {
        let rows = self
            .list_project_access_members(company_id, project_id)
            .await?;
        let mut conn = self.pool.acquire().await?;
        let key = |kind: &str, id: &str| (kind.to_owned(), id.to_owned());
        let wanted = rows
            .iter()
            .map(|row| key(&row.subject_type, &row.subject_id))
            .collect();
        let shown = subjects_on(&mut conn, company_id, wanted).await?;
        Ok(rows
            .into_iter()
            .map(|row| ProjectAccessEntry {
                subject: shown
                    .get(&key(&row.subject_type, &row.subject_id))
                    .cloned()
                    .unwrap_or_default(),
                id: row.id.to_string(),
                company_id,
                project_id,
                subject_type: row.subject_type,
                subject_id: row.subject_id,
                created_at: row.created_at.to_string(),
            })
            .collect())
    }

    /// Returns whether there was such a member.
    pub async fn remove_project_access_member(
        &self,
        company_id: Uuid,
        project_id: Uuid,
        member_id: Uuid,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_tree_write(company_id).await?;
        let member: Option<(String, String)> = sqlx::query_as(
            "DELETE FROM project_access_members WHERE id = ? AND company_id = ? AND project_id = ? \
             RETURNING subject_type, subject_id",
        )
        .bind(member_id.to_string())
        .bind(company_id.to_string())
        .bind(project_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((kind, id)) = member else {
            return Ok(false);
        };
        let member = Some((kind.as_str(), id.as_str()));
        revoke_project_grants_on(&mut tx, company_id, project_id, member).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Whether this person may open the task and project something is
    /// bound to. Someone unknown, or no longer in the company, may only
    /// use what is open to everyone.
    pub async fn person_may_use_work(
        &self,
        company_id: Uuid,
        person: Option<&str>,
        issue_id: Option<Uuid>,
        project_id: Option<Uuid>,
    ) -> StoreResult<bool> {
        let person = person.unwrap_or_default();
        let admin: Option<String> =
            sqlx::query_scalar("SELECT id FROM \"user\" WHERE id = ? AND is_instance_admin = 1")
                .bind(person.to_owned())
                .fetch_optional(&self.pool)
                .await?;
        let scope = if admin.is_some() || person == LOCAL_BOARD {
            ReadScope::Admin(person.to_owned())
        } else if self.is_access_subject(company_id, "user", person).await? {
            ReadScope::User(person.to_owned())
        } else {
            ReadScope::User(String::new())
        };
        if let Some(issue_id) = issue_id {
            let ids = BTreeSet::from([issue_id]);
            let readable = self.readable_issue_ids(company_id, &scope, &ids).await?;
            if readable.is_empty() {
                return Ok(false);
            }
        }
        match project_id {
            Some(project_id) => self.project_readable(company_id, &scope, project_id).await,
            None => Ok(true),
        }
    }
}
