//! Tasks that programs and people take for a while (P58; TS
//! `services/headless-task-queue.ts`). Whoever has one shows a secret for it.
//! It is free again when they let go of it, or are not heard of in time.

use std::collections::BTreeSet;

use paperclip_domain::redaction::redact_value;
use paperclip_domain::{IssuePriority, IssueStatus, new_id, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use time::Duration;
use uuid::Uuid;

use super::board_events::{
    EventActor, LabelChange, LabelsDone, append_on, change_labels_on, place_on, told,
};
use super::case_handoffs::ON_ITS_WAY;
use super::channel_posts::{LabelFilter, label_conditions, put_in_channel_on};
use super::channels::{ChannelUser, channel_for_post_on};
use super::issue_privacy::share_with_assignee_on;
use super::resource_visibility::{ReadScope, issue_read_condition};
use super::task_questions::{NewQuestion, ask_on};
use super::{
    IssueCreator, NewComment, Store, StoreError, StoreResult, fmt_time, int, opt_text, parse_uuid,
    text,
};

/// So often a task is taken without an end before somebody has to look at it.
const USUAL_ATTEMPTS: i64 = 3;
/// So many claims are ended in one go.
const ONE_SWEEP: i64 = 50;

/// Who takes a task: an agent or a person.
#[derive(Debug, Clone, Copy)]
pub struct Claimant<'a> {
    pub agent: Option<Uuid>,
    pub user: Option<&'a str>,
}

impl Claimant<'_> {
    fn binds(&self) -> [String; 2] {
        [
            self.agent.map(|id| id.to_string()).unwrap_or_default(),
            self.user.unwrap_or_default().to_owned(),
        ]
    }
}

/// Whose tasks somebody looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Whose {
    Nobodys,
    Mine,
    Either,
}

/// Which of the tasks that are in no channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outside {
    None,
    /// Those that they have already.
    Own,
    All,
}

/// Which tasks somebody would take.
#[derive(Debug, Clone)]
pub struct Pool {
    pub statuses: Vec<IssueStatus>,
    pub whose: Whose,
    pub channels: Vec<Uuid>,
    pub outside: Outside,
    pub project: Option<Uuid>,
    pub labels: Vec<LabelFilter>,
    /// Those that an agent without trust made too.
    pub with_untrusted: bool,
    /// The oldest first, however urgent others are.
    pub oldest_first: bool,
    /// Not these.
    pub skip: BTreeSet<Uuid>,
}

/// A task that somebody has now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub epoch: i64,
    pub attempts: i64,
    pub expires_at: String,
}

/// Why a task cannot be taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotFree {
    pub status: String,
    pub why: String,
}

/// Whether somebody works on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkOn {
    pub epoch: i64,
    pub is_claimed: bool,
    pub is_running: bool,
}

/// What shows that somebody has a task.
#[derive(Debug, Clone, Default)]
pub struct ClaimProof {
    /// A digest of the secret.
    pub token_hash: Option<String>,
    pub epoch: Option<i64>,
}

/// They do not have it any more, or never had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimLost {
    pub epoch: i64,
    pub status: String,
}

/// What the result of a task has to be like from now on.
#[derive(Debug, Clone)]
pub struct NewDemand {
    /// As `name@version`, or nothing in particular.
    pub schema: Option<String>,
    /// Not if something else is asked for already.
    pub only_if_none: bool,
}

/// How a task has to be still when a change of it is saved.
#[derive(Debug, Clone, Default)]
pub struct Expected {
    /// Nobody took it since its claims counted so many.
    pub claims: Option<i64>,
    pub status: Option<IssueStatus>,
    /// What its result has to be like when it ends, as `name@version`.
    pub demand: Option<Option<String>>,
}

impl From<Option<i64>> for Expected {
    fn from(claims: Option<i64>) -> Self {
        Self {
            claims,
            ..Self::default()
        }
    }
}

/// Refuse a change of a task that is another by now. What is asked of its
/// result is only looked at when it ends, as that can change along with it.
pub(crate) async fn refuse_other_on(
    conn: &mut AnyConnection,
    task: Uuid,
    expected: &Expected,
    ends: bool,
) -> StoreResult<()> {
    refuse_new_claim_on(conn, task, expected.claims).await?;
    let (status, demand): (String, Option<String>) =
        sqlx::query_as("SELECT status, result_schema_ref FROM issues WHERE id = ?")
            .bind(task.to_string())
            .fetch_one(conn)
            .await?;
    let is_other = expected.status.is_some_and(|then| then.as_str() != status);
    let asks_other = expected.demand.as_ref().is_some_and(|then| *then != demand);
    if is_other || (ends && asks_other) {
        return Err(StoreError::Conflict(
            "Somebody changed this task meanwhile".to_owned(),
        ));
    }
    Ok(())
}

/// False is that something else is asked for already.
pub(crate) async fn save_demand_on(
    conn: &mut AnyConnection,
    task: Uuid,
    demand: &NewDemand,
) -> StoreResult<bool> {
    let done = sqlx::query(
        "UPDATE issues SET result_schema_ref = ? WHERE id = ? \
         AND (? = 0 OR COALESCE(result_schema_ref, ?) = ?)",
    )
    .bind(demand.schema.clone())
    .bind(task.to_string())
    .bind(i64::from(demand.only_if_none))
    .bind(demand.schema.clone().unwrap_or_default())
    .bind(demand.schema.clone().unwrap_or_default())
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Where a task goes from here.
#[derive(Debug, Clone)]
pub struct Moving {
    pub status: IssueStatus,
    pub labels: LabelChange,
    /// To a channel with this name, which is made when it is not there.
    pub channel: Option<(ChannelUser, String)>,
    /// To an agent, or to nobody.
    pub agent: Option<Option<Uuid>>,
    /// Not to an agent if the task was made private meanwhile.
    pub assign_only_open: bool,
    pub priority: Option<IssuePriority>,
    pub result_schema: Option<NewDemand>,
    /// What it waits for from now on besides, and what no longer.
    pub blockers: (Vec<Uuid>, Vec<Uuid>),
    pub by: IssueCreator,
}

/// How a claim ends.
#[derive(Debug, Clone)]
pub enum ClaimEnd {
    Release(Box<Moving>),
    /// For others to go on with it. One that nobody has can be handed on too.
    HandOff(Box<Moving>),
    Cancel,
    Complete {
        /// The address of a pull request.
        pull_request: Option<String>,
        /// The result as data, which comes with the comment too.
        blocks: Vec<Value>,
        /// What the task asked for when these were looked at.
        asked: Option<String>,
        /// Not while something that it asked to use is looked at.
        waits_for_tools: bool,
    },
    Fail {
        reason: String,
        requeue: bool,
    },
    /// The task waits for the answer. A question can be asked on one that
    /// nobody has too.
    Ask(Box<NewQuestion>),
}

#[derive(Debug, Clone)]
pub enum ClaimEnded {
    Done {
        comment: Option<Uuid>,
        epoch: i64,
        attempts: i64,
        most_attempts: i64,
        /// The last entry in the log.
        seq: i64,
    },
    Lost(ClaimLost),
    /// A run is at work on it.
    Running,
    /// Closed already.
    Finished,
    TooManyLabels,
    /// The result has to be like something else.
    OtherDemand,
    /// These are not as they were to be.
    OtherLabels(Vec<String>),
    /// Tasks move only between open channels: who reads them would change.
    IsPrivate,
    /// Whoever would get the task could read it then, which nobody allowed.
    MadePrivate,
    NoChannel,
    /// By its id, what somebody has to allow first.
    WaitsForTool(Uuid),
    /// The same was asked just now.
    AskedAlready,
}

fn id_list<'a>(ids: impl Iterator<Item = &'a Uuid>) -> String {
    json!(ids.map(Uuid::to_string).collect::<Vec<_>>()).to_string()
}

fn status_list(statuses: &[IssueStatus]) -> String {
    let names: Vec<String> = statuses
        .iter()
        .map(|status| format!("'{}'", status.as_str()))
        .collect();
    format!("({})", names.join(", "))
}

/// SQL that says why nobody can take a task `i` now, `''` when it is free. It
/// binds an agent and a person.
pub(crate) fn why_not(statuses: &[IssueStatus]) -> String {
    let statuses = status_list(statuses);
    format!(
        "CASE \
           WHEN i.hidden_at IS NOT NULL OR i.conversation_agent_id IS NOT NULL THEN 'not_a_task' \
           WHEN COALESCE(i.assignee_agent_id, '') NOT IN ('', ?) THEN 'assigned_to_other_agent' \
           WHEN COALESCE(i.assignee_user_id, '') NOT IN ('', ?) THEN 'assigned_to_other_user' \
           WHEN i.status NOT IN {statuses} THEN 'status' \
           WHEN i.claim_token_hash IS NOT NULL OR i.checkout_run_id IS NOT NULL \
             OR i.execution_run_id IS NOT NULL OR i.tree_released_execution_run_id IS NOT NULL \
             OR EXISTS (SELECT 1 FROM case_handoffs h WHERE h.issue_id = i.id \
               AND h.state IN {ON_ITS_WAY}) \
             THEN 'already_claimed_or_running' \
           WHEN i.status = 'in_review' AND EXISTS (SELECT 1 FROM issue_thread_interactions q \
             WHERE q.company_id = i.company_id AND q.issue_id = i.id AND q.status = 'pending') \
             THEN 'pending_interaction' \
           WHEN EXISTS (SELECT 1 FROM issue_relations r JOIN issues b ON b.id = r.issue_id \
             WHERE r.company_id = i.company_id AND r.related_issue_id = i.id \
               AND r.type = 'blocks' AND b.status <> 'done') THEN 'blocked_by_dependencies' \
           WHEN EXISTS (WITH RECURSIVE above(id, parent_id) AS (SELECT i.id, i.parent_id \
               UNION SELECT p.id, p.parent_id FROM above a JOIN issues p ON p.id = a.parent_id) \
             SELECT 1 FROM above a JOIN issue_tree_holds h ON h.root_issue_id = a.id \
             WHERE h.company_id = i.company_id AND h.mode = 'pause' AND h.status = 'active') \
             THEN 'issue_paused' \
           ELSE '' END"
    )
}

/// The claim of a task that somebody shows, with how it was tried.
struct Held {
    status: String,
    epoch: i64,
    is_claimed: bool,
    is_shown: bool,
    is_running: bool,
    attempts: i64,
    most_attempts: i64,
}

impl Held {
    fn lost(&self) -> ClaimLost {
        ClaimLost {
            epoch: self.epoch,
            status: self.status.clone(),
        }
    }

    /// Whether it was in progress all the time and this is the secret for it.
    fn is_theirs(&self) -> bool {
        self.is_claimed && self.is_shown && self.status == IssueStatus::InProgress.as_str()
    }
}

async fn held_on(
    conn: &mut AnyConnection,
    company: Uuid,
    task: Uuid,
    proof: &ClaimProof,
) -> StoreResult<Held> {
    let row = sqlx::query(
        "SELECT i.status, i.claim_epoch, i.claim_token_hash, i.claim_attempt_count, \
           CASE WHEN i.checkout_run_id IS NOT NULL OR i.execution_run_id IS NOT NULL \
             OR i.tree_released_execution_run_id IS NOT NULL THEN 1 ELSE 0 END AS running, \
           COALESCE(JSON_EXTRACT(c.queue_config, '$.maxClaimAttempts'), 0) AS most \
         FROM issues i LEFT JOIN channels c ON c.id = i.channel_id \
         WHERE i.company_id = ? AND i.id = ?",
    )
    .bind(company.to_string())
    .bind(task.to_string())
    .fetch_one(conn)
    .await?;
    let (epoch, hash) = (
        int(&row, "claim_epoch")?,
        opt_text(&row, "claim_token_hash")?,
    );
    let most = int(&row, "most")?;
    Ok(Held {
        status: text(&row, "status")?,
        epoch,
        is_claimed: hash.is_some(),
        is_running: int(&row, "running")? != 0,
        is_shown: hash == proof.token_hash && proof.epoch.is_none_or(|one| one == epoch),
        attempts: int(&row, "claim_attempt_count")?,
        most_attempts: if most > 0 { most } else { USUAL_ATTEMPTS },
    })
}

/// Refuse to go on if somebody took a task since its claims counted so many.
pub(crate) async fn refuse_new_claim_on(
    conn: &mut AnyConnection,
    task: Uuid,
    claims: Option<i64>,
) -> StoreResult<()> {
    let Some(claims) = claims else { return Ok(()) };
    let now: i64 = sqlx::query_scalar("SELECT claim_epoch FROM issues WHERE id = ?")
        .bind(task.to_string())
        .fetch_one(conn)
        .await?;
    if now == claims {
        return Ok(());
    }
    Err(StoreError::Conflict(
        "Somebody took or gave back this task meanwhile".to_owned(),
    ))
}

/// Nobody has a task from then on, and it is so.
async fn let_go_on(
    conn: &mut AnyConnection,
    task: Uuid,
    status: IssueStatus,
    (epochs, attempts): (i64, i64),
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    sqlx::query(
        "UPDATE issues SET status = ?, claim_token_hash = NULL, claim_holder_agent_id = NULL, \
           claim_holder_user_id = NULL, claim_holder_profile = NULL, claim_leased_at = NULL, \
           claim_lease_expires_at = NULL, claim_epoch = claim_epoch + CAST(? AS INTEGER), \
           claim_attempt_count = CAST(? AS INTEGER), completed_at = ?, cancelled_at = ?, \
           updated_at = ? WHERE id = ?",
    )
    .bind(status.as_str())
    .bind(epochs)
    .bind(attempts.max(0))
    .bind((status == IssueStatus::Done).then(|| stamp.clone()))
    .bind((status == IssueStatus::Cancelled).then(|| stamp.clone()))
    .bind(stamp)
    .bind(task.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

/// Tell something of a task in the log.
pub(crate) async fn tell_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    by: &EventActor,
    kind: &'static str,
    mut payload: Value,
) -> StoreResult<i64> {
    let place = place_on(conn, task).await?;
    payload["kvLabels"] = redact_value(&place.labels);
    payload["tagLabels"] = place.tags.clone();
    append_on(conn, company, by, place.event(task, kind, payload)).await
}

/// Whether nobody has a task and it can be begun.
pub(crate) async fn is_ready_on(conn: &mut AnyConnection, task: Uuid) -> StoreResult<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM issues i WHERE i.id = ? AND i.status = 'todo' \
         AND i.assignee_agent_id IS NULL AND i.assignee_user_id IS NULL AND i.hidden_at IS NULL \
         AND NOT EXISTS (SELECT 1 FROM issue_relations r JOIN issues b ON b.id = r.issue_id \
           WHERE r.company_id = i.company_id AND r.type = 'blocks' \
             AND r.related_issue_id = i.id AND b.status <> 'done')",
    )
    .bind(task.to_string())
    .fetch_one(conn)
    .await?;
    Ok(count > 0)
}

/// Tell that a task can be begun, if it can.
pub(crate) async fn tell_ready_on(
    conn: &mut AnyConnection,
    on: (Uuid, Uuid),
    by: &EventActor,
) -> StoreResult<Option<i64>> {
    if !is_ready_on(conn, on.1).await? {
        return Ok(None);
    }
    let seq = tell_on(conn, on, by, "task.ready", json!({})).await?;
    Ok(Some(seq))
}

/// Put a task into another channel. `None` in the end is that it may not leave
/// where it is.
pub(crate) async fn move_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    (who, path): &(ChannelUser, String),
) -> StoreResult<Result<(), ClaimEnded>> {
    let row = sqlx::query(
        "SELECT i.channel_id, i.assignee_agent_id, COALESCE(c.visibility, 'open') AS visibility \
         FROM issues i LEFT JOIN channels c ON c.id = i.channel_id WHERE i.id = ?",
    )
    .bind(task.to_string())
    .fetch_one(&mut *conn)
    .await?;
    let to = match channel_for_post_on(conn, company, who, path).await? {
        Ok(channel) => channel,
        Err(_) => return Ok(Err(ClaimEnded::NoChannel)),
    };
    if opt_text(&row, "channel_id")? == Some(to.id.to_string()) {
        return Ok(Ok(()));
    }
    if to.is_private || text(&row, "visibility")? != "open" {
        return Ok(Err(ClaimEnded::IsPrivate));
    }
    let agent = opt_text(&row, "assignee_agent_id")?;
    let agent = agent.map(|id| parse_uuid("assignee_agent_id", &id));
    put_in_channel_on(conn, (company, task), &to, agent.transpose()?, &who.by).await?;
    Ok(Ok(()))
}

impl Store {
    /// The first of these tasks that is free, if any is. That can change until
    /// it is taken.
    pub async fn free_task(
        &self,
        company: Uuid,
        scope: &ReadScope,
        who: Claimant<'_>,
        pool: &Pool,
    ) -> StoreResult<Option<Uuid>> {
        let [agent, user] = who.binds();
        // The first of these are quick to see, unlike what holds a task up.
        let mut sql = format!(
            "SELECT i.id FROM issues i WHERE i.company_id = ? AND i.status IN {} \
             AND i.claim_token_hash IS NULL AND i.hidden_at IS NULL",
            status_list(&pool.statuses)
        );
        let mut binds = vec![company.to_string()];
        let nobodys = "(i.assignee_agent_id IS NULL AND i.assignee_user_id IS NULL)";
        let mine = "(COALESCE(i.assignee_agent_id, '-') = ? \
                     OR COALESCE(i.assignee_user_id, '-') = ?)";
        let whose = match pool.whose {
            Whose::Nobodys => nobodys.to_owned(),
            Whose::Mine => mine.to_owned(),
            Whose::Either => format!("({nobodys} OR {mine})"),
        };
        sql.push_str(&format!(" AND {whose}"));
        if pool.whose != Whose::Nobodys {
            binds.extend([agent.clone(), user.clone()]);
        }
        let outside = match pool.outside {
            Outside::None => String::new(),
            Outside::Own => {
                binds.extend([agent.clone(), user.clone()]);
                format!("(i.channel_id IS NULL AND {mine}) OR ")
            }
            Outside::All => "i.channel_id IS NULL OR ".to_owned(),
        };
        sql.push_str(&format!(
            " AND ({outside}i.channel_id IN (SELECT value FROM JSON_EACH(?))) \
             AND i.id NOT IN (SELECT value FROM JSON_EACH(?))"
        ));
        binds.extend([id_list(pool.channels.iter()), id_list(pool.skip.iter())]);
        if let Some(project) = pool.project {
            sql.push_str(" AND i.project_id = ?");
            binds.push(project.to_string());
        }
        if !pool.with_untrusted {
            sql.push_str(
                " AND COALESCE(JSON_EXTRACT(i.source_trust, '$.level'), '') <> 'untrusted' \
                 AND COALESCE(JSON_EXTRACT(i.source_trust, '$.disposition'), '') <> 'quarantined'",
            );
        }
        label_conditions(&pool.labels, &mut sql, &mut binds);
        let readable = issue_read_condition("i", scope);
        let urgent = if pool.oldest_first {
            ""
        } else {
            "CASE i.priority WHEN 'critical' THEN 0 WHEN 'high' THEN 1 WHEN 'medium' THEN 2 \
             WHEN 'low' THEN 3 ELSE 4 END, "
        };
        sql.push_str(&format!(
            " AND {} AND {} = '' ORDER BY {urgent}i.created_at, i.issue_number, i.id LIMIT 1",
            readable.sql,
            why_not(&pool.statuses)
        ));
        binds.extend(readable.binds);
        binds.extend([agent, user]);
        let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql));
        for bind in binds {
            query = query.bind(bind);
        }
        let id: Option<String> = query.fetch_optional(self.pool()).await?;
        id.map(|id| parse_uuid("id", &id)).transpose()
    }

    /// Take a task that is in one of these states, if it is free. Whether they
    /// may is asked before.
    pub async fn claim_task(
        &self,
        (company, task): (Uuid, Uuid),
        statuses: &[IssueStatus],
        (who, by): (Claimant<'_>, &EventActor),
        (token_hash, lease): (&str, Duration),
    ) -> StoreResult<Result<Claim, NotFree>> {
        let mut tx = self.begin_tree_write(company).await?;
        let [agent, user] = who.binds();
        let sql = format!(
            "SELECT i.status, {} AS why FROM issues i WHERE i.company_id = ? AND i.id = ?",
            why_not(statuses)
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(agent)
            .bind(user)
            .bind(company.to_string())
            .bind(task.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let why = text(&row, "why")?;
        if !why.is_empty() {
            let status = text(&row, "status")?;
            return Ok(Err(NotFree { status, why }));
        }
        let (at, expires_at) = (fmt_time(now()), fmt_time(now() + lease));
        let row = sqlx::query(
            "UPDATE issues SET status = 'in_progress', started_at = COALESCE(started_at, ?), \
               claim_epoch = claim_epoch + 1, claim_attempt_count = claim_attempt_count + 1, \
               claim_token_hash = ?, claim_holder_agent_id = ?, claim_holder_user_id = ?, \
               claim_holder_profile = ?, claim_leased_at = ?, claim_lease_expires_at = ?, \
               updated_at = ? WHERE id = ? RETURNING claim_epoch, claim_attempt_count",
        )
        .bind(at.clone())
        .bind(token_hash.to_owned())
        .bind(who.agent.map(|id| id.to_string()))
        .bind(who.user.map(str::to_owned))
        .bind(by.profile.clone())
        .bind(at.clone())
        .bind(expires_at.clone())
        .bind(at)
        .bind(task.to_string())
        .fetch_one(&mut *tx)
        .await?;
        let claim = Claim {
            epoch: int(&row, "claim_epoch")?,
            attempts: int(&row, "claim_attempt_count")?,
            expires_at,
        };
        let payload = json!({
            "claimEpoch": claim.epoch,
            "claimAttemptCount": claim.attempts,
            "leaseExpiresAt": claim.expires_at,
            "holderProfile": by.profile,
        });
        tell_on(&mut tx, (company, task), by, "task.claimed", payload).await?;
        tx.commit().await?;
        Ok(Ok(claim))
    }

    /// Have a task for longer. That works as long as nobody else took it, also
    /// when its time was over already.
    pub async fn renew_claim(
        &self,
        (company, task): (Uuid, Uuid),
        proof: &ClaimProof,
        by: &EventActor,
        lease: Duration,
    ) -> StoreResult<Result<Claim, ClaimLost>> {
        let mut tx = self.begin_tree_write(company).await?;
        let held = held_on(&mut tx, company, task, proof).await?;
        if !held.is_theirs() {
            return Ok(Err(held.lost()));
        }
        let expires_at = fmt_time(now() + lease);
        sqlx::query("UPDATE issues SET claim_lease_expires_at = ?, updated_at = ? WHERE id = ?")
            .bind(expires_at.clone())
            .bind(fmt_time(now()))
            .bind(task.to_string())
            .execute(&mut *tx)
            .await?;
        let payload = json!({ "claimEpoch": held.epoch, "leaseExpiresAt": expires_at });
        tell_on(&mut tx, (company, task), by, "task.lease_renewed", payload).await?;
        tx.commit().await?;
        Ok(Ok(Claim {
            epoch: held.epoch,
            attempts: held.attempts,
            expires_at,
        }))
    }

    /// End what somebody does on a task, with what they say about it. One that
    /// nobody has can be completed too, by who shows no secret.
    pub async fn end_claim(
        &self,
        (company, task): (Uuid, Uuid),
        proof: &ClaimProof,
        by: &EventActor,
        end: &ClaimEnd,
        comment: Option<&NewComment<'_>>,
    ) -> StoreResult<ClaimEnded> {
        let mut tx = self.begin_tree_write(company).await?;
        let held = held_on(&mut tx, company, task, proof).await?;
        let is_open = !["done", "cancelled"].contains(&held.status.as_str());
        let is_free = !held.is_claimed && held.is_shown;
        let could = match end {
            ClaimEnd::HandOff(_) if !is_open => return Ok(ClaimEnded::Finished),
            ClaimEnd::HandOff(_) if held.is_running => return Ok(ClaimEnded::Running),
            ClaimEnd::HandOff(_) => is_free,
            ClaimEnd::Ask(_) if !is_open => return Ok(ClaimEnded::Finished),
            ClaimEnd::Complete { .. } | ClaimEnd::Ask(_) => is_free && is_open,
            _ => false,
        };
        if !(held.is_theirs() || could) {
            return Ok(ClaimEnded::Lost(held.lost()));
        }
        if let ClaimEnd::Complete {
            waits_for_tools: true,
            ..
        } = end
        {
            let waits: Option<String> = sqlx::query_scalar(
                "SELECT id FROM tool_action_requests WHERE company_id = ? AND issue_id = ? \
                 AND status IN ('pending', 'approved', 'executing') ORDER BY created_at LIMIT 1",
            )
            .bind(company.to_string())
            .bind(task.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(id) = waits {
                return Ok(ClaimEnded::WaitsForTool(parse_uuid("id", &id)?));
            }
        }
        if let ClaimEnd::Ask(new) = end
            && let Some(key) = &new.key
        {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM issue_thread_interactions \
                 WHERE company_id = ? AND issue_id = ? AND idempotency_key = ?",
            )
            .bind(company.to_string())
            .bind(task.to_string())
            .bind(key.clone())
            .fetch_one(&mut *tx)
            .await?;
            if count > 0 {
                return Ok(ClaimEnded::AskedAlready);
            }
        }
        if let ClaimEnd::Complete { asked, .. } = end {
            let now: Option<String> =
                sqlx::query_scalar("SELECT result_schema_ref FROM issues WHERE id = ?")
                    .bind(task.to_string())
                    .fetch_one(&mut *tx)
                    .await?;
            if now != *asked {
                return Ok(ClaimEnded::OtherDemand);
            }
        }
        let trust = comment.and_then(|new| new.source_trust);
        let comment = match comment {
            Some(new) => Some(Self::create_comment_on(&mut tx, new).await?),
            None => None,
        };
        // What they say is told with the end of the claim too, until the
        // comment is deleted.
        let mark = |mut payload: Value| {
            if let Some(comment) = &comment {
                payload["commentId"] = json!(comment);
            }
            if trust.is_some_and(|trust| trust["disposition"] == "quarantined") {
                payload["quarantined"] = json!(true);
            }
            payload
        };
        let on = (company, task);
        let mut epoch = held.epoch;
        let seq = match end {
            ClaimEnd::Release(moving) | ClaimEnd::HandOff(moving) => {
                let from = place_on(&mut tx, task).await?;
                let (added, removed) = &moving.blockers;
                if !added.is_empty() || !removed.is_empty() {
                    let who = (moving.by.agent_id, moving.by.user_id.as_deref());
                    Self::change_blockers_on(
                        &mut tx,
                        on,
                        (added.as_slice(), removed.as_slice()),
                        who,
                    )
                    .await?;
                }
                match change_labels_on(&mut tx, on, by, &moving.labels).await? {
                    LabelsDone::TooMany => return Ok(ClaimEnded::TooManyLabels),
                    LabelsDone::Conflict { names, .. } => {
                        return Ok(ClaimEnded::OtherLabels(names));
                    }
                    LabelsDone::Changed { .. } | LabelsDone::Same(_) => {}
                }
                // It was tried only until then, not in vain.
                let less = i64::from(held.is_claimed);
                epoch += less;
                let_go_on(&mut tx, task, moving.status, (less, held.attempts - less)).await?;
                if let Some(agent) = moving.agent {
                    if moving.assign_only_open {
                        let private: i64 = sqlx::query_scalar(
                            "SELECT COUNT(*) FROM issues WHERE id = ? AND visibility <> 'open'",
                        )
                        .bind(task.to_string())
                        .fetch_one(&mut *tx)
                        .await?;
                        if private > 0 {
                            return Ok(ClaimEnded::MadePrivate);
                        }
                    }
                    sqlx::query(
                        "UPDATE issues SET assignee_agent_id = ?, assignee_user_id = NULL \
                         WHERE id = ?",
                    )
                    .bind(agent.map(|id| id.to_string()))
                    .bind(task.to_string())
                    .execute(&mut *tx)
                    .await?;
                    share_with_assignee_on(&mut tx, task, &moving.by).await?;
                }
                if let Some(priority) = moving.priority {
                    sqlx::query("UPDATE issues SET priority = ? WHERE id = ?")
                        .bind(priority.as_str())
                        .bind(task.to_string())
                        .execute(&mut *tx)
                        .await?;
                }
                if let Some(demand) = &moving.result_schema
                    && !save_demand_on(&mut tx, task, demand).await?
                {
                    return Ok(ClaimEnded::OtherDemand);
                }
                if let Some(channel) = &moving.channel
                    && let Err(why) = move_on(&mut tx, on, channel).await?
                {
                    return Ok(why);
                }
                let mut payload = json!({ "claimEpoch": epoch, "status": moving.status });
                let kind = if matches!(end, ClaimEnd::HandOff(_)) {
                    payload["fromChannel"] = json!(from.path());
                    payload["toChannel"] = json!(place_on(&mut tx, task).await?.path());
                    payload["assigneeAgentId"] = json!(moving.agent.flatten());
                    "task.handed_off"
                } else {
                    "task.lease_released"
                };
                let told = tell_on(&mut tx, on, by, kind, payload).await?;
                tell_ready_on(&mut tx, on, by).await?.unwrap_or(told)
            }
            ClaimEnd::Ask(new) => {
                let is_hidden = trust.is_some_and(|trust| trust["disposition"] == "quarantined");
                let how = (comment, is_hidden, held.is_claimed);
                ask_on(&mut tx, on, by, new, how).await?;
                if held.is_claimed {
                    epoch += 1;
                    let_go_on(&mut tx, task, IssueStatus::Blocked, (1, held.attempts - 1)).await?;
                } else if held.status != "blocked" {
                    let stamp = fmt_time(now());
                    let to = IssueStatus::Blocked;
                    Self::write_issue_status(&mut *tx, task, to, None, &stamp).await?;
                }
                let payload = json!({ "reason": new.waits_for, "interactionId": new.id });
                tell_on(&mut tx, on, by, "task.blocked", payload).await?
            }
            ClaimEnd::Cancel => {
                let_go_on(&mut tx, task, IssueStatus::Cancelled, (1, held.attempts)).await?;
                tell_on(&mut tx, on, by, "task.cancelled", json!({})).await?
            }
            ClaimEnd::Complete {
                pull_request,
                blocks,
                ..
            } => {
                if let Some(url) = pull_request {
                    let stamp = fmt_time(now());
                    sqlx::query(
                        "INSERT INTO issue_work_products (id, company_id, project_id, issue_id, \
                           type, provider, url, title, status, source_trust, created_at, \
                           updated_at) \
                         SELECT ?, company_id, project_id, id, 'pull_request', 'github', ?, \
                           'Pull Request', 'ready_for_review', ?, ?, ? FROM issues WHERE id = ?",
                    )
                    .bind(new_id().to_string())
                    .bind(url.clone())
                    .bind(trust.map(super::p10_encode).transpose()?)
                    .bind(stamp.clone())
                    .bind(stamp)
                    .bind(task.to_string())
                    .execute(&mut *tx)
                    .await?;
                }
                let_go_on(&mut tx, task, IssueStatus::Done, (0, held.attempts)).await?;
                let mut payload =
                    json!({ "claimEpoch": epoch, "blocks": redact_value(&json!(blocks)) });
                if let Some(url) = pull_request {
                    payload["prUrl"] = json!(told(url));
                }
                tell_on(&mut tx, on, by, "task.completed", mark(payload)).await?
            }
            ClaimEnd::Fail { reason, requeue } => {
                let is_requeued = *requeue && held.attempts < held.most_attempts;
                let then = if is_requeued {
                    IssueStatus::Todo
                } else {
                    IssueStatus::Blocked
                };
                let_go_on(&mut tx, task, then, (0, held.attempts)).await?;
                let payload = json!({
                    "reason": told(reason),
                    "claimAttemptCount": held.attempts,
                    "requeued": is_requeued,
                });
                let told_failed = tell_on(&mut tx, on, by, "task.failed", mark(payload)).await?;
                if is_requeued {
                    tell_ready_on(&mut tx, on, by).await?.unwrap_or(told_failed)
                } else {
                    let payload = json!({
                        "reason": told(reason),
                        "claimAttemptCount": held.attempts,
                        "maxAttempts": held.most_attempts,
                    });
                    let payload = mark(payload);
                    tell_on(&mut tx, on, by, "task.lease_poison_blocked", payload).await?
                }
            }
        };
        tx.commit().await?;
        Ok(ClaimEnded::Done {
            comment,
            epoch,
            attempts: held.attempts,
            most_attempts: held.most_attempts,
            seq,
        })
    }

    /// Take tasks back from those who were not heard of in time, and tell in
    /// which companies. What was tried too often is blocked.
    pub async fn expire_claims(&self) -> StoreResult<BTreeSet<Uuid>> {
        let mut companies = BTreeSet::new();
        // One that cannot be taken back does not hold up the others.
        let mut failed = BTreeSet::new();
        loop {
            let due = sqlx::query(
                "SELECT id, company_id FROM issues WHERE claim_token_hash IS NOT NULL \
                 AND claim_lease_expires_at <= ? \
                 AND id NOT IN (SELECT value FROM JSON_EACH(?)) ORDER BY claim_lease_expires_at \
                 LIMIT CAST(? AS INTEGER)",
            )
            .bind(fmt_time(now()))
            .bind(id_list(failed.iter()))
            .bind(ONE_SWEEP)
            .fetch_all(self.pool())
            .await?;
            for row in &due {
                let task = parse_uuid("id", &text(row, "id")?)?;
                let company = parse_uuid("company_id", &text(row, "company_id")?)?;
                match self.expire_claim(company, task).await {
                    Ok(()) => {
                        companies.insert(company);
                    }
                    Err(err) => {
                        tracing::error!(%err, %task, "a task is not taken back in time");
                        failed.insert(task);
                    }
                }
            }
            if i64::try_from(due.len()).unwrap_or(ONE_SWEEP) < ONE_SWEEP {
                return Ok(companies);
            }
        }
    }

    async fn expire_claim(&self, company: Uuid, task: Uuid) -> StoreResult<()> {
        let mut tx = self.begin_tree_write(company).await?;
        // They can have asked for more time just now.
        let is_due: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues WHERE id = ? AND claim_token_hash IS NOT NULL \
             AND claim_lease_expires_at <= ?",
        )
        .bind(task.to_string())
        .bind(fmt_time(now()))
        .fetch_one(&mut *tx)
        .await?;
        if is_due == 0 {
            return Ok(());
        }
        let held = held_on(&mut tx, company, task, &ClaimProof::default()).await?;
        let is_requeued = held.attempts < held.most_attempts;
        let then = if is_requeued {
            IssueStatus::Todo
        } else {
            IssueStatus::Blocked
        };
        let_go_on(&mut tx, task, then, (1, held.attempts)).await?;
        let mut payload = json!({
            "claimEpoch": held.epoch + 1,
            "claimAttemptCount": held.attempts,
            "maxAttempts": held.most_attempts,
        });
        let (on, by) = ((company, task), EventActor::system("lease-reconciler"));
        let action = if is_requeued {
            tell_on(
                &mut tx,
                on,
                &by,
                "task.lease_expired_requeued",
                payload.clone(),
            )
            .await?;
            tell_ready_on(&mut tx, on, &by).await?;
            "issue.claim_expired"
        } else {
            payload["reason"] = json!("lease_expired_max_attempts");
            tell_on(
                &mut tx,
                on,
                &by,
                "task.lease_poison_blocked",
                payload.clone(),
            )
            .await?;
            "issue.claim_poison_blocked"
        };
        payload["status"] = json!(then);
        payload["_previous"] = json!({ "status": held.status });
        self.log_activity_on(
            &mut tx,
            company,
            "system",
            "lease-reconciler",
            action,
            "issue",
            &task.to_string(),
            None,
            None,
            &payload,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Whether this shows a claim, or that nobody has the task.
    pub async fn check_claim(
        &self,
        (company, task): (Uuid, Uuid),
        proof: &ClaimProof,
    ) -> StoreResult<Result<(), ClaimLost>> {
        let mut conn = self.pool().acquire().await?;
        let held = held_on(&mut conn, company, task, proof).await?;
        let is_so = held.is_theirs() || (!held.is_claimed && held.is_shown);
        Ok(if is_so { Ok(()) } else { Err(held.lost()) })
    }

    /// Whether somebody works on a task now.
    pub async fn work_on(&self, company: Uuid, task: Uuid) -> StoreResult<WorkOn> {
        let mut conn = self.pool().acquire().await?;
        let held = held_on(&mut conn, company, task, &ClaimProof::default()).await?;
        Ok(WorkOn {
            epoch: held.epoch,
            is_claimed: held.is_claimed,
            is_running: held.is_running,
        })
    }

    /// Whether nobody has a task and it can be begun.
    pub async fn is_ready_task(&self, task: Uuid) -> StoreResult<bool> {
        let mut conn = self.pool().acquire().await?;
        is_ready_on(&mut conn, task).await
    }

    /// Tell what was done to a task, and that it can be begun if it could not
    /// before.
    pub async fn tell_of_task(
        &self,
        on: (Uuid, Uuid),
        by: &EventActor,
        (kind, payload): (&'static str, Value),
        was_ready: bool,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        tell_on(&mut tx, on, by, kind, payload).await?;
        if !was_ready {
            tell_ready_on(&mut tx, on, by).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Whether an agent without trust made a task.
    pub async fn is_untrusted_task(&self, task: Uuid) -> StoreResult<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues WHERE id = ? \
             AND (JSON_EXTRACT(source_trust, '$.level') = 'untrusted' \
               OR JSON_EXTRACT(source_trust, '$.disposition') = 'quarantined')",
        )
        .bind(task.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(count > 0)
    }

    /// The tasks that wait for this one.
    pub async fn tasks_waiting_for(&self, company: Uuid, task: Uuid) -> StoreResult<Vec<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT i.id FROM issue_relations r JOIN issues i ON i.id = r.related_issue_id \
             WHERE r.company_id = ? AND r.type = 'blocks' AND r.issue_id = ? \
             ORDER BY i.issue_number, i.id",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| parse_uuid("id", id)).collect()
    }

    /// Whether this agent has the task now.
    pub async fn holds_claim(&self, task: Uuid, agent: Uuid) -> StoreResult<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues WHERE id = ? AND claim_token_hash IS NOT NULL \
             AND claim_holder_agent_id = ?",
        )
        .bind(task.to_string())
        .bind(agent.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(count > 0)
    }

    /// Whether somebody has the task now who is not this agent.
    pub async fn is_claimed_by_other(&self, task: Uuid, agent: Uuid) -> StoreResult<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues WHERE id = ? AND claim_token_hash IS NOT NULL \
             AND COALESCE(claim_holder_agent_id, '') <> ?",
        )
        .bind(task.to_string())
        .bind(agent.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(count > 0)
    }

    /// Tell in the log which tasks of nobody can be begun now that this one is
    /// done.
    pub async fn tell_freed(&self, company: Uuid, done: Uuid) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let freed: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT i.id FROM issue_relations w JOIN issues i ON i.id = w.related_issue_id \
             WHERE w.company_id = ? AND w.issue_id = ? AND w.type = 'blocks' \
               AND i.status = 'todo' AND i.hidden_at IS NULL AND i.conversation_agent_id IS NULL \
               AND i.assignee_agent_id IS NULL AND i.assignee_user_id IS NULL \
               AND NOT EXISTS (SELECT 1 FROM issue_relations r JOIN issues b ON b.id = r.issue_id \
                 WHERE r.company_id = i.company_id AND r.type = 'blocks' \
                   AND r.related_issue_id = i.id AND b.status <> 'done') ORDER BY i.id",
        )
        .bind(company.to_string())
        .bind(done.to_string())
        .fetch_all(&mut *tx)
        .await?;
        // Which it was is not told, as not all who see these see that one.
        let by = EventActor::system("dependencies");
        for id in freed {
            let on = (company, parse_uuid("id", &id)?);
            tell_on(&mut tx, on, &by, "task.unblocked", json!({})).await?;
            tell_on(&mut tx, on, &by, "task.ready", json!({})).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

/// How the tasks of a channel are handed out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueRules {
    pub usual_lease: Option<i64>,
    pub longest_lease: Option<i64>,
    pub is_oldest_first: bool,
    /// Empty is all.
    pub agents: Vec<String>,
    pub roles: Vec<String>,
}

impl QueueRules {
    pub fn of(queue: &Value) -> Self {
        let names = |key: &str| {
            let all = queue[key].as_array().into_iter().flatten();
            all.filter_map(Value::as_str).map(str::to_owned).collect()
        };
        Self {
            usual_lease: queue["defaultLeaseSec"].as_i64(),
            longest_lease: queue["maxLeaseSec"].as_i64(),
            is_oldest_first: queue["ordering"] == "strict_fifo",
            agents: names("allowedAgentIds"),
            roles: names("allowedRoles"),
        }
    }
}
