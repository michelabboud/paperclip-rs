//! What comes with a new task: its plan, that it is made only once, and a
//! title that is only the beginning of what was asked (P111, plan
//! `docs/plans/parity/p111-new-tasks.md`; TS `issueService.create` and
//! `services/issue-title.ts`).

use std::collections::BTreeSet;

use paperclip_domain::{Issue, new_id, now};
use sqlx::AnyConnection;
use time::Duration;
use uuid::Uuid;

use super::resource_visibility::{ReadScope, readable_issue_ids_on};
use super::task_blockers::{add_blocker_on, refuse_circle_on};
use super::{IssueCreator, NewIssue, Store, StoreResult, fmt_time, parse_uuid};

/// How long a key is known.
const KEYS_ARE_KEPT: Duration = Duration::days(7);
/// How long somebody who asks for the same title is told of an open task.
const SAME_TITLE: Duration = Duration::hours(48);
/// How many keys one run can give titles with.
const MOST_TITLE_KEYS: i64 = 64;

/// The plan that a new task begins with.
#[derive(Debug, Clone)]
pub struct NewPlan {
    /// The document that it becomes.
    pub document: Uuid,
    pub text: String,
}

/// When a task is there already.
#[derive(Debug, Clone)]
pub struct Once {
    pub key: Option<String>,
    /// Also when an open one beside it has the same title.
    pub by_title: bool,
    /// It has to be below this one.
    pub below: Option<Uuid>,
    /// What whoever asks may read.
    pub scope: ReadScope,
}

#[derive(Debug)]
pub enum MadeOnce {
    New(Issue),
    /// It was there, and why it is the same.
    Before(Issue, &'static str),
    KeyIsUsed,
}

/// A title for a task.
#[derive(Debug, Clone)]
pub struct NewTitle {
    pub title: String,
    /// Only while it has none that somebody chose.
    pub only_if_provisional: bool,
    /// The key it is given with, and the hash of what was asked for.
    pub once: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Titled {
    pub title: String,
    pub needs_title: bool,
    pub changed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Titling {
    Done(Titled),
    /// The run does not work on it, or not any more.
    NotTheirs,
    KeyIsUsed,
    TooManyKeys,
}

/// The same title, however it is written.
fn plain(title: &str) -> String {
    let words: Vec<_> = title.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

async fn made_for_key_on(
    conn: &mut AnyConnection,
    company: Uuid,
    once: &Once,
) -> StoreResult<Option<MadeOnce>> {
    if let Some(key) = &once.key {
        let known: Option<String> = sqlx::query_scalar(
            "SELECT issue_id FROM task_creation_keys \
             WHERE company_id = ? AND key = ? AND created_at >= ?",
        )
        .bind(company.to_string())
        .bind(key.clone())
        .bind(fmt_time(now() - KEYS_ARE_KEPT))
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(known) = known {
            let known = parse_uuid("issue_id", &known)?;
            let ids = BTreeSet::from([known]);
            let readable = readable_issue_ids_on(conn, company, &once.scope, &ids).await?;
            if readable.is_empty() {
                return Ok(Some(MadeOnce::KeyIsUsed));
            }
            let task = Store::get_issue_on(&mut *conn, known).await?;
            let is_there = once.below.is_none() || task.parent_id == once.below;
            return Ok(Some(match is_there {
                true => MadeOnce::Before(task, "idempotency_key"),
                false => MadeOnce::KeyIsUsed,
            }));
        }
    }
    Ok(None)
}

async fn made_before_on(
    conn: &mut AnyConnection,
    company: Uuid,
    new: &NewIssue,
    once: &Once,
) -> StoreResult<Option<MadeOnce>> {
    if let Some(made) = made_for_key_on(conn, company, once).await? {
        return Ok(Some(made));
    }
    if !once.by_title {
        return Ok(None);
    }
    let beside: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, title FROM issues WHERE company_id = ? AND COALESCE(parent_id, '') = ? \
           AND hidden_at IS NULL AND conversation_agent_id IS NULL \
           AND status NOT IN ('done', 'cancelled') AND created_at >= ? \
         ORDER BY created_at, id",
    )
    .bind(company.to_string())
    .bind(new.parent_id.map(|id| id.to_string()).unwrap_or_default())
    .bind(fmt_time(now() - SAME_TITLE))
    .fetch_all(&mut *conn)
    .await?;
    let wanted = plain(&new.title);
    let mut same = Vec::new();
    for (id, title) in beside {
        if plain(&title) == wanted {
            same.push(parse_uuid("id", &id)?);
        }
    }
    let ids = same.iter().copied().collect();
    let readable = readable_issue_ids_on(conn, company, &once.scope, &ids).await?;
    let Some(first) = same.into_iter().find(|id| readable.contains(id)) else {
        return Ok(None);
    };
    let task = Store::get_issue_on(&mut *conn, first).await?;
    Ok(Some(MadeOnce::Before(task, "recent_open_title")))
}

/// Know which task was made for a key, and forget old ones.
async fn save_key_on(
    conn: &mut AnyConnection,
    company: Uuid,
    task: Uuid,
    key: &str,
) -> StoreResult<()> {
    sqlx::query("DELETE FROM task_creation_keys WHERE company_id = ? AND created_at < ?")
        .bind(company.to_string())
        .bind(fmt_time(now() - KEYS_ARE_KEPT))
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO task_creation_keys (company_id, key, issue_id, created_at) \
         VALUES (?, ?, ?, ?) ON CONFLICT (company_id, key) DO NOTHING",
    )
    .bind(company.to_string())
    .bind(key.to_owned())
    .bind(task.to_string())
    .bind(fmt_time(now()))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Save the plan of a task that was just made.
pub(crate) async fn save_plan_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    plan: &NewPlan,
    creator: &IssueCreator,
    stamp: &str,
) -> StoreResult<()> {
    let (document, revision) = (plan.document.to_string(), new_id().to_string());
    let agent = creator.agent_id.map(|id| id.to_string());
    let person = creator.user_id.clone();
    sqlx::query(
        "INSERT INTO documents (id, company_id, title, format, latest_body, latest_revision_id, \
           latest_revision_number, created_by_agent_id, created_by_user_id, updated_by_agent_id, \
           updated_by_user_id, source_trust, created_at, updated_at) \
         VALUES (?, ?, 'Plan', 'markdown', ?, ?, 1, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(document.clone())
    .bind(company.to_string())
    .bind(plan.text.clone())
    .bind(revision.clone())
    .bind(agent.clone())
    .bind(person.clone())
    .bind(agent.clone())
    .bind(person.clone())
    .bind(creator.trust.as_ref().map(|trust| trust.to_string()))
    .bind(stamp.to_owned())
    .bind(stamp.to_owned())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO document_revisions (id, company_id, document_id, revision_number, title, \
           format, body, created_by_agent_id, created_by_user_id, created_by_run_id, created_at) \
         VALUES (?, ?, ?, 1, 'Plan', 'markdown', ?, ?, ?, ?, ?)",
    )
    .bind(revision)
    .bind(company.to_string())
    .bind(document.clone())
    .bind(plan.text.clone())
    .bind(agent)
    .bind(person)
    .bind(creator.run_id.map(|id| id.to_string()))
    .bind(stamp.to_owned())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, created_at, \
           updated_at) VALUES (?, ?, ?, ?, 'plan', ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(task.to_string())
    .bind(document)
    .bind(stamp.to_owned())
    .bind(stamp.to_owned())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Whether the run of this agent works on its task.
async fn is_at_work_on(
    conn: &mut AnyConnection,
    task: Uuid,
    (agent, run): (Uuid, Uuid),
) -> StoreResult<bool> {
    let works: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM issues i JOIN heartbeat_runs r ON r.issue_id = i.id \
         WHERE i.id = ? AND r.id = ? AND r.agent_id = ? AND r.company_id = i.company_id \
           AND r.status = 'running' AND i.assignee_agent_id = r.agent_id \
           AND COALESCE(i.execution_run_id, r.id) = r.id \
           AND COALESCE(i.checkout_run_id, r.id) = r.id",
    )
    .bind(task.to_string())
    .bind(run.to_string())
    .bind(agent.to_string())
    .fetch_one(&mut *conn)
    .await?;
    Ok(works > 0)
}

impl Store {
    /// The task that was made for a key. To be asked before all else, as what
    /// was allowed then can be refused by now.
    pub async fn made_for_key(&self, company: Uuid, once: &Once) -> StoreResult<Option<MadeOnce>> {
        let mut conn = self.pool().acquire().await?;
        made_for_key_on(&mut conn, company, once).await
    }

    /// Have an open task count as the one that was asked for: with this key, and
    /// with the task above it waiting for it (`above`). Whether that is new.
    pub async fn take_as_made(
        &self,
        (company, task): (Uuid, Uuid),
        key: Option<&str>,
        above: Option<Uuid>,
        by: &IssueCreator,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_tree_write(company).await?;
        if let Some(key) = key {
            save_key_on(&mut tx, company, task, key).await?;
        }
        let mut waits = false;
        if let Some(above) = above {
            let known: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM issue_relations WHERE company_id = ? AND type = 'blocks' \
                 AND issue_id = ? AND related_issue_id = ?",
            )
            .bind(company.to_string())
            .bind(task.to_string())
            .bind(above.to_string())
            .fetch_one(&mut *tx)
            .await?;
            if known == 0 {
                let by = (by.agent_id, by.user_id.as_deref());
                let stamp = fmt_time(now());
                refuse_circle_on(&mut tx, company, above, &[task]).await?;
                add_blocker_on(&mut tx, company, (task, above), by, &stamp).await?;
                waits = true;
            }
        }
        tx.commit().await?;
        Ok(waits)
    }

    /// Make a task, unless it was made before.
    pub async fn create_once(
        &self,
        company: Uuid,
        id: Uuid,
        (new, creator): (&NewIssue, &IssueCreator),
        once: &Once,
    ) -> StoreResult<MadeOnce> {
        let mut tx = self.begin_tree_write(company).await?;
        if let Some(before) = made_before_on(&mut tx, company, new, once).await? {
            return Ok(before);
        }
        let trust = creator.trust.as_ref();
        Self::create_issue_in_tx(&mut tx, company, id, new, creator, trust).await?;
        let task = Self::get_issue_on(&mut *tx, id).await?;
        if let Some(key) = &once.key {
            save_key_on(&mut tx, company, id, key).await?;
        }
        tx.commit().await?;
        Ok(MadeOnce::New(task))
    }

    /// Give a task a title. An agent can only do that for the one it works on
    /// (`run`).
    pub async fn give_title(
        &self,
        (company, task): (Uuid, Uuid),
        run: Option<(Uuid, Uuid)>,
        new: &NewTitle,
        by: &IssueCreator,
    ) -> StoreResult<Titling> {
        let mut tx = self.begin_tree_write(company).await?;
        if let Some(run) = run
            && !is_at_work_on(&mut tx, task, run).await?
        {
            return Ok(Titling::NotTheirs);
        }
        let once = run.map(|(_, run)| run.to_string()).zip(new.once.as_ref());
        let only_if_provisional = i64::from(new.only_if_provisional);
        if let Some((run, (key, asked))) = &once {
            let before: Option<(String, String, i64, String, i64, i64)> = sqlx::query_as(
                "SELECT issue_id, asked_sha256, only_if_provisional, title, \
                   title_needs_generation, changed \
                 FROM task_title_keys WHERE run_id = ? AND key = ?",
            )
            .bind(run.clone())
            .bind(key.clone())
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((of, its_asked, its_only, title, needs_title, changed)) = before {
                let is_same = of == task.to_string()
                    && its_asked == *asked
                    && its_only == only_if_provisional;
                return Ok(match is_same {
                    false => Titling::KeyIsUsed,
                    true => Titling::Done(Titled {
                        title,
                        needs_title: needs_title != 0,
                        changed: changed != 0,
                    }),
                });
            }
            let known: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM task_title_keys WHERE run_id = ?")
                    .bind(run.clone())
                    .fetch_one(&mut *tx)
                    .await?;
            if known >= MOST_TITLE_KEYS {
                return Ok(Titling::TooManyKeys);
            }
        }
        let (title, needs_title): (String, i64) =
            sqlx::query_as("SELECT title, title_needs_generation FROM issues WHERE id = ?")
                .bind(task.to_string())
                .fetch_one(&mut *tx)
                .await?;
        let is_provisional = needs_title != 0;
        let stays = !is_provisional && (new.only_if_provisional || title == new.title);
        let titled = Titled {
            title: if stays { title } else { new.title.clone() },
            needs_title: false,
            changed: !stays,
        };
        if titled.changed {
            Self::doubt_if_untrusted_on(&mut tx, task, by).await?;
            sqlx::query(
                "UPDATE issues SET title = ?, title_needs_generation = 0, updated_at = ? \
                 WHERE id = ?",
            )
            .bind(titled.title.clone())
            .bind(fmt_time(now()))
            .bind(task.to_string())
            .execute(&mut *tx)
            .await?;
        }
        if let Some((run, (key, asked))) = once {
            sqlx::query(
                "INSERT INTO task_title_keys (run_id, key, issue_id, asked_sha256, \
                   only_if_provisional, title, title_needs_generation, changed) \
                 VALUES (?, ?, ?, ?, CAST(? AS INTEGER), ?, 0, CAST(? AS INTEGER))",
            )
            .bind(run)
            .bind(key.clone())
            .bind(task.to_string())
            .bind(asked.clone())
            .bind(only_if_provisional)
            .bind(titled.title.clone())
            .bind(i64::from(titled.changed))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(Titling::Done(titled))
    }
}
