//! The tasks that are made from a plan that somebody accepted (P48; TS
//! `decomposeAcceptedPlan`). Each is saved together with the note that it is
//! made, so that whoever is interrupted can ask again.

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::{
    IssueCreator, Store, StoreError, StoreResult, fmt_time, now, p10_canonical, p10_sha256_hex,
    parse_uuid, text,
};

/// The place of a new task among those of a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPart {
    pub split: Uuid,
    /// Of the tasks it is one of, as others can be wanted meanwhile.
    pub fingerprint: String,
    /// So many are made before it.
    pub at: usize,
}

/// What somebody wants to have made from a plan.
#[derive(Debug, Clone)]
pub struct WantedSplit {
    pub company: Uuid,
    pub task: Uuid,
    /// The version of the plan.
    pub revision: Uuid,
    /// The tasks as they were sent.
    pub children: Vec<Value>,
}

impl WantedSplit {
    pub fn fingerprint(&self) -> String {
        p10_sha256_hex(&p10_canonical(&json!({
            "acceptedPlanRevisionId": self.revision,
            "children": self.children,
        })))
    }
}

#[derive(Debug, Clone)]
pub struct PlanSplit {
    pub id: Uuid,
    pub is_done: bool,
    /// Of the tasks that are wanted now.
    pub fingerprint: String,
    /// The tasks that are made.
    pub children: Vec<Uuid>,
    /// All of it but those, in the words of the API.
    pub shown: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitRefused {
    /// This is no version of the plan of that task.
    NotItsPlan,
    NotAccepted,
    /// Other tasks were made from it.
    OtherTasks,
}

const COLUMNS: &str = "id, company_id, source_issue_id, accepted_plan_revision_id, \
     accepted_interaction_id, status, request_fingerprint, requested_child_count, \
     child_issue_ids, owner_agent_id, owner_user_id, owner_run_id, completed_at, created_at, \
     updated_at";

fn split_from(row: &AnyRow) -> StoreResult<PlanSplit> {
    let children: Vec<Uuid> = serde_json::from_str(&text(row, "child_issue_ids")?)
        .map_err(|err| StoreError::InvalidJson("child_issue_ids".to_owned(), err.to_string()))?;
    let status = text(row, "status")?;
    let own = |name: &str| row.try_get::<Option<String>, _>(name);
    let count: i64 = row.try_get("requested_child_count")?;
    Ok(PlanSplit {
        id: parse_uuid("id", &text(row, "id")?)?,
        is_done: status == "completed",
        fingerprint: text(row, "request_fingerprint")?,
        children,
        shown: json!({
            "id": text(row, "id")?,
            "companyId": text(row, "company_id")?,
            "sourceIssueId": text(row, "source_issue_id")?,
            "acceptedPlanRevisionId": text(row, "accepted_plan_revision_id")?,
            "acceptedInteractionId": own("accepted_interaction_id")?,
            "status": status,
            "requestFingerprint": text(row, "request_fingerprint")?,
            "requestedChildCount": count,
            "ownerAgentId": own("owner_agent_id")?,
            "ownerUserId": own("owner_user_id")?,
            "ownerRunId": own("owner_run_id")?,
            "completedAt": own("completed_at")?,
            "createdAt": text(row, "created_at")?,
            "updatedAt": text(row, "updated_at")?,
        }),
    })
}

async fn split_on(
    conn: &mut AnyConnection,
    wanted: &WantedSplit,
) -> StoreResult<Option<PlanSplit>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM issue_plan_decompositions WHERE company_id = ? \
         AND source_issue_id = ? AND accepted_plan_revision_id = ?"
    )))
    .bind(wanted.company.to_string())
    .bind(wanted.task.to_string())
    .bind(wanted.revision.to_string())
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(split_from).transpose()
}

/// Whether these can take the place of those that were wanted before: nothing
/// is made yet, or only what these begin with.
async fn goes_on_on(
    conn: &mut AnyConnection,
    there: &PlanSplit,
    wanted: &WantedSplit,
) -> StoreResult<bool> {
    let made = there.children.len();
    if there.is_done || made >= wanted.children.len() {
        return Ok(false);
    }
    let asked: String =
        sqlx::query_scalar("SELECT requested_children FROM issue_plan_decompositions WHERE id = ?")
            .bind(there.id.to_string())
            .fetch_one(conn)
            .await?;
    let asked: Vec<Value> = serde_json::from_str(&asked)
        .map_err(|err| StoreError::InvalidJson("requested_children".to_owned(), err.to_string()))?;
    Ok(asked.get(..made) == wanted.children.get(..made))
}

/// Whether some of what a card with boxes offers was chosen (TS
/// `readPersistedConfirmationDecision`).
fn has_chosen(payload: &Value, result: &Value) -> bool {
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let offered: Vec<Value> = list(&payload["options"])
        .iter()
        .map(|option| option["id"].clone())
        .collect();
    let chosen = list(&result["selectedOptionIds"]);
    let count = chosen.len() as u64;
    count > 0
        && chosen.iter().all(|id| offered.contains(id))
        && count >= payload["minSelected"].as_u64().unwrap_or(0)
        && count <= payload["maxSelected"].as_u64().unwrap_or(u64::MAX)
}

/// The yes to this version of the plan (TS
/// `findAcceptedPlanDocumentInteraction`).
async fn acceptance_on(
    conn: &mut AnyConnection,
    wanted: &WantedSplit,
) -> StoreResult<Option<String>> {
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, kind, payload, result FROM issue_thread_interactions \
         WHERE company_id = ? AND issue_id = ? AND status = 'accepted' \
         AND resolved_at IS NOT NULL \
         AND kind IN ('request_confirmation', 'request_checkbox_confirmation') \
         ORDER BY resolved_at DESC, created_at DESC",
    )
    .bind(wanted.company.to_string())
    .bind(wanted.task.to_string())
    .fetch_all(conn)
    .await?;
    let read = |raw: &str| serde_json::from_str::<Value>(raw).unwrap_or_default();
    let is_id = |value: &Value, id: Uuid| {
        let said = value.as_str().map(str::trim);
        said.and_then(|said| Uuid::parse_str(said).ok()) == Some(id)
    };
    let is_yes = |(_, kind, payload, result): &(String, String, String, Option<String>)| {
        let payload = read(payload);
        let result = read(result.as_deref().unwrap_or_default());
        let target = &payload["target"];
        let key = target["key"].as_str().map(|key| key.trim().to_lowercase());
        result["outcome"] == "accepted"
            && (kind == "request_confirmation" || has_chosen(&payload, &result))
            && target["type"] == "issue_document"
            && key.as_deref() == Some("plan")
            && is_id(&target["revisionId"], wanted.revision)
            && (target["issueId"].is_null() || is_id(&target["issueId"], wanted.task))
    };
    Ok(rows.into_iter().find(is_yes).map(|(id, ..)| id))
}

async fn checked_on(
    conn: &mut AnyConnection,
    wanted: &WantedSplit,
) -> StoreResult<Result<(String, Option<PlanSplit>), SplitRefused>> {
    let is_its_plan: Option<String> = sqlx::query_scalar(
        "SELECT r.id FROM issue_documents d \
         JOIN document_revisions r ON r.document_id = d.document_id \
         WHERE d.company_id = ? AND d.issue_id = ? AND d.key = 'plan' AND r.id = ?",
    )
    .bind(wanted.company.to_string())
    .bind(wanted.task.to_string())
    .bind(wanted.revision.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    if is_its_plan.is_none() {
        return Ok(Err(SplitRefused::NotItsPlan));
    }
    let Some(acceptance) = acceptance_on(conn, wanted).await? else {
        return Ok(Err(SplitRefused::NotAccepted));
    };
    let there = split_on(conn, wanted).await?;
    let is_other = match &there {
        Some(there) if there.fingerprint != wanted.fingerprint() => {
            !goes_on_on(conn, there, wanted).await?
        }
        _ => false,
    };
    Ok(match is_other {
        true => Err(SplitRefused::OtherTasks),
        false => Ok((acceptance, there)),
    })
}

/// Note that this task of a plan is made. Only one can have each place, and
/// only while the tasks it is one of are the ones that are wanted.
pub(super) async fn add_part_on(
    conn: &mut AnyConnection,
    part: &PlanPart,
    child: Uuid,
    stamp: &str,
) -> StoreResult<()> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT child_issue_ids, requested_child_count FROM issue_plan_decompositions \
         WHERE id = ? AND request_fingerprint = ?",
    )
    .bind(part.split.to_string())
    .bind(part.fingerprint.clone())
    .fetch_optional(&mut *conn)
    .await?;
    let taken = || StoreError::Conflict("The tasks of this plan are being made already".to_owned());
    let (made, wanted) = row.ok_or_else(taken)?;
    let mut made: Vec<Uuid> = serde_json::from_str(&made)
        .map_err(|err| StoreError::InvalidJson("child_issue_ids".to_owned(), err.to_string()))?;
    if made.len() != part.at {
        return Err(taken());
    }
    made.push(child);
    let is_done = made.len() as i64 >= wanted;
    sqlx::query(
        "UPDATE issue_plan_decompositions SET child_issue_ids = ?, status = ?, \
         completed_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(json!(made).to_string())
    .bind(if is_done { "completed" } else { "in_flight" })
    .bind(is_done.then_some(stamp))
    .bind(stamp)
    .bind(part.split.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

impl Store {
    /// What is made of these already, if they may be made.
    pub async fn plan_split(
        &self,
        wanted: &WantedSplit,
    ) -> StoreResult<Result<Option<PlanSplit>, SplitRefused>> {
        let mut conn = self.pool().acquire().await?;
        let found = checked_on(&mut conn, wanted).await?;
        Ok(found.map(|(_, there)| there))
    }

    /// Begin to make these, or go on with them.
    pub async fn begin_plan_split(
        &self,
        wanted: &WantedSplit,
        by: &IssueCreator,
    ) -> StoreResult<Result<PlanSplit, SplitRefused>> {
        let mut tx = self.begin_tree_write(wanted.company).await?;
        let (acceptance, there) = match checked_on(&mut tx, wanted).await? {
            Ok(found) => found,
            Err(why) => return Ok(Err(why)),
        };
        let stamp = fmt_time(now());
        let owner_run = by.run_id.map(|run| run.to_string());
        let owner_agent = by.agent_id.map(|agent| agent.to_string());
        if let Some(there) = &there {
            // It stays with a run that is still at work on it.
            let is_held = "owner_run_id IN (SELECT id FROM heartbeat_runs WHERE status IN \
                           ('queued', 'running', 'scheduled_retry'))";
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE issue_plan_decompositions SET request_fingerprint = ?, \
                 requested_child_count = ?, requested_children = ?, \
                 owner_agent_id = CASE WHEN {is_held} THEN owner_agent_id ELSE ? END, \
                 owner_user_id = CASE WHEN {is_held} THEN owner_user_id ELSE ? END, \
                 owner_run_id = CASE WHEN {is_held} THEN owner_run_id ELSE ? END, \
                 updated_at = ? WHERE id = ? AND status = 'in_flight'"
            )))
            .bind(wanted.fingerprint())
            .bind(wanted.children.len() as i64)
            .bind(json!(wanted.children).to_string())
            .bind(owner_agent)
            .bind(by.user_id.clone())
            .bind(owner_run)
            .bind(&stamp)
            .bind(there.id.to_string())
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "INSERT INTO issue_plan_decompositions (id, company_id, source_issue_id, \
                 accepted_plan_revision_id, accepted_interaction_id, status, \
                 request_fingerprint, requested_child_count, requested_children, \
                 child_issue_ids, owner_agent_id, owner_user_id, owner_run_id, created_at, \
                 updated_at) VALUES (?, ?, ?, ?, ?, 'in_flight', ?, ?, ?, '[]', ?, ?, ?, ?, ?)",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(wanted.company.to_string())
            .bind(wanted.task.to_string())
            .bind(wanted.revision.to_string())
            .bind(acceptance)
            .bind(wanted.fingerprint())
            .bind(wanted.children.len() as i64)
            .bind(json!(wanted.children).to_string())
            .bind(owner_agent)
            .bind(by.user_id.clone())
            .bind(owner_run)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        }
        let begun = split_on(&mut tx, wanted).await?;
        tx.commit().await?;
        let gone = || StoreError::NotFound(format!("plan of issue {}", wanted.task));
        begun.ok_or_else(gone).map(Ok)
    }

    /// What was made from the plans of a task, the newest first, each with the
    /// number of its version.
    pub async fn plan_splits_of(
        &self,
        company: Uuid,
        task: Uuid,
    ) -> StoreResult<Vec<(PlanSplit, Option<i64>)>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS}, (SELECT r.revision_number FROM document_revisions r \
             WHERE r.id = issue_plan_decompositions.accepted_plan_revision_id) AS number \
             FROM issue_plan_decompositions WHERE company_id = ? AND source_issue_id = ? \
             ORDER BY created_at DESC, id"
        )))
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_all(self.pool())
        .await?;
        let one = |row: &AnyRow| Ok((split_from(row)?, row.try_get("number")?));
        rows.iter().map(one).collect()
    }

    /// How many tasks below this one are not done or given up.
    pub async fn open_children(&self, company: Uuid, task: Uuid) -> StoreResult<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues WHERE company_id = ? AND parent_id = ? \
             AND status NOT IN ('done', 'cancelled')",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_one(self.pool())
        .await?)
    }
}
