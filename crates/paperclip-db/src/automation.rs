//! The work under the responsibilities of a person, to tell what of it runs
//! by itself (W4-21; TS `automationWork` of `services/responsibilities.ts` and
//! `automationFacts` of `services/routines.ts`). Plan:
//! `docs/plans/parity/w4-21-automation.md`.

use std::collections::HashMap;

use serde_json::Value;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::dashboard_talks::reader_of;
use super::resource_visibility::{ReadScope, issue_read_condition, project_read_condition};
use super::routine_offers::{OFFER, ORIGIN};
use super::{Store, StoreResult, int, opt_text, text};

/// Where a conversation about automating a task comes from. Its origin is
/// that task.
pub const AUTOMATION_TALK: &str = "automation_conversation";
/// What kind of card a proposal in such a conversation is.
pub const AUTOMATION_PROPOSAL: &str = "propose_automation";

/// Tasks of these kinds are no work that a person does by hand, nor are those
/// below them.
pub const NOT_BY_HAND: [&str; 6] = [
    "routine_execution",
    "onboarding_first_task",
    "responsibility_bar",
    AUTOMATION_TALK,
    "responsibility_status_update",
    "responsibility_dashboard",
];

/// Takes the company and the person.
const DUTIES: &str = "duties (id) AS (SELECT id FROM responsibilities \
       WHERE company_id = ? AND owner_user_id = ? AND status = 'active')";

#[derive(Debug, Clone)]
pub struct ActiveDuty {
    pub id: String,
    pub area: Option<String>,
    pub run_by: Option<String>,
    /// Something is filed under it.
    pub has_links: bool,
}

/// A task under a responsibility, that is open or was done not long ago.
#[derive(Debug, Clone)]
pub struct WorkTask {
    pub duty: String,
    pub id: String,
    pub identifier: Option<String>,
    pub title: String,
    pub status: String,
    pub agent: Option<String>,
    pub user: Option<String>,
    pub completed_at: Option<String>,
    pub updated_at: String,
    /// No routine made it or was made of it, and it is no conversation.
    pub is_manual: bool,
}

/// What starts a routine. Only those that are on are named.
#[derive(Debug, Clone)]
pub struct Start {
    pub kind: String,
    pub label: Option<String>,
    pub timezone: Option<String>,
    pub next_run_at: Option<String>,
    pub public_id: Option<String>,
    pub signing_mode: Option<String>,
    /// When another system called last, but for tests.
    pub called_at: Option<String>,
}

/// A routine under a responsibility.
#[derive(Debug, Clone)]
pub struct WorkRoutine {
    pub duty: String,
    pub id: String,
    pub title: String,
    pub status: String,
    pub agent: Option<String>,
    pub last_run_at: Option<String>,
    pub starts: Vec<Start>,
}

/// An offer to repeat a task that waits for a person.
#[derive(Debug, Clone)]
pub struct WaitingOffer {
    pub card: String,
    pub agent: Option<String>,
    pub payload: Value,
}

/// A conversation about automating a task.
#[derive(Debug, Clone)]
pub struct OpenTalk {
    pub issue: String,
    pub identifier: Option<String>,
    pub agent: Option<String>,
    /// A proposal waits for the person.
    pub is_waiting: bool,
}

#[derive(Debug, Default)]
pub struct AutomationWork {
    pub duties: Vec<ActiveDuty>,
    pub tasks: Vec<WorkTask>,
    pub routines: Vec<WorkRoutine>,
    /// By the task that they are on.
    pub offers: HashMap<String, WaitingOffer>,
    /// By the task that they are about.
    pub talks: HashMap<String, OpenTalk>,
}

/// Bind these values, in order.
macro_rules! ask {
    ($sql:expr, $values:expr) => {{
        let mut query = sqlx::query(sqlx::AssertSqlSafe($sql));
        for value in $values {
            query = query.bind(value);
        }
        query
    }};
}
pub(super) use ask;

impl Store {
    /// What is under the active responsibilities of a person, as this reader
    /// may see it. Tasks that were done before `since` are left out.
    pub async fn automation_work(
        &self,
        company: Uuid,
        owner: &str,
        since: &str,
        scope: &ReadScope,
    ) -> StoreResult<AutomationWork> {
        let company = company.to_string();
        let rows = sqlx::query(
            "SELECT r.id, r.area_id, r.run_by_agent_id, CAST(CASE WHEN EXISTS ( \
               SELECT 1 FROM responsibility_links l WHERE l.responsibility_id = r.id) \
               THEN 1 ELSE 0 END AS BIGINT) AS has_links \
             FROM responsibilities r WHERE r.company_id = ? AND r.owner_user_id = ? \
             AND r.status = 'active' ORDER BY r.sort_order, r.created_at, r.id",
        )
        .bind(company.clone())
        .bind(owner.to_owned())
        .fetch_all(self.pool())
        .await?;
        if rows.is_empty() {
            return Ok(AutomationWork::default());
        }
        let duty = |row: &AnyRow| {
            Ok(ActiveDuty {
                id: text(row, "id")?,
                area: opt_text(row, "area_id")?,
                run_by: opt_text(row, "run_by_agent_id")?,
                has_links: int(row, "has_links")? > 0,
            })
        };
        let duties = rows.iter().map(duty).collect::<StoreResult<_>>()?;
        Ok(AutomationWork {
            duties,
            tasks: self.work_tasks(&company, owner, since, scope).await?,
            routines: self.work_routines(&company, owner, scope).await?,
            offers: self.waiting_offers(&company).await?,
            talks: self.open_talks(&company, owner, scope).await?,
        })
    }

    async fn work_tasks(
        &self,
        company: &str,
        owner: &str,
        since: &str,
        scope: &ReadScope,
    ) -> StoreResult<Vec<WorkTask>> {
        let readable = issue_read_condition("i", scope);
        let kinds = NOT_BY_HAND.map(|kind| format!("'{kind}'")).join(", ");
        // Those above that were seen already are not followed again.
        let sql = format!(
            "WITH RECURSIVE {DUTIES}, \
             members (duty, id) AS ( \
               SELECT l.responsibility_id, l.issue_id FROM duties d \
                 JOIN responsibility_links l ON l.responsibility_id = d.id \
                 WHERE l.issue_id IS NOT NULL \
               UNION SELECT l.responsibility_id, t.id FROM duties d \
                 JOIN responsibility_links l ON l.responsibility_id = d.id \
                 JOIN issues t ON t.project_id = l.project_id AND t.company_id = l.company_id), \
             above (start, id, parent_id, origin_kind) AS ( \
               SELECT i.id, i.id, i.parent_id, i.origin_kind FROM members m \
                 JOIN issues i ON i.id = m.id \
               UNION SELECT a.start, p.id, p.parent_id, p.origin_kind FROM above a \
                 JOIN issues p ON p.id = a.parent_id WHERE p.company_id = ?) \
             SELECT m.duty, i.id, i.identifier, i.title, i.status, i.assignee_agent_id, \
               i.assignee_user_id, i.completed_at, i.updated_at, CAST(CASE \
                 WHEN i.id IN (SELECT a.start FROM above a WHERE a.origin_kind IN ({kinds})) \
                   OR i.id IN (SELECT ro.origin_id FROM routines ro WHERE ro.company_id = ? \
                     AND ro.origin_kind = '{ORIGIN}' AND ro.status <> 'archived' \
                     AND ro.origin_id IS NOT NULL) \
                   OR i.id IN (SELECT c.issue_id FROM issue_thread_interactions c \
                     WHERE c.company_id = ? AND c.kind = '{OFFER}' AND c.status = 'accepted') \
                 THEN 0 ELSE 1 END AS BIGINT) AS is_manual \
             FROM members m JOIN issues i ON i.id = m.id \
             WHERE i.company_id = ? AND i.hidden_at IS NULL AND {} \
               AND (i.status NOT IN ('done', 'cancelled') OR (i.status = 'done' \
                 AND COALESCE(i.completed_at, i.updated_at) >= ?))",
            readable.sql
        );
        let mut values = vec![company.to_owned(), owner.to_owned()];
        values.extend(vec![company.to_owned(); 4]);
        values.extend(readable.binds);
        values.push(since.to_owned());
        let rows = ask!(sql, values).fetch_all(self.pool()).await?;
        let task = |row: &AnyRow| {
            Ok(WorkTask {
                duty: text(row, "duty")?,
                id: text(row, "id")?,
                identifier: opt_text(row, "identifier")?,
                title: text(row, "title")?,
                status: text(row, "status")?,
                agent: opt_text(row, "assignee_agent_id")?,
                user: opt_text(row, "assignee_user_id")?,
                completed_at: opt_text(row, "completed_at")?,
                updated_at: text(row, "updated_at")?,
                is_manual: int(row, "is_manual")? > 0,
            })
        };
        rows.iter().map(task).collect()
    }

    /// The routines, by title. One in a project that this reader cannot see
    /// is left out.
    async fn work_routines(
        &self,
        company: &str,
        owner: &str,
        scope: &ReadScope,
    ) -> StoreResult<Vec<WorkRoutine>> {
        let readable = project_read_condition("p", scope);
        let members = format!(
            "{DUTIES}, members (duty, id) AS ( \
               SELECT l.responsibility_id, l.routine_id FROM duties d \
                 JOIN responsibility_links l ON l.responsibility_id = d.id \
                 WHERE l.routine_id IS NOT NULL \
               UNION SELECT l.responsibility_id, t.id FROM duties d \
                 JOIN responsibility_links l ON l.responsibility_id = d.id \
                 JOIN routines t ON t.project_id = l.project_id AND t.company_id = l.company_id)"
        );
        let sql = format!(
            "WITH {members} SELECT t.routine_id, t.kind, t.label, t.timezone, t.next_run_at, \
               t.public_id, t.signing_mode, t.last_webhook_delivery FROM routine_triggers t \
             WHERE t.company_id = ? AND t.enabled = 1 AND t.archived = 0 \
               AND t.routine_id IN (SELECT id FROM members) ORDER BY t.created_at, t.id"
        );
        let own = || vec![company.to_owned(), owner.to_owned(), company.to_owned()];
        let mut starts: HashMap<String, Vec<Start>> = HashMap::new();
        for row in &ask!(sql, own()).fetch_all(self.pool()).await? {
            let call = opt_text(row, "last_webhook_delivery")?.unwrap_or_default();
            let call: Value = serde_json::from_str(&call).unwrap_or_default();
            let called_at = call["receivedAt"].as_str().filter(|_| call["test"] != true);
            let start = Start {
                kind: text(row, "kind")?,
                label: opt_text(row, "label")?,
                timezone: opt_text(row, "timezone")?,
                next_run_at: opt_text(row, "next_run_at")?,
                public_id: opt_text(row, "public_id")?,
                signing_mode: opt_text(row, "signing_mode")?,
                called_at: called_at.map(str::to_owned),
            };
            let routine = text(row, "routine_id")?;
            starts.entry(routine).or_default().push(start);
        }
        let sql = format!(
            "WITH {members} SELECT m.duty, ro.id, ro.title, ro.status, ro.assignee_agent_id, \
               ro.last_triggered_at FROM members m JOIN routines ro ON ro.id = m.id \
             WHERE ro.company_id = ? AND ro.status <> 'archived' \
               AND (ro.project_id IS NULL OR EXISTS (SELECT 1 FROM projects p \
                 WHERE p.id = ro.project_id AND {})) ORDER BY LOWER(ro.title), ro.id",
            readable.sql
        );
        let values = own().into_iter().chain(readable.binds);
        let rows = ask!(sql, values).fetch_all(self.pool()).await?;
        let routine = |row: &AnyRow| {
            let id = text(row, "id")?;
            Ok(WorkRoutine {
                duty: text(row, "duty")?,
                title: text(row, "title")?,
                status: text(row, "status")?,
                agent: opt_text(row, "assignee_agent_id")?,
                last_run_at: opt_text(row, "last_triggered_at")?,
                starts: starts.get(&id).cloned().unwrap_or_default(),
                id,
            })
        };
        rows.iter().map(routine).collect()
    }

    /// All that wait in the company. Only what is on a task that is shown is
    /// used.
    async fn waiting_offers(&self, company: &str) -> StoreResult<HashMap<String, WaitingOffer>> {
        let rows = sqlx::query(
            "SELECT id, issue_id, created_by_agent_id, payload FROM issue_thread_interactions \
             WHERE company_id = ? AND kind = ? AND status = 'pending' ORDER BY created_at, id",
        )
        .bind(company.to_owned())
        .bind(OFFER)
        .fetch_all(self.pool())
        .await?;
        let mut found = HashMap::new();
        for row in &rows {
            let payload = serde_json::from_str(&text(row, "payload")?).unwrap_or_default();
            let offer = WaitingOffer {
                card: text(row, "id")?,
                agent: opt_text(row, "created_by_agent_id")?,
                payload,
            };
            found.insert(text(row, "issue_id")?, offer);
        }
        Ok(found)
    }

    /// The last conversation of this person about each task, while it is open
    /// or a proposal waits in it.
    async fn open_talks(
        &self,
        company: &str,
        owner: &str,
        scope: &ReadScope,
    ) -> StoreResult<HashMap<String, OpenTalk>> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "SELECT i.origin_id, i.id, i.identifier, i.status, i.assignee_agent_id, \
               CAST(CASE WHEN EXISTS (SELECT 1 FROM issue_thread_interactions c \
                 WHERE c.company_id = i.company_id AND c.issue_id = i.id \
                   AND c.kind = '{AUTOMATION_PROPOSAL}' AND c.status = 'pending') \
                 THEN 1 ELSE 0 END AS BIGINT) AS is_waiting \
             FROM issues i WHERE i.company_id = ? AND i.origin_kind = '{AUTOMATION_TALK}' \
               AND i.personal_to = ? AND i.status <> 'cancelled' AND i.origin_id IS NOT NULL \
               AND {} ORDER BY i.created_at, i.id",
            readable.sql
        );
        let values = [company.to_owned(), reader_of(owner)];
        let values = values.into_iter().chain(readable.binds);
        let mut found = HashMap::new();
        for row in &ask!(sql, values).fetch_all(self.pool()).await? {
            let (task, is_waiting) = (text(row, "origin_id")?, int(row, "is_waiting")? > 0);
            if !is_waiting && text(row, "status")? == "done" {
                found.remove(&task);
                continue;
            }
            let talk = OpenTalk {
                issue: text(row, "id")?,
                identifier: opt_text(row, "identifier")?,
                agent: opt_text(row, "assignee_agent_id")?,
                is_waiting,
            };
            found.insert(task, talk);
        }
        Ok(found)
    }
}
