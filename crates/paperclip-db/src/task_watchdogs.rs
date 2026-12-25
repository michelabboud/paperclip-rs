//! Watchdogs: an agent looks at a task and those below it once nothing goes on
//! there any more (P51; TS `services/task-watchdogs.ts`).
//!
//! What stands still is known by a fingerprint of the open tasks at the ends of
//! the tree. The same standstill is looked at once.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use paperclip_domain::{IssueStatus, new_id, now};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::tree_control::active_pause;
use super::{
    IssueCreator, NewComment, NewIssue, Store, StoreError, StoreResult, fmt_time, int, json_text,
    opt_text, opt_uuid, parse_uuid, text,
};

/// Where the task comes from in which a watchdog looks.
pub const ORIGIN: &str = "task_watchdog";
const PREFIX: &str = "task_watchdog_stop:";
/// A tree that is deeper is not looked at, as something could go on there.
const DEEPEST: i64 = 100;
/// The first run of a new task may not be there yet.
const FIRST_RUN: Duration = Duration::seconds(15);
/// What a watchdog changes can make the tree stand still in another way, at
/// which it looks again. So often in a day.
const MOST_A_DAY: i64 = 24;
/// As many tasks are named where it is told what stands still.
const MOST_NAMED: usize = 12;

#[derive(Debug, Clone, PartialEq)]
pub struct Watchdog {
    pub id: Uuid,
    pub company: Uuid,
    /// The one it watches.
    pub task: Uuid,
    pub agent: Uuid,
    pub instructions: Option<String>,
    /// In which it looks.
    pub review: Option<Uuid>,
    for_person: Option<String>,
    observed: Option<String>,
    observed_as: Value,
    reviewed: Option<String>,
    reviewed_as: Value,
    triggered_at: Option<String>,
    /// All of it as the API shows it.
    shown: Value,
}

impl Watchdog {
    /// As it is shown where it was asked for.
    pub fn shown(&self) -> &Value {
        &self.shown
    }

    /// As it is shown on a task: without who set it.
    pub fn summary(&self) -> Value {
        let mut shown = self.shown.clone();
        if let Some(fields) = shown.as_object_mut() {
            fields
                .retain(|name, _| !name.starts_with("createdBy") && !name.starts_with("updatedBy"));
        }
        shown
    }

    /// The tasks that stood still when it was woken.
    pub fn stopped(&self) -> Vec<Uuid> {
        let leaves = self.observed_as["materialLeaves"].as_array();
        let ids = leaves.into_iter().flatten();
        ids.filter_map(|leaf| leaf["issueId"].as_str()?.parse().ok())
            .collect()
    }

    fn has_reviewed(&self, stop: &Stop) -> bool {
        self.reviewed.as_deref() == Some(stop.fingerprint.as_str())
            || is_less_of(&stop.snapshot, &self.reviewed_as)
    }
}

/// Who sets a watchdog.
#[derive(Debug, Clone, Default)]
pub struct Setter {
    pub agent: Option<Uuid>,
    pub user: Option<String>,
    pub run: Option<Uuid>,
    /// For whom it is to look.
    pub person: Option<String>,
}

/// One that is to be set.
#[derive(Debug, Clone)]
pub struct NewWatchdog {
    pub agent: Uuid,
    pub instructions: Option<String>,
    pub by: Setter,
}

/// Why an agent is to look now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub company: Uuid,
    pub review: Uuid,
    pub agent: Uuid,
    /// The same as long as it is about the same standstill.
    pub key: String,
}

/// What a run may do that looks for a watchdog.
#[derive(Debug, Clone, PartialEq)]
pub struct Watch {
    pub review: Uuid,
    pub task: Uuid,
    /// Of the standstill it is to look at.
    pub fingerprint: String,
    /// None when nobody wants it to look any more.
    pub watchdog: Option<Watchdog>,
}

/// An open task without open ones below it.
#[derive(Debug, Clone, PartialEq)]
struct Leaf {
    name: String,
    status: String,
    is_open: bool,
    waits: usize,
}

#[derive(Debug, Clone, PartialEq)]
struct Stop {
    fingerprint: String,
    snapshot: Value,
    leaves: Vec<Leaf>,
}

#[derive(Debug, Clone, PartialEq)]
enum Tree {
    /// It is gone or no task that can be watched.
    Gone,
    Paused,
    TooDeep,
    Live,
    /// A task in it was only just made.
    New,
    Stopped(Stop),
}

/// The tasks that are watched as `sub`: the first and all below it, without
/// those in which watchdogs look. Takes the company, the task and the company.
const SUB: &str = "WITH RECURSIVE sub (id, depth) AS ( \
     SELECT id, 0 FROM issues WHERE company_id = ? AND id = ? AND hidden_at IS NULL \
       AND harness_kind IS NULL \
     UNION SELECT c.id, sub.depth + 1 FROM issues c JOIN sub ON c.parent_id = sub.id \
     WHERE c.company_id = ? AND c.hidden_at IS NULL AND c.harness_kind IS NULL \
       AND COALESCE(c.origin_kind, '') <> 'task_watchdog' AND sub.depth < 100)";

/// Whether something goes on in `sub.id`, or is about to.
const GOES_ON: &str = "(EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.issue_id = sub.id \
       AND r.status IN ('queued', 'running', 'scheduled_retry')) \
     OR EXISTS (SELECT 1 FROM issues i JOIN heartbeat_runs r \
       ON r.id IN (i.checkout_run_id, i.execution_run_id) \
       WHERE i.id = sub.id AND r.status IN ('queued', 'running', 'scheduled_retry')) \
     OR EXISTS (SELECT 1 FROM agent_wakeup_requests w \
       WHERE w.company_id = (SELECT i.company_id FROM issues i WHERE i.id = sub.id) \
         AND w.status IN ('queued', 'deferred_issue_execution') \
         AND json_extract(w.payload, '$.issueId') = sub.id) \
     OR EXISTS (SELECT 1 FROM issues i WHERE i.id = sub.id \
       AND i.claim_token_hash IS NOT NULL) \
     OR EXISTS (SELECT 1 FROM task_monitors m WHERE m.issue_id = sub.id \
       AND m.next_check_at IS NOT NULL))";

/// Whether somebody is to answer or decide something on `i`.
const HAS_WAIT: &str = "(EXISTS (SELECT 1 FROM issue_thread_interactions q \
       WHERE q.company_id = i.company_id AND q.issue_id = i.id AND q.status = 'pending') \
     OR EXISTS (SELECT 1 FROM issue_approvals l JOIN approvals a ON a.id = l.approval_id \
       WHERE l.company_id = i.company_id AND l.issue_id = i.id \
         AND a.status IN ('pending', 'revision_requested')))";

const COLUMNS: &str = "id, company_id, issue_id, watchdog_agent_id, instructions, status, \
     for_user_id, watchdog_issue_id, last_observed_fingerprint, last_observed_stop_snapshot, \
     last_reviewed_fingerprint, last_reviewed_stop_snapshot, last_triggered_at, \
     last_completed_at, trigger_count, created_by_agent_id, created_by_user_id, \
     created_by_run_id, updated_by_agent_id, updated_by_user_id, updated_by_run_id, created_at, \
     updated_at";

fn watchdog(row: &AnyRow) -> StoreResult<Watchdog> {
    let mut shown = json!({
        "lastTriggeredAt": opt_text(row, "last_triggered_at")?,
        "triggerCount": int(row, "trigger_count")?,
    });
    for (name, column) in [
        ("id", "id"),
        ("companyId", "company_id"),
        ("issueId", "issue_id"),
        ("watchdogAgentId", "watchdog_agent_id"),
        ("instructions", "instructions"),
        ("status", "status"),
        ("watchdogIssueId", "watchdog_issue_id"),
        ("lastObservedFingerprint", "last_observed_fingerprint"),
        ("lastReviewedFingerprint", "last_reviewed_fingerprint"),
        ("lastCompletedAt", "last_completed_at"),
        ("createdByAgentId", "created_by_agent_id"),
        ("createdByUserId", "created_by_user_id"),
        ("createdByRunId", "created_by_run_id"),
        ("updatedByAgentId", "updated_by_agent_id"),
        ("updatedByUserId", "updated_by_user_id"),
        ("updatedByRunId", "updated_by_run_id"),
        ("createdAt", "created_at"),
        ("updatedAt", "updated_at"),
    ] {
        shown[name] = json!(opt_text(row, column)?);
    }
    let snapshot = |column: &str| json_text(row, column).unwrap_or_default();
    Ok(Watchdog {
        id: parse_uuid("id", &text(row, "id")?)?,
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        task: parse_uuid("issue_id", &text(row, "issue_id")?)?,
        agent: parse_uuid("watchdog_agent_id", &text(row, "watchdog_agent_id")?)?,
        instructions: opt_text(row, "instructions")?,
        review: opt_uuid(row, "watchdog_issue_id")?,
        for_person: opt_text(row, "for_user_id")?,
        observed: opt_text(row, "last_observed_fingerprint")?,
        observed_as: snapshot("last_observed_stop_snapshot"),
        reviewed: opt_text(row, "last_reviewed_fingerprint")?,
        reviewed_as: snapshot("last_reviewed_stop_snapshot"),
        triggered_at: opt_text(row, "last_triggered_at")?,
        shown,
    })
}

async fn active_on(conn: &mut AnyConnection, task: Uuid) -> StoreResult<Option<Watchdog>> {
    let sql =
        format!("SELECT {COLUMNS} FROM issue_watchdogs WHERE issue_id = ? AND status = 'active'");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(task.to_string())
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(watchdog).transpose()
}

/// Whether what stands still is only what was looked at already, or less.
fn is_less_of(now: &Value, reviewed: &Value) -> bool {
    let leaves = |of: &Value| of["materialLeaves"].as_array().cloned();
    let (Some(now_leaves), Some(before)) = (leaves(now), leaves(reviewed)) else {
        return false;
    };
    now["waitsByIssueId"] == reviewed["waitsByIssueId"]
        && now_leaves.iter().all(|leaf| before.contains(leaf))
}

type Found = BTreeMap<String, BTreeSet<String>>;

/// What belongs to the tasks of a tree, as `task` and `what`.
async fn found_on(
    conn: &mut AnyConnection,
    (company, task): (&str, &str),
    from: &str,
) -> StoreResult<Found> {
    let sql = format!("{SUB} SELECT {from}");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company.to_owned())
        .bind(task.to_owned())
        .bind(company.to_owned())
        .bind(company.to_owned())
        .fetch_all(conn)
        .await?;
    let mut found = Found::new();
    for row in &rows {
        let all = found.entry(text(row, "task")?).or_default();
        all.insert(text(row, "what")?);
    }
    Ok(found)
}

/// How a task and those below it are now.
async fn look_on(
    conn: &mut AnyConnection,
    company: Uuid,
    task: Uuid,
    at: OffsetDateTime,
) -> StoreResult<Tree> {
    let (company_id, task_id) = (company.to_string(), task.to_string());
    let of = (company_id.as_str(), task_id.as_str());
    let sql = format!(
        "{SUB} SELECT i.id, i.parent_id, i.identifier, i.status, i.visibility, \
         i.assignee_agent_id, i.assignee_user_id, i.origin_kind, i.created_at, \
         CAST(sub.depth AS BIGINT) AS depth, \
         CAST(CASE WHEN {GOES_ON} THEN 1 ELSE 0 END AS BIGINT) AS goes_on, \
         (SELECT COUNT(*) FROM heartbeat_runs r WHERE r.issue_id = i.id \
           AND r.status NOT IN ('queued', 'running', 'scheduled_retry')) AS ended \
         FROM sub JOIN issues i ON i.id = sub.id ORDER BY i.id"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&company_id)
        .bind(&task_id)
        .bind(&company_id)
        .fetch_all(&mut *conn)
        .await?;
    let (mut above, mut first) = (HashSet::new(), None);
    let (mut deepest, mut goes_on, mut is_new) = (0, false, false);
    let since = fmt_time(at - FIRST_RUN);
    for row in &rows {
        let is_open = !is_closed(&text(row, "status")?);
        if text(row, "id")? == task_id {
            first = Some(opt_text(row, "origin_kind")?);
        } else if is_open {
            above.extend(opt_text(row, "parent_id")?);
        }
        deepest = deepest.max(int(row, "depth")?);
        goes_on |= int(row, "goes_on")? > 0;
        is_new |= is_open && int(row, "ended")? == 0 && text(row, "created_at")? > since;
    }
    if first.is_none_or(|origin| origin.as_deref() == Some(ORIGIN)) {
        return Ok(Tree::Gone);
    }
    if deepest >= DEEPEST {
        return Ok(Tree::TooDeep);
    }
    if goes_on {
        return Ok(Tree::Live);
    }
    if active_pause(&mut *conn, company, task).await?.is_some() {
        return Ok(Tree::Paused);
    }
    if is_new {
        return Ok(Tree::New);
    }
    let blockers = found_on(
        &mut *conn,
        of,
        "r.related_issue_id AS task, r.issue_id AS what FROM issue_relations r \
         JOIN sub ON sub.id = r.related_issue_id WHERE r.company_id = ? AND r.type = 'blocks'",
    );
    let blockers = blockers.await?;
    let questions = found_on(
        &mut *conn,
        of,
        "q.issue_id AS task, q.id AS what FROM issue_thread_interactions q \
         JOIN sub ON sub.id = q.issue_id WHERE q.company_id = ? AND q.status = 'pending'",
    );
    let questions = questions.await?;
    let approvals = found_on(
        &mut *conn,
        of,
        "l.issue_id AS task, a.id AS what FROM issue_approvals l \
         JOIN approvals a ON a.id = l.approval_id JOIN sub ON sub.id = l.issue_id \
         WHERE l.company_id = ? AND a.status IN ('pending', 'revision_requested')",
    );
    let approvals = approvals.await?;
    let none = BTreeSet::new();
    let (mut leaves, mut ends, mut waits) = (Vec::new(), Vec::new(), json!({}));
    for row in &rows {
        let (id, status) = (text(row, "id")?, text(row, "status")?);
        if is_closed(&status) {
            continue;
        }
        let its = |of: &Found| of.get(&id).unwrap_or(&none).clone();
        let (asked, decides) = (its(&questions), its(&approvals));
        if !asked.is_empty() || !decides.is_empty() {
            waits[id.as_str()] =
                json!({ "pendingInteractionIds": asked, "pendingApprovalIds": decides });
        }
        if above.contains(&id) {
            continue;
        }
        ends.push(json!({
            "issueId": id,
            "status": status,
            "assigneeAgentId": opt_text(row, "assignee_agent_id")?,
            "assigneeUserId": opt_text(row, "assignee_user_id")?,
            "blockerIssueIds": its(&blockers),
            "pendingInteractionIds": asked,
            "pendingApprovalIds": decides,
        }));
        leaves.push(Leaf {
            name: opt_text(row, "identifier")?.unwrap_or(id),
            status,
            is_open: text(row, "visibility")? == "open",
            waits: asked.len() + decides.len(),
        });
    }
    let mut snapshot = json!({
        "version": 2,
        "companyId": company,
        "watchedIssueId": task,
        "materialLeaves": ends,
        "waitsByIssueId": waits,
    });
    let digest = Sha256::digest(snapshot.to_string().as_bytes());
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let fingerprint = format!("{PREFIX}{digest}");
    snapshot["fingerprint"] = json!(fingerprint);
    Ok(Tree::Stopped(Stop {
        fingerprint,
        snapshot,
        leaves,
    }))
}

fn is_closed(status: &str) -> bool {
    [IssueStatus::Done, IssueStatus::Cancelled]
        .iter()
        .any(|closed| closed.as_str() == status)
}

/// The task in which a watchdog looks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Review {
    id: Uuid,
    status: String,
    fingerprint: String,
    /// Somebody other than its agent is to do something about it, or its
    /// agent has looked and wants nothing more.
    has_path: bool,
}

impl Review {
    /// Whether the agent has said what it found. Cancelling it says that
    /// nobody has to look.
    fn is_over(&self) -> bool {
        is_closed(&self.status)
            || self.status == IssueStatus::Blocked.as_str()
            || (self.status == IssueStatus::InReview.as_str() && self.has_path)
    }
}

/// The one of this watchdog: for the same agent and the same person, as it can
/// say what only they may read. For nobody in particular it is the one it had.
async fn review_on(conn: &mut AnyConnection, of: &Watchdog) -> StoreResult<Option<Review>> {
    let sql = format!(
        "SELECT i.id, i.status, i.origin_fingerprint, CAST(CASE WHEN i.assignee_user_id IS NOT \
         NULL OR {HAS_WAIT} OR EXISTS (SELECT 1 FROM task_monitors m WHERE m.issue_id = i.id \
         AND m.next_check_at IS NOT NULL) OR EXISTS (SELECT 1 FROM heartbeat_runs r \
         WHERE r.issue_id = i.id AND r.created_at >= ? \
           AND r.status NOT IN ('queued', 'running', 'scheduled_retry')) \
         THEN 1 ELSE 0 END AS BIGINT) AS has_path \
         FROM issues i WHERE i.company_id = ? AND i.origin_kind = '{ORIGIN}' AND i.origin_id = ? \
         AND i.hidden_at IS NULL AND (i.assignee_agent_id = ? OR (i.assignee_user_id IS NOT NULL \
           AND i.id = ?)) AND (i.responsible_user_id = ? OR (CAST(? AS TEXT) IS NULL \
           AND i.id = ?)) ORDER BY i.created_at DESC, i.id DESC LIMIT 1"
    );
    let had = of.review.map(|id| id.to_string());
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(of.triggered_at.clone().unwrap_or_default())
        .bind(of.company.to_string())
        .bind(of.task.to_string())
        .bind(of.agent.to_string())
        .bind(had.clone())
        .bind(of.for_person.clone())
        .bind(of.for_person.clone())
        .bind(had)
        .fetch_optional(conn)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(Review {
        id: parse_uuid("id", &text(&row, "id")?)?,
        status: text(&row, "status")?,
        fingerprint: text(&row, "origin_fingerprint")?,
        has_path: int(&row, "has_path")? > 0,
    }))
}

/// Of which standstill the agent has said what it found, if that is not known
/// yet.
fn newly_reviewed<'r>(of: &Watchdog, review: Option<&'r Review>) -> Option<&'r Review> {
    review.filter(|review| {
        review.is_over()
            && review.fingerprint.starts_with(PREFIX)
            && of.reviewed.as_deref() != Some(review.fingerprint.as_str())
    })
}

async fn goes_on_on(conn: &mut AnyConnection, task: Uuid) -> StoreResult<bool> {
    let sql = format!("SELECT COUNT(*) FROM issues sub WHERE sub.id = ? AND {GOES_ON}");
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(task.to_string())
        .fetch_one(conn)
        .await?;
    Ok(count > 0)
}

async fn count_on(
    conn: &mut AnyConnection,
    sql: &'static str,
    binds: [&str; 2],
) -> StoreResult<i64> {
    Ok(sqlx::query_scalar(sql)
        .bind(binds[0].to_owned())
        .bind(binds[1].to_owned())
        .fetch_one(conn)
        .await?)
}

/// What the task of a watchdog says about what stands still.
fn words(name: &str, stop: &Stop, again: bool) -> String {
    let mut said = format!(
        "Task watchdog {} for stopped subtree.\n\nWatched issue: {name}\nStopped fingerprint: \
         `{}`\n\nStopped leaves:\n",
        if again { "resumed" } else { "started" },
        stop.fingerprint
    );
    // Whoever reads this may not read those that are private.
    let named = stop.leaves.iter().filter(|leaf| leaf.is_open);
    let mut count = 0;
    for leaf in named.take(MOST_NAMED) {
        count += 1;
        said.push_str(&format!("- {}: {}", leaf.name, leaf.status));
        if leaf.waits > 0 {
            said.push_str(&format!(" (waits for {} answers)", leaf.waits));
        }
        said.push('\n');
    }
    match stop.leaves.len() - count {
        0 if count == 0 => said.push_str("- No leaf issues found.\n"),
        0 => {}
        more => said.push_str(&format!("- {more} more\n")),
    }
    said
}

impl Store {
    pub async fn task_watchdog(&self, task: Uuid) -> StoreResult<Option<Watchdog>> {
        let mut conn = self.pool().acquire().await?;
        active_on(&mut conn, task).await
    }

    /// Have an agent watch a task, in the place of whichever did before. Also
    /// whether there was none before.
    pub async fn set_task_watchdog(
        &self,
        (company, task): (Uuid, Uuid),
        new: &NewWatchdog,
    ) -> StoreResult<(Watchdog, bool)> {
        let mut tx = self.begin_tree_write(company).await?;
        let set = Self::set_watchdog_on(&mut tx, (company, task), new).await?;
        tx.commit().await?;
        Ok(set)
    }

    pub(super) async fn set_watchdog_on(
        conn: &mut AnyConnection,
        (company, task): (Uuid, Uuid),
        new: &NewWatchdog,
    ) -> StoreResult<(Watchdog, bool)> {
        let (agent, by) = (new.agent, &new.by);
        let person = by.person.as_deref();
        // Else it would never look, and nobody know.
        if !Self::agent_may_work_for_on(&mut *conn, company, agent, person, task).await? {
            return Err(StoreError::Conflict(
                "The agent that is to watch this private task takes no part in it".to_owned(),
            ));
        }
        let stamp = fmt_time(now());
        let before: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT watchdog_agent_id, for_user_id FROM issue_watchdogs WHERE issue_id = ?",
        )
        .bind(task.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let by_agent = by.agent.map(|id| id.to_string());
        let by_run = by.run.map(|id| id.to_string());
        if before.is_none() {
            sqlx::query(
                "INSERT INTO issue_watchdogs (id, company_id, issue_id, watchdog_agent_id, \
                 status, created_by_agent_id, created_by_user_id, created_by_run_id, created_at, \
                 updated_at) VALUES (?, ?, ?, ?, 'active', ?, ?, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company.to_string())
            .bind(task.to_string())
            .bind(agent.to_string())
            .bind(by_agent.clone())
            .bind(by.user.clone())
            .bind(by_run.clone())
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query(
            "UPDATE issue_watchdogs SET watchdog_agent_id = ?, for_user_id = ?, \
             instructions = ?, status = 'active', updated_by_agent_id = ?, \
             updated_by_user_id = ?, updated_by_run_id = ?, updated_at = ? WHERE issue_id = ?",
        )
        .bind(agent.to_string())
        .bind(by.person.clone())
        .bind(new.instructions.clone())
        .bind(by_agent)
        .bind(by.user.clone())
        .bind(by_run)
        .bind(&stamp)
        .bind(task.to_string())
        .execute(&mut *conn)
        .await?;
        // Somebody else has not looked at anything yet.
        let is_other = before
            .as_ref()
            .is_some_and(|(had, person)| *had != agent.to_string() || *person != by.person);
        if is_other {
            sqlx::query(
                "UPDATE issue_watchdogs SET watchdog_issue_id = NULL, \
                 last_observed_fingerprint = NULL, last_observed_stop_snapshot = NULL, \
                 last_reviewed_fingerprint = NULL, last_reviewed_stop_snapshot = NULL \
                 WHERE issue_id = ?",
            )
            .bind(task.to_string())
            .execute(&mut *conn)
            .await?;
        }
        let now = active_on(&mut *conn, task).await?;
        let now = now.ok_or_else(|| StoreError::NotFound("watchdog".to_owned()))?;
        Ok((now, before.is_none()))
    }

    /// Have nobody watch a task any more. The one that did.
    pub async fn end_task_watchdog(
        &self,
        company: Uuid,
        task: Uuid,
        by: &Setter,
    ) -> StoreResult<Option<Watchdog>> {
        let mut tx = self.begin_tree_write(company).await?;
        let Some(had) = active_on(&mut tx, task).await? else {
            return Ok(None);
        };
        sqlx::query(
            "UPDATE issue_watchdogs SET status = 'disabled', updated_by_agent_id = ?, \
             updated_by_user_id = ?, updated_by_run_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(by.agent.map(|id| id.to_string()))
        .bind(by.user.clone())
        .bind(by.run.map(|id| id.to_string()))
        .bind(fmt_time(now()))
        .bind(had.id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(had))
    }

    /// All that watch something.
    pub async fn task_watchdogs(&self) -> StoreResult<Vec<Watchdog>> {
        let sql =
            format!("SELECT {COLUMNS} FROM issue_watchdogs WHERE status = 'active' ORDER BY id");
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(watchdog).collect()
    }

    /// Look at what one watches, and have its task ready when its agent is to
    /// look. None when there is nothing new that stands still.
    pub async fn look_for_watchdog(
        &self,
        of: &Watchdog,
        at: OffsetDateTime,
    ) -> StoreResult<Option<Trigger>> {
        // Most of the time nothing is to be done, for which others need not wait.
        {
            let mut conn = self.pool().acquire().await?;
            let review = review_on(&mut conn, of).await?;
            let is_known = newly_reviewed(of, review.as_ref()).is_none();
            let is_quiet = match look_on(&mut conn, of.company, of.task, at).await? {
                Tree::Stopped(stop) => of.has_reviewed(&stop),
                _ => true,
            };
            if is_known && is_quiet {
                return Ok(None);
            }
        }
        let mut tx = self.begin_tree_write(of.company).await?;
        let Some(of) = active_on(&mut tx, of.task).await? else {
            return Ok(None);
        };
        let found = self.look_again_on(&mut tx, of, at).await?;
        tx.commit().await?;
        Ok(found)
    }

    async fn look_again_on(
        &self,
        conn: &mut AnyConnection,
        mut of: Watchdog,
        at: OffsetDateTime,
    ) -> StoreResult<Option<Trigger>> {
        let (company, watched) = (of.company, of.task);
        let review = review_on(&mut *conn, &of).await?;
        if let Some(over) = newly_reviewed(&of, review.as_ref()) {
            self.note_reviewed_on(&mut *conn, &mut of, over).await?;
        }
        let Tree::Stopped(stop) = look_on(&mut *conn, company, watched, at).await? else {
            return Ok(None);
        };
        if of.has_reviewed(&stop) {
            return Ok(None);
        }
        // Nor for somebody who lost the task or left.
        let person = of.for_person.as_deref();
        let is_theirs = match person {
            Some(person) => {
                Self::identity_reader_candidate(&mut *conn, company, Some(watched), Some(person))
                    .await?
                    .is_some()
            }
            None => true,
        };
        if !is_theirs
            || !Self::agent_may_work_for_on(&mut *conn, company, of.agent, person, watched).await?
        {
            return Ok(None);
        }
        // Runs that begin after this look for what is found now.
        let stamp = fmt_time(now());
        if let Some(review) = &review {
            // Somebody wants it to rest.
            if active_pause(&mut *conn, company, review.id)
                .await?
                .is_some()
            {
                return Ok(None);
            }
            let is_same = review.fingerprint == stop.fingerprint;
            let is_open = !review.is_over() && review.status != IssueStatus::Backlog.as_str();
            if goes_on_on(&mut *conn, review.id).await? || (is_same && is_open) {
                note_seen_on(&mut *conn, &of, review.id, &stop, &stamp).await?;
                // Nobody was woken for it, as when the server stopped.
                let since = of.triggered_at.as_deref().unwrap_or_default();
                let sql = "SELECT COUNT(*) FROM heartbeat_runs WHERE issue_id = ? \
                           AND created_at >= ?";
                let is_lost = review.status == IssueStatus::Todo.as_str()
                    && count_on(&mut *conn, sql, [&review.id.to_string(), since]).await? == 0;
                let count = of.shown["triggerCount"].as_i64().unwrap_or(0);
                return Ok(is_lost.then(|| trigger(&of, review.id, &stop, count)));
            }
        }
        // Agents can file what they like, but not as the server.
        let looked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE company_id = ? AND entity_type = 'issue' \
             AND entity_id = ? AND actor_type = 'system' \
             AND action = 'issue.task_watchdog_triggered' AND created_at > ?",
        )
        .bind(company.to_string())
        .bind(watched.to_string())
        .bind(fmt_time(at - Duration::DAY))
        .fetch_one(&mut *conn)
        .await?;
        if looked >= MOST_A_DAY {
            tracing::debug!(issue = %watched, "a watchdog looked as often as it may in a day");
            return Ok(None);
        }
        let again = review.is_some();
        let review = match review {
            Some(review) => {
                take_up_on(&mut *conn, &of, review.id, &stop, &stamp).await?;
                review.id
            }
            None => self.new_review_on(&mut *conn, &of, &stop).await?,
        };
        let name = Self::get_issue_on(&mut *conn, watched).await?.identifier;
        let said = words(&name.unwrap_or_else(|| watched.to_string()), &stop, again);
        let said = NewComment {
            company,
            issue: review,
            agent: None,
            user: None,
            run: None,
            body: &said,
            client_request_id: None,
            source_trust: None,
            on_behalf_of: None,
            files: &[],
            program: None,
        };
        Self::create_comment_on(&mut *conn, &said).await?;
        note_seen_on(&mut *conn, &of, review, &stop, &stamp).await?;
        let count: i64 = sqlx::query_scalar(
            "UPDATE issue_watchdogs SET last_triggered_at = ?, trigger_count = trigger_count + 1 \
             WHERE id = ? RETURNING trigger_count",
        )
        .bind(&stamp)
        .bind(of.id.to_string())
        .fetch_one(&mut *conn)
        .await?;
        let details = json!({
            "source": "task_watchdogs.evaluate",
            "watchdogId": of.id,
            "watchdogIssueId": review,
            "stopFingerprint": stop.fingerprint,
            "stoppedLeaves": stop.leaves.len(),
        });
        self.file_watchdog_on(&mut *conn, &of, "issue.task_watchdog_triggered", &details)
            .await?;
        Ok(Some(trigger(&of, review, &stop, count)))
    }

    async fn file_watchdog_on(
        &self,
        conn: &mut AnyConnection,
        of: &Watchdog,
        action: &str,
        details: &Value,
    ) -> StoreResult<()> {
        self.log_activity_on(
            conn,
            of.company,
            "system",
            "system",
            action,
            "issue",
            &of.task.to_string(),
            Some(of.agent),
            None,
            details,
        )
        .await
    }

    /// Keep that the agent has said what it found.
    async fn note_reviewed_on(
        &self,
        conn: &mut AnyConnection,
        of: &mut Watchdog,
        over: &Review,
    ) -> StoreResult<()> {
        let is_seen = of.observed.as_deref() == Some(over.fingerprint.as_str());
        of.reviewed_as = match is_seen {
            true => of.observed_as.clone(),
            false => Value::Null,
        };
        of.reviewed = Some(over.fingerprint.clone());
        let stamp = fmt_time(now());
        let snapshot = (!of.reviewed_as.is_null()).then(|| of.reviewed_as.to_string());
        sqlx::query(
            "UPDATE issue_watchdogs SET last_reviewed_fingerprint = ?, \
             last_reviewed_stop_snapshot = ?, last_completed_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&over.fingerprint)
        .bind(snapshot)
        .bind(&stamp)
        .bind(&stamp)
        .bind(of.id.to_string())
        .execute(&mut *conn)
        .await?;
        let details = json!({
            "source": "task_watchdogs.review_disposition",
            "watchdogId": of.id,
            "watchdogIssueId": over.id,
            "reviewedFingerprint": over.fingerprint,
            "watchdogIssueStatus": over.status,
        });
        let action = "issue.task_watchdog_fingerprint_reviewed";
        self.file_watchdog_on(conn, of, action, &details).await
    }

    async fn new_review_on(
        &self,
        conn: &mut AnyConnection,
        of: &Watchdog,
        stop: &Stop,
    ) -> StoreResult<Uuid> {
        let watched = Self::get_issue_on(&mut *conn, of.task).await?;
        let name = watched.identifier.clone();
        let name = name.unwrap_or_else(|| of.task.to_string());
        let new = NewIssue {
            project_id: watched.project_id,
            goal_id: watched.goal_id,
            parent_id: Some(of.task),
            title: format!("Watchdog review for {name}"),
            description: Some(format!(
                "Task watchdog review issue.\n\nWatched issue: {name}\n\nThe watchdog agent \
                 should verify the stopped subtree and either confirm the disposition or restore \
                 a valid live path."
            )),
            priority: watched.priority,
            assignee_agent_id: Some(of.agent),
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let by = IssueCreator {
            status: Some(IssueStatus::Todo),
            responsible_user_id: of.for_person.clone(),
            ..IssueCreator::default()
        };
        let id = new_id();
        Self::create_issue_in_tx(&mut *conn, of.company, id, &new, &by, None).await?;
        // It reads no more than the one it watches.
        sqlx::query(
            "UPDATE issues SET origin_kind = ?, origin_id = ?, origin_fingerprint = ?, \
             reads_open_only = (SELECT above.reads_open_only FROM issues above WHERE above.id = ?) \
             WHERE id = ?",
        )
        .bind(ORIGIN)
        .bind(of.task.to_string())
        .bind(&stop.fingerprint)
        .bind(of.task.to_string())
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
        Ok(id)
    }

    /// The watch that a run is at work on, if it is on the task of one.
    pub async fn watch_of_run(&self, run: Uuid) -> StoreResult<Option<Watch>> {
        let row = sqlx::query(
            "SELECT i.id, i.origin_id, i.origin_fingerprint, r.agent_id FROM heartbeat_runs r \
             JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id \
             WHERE r.id = ? AND i.origin_kind = ?",
        )
        .bind(run.to_string())
        .bind(ORIGIN)
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let task = parse_uuid("origin_id", &text(&row, "origin_id")?)?;
        let agent = text(&row, "agent_id")?;
        let review = parse_uuid("id", &text(&row, "id")?)?;
        let watchdog = self.task_watchdog(task).await?;
        // Of another agent, or for another person, it is another watch.
        let watchdog =
            watchdog.filter(|one| one.agent.to_string() == agent && one.review == Some(review));
        Ok(Some(Watch {
            review,
            task,
            fingerprint: text(&row, "origin_fingerprint")?,
            watchdog,
        }))
    }

    /// Whether a task is the one that is watched or below it, and none in
    /// which a watchdog looks.
    pub async fn is_watched_with(
        &self,
        company: Uuid,
        watched: Uuid,
        task: Uuid,
    ) -> StoreResult<bool> {
        let sql = format!("{SUB} SELECT COUNT(*) FROM sub WHERE sub.id = ?");
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(watched.to_string())
            .bind(company.to_string())
            .bind(task.to_string())
            .fetch_one(self.pool())
            .await?;
        Ok(count > 0)
    }

    /// Whether what a watchdog was woken for is still so.
    pub async fn stands_still_as(
        &self,
        company: Uuid,
        watched: Uuid,
        fingerprint: &str,
    ) -> StoreResult<bool> {
        let mut conn = self.pool().acquire().await?;
        // It was woken for this already, so that no first run is waited for.
        let now = look_on(&mut conn, company, watched, now() + FIRST_RUN).await?;
        Ok(matches!(now, Tree::Stopped(stop) if stop.fingerprint == fingerprint))
    }

    /// Whether a watchdog looks in this task.
    pub async fn is_for_a_watchdog(&self, task: Uuid) -> StoreResult<bool> {
        let sql = "SELECT COUNT(*) FROM issues WHERE id = ? AND origin_kind = ?";
        let mut conn = self.pool().acquire().await?;
        Ok(count_on(&mut conn, sql, [&task.to_string(), ORIGIN]).await? > 0)
    }
}

fn trigger(of: &Watchdog, review: Uuid, stop: &Stop, count: i64) -> Trigger {
    Trigger {
        company: of.company,
        review,
        agent: of.agent,
        key: format!("task_watchdog:{}:{count}:{}", of.id, stop.fingerprint),
    }
}

async fn note_seen_on(
    conn: &mut AnyConnection,
    of: &Watchdog,
    review: Uuid,
    stop: &Stop,
    stamp: &str,
) -> StoreResult<()> {
    if of.review == Some(review) && of.observed.as_deref() == Some(stop.fingerprint.as_str()) {
        return Ok(());
    }
    sqlx::query(
        "UPDATE issue_watchdogs SET watchdog_issue_id = ?, last_observed_fingerprint = ?, \
         last_observed_stop_snapshot = ?, updated_at = ? WHERE id = ?",
    )
    .bind(review.to_string())
    .bind(&stop.fingerprint)
    .bind(stop.snapshot.to_string())
    .bind(stamp.to_owned())
    .bind(of.id.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

/// Have the agent look once more in the task it had.
async fn take_up_on(
    conn: &mut AnyConnection,
    of: &Watchdog,
    review: Uuid,
    stop: &Stop,
    stamp: &str,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE issues SET status = 'todo', completed_at = NULL, cancelled_at = NULL, \
         assignee_agent_id = ?, assignee_user_id = NULL, origin_fingerprint = ?, updated_at = ? \
         WHERE id = ?",
    )
    .bind(of.agent.to_string())
    .bind(&stop.fingerprint)
    .bind(stamp.to_owned())
    .bind(review.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stands(leaves: &[(&str, &str)], waits: Value) -> Value {
        let leaves: Vec<_> = leaves
            .iter()
            .map(|(id, status)| json!({ "issueId": id, "status": status }))
            .collect();
        json!({ "materialLeaves": leaves, "waitsByIssueId": waits })
    }

    #[test]
    fn less_of_the_same_was_looked_at_already() {
        let before = stands(&[("a", "blocked"), ("b", "todo")], json!({}));
        let is = |leaves: &[(&str, &str)], waits| is_less_of(&stands(leaves, waits), &before);
        assert!(is(&[("b", "todo")], json!({})));
        assert!(is(&[], json!({})));
        assert!(!is(&[("b", "blocked")], json!({})));
        assert!(!is(&[("c", "todo")], json!({})));
        assert!(!is(&[("b", "todo")], json!({ "b": {} })));
        assert!(!is_less_of(&stands(&[], json!({})), &Value::Null));
    }

    #[test]
    fn private_tasks_are_only_counted() {
        let leaf = |name: &str, is_open| Leaf {
            name: name.to_owned(),
            status: "todo".to_owned(),
            is_open,
            waits: 0,
        };
        let stop = Stop {
            fingerprint: format!("{PREFIX}1"),
            snapshot: Value::Null,
            leaves: vec![leaf("A-1", true), leaf("A-2", false)],
        };
        let said = words("A-0", &stop, false);
        assert!(said.contains("- A-1: todo\n- 1 more\n"), "{said}");
        assert!(!said.contains("A-2"));
    }
}
