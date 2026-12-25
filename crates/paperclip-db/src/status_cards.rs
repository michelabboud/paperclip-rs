//! Status cards (W4-16, plan `docs/plans/parity/w4-16-status-cards.md`).
//! Mirrors the tables of TS `services/status-cards.ts`. When a card is
//! written again, and from what, is decided by the server.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::resource_visibility::{ReadScope, issue_read_condition, readable_issue_ids_on};
use super::summary_slots::{HiddenTask, NewText, cancel_on, note_sources_on, save_text_on};
use super::{
    Store, StoreError, StoreResult, fmt_time, int, json_text, new_id, now, opt_json, opt_text,
    parse_uuid, text,
};

/// The least time between two looks at the same card for changes, and the
/// most.
const LOOK_AGAIN: Duration = Duration::minutes(1);
const LOOK_ANYWAY: Duration = Duration::minutes(5);

/// Of tasks or cards in one query.
const CHUNK: usize = 500;

const ENDED: &str = "The task to write this card ended without a text.";

/// How long a card that keeps itself written waits after a task that ended
/// without a text. Four times as long after each further one, until it was
/// tried this often.
const AFTER_FAILURE: Duration = Duration::minutes(5);
const MOST_FAILURES: i64 = 5;

/// What a card waits for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardWork {
    /// `compile`, `full` or `incremental`.
    pub kind: String,
    /// `manual`, `interval`, `reactive` or `restore`.
    pub trigger: String,
    /// The words that searches are made from.
    pub prompt: Option<String>,
    /// The tasks as they were when the text was asked for.
    pub fingerprint: Option<Value>,
    /// Every task that the writer was told of, also through the last text.
    #[serde(default)]
    pub told: BTreeSet<Uuid>,
}

#[derive(Debug, Clone)]
pub struct StatusCard {
    pub id: Uuid,
    pub company: Uuid,
    pub created_by_user: Option<String>,
    pub created_by_agent: Option<Uuid>,
    pub title: Option<String>,
    pub title_pinned: bool,
    pub prompt: String,
    pub queries: Vec<Value>,
    pub query_version: i64,
    pub query_compiled_at: Option<String>,
    pub query_compiled_by: Option<Uuid>,
    pub agent: Option<Uuid>,
    pub policy: Value,
    pub state: String,
    pub pending_changes: i64,
    pub pending_hash: Option<String>,
    pub changed_at: Option<String>,
    pub fingerprint: Option<Value>,
    pub fingerprint_at: Option<String>,
    pub mentioned: BTreeSet<Uuid>,
    pub document: Option<Uuid>,
    pub last_kind: Option<String>,
    pub last_generated_at: Option<String>,
    pub last_model: Option<String>,
    /// The task that it waits for, unless that was deleted.
    pub generating: Option<Uuid>,
    pub work: Option<CardWork>,
    pub failure_reason: Option<String>,
    pub failures: i64,
    pub next_eval_at: Option<String>,
    pub checked_at: Option<String>,
    pub archived_at: Option<String>,
    pub archived_by_user: Option<String>,
    pub archived_by_agent: Option<Uuid>,
    pub created_at: String,
    pub updated_at: String,
    revision: i64,
}

/// An entry of the history of a card.
#[derive(Debug, Clone)]
pub struct CardUpdate {
    pub id: Uuid,
    pub kind: String,
    pub trigger: String,
    pub task: Option<Uuid>,
    pub run: Option<Uuid>,
    pub changes: Value,
    pub model: Option<String>,
    pub query_version: Option<i64>,
    pub change_summary: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub cost: CardCost,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CardCost {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub sub_cents: i64,
}

/// A task as a card watches it.
#[derive(Debug, Clone)]
pub struct WatchedTask {
    pub id: Uuid,
    pub identifier: Option<String>,
    pub title: String,
    pub status: String,
    pub priority: String,
    pub project: Option<Uuid>,
    pub updated_at: String,
    pub assignee_agent: Option<Uuid>,
    pub assignee_user: Option<String>,
    pub last_human_comment_at: Option<String>,
}

/// A task to be given to the agent that writes a card.
pub struct NewCardTask<'a> {
    pub task: HiddenTask<'a>,
    /// Filed in the history.
    pub changes: Value,
}

/// A text for a card, which waited for `work`.
pub struct NewCardText<'a> {
    pub text: NewText<'a>,
    pub model: Option<&'a str>,
    pub work: &'a CardWork,
    /// The tasks it was written from.
    pub sources: BTreeSet<Uuid>,
}

/// Who writes to a card.
#[derive(Debug, Clone, Copy)]
pub struct CardWriter {
    pub agent: Uuid,
    pub run: Uuid,
    pub task: Uuid,
}

fn opt_id(row: &AnyRow, column: &str) -> StoreResult<Option<Uuid>> {
    opt_text(row, column)?
        .map(|id| parse_uuid(column, &id))
        .transpose()
}

fn read<T: serde::de::DeserializeOwned>(what: &str, value: Value) -> StoreResult<T> {
    serde_json::from_value(value)
        .map_err(|err| StoreError::InvalidJson(what.to_owned(), err.to_string()))
}

fn card_from(row: &AnyRow) -> StoreResult<StatusCard> {
    let work = opt_json(row, "generating_for")?;
    Ok(StatusCard {
        id: parse_uuid("id", &text(row, "id")?)?,
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        created_by_user: opt_text(row, "created_by_user_id")?,
        created_by_agent: opt_id(row, "created_by_agent_id")?,
        title: opt_text(row, "title")?,
        title_pinned: int(row, "title_pinned")? != 0,
        prompt: text(row, "interest_prompt")?,
        queries: read("queries", json_text(row, "queries")?)?,
        query_version: int(row, "query_version")?,
        query_compiled_at: opt_text(row, "query_compiled_at")?,
        query_compiled_by: opt_id(row, "query_compiled_by_agent_id")?,
        agent: opt_id(row, "agent_id")?,
        policy: json_text(row, "refresh_policy")?,
        state: text(row, "state")?,
        pending_changes: int(row, "pending_change_count")?,
        pending_hash: opt_text(row, "pending_change_hash")?,
        changed_at: opt_text(row, "last_change_at")?,
        fingerprint: opt_json(row, "fingerprint")?,
        fingerprint_at: opt_text(row, "fingerprint_at")?,
        mentioned: read(
            "mentioned_issue_ids",
            json_text(row, "mentioned_issue_ids")?,
        )?,
        document: opt_id(row, "document_id")?,
        last_kind: opt_text(row, "last_update_run_kind")?,
        last_generated_at: opt_text(row, "last_generated_at")?,
        last_model: opt_text(row, "last_model")?,
        generating: opt_id(row, "generating_issue_id")?,
        work: work.map(|work| read("generating_for", work)).transpose()?,
        failure_reason: opt_text(row, "failure_reason")?,
        failures: int(row, "failures")?,
        next_eval_at: opt_text(row, "next_eval_at")?,
        checked_at: opt_text(row, "checked_at")?,
        archived_at: opt_text(row, "archived_at")?,
        archived_by_user: opt_text(row, "archived_by_user_id")?,
        archived_by_agent: opt_id(row, "archived_by_agent_id")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
        revision: int(row, "revision")?,
    })
}

impl StatusCard {
    pub fn new(company: Uuid, prompt: String, policy: Value) -> Self {
        let stamp = fmt_time(now());
        Self {
            id: new_id(),
            company,
            created_by_user: None,
            created_by_agent: None,
            title: None,
            title_pinned: false,
            prompt,
            queries: Vec::new(),
            query_version: 0,
            query_compiled_at: None,
            query_compiled_by: None,
            agent: None,
            policy,
            state: "compiling".to_owned(),
            pending_changes: 0,
            pending_hash: None,
            changed_at: None,
            fingerprint: None,
            fingerprint_at: None,
            mentioned: BTreeSet::new(),
            document: None,
            last_kind: None,
            last_generated_at: None,
            last_model: None,
            generating: None,
            work: None,
            failure_reason: None,
            failures: 0,
            next_eval_at: None,
            checked_at: None,
            archived_at: None,
            archived_by_user: None,
            archived_by_agent: None,
            created_at: stamp.clone(),
            updated_at: stamp,
            revision: 0,
        }
    }
}

/// Save what is in `card`, unless somebody else changed it since it was
/// read.
async fn save_on(conn: &mut AnyConnection, card: &StatusCard) -> StoreResult<bool> {
    let id = |id: &Option<Uuid>| id.map(|id| id.to_string());
    let saved = sqlx::query(
        "UPDATE status_cards SET title = ?, title_pinned = ?, interest_prompt = ?, queries = ?, \
         query_version = ?, query_compiled_at = ?, query_compiled_by_agent_id = ?, agent_id = ?, \
         refresh_policy = ?, state = ?, pending_change_count = ?, pending_change_hash = ?, \
         last_change_at = ?, fingerprint = ?, fingerprint_at = ?, mentioned_issue_ids = ?, \
         document_id = ?, last_update_run_kind = ?, last_generated_at = ?, last_model = ?, \
         generating_issue_id = ?, generating_for = ?, failure_reason = ?, failures = ?, \
         next_eval_at = ?, checked_at = ?, archived_at = ?, archived_by_user_id = ?, archived_by_agent_id = ?, \
         updated_at = ?, revision = revision + 1 WHERE id = ? AND revision = ?",
    )
    .bind(card.title.clone())
    .bind(i64::from(card.title_pinned))
    .bind(card.prompt.clone())
    .bind(json!(card.queries).to_string())
    .bind(card.query_version)
    .bind(card.query_compiled_at.clone())
    .bind(id(&card.query_compiled_by))
    .bind(id(&card.agent))
    .bind(card.policy.to_string())
    .bind(card.state.clone())
    .bind(card.pending_changes)
    .bind(card.pending_hash.clone())
    .bind(card.changed_at.clone())
    .bind(card.fingerprint.as_ref().map(Value::to_string))
    .bind(card.fingerprint_at.clone())
    .bind(json!(card.mentioned).to_string())
    .bind(id(&card.document))
    .bind(card.last_kind.clone())
    .bind(card.last_generated_at.clone())
    .bind(card.last_model.clone())
    .bind(id(&card.generating))
    .bind(card.work.as_ref().map(|work| json!(work).to_string()))
    .bind(card.failure_reason.clone())
    .bind(card.failures)
    .bind(card.next_eval_at.clone())
    .bind(card.checked_at.clone())
    .bind(card.archived_at.clone())
    .bind(card.archived_by_user.clone())
    .bind(id(&card.archived_by_agent))
    .bind(card.updated_at.clone())
    .bind(card.id.to_string())
    .bind(card.revision)
    .execute(&mut *conn)
    .await?;
    Ok(saved.rows_affected() == 1)
}

/// What is filed about one step of a card.
struct Entry<'a> {
    kind: &'a str,
    trigger: &'a str,
    task: Uuid,
    changes: &'a Value,
    query_version: i64,
}

/// File what was started. Returns its id.
async fn file_on(conn: &mut AnyConnection, card: Uuid, entry: &Entry<'_>) -> StoreResult<String> {
    let id = new_id().to_string();
    sqlx::query(
        "INSERT INTO status_card_updates (id, card_id, kind, trigger, generation_issue_id, \
         changes, query_version, started_at, status) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'running')",
    )
    .bind(id.clone())
    .bind(card.to_string())
    .bind(entry.kind.to_owned())
    .bind(entry.trigger.to_owned())
    .bind(entry.task.to_string())
    .bind(entry.changes.to_string())
    .bind(entry.query_version)
    .bind(fmt_time(now()))
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// How a step of a card ended well.
struct Finished<'a> {
    run: Uuid,
    model: Option<&'a str>,
    query_version: i64,
    change_summary: &'a str,
}

async fn finish_on(conn: &mut AnyConnection, id: &str, how: &Finished<'_>) -> StoreResult<()> {
    sqlx::query(
        "UPDATE status_card_updates SET status = 'ok', run_id = ?, model = ?, \
         query_version = ?, change_summary = ?, finished_at = ?, error = NULL WHERE id = ?",
    )
    .bind(how.run.to_string())
    .bind(how.model.map(str::to_owned))
    .bind(how.query_version)
    .bind(how.change_summary.to_owned())
    .bind(fmt_time(now()))
    .bind(id.to_owned())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The step of a card that its task is to make searches in, or to write a
/// text in.
async fn step_on(
    conn: &mut AnyConnection,
    task: Uuid,
    searches: bool,
) -> StoreResult<Option<String>> {
    let id = sqlx::query_scalar(
        "SELECT id FROM status_card_updates WHERE generation_issue_id = ? \
         AND CASE WHEN kind = 'compile' THEN 1 ELSE 0 END = ? \
         ORDER BY started_at DESC, id DESC LIMIT 1",
    )
    .bind(task.to_string())
    .bind(i64::from(searches))
    .fetch_optional(&mut *conn)
    .await?;
    Ok(id)
}

/// Whether `by` works on the task that it writes for.
async fn works_on(conn: &mut AnyConnection, company: Uuid, by: &CardWriter) -> StoreResult<bool> {
    let run = by.run.to_string();
    let found: Option<String> = sqlx::query_scalar(
        "SELECT id FROM issues WHERE id = ? AND company_id = ? AND assignee_agent_id = ? \
         AND status NOT IN ('done', 'cancelled') \
         AND (checkout_run_id = ? OR execution_run_id = ?)",
    )
    .bind(by.task.to_string())
    .bind(company.to_string())
    .bind(by.agent.to_string())
    .bind(run.clone())
    .bind(run)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

/// Those of these tasks that a text can depend on: neither deleted, nor a task
/// that itself was to write one, which closes when it ends.
async fn lasting_on(
    conn: &mut AnyConnection,
    company: Uuid,
    ids: &BTreeSet<Uuid>,
) -> StoreResult<BTreeSet<Uuid>> {
    let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    let mut found = BTreeSet::new();
    for chunk in ids.chunks(CHUNK) {
        let marks = vec!["?"; chunk.len()].join(", ");
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM issues WHERE company_id = ? AND reads_open_only = 0 \
             AND id IN ({marks})"
        )))
        .bind(company.to_string());
        for id in chunk {
            query = query.bind(id.clone());
        }
        for id in query.fetch_all(&mut *conn).await? {
            found.insert(parse_uuid("id", &id)?);
        }
    }
    Ok(found)
}

/// Cards that wait for a task that will not write anything any more, as `c`.
const STALLED: &str = "c.generating_for IS NOT NULL AND NOT EXISTS (SELECT 1 FROM issues i \
     JOIN heartbeat_runs r ON r.issue_id = i.id \
     WHERE i.id = c.generating_issue_id AND i.status NOT IN ('done', 'cancelled', 'blocked') \
       AND r.status IN ('queued', 'running', 'scheduled_retry'))";
/// Entries that nobody finishes any more.
const LEFT: &str = "finished_at IS NULL AND NOT EXISTS (SELECT 1 FROM status_cards c \
     WHERE c.id = status_card_updates.card_id AND c.generating_for IS NOT NULL \
       AND c.generating_issue_id = status_card_updates.generation_issue_id)";

impl Store {
    /// Notice the tasks that ended without a text. Only reads when there is
    /// none.
    pub async fn settle_status_cards(&self) -> StoreResult<()> {
        let stalled: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT c.id FROM status_cards c WHERE {STALLED}"
        )))
        .fetch_all(self.pool())
        .await?;
        for id in &stalled {
            self.settle_status_card(id).await?;
        }
        let left: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM status_card_updates WHERE {LEFT} LIMIT 1"
        )))
        .fetch_optional(self.pool())
        .await?;
        if left.is_none() {
            return Ok(());
        }
        let mut tx = self.begin_write().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE status_card_updates SET status = 'failed', error = ?, finished_at = ? \
             WHERE {LEFT}"
        )))
        .bind(ENDED)
        .bind(fmt_time(now()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Let go of a task that ended without a text, and try again later when
    /// the card is one that keeps itself written.
    async fn settle_status_card(&self, id: &str) -> StoreResult<()> {
        let company: Option<String> =
            sqlx::query_scalar("SELECT company_id FROM status_cards WHERE id = ?")
                .bind(id.to_owned())
                .fetch_optional(self.pool())
                .await?;
        let Some(company) = company else {
            return Ok(());
        };
        let company = parse_uuid("company_id", &company)?;
        let mut tx = self.begin_tree_write(company).await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT c.* FROM status_cards c WHERE c.id = ? AND {STALLED}"
        )))
        .bind(id.to_owned())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(());
        };
        let mut card = card_from(&row)?;
        let (task, work) = (card.generating.take(), card.work.take());
        if let Some(task) = task {
            let open: Option<String> = sqlx::query_scalar(
                "SELECT id FROM issues WHERE id = ? AND status NOT IN ('done', 'cancelled')",
            )
            .bind(task.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            if open.is_some() {
                cancel_on(&mut tx, task).await?;
            }
        }
        let at = now();
        card.state = "error".to_owned();
        card.failure_reason = Some(ENDED.to_owned());
        card.failures += 1;
        // Without searches for its words there is nothing to try again.
        let has_searches = work.is_some_and(|work| work.fingerprint.is_some());
        let by_itself =
            ["interval", "reactive"].contains(&card.policy["mode"].as_str().unwrap_or(""));
        let tries = u32::try_from(card.failures - 1).unwrap_or(u32::MAX);
        card.next_eval_at = (has_searches && by_itself && card.failures < MOST_FAILURES)
            .then(|| fmt_time(at + AFTER_FAILURE * 4_i32.saturating_pow(tries)));
        card.updated_at = fmt_time(at);
        save_on(&mut tx, &card).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn status_card(&self, id: Uuid) -> StoreResult<Option<StatusCard>> {
        let row = sqlx::query("SELECT * FROM status_cards WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(card_from).transpose()
    }

    pub async fn status_cards(
        &self,
        company: Uuid,
        archived: bool,
    ) -> StoreResult<Vec<StatusCard>> {
        let which = match archived {
            true => {
                "SELECT * FROM status_cards WHERE company_id = ? AND archived_at IS NOT NULL \
                 ORDER BY updated_at DESC, id DESC"
            }
            false => {
                "SELECT * FROM status_cards WHERE company_id = ? AND archived_at IS NULL \
                 ORDER BY updated_at DESC, id DESC"
            }
        };
        let rows = sqlx::query(which)
            .bind(company.to_string())
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(card_from).collect()
    }

    /// Add a card together with its first task. False when its agent has
    /// `most` already.
    pub async fn add_status_card(
        &self,
        card: &StatusCard,
        task: &NewCardTask<'_>,
        most: i64,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_tree_write(card.company).await?;
        if let Some(agent) = card.created_by_agent {
            let has: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM status_cards WHERE company_id = ? AND created_by_agent_id = ?",
            )
            .bind(card.company.to_string())
            .bind(agent.to_string())
            .fetch_one(&mut *tx)
            .await?;
            if has >= most {
                return Ok(false);
            }
        }
        sqlx::query(
            "INSERT INTO status_cards (id, company_id, created_by_user_id, created_by_agent_id, \
             interest_prompt, refresh_policy, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(card.id.to_string())
        .bind(card.company.to_string())
        .bind(card.created_by_user.clone())
        .bind(card.created_by_agent.map(|id| id.to_string()))
        .bind(card.prompt.clone())
        .bind(card.policy.to_string())
        .bind(card.created_at.clone())
        .bind(card.updated_at.clone())
        .execute(&mut *tx)
        .await?;
        self.start_on(&mut tx, card, task).await?;
        save_on(&mut tx, card).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn start_on(
        &self,
        conn: &mut AnyConnection,
        card: &StatusCard,
        task: &NewCardTask<'_>,
    ) -> StoreResult<()> {
        self.give_hidden_task_on(conn, card.company, &task.task)
            .await?;
        if let Some(work) = &card.work {
            let entry = Entry {
                kind: &work.kind,
                trigger: &work.trigger,
                task: task.task.id,
                changes: &task.changes,
                query_version: card.query_version,
            };
            file_on(conn, card.id, &entry).await?;
        }
        Ok(())
    }

    /// Save a card as it was changed, with the task that it waits for from
    /// now on, if there is a new one. False, and nothing is saved, when
    /// somebody else changed it since it was read.
    pub async fn save_status_card(
        &self,
        card: &StatusCard,
        task: Option<&NewCardTask<'_>>,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_tree_write(card.company).await?;
        if let Some(task) = task {
            self.start_on(&mut tx, card, task).await?;
        }
        if !save_on(&mut tx, card).await? {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Do not look at a card again before `until`.
    pub async fn leave_status_card(&self, id: Uuid, until: OffsetDateTime) -> StoreResult<()> {
        let until = fmt_time(until);
        sqlx::query(
            "UPDATE status_cards SET next_eval_at = ?, checked_at = ?, revision = revision + 1 \
             WHERE id = ? AND archived_at IS NULL",
        )
        .bind(until.clone())
        .bind(until)
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn delete_status_card(&self, id: Uuid) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let document: Option<Option<String>> =
            sqlx::query_scalar("SELECT document_id FROM status_cards WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        let Some(document) = document else {
            return Ok(false);
        };
        sqlx::query("DELETE FROM status_cards WHERE id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        // Nothing else leads to its texts.
        if let Some(document) = document {
            sqlx::query("DELETE FROM documents WHERE id = ?")
                .bind(document)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Save the searches in `card`, which its task made. False as in
    /// [`Store::save_status_card`]. The text is written by the same task.
    pub async fn save_status_card_queries(
        &self,
        card: &StatusCard,
        by: &CardWriter,
        change_summary: &str,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        if !works_on(&mut tx, card.company, by).await? || !save_on(&mut tx, card).await? {
            return Ok(false);
        }
        let nothing = json!([]);
        let entry = |kind| Entry {
            kind,
            trigger: "manual",
            task: by.task,
            changes: &nothing,
            query_version: card.query_version,
        };
        let id = match step_on(&mut tx, by.task, true).await? {
            Some(id) => id,
            None => file_on(&mut tx, card.id, &entry("compile")).await?,
        };
        let how = Finished {
            run: by.run,
            model: None,
            query_version: card.query_version,
            change_summary,
        };
        finish_on(&mut tx, &id, &how).await?;
        if step_on(&mut tx, by.task, false).await?.is_none() {
            file_on(&mut tx, card.id, &entry("full")).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Save a text of a card, which then waits for nothing. None when
    /// somebody else changed the card since it was read, or its task went to
    /// somebody else.
    pub async fn save_status_card_text(
        &self,
        card: &StatusCard,
        by: &CardWriter,
        new: &NewCardText<'_>,
    ) -> StoreResult<Option<Uuid>> {
        let mut tx = self.begin_write().await?;
        if !works_on(&mut tx, card.company, by).await? {
            return Ok(None);
        }
        let (document, revision) =
            save_text_on(&mut tx, card.company, card.document, &new.text).await?;
        let mut card = card.clone();
        card.document = Some(document);
        if !save_on(&mut tx, &card).await? {
            return Ok(None);
        }
        let everybody = ReadScope::User(String::new());
        let sources = lasting_on(&mut tx, card.company, &new.sources).await?;
        let open = readable_issue_ids_on(&mut tx, card.company, &everybody, &sources).await?;
        note_sources_on(&mut tx, revision, &sources, &open).await?;
        let id = match step_on(&mut tx, by.task, false).await? {
            Some(id) => id,
            None => {
                let entry = Entry {
                    kind: if new.work.kind == "incremental" {
                        "incremental"
                    } else {
                        "full"
                    },
                    trigger: &new.work.trigger,
                    task: by.task,
                    changes: &json!([]),
                    query_version: card.query_version,
                };
                file_on(&mut tx, card.id, &entry).await?
            }
        };
        let how = Finished {
            run: by.run,
            model: new.model,
            query_version: card.query_version,
            change_summary: new.text.change_summary.unwrap_or_default(),
        };
        finish_on(&mut tx, &id, &how).await?;
        tx.commit().await?;
        Ok(Some(revision))
    }

    /// The tasks that the last text of a document was written from.
    pub async fn latest_sources(&self, document: Option<Uuid>) -> StoreResult<BTreeSet<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT s.issue_id FROM document_revision_sources s \
             JOIN documents d ON d.latest_revision_id = s.revision_id WHERE d.id = ?",
        )
        .bind(document.map(|id| id.to_string()))
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| parse_uuid("issue_id", id)).collect()
    }

    /// What the tasks of a card used up that were started since then.
    pub async fn status_card_spent(&self, card: Uuid, since: &str) -> StoreResult<CardCost> {
        let row = sqlx::query(
            "SELECT COALESCE(SUM(input_tokens), 0) AS input_tokens, \
             COALESCE(SUM(output_tokens), 0) AS output_tokens, \
             COALESCE(SUM(amount_sub_cents), 0) AS sub_cents FROM cost_events \
             WHERE issue_id IN (SELECT generation_issue_id FROM status_card_updates \
               WHERE card_id = ? AND started_at >= ?)",
        )
        .bind(card.to_string())
        .bind(since.to_owned())
        .fetch_one(self.pool())
        .await?;
        Ok(CardCost {
            input_tokens: int(&row, "input_tokens")?,
            output_tokens: int(&row, "output_tokens")?,
            sub_cents: int(&row, "sub_cents")?,
        })
    }

    /// The history of a card, newest first.
    pub async fn status_card_updates(&self, card: Uuid) -> StoreResult<Vec<CardUpdate>> {
        let id = card.to_string();
        let rows = sqlx::query(
            "SELECT * FROM status_card_updates WHERE card_id = ? \
             ORDER BY started_at DESC, id DESC",
        )
        .bind(id.clone())
        .fetch_all(self.pool())
        .await?;
        let costs = sqlx::query(
            "SELECT issue_id, COALESCE(SUM(input_tokens), 0) AS input_tokens, \
             COALESCE(SUM(output_tokens), 0) AS output_tokens, \
             COALESCE(SUM(amount_sub_cents), 0) AS sub_cents FROM cost_events \
             WHERE issue_id IN (SELECT generation_issue_id FROM status_card_updates \
               WHERE card_id = ?) GROUP BY issue_id",
        )
        .bind(id)
        .fetch_all(self.pool())
        .await?;
        let mut left: BTreeMap<Option<Uuid>, CardCost> = BTreeMap::new();
        for row in &costs {
            let cost = CardCost {
                input_tokens: int(row, "input_tokens")?,
                output_tokens: int(row, "output_tokens")?,
                sub_cents: int(row, "sub_cents")?,
            };
            left.insert(opt_id(row, "issue_id")?, cost);
        }
        let mut updates = Vec::with_capacity(rows.len());
        for row in &rows {
            let task = opt_id(row, "generation_issue_id")?;
            updates.push(CardUpdate {
                id: parse_uuid("id", &text(row, "id")?)?,
                kind: text(row, "kind")?,
                trigger: text(row, "trigger")?,
                task,
                run: opt_id(row, "run_id")?,
                changes: json_text(row, "changes")?,
                model: opt_text(row, "model")?,
                query_version: super::opt_int(row, "query_version")?,
                change_summary: opt_text(row, "change_summary")?,
                started_at: text(row, "started_at")?,
                finished_at: opt_text(row, "finished_at")?,
                status: text(row, "status")?,
                error: opt_text(row, "error")?,
                cost: CardCost::default(),
            });
        }
        // One task can make the searches and write the text. The text comes
        // first here, and gets what both cost.
        updates.iter_mut().for_each(|update| {
            if update.kind != "compile" {
                update.cost = left.remove(&update.task).unwrap_or_default();
            }
        });
        for update in &mut updates {
            if update.kind == "compile" {
                update.cost = left.remove(&update.task).unwrap_or_default();
            }
        }
        Ok(updates)
    }

    /// Those of these tasks that `scope` may read, as a card watches them.
    /// Hidden ones are left out.
    pub async fn watched_tasks(
        &self,
        company: Uuid,
        scope: &ReadScope,
        ids: &BTreeSet<Uuid>,
    ) -> StoreResult<Vec<WatchedTask>> {
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        let mut found = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(CHUNK) {
            let readable = issue_read_condition("i", scope);
            let marks = vec!["?"; chunk.len()].join(", ");
            let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT i.id, i.identifier, i.title, i.status, i.priority, i.project_id, \
                 i.updated_at, i.assignee_agent_id, i.assignee_user_id, \
                 (SELECT MAX(c.updated_at) FROM issue_comments c WHERE c.issue_id = i.id \
                    AND c.author_user_id IS NOT NULL AND c.deleted_at IS NULL) AS said_at \
                 FROM issues i WHERE i.company_id = ? AND i.hidden_at IS NULL \
                 AND i.id IN ({marks}) AND {} ORDER BY i.id",
                readable.sql
            )))
            .bind(company.to_string());
            for value in chunk.iter().cloned().chain(readable.binds) {
                query = query.bind(value);
            }
            for row in &query.fetch_all(self.pool()).await? {
                found.push(WatchedTask {
                    id: parse_uuid("id", &text(row, "id")?)?,
                    identifier: opt_text(row, "identifier")?,
                    title: text(row, "title")?,
                    status: text(row, "status")?,
                    priority: text(row, "priority")?,
                    project: opt_id(row, "project_id")?,
                    updated_at: text(row, "updated_at")?,
                    assignee_agent: opt_id(row, "assignee_agent_id")?,
                    assignee_user: opt_text(row, "assignee_user_id")?,
                    last_human_comment_at: opt_text(row, "said_at")?,
                });
            }
        }
        Ok(found)
    }

    /// Those of these tasks that are there and that `scope` may not read.
    pub async fn unreadable_issue_ids(
        &self,
        company: Uuid,
        scope: &ReadScope,
        ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        let there = self
            .readable_issue_ids(company, &ReadScope::System, ids)
            .await?;
        let readable = self.readable_issue_ids(company, scope, ids).await?;
        Ok(there.difference(&readable).copied().collect())
    }

    /// The tasks of a company that have one of these identifiers.
    pub async fn issue_ids_named(
        &self,
        company: Uuid,
        names: &BTreeSet<String>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        let names: Vec<&String> = names.iter().collect();
        let mut found = BTreeSet::new();
        for chunk in names.chunks(CHUNK) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
                "SELECT id FROM issues WHERE company_id = ? AND identifier IN ({marks})"
            )))
            .bind(company.to_string());
            for name in chunk {
                query = query.bind((*name).clone());
            }
            for id in query.fetch_all(self.pool()).await? {
                found.insert(parse_uuid("id", &id)?);
            }
        }
        Ok(found)
    }

    /// The cards that are due, by the clock or because something in their
    /// company changed since they were last looked at.
    pub async fn due_status_cards(&self, at: OffsetDateTime) -> StoreResult<Vec<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT c.id FROM status_cards c JOIN companies o ON o.id = c.company_id \
             WHERE o.status = 'active' AND c.archived_at IS NULL AND c.generating_for IS NULL \
               AND c.queries <> '[]' AND (c.next_eval_at <= ? \
                 OR (json_extract(c.refresh_policy, '$.mode') = 'reactive' \
                   AND c.state NOT IN ('error', 'compiling') \
                   AND (c.checked_at IS NULL OR c.checked_at <= ? OR (c.checked_at <= ? \
                     AND (EXISTS (SELECT 1 FROM issues i WHERE i.company_id = c.company_id \
                            AND i.updated_at >= c.checked_at AND i.hidden_at IS NULL) \
                       OR EXISTS (SELECT 1 FROM issue_comments m \
                            JOIN issues s ON s.id = m.issue_id \
                            WHERE m.company_id = c.company_id AND s.hidden_at IS NULL \
                              AND m.updated_at >= c.checked_at)))))) \
             ORDER BY c.next_eval_at IS NULL, c.next_eval_at, c.id",
        )
        .bind(fmt_time(at))
        .bind(fmt_time(at - LOOK_ANYWAY))
        .bind(fmt_time(at - LOOK_AGAIN))
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| parse_uuid("id", id)).collect()
    }
}
