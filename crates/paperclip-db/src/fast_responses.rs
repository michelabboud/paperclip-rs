//! Short acknowledgements by a quick model, and what each cost (W4-23; TS
//! `services/fast-responses.ts`). Plan:
//! `docs/plans/parity/w4-23-fast-responses.md`.

use paperclip_domain::{new_id, now};
use serde_json::{Value, json};
use sqlx::any::AnyRow;
use sqlx::{AnyConnection, Row as _};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::budgets::block_on;
use super::decision_model::LAST_DAY;
use super::model_calls::{
    Booking, INTERRUPTED, Kind, Opened, Receipt, Settled, book_on, is_given_on, is_same_on,
    reserve_on, took,
};
use super::resource_visibility::{ReadScope, issue_read_condition};
use super::tree_control::active_pause;
use super::{
    Store, StoreResult, cost_exact_cents, fmt_time, int, opt_text, parse_time, parse_uuid, text,
};

/// So many are closed at a time.
const CHUNK: i64 = 50;
/// What a company chose. The summaries are written with the same.
pub(super) const TABLE: &str = "company_fast_responses";
const KIND: Kind = Kind {
    usage: "fast_response",
    key: "fast-response",
    column: "fast_response_request_id",
};

/// Before the source of a test in the settings.
const TEST: &str = "test:";

#[derive(Debug, Clone)]
pub struct FastSettings {
    pub enabled: bool,
    /// The connection and its grant, both or none.
    pub account: Option<(Uuid, Uuid)>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Also for guests of a channel, who are nobody in the company.
    pub allow_sponsored: bool,
    pub updated_at: String,
}

/// What is to be saved.
#[derive(Debug)]
pub struct NewFastSettings<'a> {
    pub enabled: bool,
    pub account: Option<(Uuid, Uuid)>,
    /// `None` leaves it as it is, for a connection that is not looked at.
    pub provider: Option<Option<&'a str>>,
    pub model: Option<&'a str>,
    pub allow_sponsored: bool,
}

/// A message that is to be acknowledged, or a test.
#[derive(Debug, Clone)]
pub struct FastRequest {
    pub id: Uuid,
    pub company: Uuid,
    pub person: Option<String>,
    pub agent: Option<Uuid>,
    pub issue: Option<Uuid>,
    /// The comment that is acknowledged, else the task itself.
    pub comment: Option<Uuid>,
    /// The run that works on it.
    run: Option<Uuid>,
    pub accepted_at: OffsetDateTime,
    /// After this it is of no use any more.
    pub expires_at: OffsetDateTime,
}

/// A person woke the agent of a task, for the task or for a comment on it.
#[derive(Debug, Clone)]
pub struct FastTurn {
    pub company: Uuid,
    pub issue: Uuid,
    pub comment: Option<Uuid>,
    pub agent: Uuid,
    pub run: Uuid,
    pub person: String,
    pub accepted_at: OffsetDateTime,
}

/// Something that was said, and whether it can be trusted.
#[derive(Debug, Clone)]
pub struct Said {
    pub body: String,
    pub trust: Option<Value>,
}

/// What an acknowledgement can refer to.
#[derive(Debug, Clone)]
pub struct FastContext {
    pub agent: String,
    pub title: Said,
    pub message: Said,
    /// What was said last before, the oldest first.
    pub recent: Vec<Said>,
    pub attachments: Vec<String>,
    /// The agent is not at it yet.
    pub is_queued: bool,
}

/// One that is on its way.
#[derive(Debug, Clone)]
pub struct FastRun {
    pub request: FastRequest,
    pub model: String,
    provider: String,
    started_at: OffsetDateTime,
}

impl Store {
    pub async fn fast_settings(&self, company: Uuid) -> StoreResult<Option<FastSettings>> {
        let row = sqlx::query(
            "SELECT connection_id, grant_id, CAST(enabled AS BIGINT) AS enabled, \
               CAST(allow_sponsored AS BIGINT) AS allow_sponsored, provider, model, updated_at \
             FROM company_fast_responses WHERE company_id = ?",
        )
        .bind(company.to_string())
        .fetch_optional(self.pool())
        .await?;
        let settings = |row: &AnyRow| {
            let id = |column: &str| -> StoreResult<Option<Uuid>> {
                let id = opt_text(row, column)?;
                id.map(|id| parse_uuid(column, &id)).transpose()
            };
            Ok(FastSettings {
                enabled: int(row, "enabled")? != 0,
                account: id("connection_id")?.zip(id("grant_id")?),
                provider: opt_text(row, "provider")?,
                model: opt_text(row, "model")?,
                allow_sponsored: int(row, "allow_sponsored")? != 0,
                updated_at: text(row, "updated_at")?,
            })
        };
        row.as_ref().map(settings).transpose()
    }

    pub async fn save_fast_settings(
        &self,
        company: Uuid,
        new: &NewFastSettings<'_>,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO company_fast_responses (company_id, connection_id, grant_id, enabled, \
               allow_sponsored, provider, model, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id) DO UPDATE SET connection_id = excluded.connection_id, \
               grant_id = excluded.grant_id, enabled = excluded.enabled, \
               allow_sponsored = excluded.allow_sponsored, \
               provider = CASE WHEN ? = 1 THEN excluded.provider \
                 ELSE company_fast_responses.provider END, \
               model = excluded.model, updated_at = excluded.updated_at",
        )
        .bind(company.to_string())
        .bind(new.account.map(|account| account.0.to_string()))
        .bind(new.account.map(|account| account.1.to_string()))
        .bind(i64::from(new.enabled))
        .bind(i64::from(new.allow_sponsored))
        .bind(new.provider.flatten().map(str::to_owned))
        .bind(new.model.map(str::to_owned))
        .bind(fmt_time(now()))
        .bind(i64::from(new.provider.is_some()))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Write a test down, which has so much time.
    pub async fn begin_fast_test(
        &self,
        company: Uuid,
        person: &str,
        within: Duration,
    ) -> StoreResult<FastRequest> {
        let at = now();
        let request = FastRequest {
            id: new_id(),
            company,
            person: Some(person.to_owned()),
            agent: None,
            issue: None,
            comment: None,
            run: None,
            accepted_at: at,
            expires_at: at + within,
        };
        sqlx::query(
            "INSERT INTO fast_response_requests (id, company_id, source_key, \
               responsible_user_id, accepted_at, expires_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(request.id.to_string())
        .bind(company.to_string())
        .bind(format!("{TEST}{}", request.id))
        .bind(person.to_owned())
        .bind(fmt_time(at))
        .bind(fmt_time(request.expires_at))
        .execute(self.pool())
        .await?;
        Ok(request)
    }

    /// Write down that this one can be acknowledged, once for each comment
    /// and once for a task that nobody worked on yet.
    pub async fn begin_fast_turn(
        &self,
        turn: &FastTurn,
        within: Duration,
    ) -> StoreResult<Option<FastRequest>> {
        let request = FastRequest {
            id: new_id(),
            company: turn.company,
            person: Some(turn.person.clone()),
            agent: Some(turn.agent),
            issue: Some(turn.issue),
            comment: turn.comment,
            run: Some(turn.run),
            accepted_at: turn.accepted_at,
            expires_at: turn.accepted_at + within,
        };
        let company = turn.company.to_string();
        let mut tx = self.begin_tree_write(turn.company).await?;
        if !is_current_on(&mut tx, &request).await? {
            return Ok(None);
        }
        // Else it was acknowledged before, or the agent knows it.
        let older: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ? AND issue_id = ? \
               AND agent_id = ? AND id <> ? \
               AND (? = '' OR status IN ('queued', 'running'))",
        )
        .bind(company.clone())
        .bind(turn.issue.to_string())
        .bind(turn.agent.to_string())
        .bind(turn.run.to_string())
        .bind(turn.comment.map_or_else(String::new, |id| id.to_string()))
        .fetch_one(&mut *tx)
        .await?;
        if older > 0 {
            return Ok(None);
        }
        let source = match turn.comment {
            Some(comment) => format!("comment:{comment}"),
            None => format!("issue:{}", turn.issue),
        };
        let written = sqlx::query(
            "INSERT INTO fast_response_requests (id, company_id, source_key, source_comment_id, \
               issue_id, project_id, agent_id, responsible_user_id, accepted_at, expires_at) \
             VALUES (?, ?, ?, ?, ?, (SELECT project_id FROM issues WHERE id = ?), ?, ?, ?, ?) \
             ON CONFLICT (company_id, source_key) DO NOTHING",
        )
        .bind(request.id.to_string())
        .bind(company)
        .bind(source)
        .bind(turn.comment.map(|id| id.to_string()))
        .bind(turn.issue.to_string())
        .bind(turn.issue.to_string())
        .bind(turn.agent.to_string())
        .bind(turn.person.clone())
        .bind(fmt_time(turn.accepted_at))
        .bind(fmt_time(request.expires_at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((written.rows_affected() > 0).then_some(request))
    }

    /// What is said about the task of a request. `None` when it is gone.
    pub async fn fast_context(&self, request: &FastRequest) -> StoreResult<Option<FastContext>> {
        let (Some(issue), Some(agent)) = (request.issue, request.agent) else {
            return Ok(None);
        };
        let company = request.company.to_string();
        let task = sqlx::query(
            "SELECT i.title, i.description, i.source_trust, a.name FROM issues i \
             JOIN agents a ON a.id = ? AND a.company_id = i.company_id \
             WHERE i.id = ? AND i.company_id = ?",
        )
        .bind(agent.to_string())
        .bind(issue.to_string())
        .bind(company.clone())
        .fetch_optional(self.pool())
        .await?;
        let Some(task) = task else {
            return Ok(None);
        };
        let title = said_in(&task, text(&task, "title")?)?;
        let (mut before, mut attachments) = (fmt_time(request.accepted_at), Vec::new());
        let message = if let Some(comment) = request.comment {
            let row = sqlx::query(
                "SELECT body, source_trust, created_at FROM issue_comments \
                 WHERE id = ? AND company_id = ? AND issue_id = ? AND deleted_at IS NULL",
            )
            .bind(comment.to_string())
            .bind(company.clone())
            .bind(issue.to_string())
            .fetch_optional(self.pool())
            .await?;
            let Some(row) = row else {
                return Ok(None);
            };
            before = text(&row, "created_at")?;
            let files = sqlx::query(
                "SELECT s.original_filename, s.content_type FROM issue_attachments x \
                 JOIN assets s ON s.id = x.asset_id AND s.company_id = x.company_id \
                 WHERE x.company_id = ? AND x.issue_comment_id = ? \
                 ORDER BY x.created_at, x.id LIMIT 5",
            )
            .bind(company.clone())
            .bind(comment.to_string())
            .fetch_all(self.pool())
            .await?;
            for file in &files {
                let name = opt_text(file, "original_filename")?;
                let name = name.unwrap_or_else(|| "file".to_owned());
                attachments.push(format!("{name} ({})", text(file, "content_type")?));
            }
            said_in(&row, text(&row, "body")?)?
        } else {
            let described = opt_text(&task, "description")?;
            let described = described.filter(|text| !text.trim().is_empty());
            described.map_or_else(|| Ok(title.clone()), |text| said_in(&task, text))?
        };
        let rows = sqlx::query(
            "SELECT body, source_trust FROM issue_comments \
             WHERE company_id = ? AND issue_id = ? AND deleted_at IS NULL \
               AND origin = 'comment' AND created_at < ? \
             ORDER BY created_at DESC, id DESC LIMIT 2",
        )
        .bind(company.clone())
        .bind(issue.to_string())
        .bind(before)
        .fetch_all(self.pool())
        .await?;
        let said = rows.iter().map(|row| said_in(row, text(row, "body")?));
        let mut recent = said.collect::<StoreResult<Vec<_>>>()?;
        recent.reverse();
        let waits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ? AND agent_id = ? \
               AND (status = 'queued' OR (status = 'running' AND id <> ? AND created_at < ?))",
        )
        .bind(company)
        .bind(agent.to_string())
        .bind(request.run.map(|id| id.to_string()).unwrap_or_default())
        .bind(fmt_time(request.accepted_at))
        .fetch_one(self.pool())
        .await?;
        Ok(Some(FastContext {
            agent: text(&task, "name")?,
            title,
            message,
            recent,
            attachments,
            is_queued: waits > 0,
        }))
    }

    /// Show the text on the task, when it is still of use and the company
    /// still has it so. It is shown before its cost is booked, as it is late
    /// soon.
    pub async fn show_fast(
        &self,
        run: &FastRun,
        opened: &Opened<'_>,
        body: &str,
    ) -> StoreResult<bool> {
        let request = &run.request;
        let (Some(issue), Some(agent)) = (request.issue, request.agent) else {
            return Ok(false);
        };
        let company = request.company.to_string();
        let mut tx = self.begin_tree_write(request.company).await?;
        let at = now();
        if at >= request.expires_at || !may_go_on(&mut tx, request, opened).await? {
            return Ok(false);
        }
        let comment = new_id();
        let shown = sqlx::query(
            "UPDATE fast_response_requests SET comment_id = ?, publication_status = 'published' \
             WHERE id = ? AND company_id = ? AND status = 'running' AND comment_id IS NULL",
        )
        .bind(comment.to_string())
        .bind(request.id.to_string())
        .bind(company.clone())
        .execute(&mut *tx)
        .await?;
        if shown.rows_affected() == 0 {
            return Ok(false);
        }
        // It is as little trusted as what it answers. That somebody checked the
        // question says nothing about the answer.
        let source = request.comment.map(|id| id.to_string()).unwrap_or_default();
        sqlx::query(
            "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, author_type, \
               origin, fast_response_request_id, body, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'agent', 'fast_response', ?, ?, \
               CASE WHEN ? = '' \
                 THEN (SELECT source_trust FROM issues WHERE id = ? AND company_id = ? \
                   AND COALESCE(JSON_EXTRACT(source_trust, '$.disposition'), '') <> 'promoted') \
                 ELSE (SELECT source_trust FROM issue_comments WHERE id = ? AND company_id = ? \
                   AND COALESCE(JSON_EXTRACT(source_trust, '$.disposition'), '') <> 'promoted') \
               END, ?, ?)",
        )
        .bind(comment.to_string())
        .bind(company.clone())
        .bind(issue.to_string())
        .bind(agent.to_string())
        .bind(request.id.to_string())
        .bind(body.to_owned())
        .bind(source.clone())
        .bind(issue.to_string())
        .bind(company.clone())
        .bind(source)
        .bind(company)
        .bind(fmt_time(at))
        .bind(fmt_time(at))
        .execute(&mut *tx)
        .await?;
        let place = (request.company, issue, comment);
        super::board_events::tell_comment_on(&mut tx, place, None).await?;
        let details = json!({ "commentId": comment, "origin": "fast_response" });
        self.log_activity_on(
            &mut tx,
            request.company,
            "system",
            "paperclip-fast-response",
            "issue.comment_added",
            "issue",
            &issue.to_string(),
            None,
            None,
            &details,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Whether an acknowledgement stands on a task, in the name of an agent.
    pub async fn has_fast_response(&self, issue: Uuid) -> StoreResult<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issue_comments \
             WHERE issue_id = ? AND origin = 'fast_response' AND deleted_at IS NULL",
        )
        .bind(issue.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(count > 0)
    }

    /// Nothing is sent for this one.
    pub async fn skip_fast(&self, request: &FastRequest, why: &str) -> StoreResult<()> {
        sqlx::query(
            "UPDATE fast_response_requests SET status = 'skipped', \
               publication_status = 'suppressed', error_code = ?, finished_at = ? \
             WHERE id = ? AND company_id = ? AND status = 'pending'",
        )
        .bind(why.to_owned())
        .bind(fmt_time(now()))
        .bind(request.id.to_string())
        .bind(request.company.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Take one up before it is sent, when nothing changed since its
    /// credential was opened, there is still time and the company may still
    /// spend. `provider` is what the cost is booked for.
    pub async fn admit_fast(
        &self,
        request: &FastRequest,
        settings: &FastSettings,
        opened: &Opened<'_>,
        provider: &str,
    ) -> StoreResult<Option<FastRun>> {
        let company = request.company.to_string();
        let mut tx = self.begin_tree_write(request.company).await?;
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM companies WHERE id = ?")
                .bind(company.clone())
                .fetch_optional(&mut *tx)
                .await?;
        let started_at = now();
        let Some(model) = &settings.model else {
            return Ok(None);
        };
        if status.as_deref() != Some("active")
            || started_at >= request.expires_at
            || !may_go_on(&mut tx, request, opened).await?
        {
            return Ok(None);
        }
        let spent = block_on(&mut tx, request.company, request.agent, started_at).await?;
        if spent.is_some() {
            return Ok(None);
        }
        let taken = sqlx::query(
            "UPDATE fast_response_requests SET status = 'running', started_at = ?, \
               connection_id = ?, grant_id = ?, provider = ?, model = ? \
             WHERE id = ? AND company_id = ? AND status = 'pending'",
        )
        .bind(fmt_time(started_at))
        .bind(opened.account.connection_id.clone())
        .bind(opened.account.grant_id.clone())
        .bind(provider.to_owned())
        .bind(model.clone())
        .bind(request.id.to_string())
        .bind(company)
        .execute(&mut *tx)
        .await?;
        if taken.rows_affected() == 0 {
            return Ok(None);
        }
        let at = fmt_time(started_at);
        reserve_on(&mut tx, KIND, request.company, request.id, &at).await?;
        tx.commit().await?;
        Ok(Some(FastRun {
            request: request.clone(),
            model: model.clone(),
            provider: provider.to_owned(),
            started_at,
        }))
    }

    /// Book how one ended. Only the first end counts, but the cost of one that
    /// was given up is still taken when it comes.
    pub async fn settle_fast(&self, run: &FastRun, end: &Settled<'_>) -> StoreResult<()> {
        let request = &run.request;
        let (company, id) = (request.company.to_string(), request.id.to_string());
        let mut tx = self.begin_tree_write(request.company).await?;
        let current: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT status, error_code, cost_event_id FROM fast_response_requests \
             WHERE id = ? AND company_id = ?",
        )
        .bind(id.clone())
        .bind(company.clone())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, error, event)) = current else {
            return Ok(());
        };
        if !end.counts_after(&status, error.as_deref()) {
            return Ok(());
        }
        let booking = Booking {
            company: request.company,
            call: request.id,
            person: request.person.as_deref(),
            agent: request.agent,
            issue: request.issue,
            maker: &run.provider,
            biller: &run.provider,
            model: &run.model,
            started_at: run.started_at,
        };
        let event = book_on(&mut tx, KIND, &booking, event, end).await?;
        let (receipt, finished) = (end.receipt, now());
        // A text for no task is only shown to who tested it.
        let shown = match (end.is_answered, request.issue) {
            (true, None) => "test",
            _ => "suppressed",
        };
        sqlx::query(
            "UPDATE fast_response_requests SET status = ?, error_code = ?, cost_event_id = ?, \
               provider_request_id = ?, input_tokens = ?, output_tokens = ?, finished_at = ?, \
               duration_ms = ?, \
               publication_status = CASE WHEN comment_id IS NULL THEN ? \
                 ELSE publication_status END \
             WHERE id = ? AND company_id = ?",
        )
        .bind(end.status())
        .bind(end.error.map(str::to_owned))
        .bind(event)
        .bind(receipt.request_id.clone())
        .bind(receipt.input_tokens)
        .bind(receipt.output_tokens)
        .bind(fmt_time(finished))
        .bind(took(request.accepted_at, finished))
        .bind(shown)
        .bind(id)
        .bind(company)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Close what the server forgot when it stopped: what was sent has an
    /// unknown cost, and what was not is too late now.
    pub async fn close_forgotten_fast(&self, older: Duration) -> StoreResult<usize> {
        let (at, before) = (fmt_time(now()), fmt_time(now() - older));
        sqlx::query(
            "UPDATE fast_response_requests SET status = 'skipped', \
               publication_status = 'suppressed', error_code = 'expired', finished_at = ? \
             WHERE status = 'pending' AND expires_at <= ?",
        )
        .bind(at.clone())
        .bind(before.clone())
        .execute(self.pool())
        .await?;
        let rows = sqlx::query(
            "SELECT id, company_id, responsible_user_id, agent_id, issue_id, accepted_at, \
               expires_at, started_at, provider, model FROM fast_response_requests \
             WHERE status = 'running' AND expires_at < ? ORDER BY expires_at, id LIMIT ?",
        )
        .bind(before)
        .bind(CHUNK)
        .fetch_all(self.pool())
        .await?;
        let receipt = Receipt::default();
        let mut closed = 0;
        for row in &rows {
            let end = Settled {
                is_answered: false,
                error: Some(INTERRUPTED),
                is_free: false,
                receipt: &receipt,
            };
            let run = run_from(row)?;
            match self.settle_fast(&run, &end).await {
                Ok(()) => closed += 1,
                // The others are not to wait for this one.
                Err(err) => {
                    tracing::error!(id = %run.request.id, %err, "a fast response is not closed");
                }
            }
        }
        Ok(closed)
    }

    /// What was asked for, the newest first. The task of one is shown to its
    /// readers.
    pub async fn fast_history(
        &self,
        company: Uuid,
        (from, to): (Option<&str>, Option<&str>),
        limit: usize,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "SELECT r.id, r.source_key, r.responsible_user_id, u.name AS user_name, r.agent_id, \
               r.connection_id, c.name AS connection_name, r.provider, r.model, r.status, \
               r.publication_status, r.error_code, r.accepted_at, r.finished_at, r.duration_ms, \
               r.input_tokens, r.output_tokens, i.id AS issue, i.identifier, e.cost_status, \
               e.amount_sub_cents \
             FROM fast_response_requests r \
             LEFT JOIN cost_events e ON e.id = r.cost_event_id AND e.company_id = r.company_id \
             LEFT JOIN \"user\" u ON u.id = r.responsible_user_id \
             LEFT JOIN tool_connections c ON c.id = r.connection_id \
               AND c.company_id = r.company_id \
             LEFT JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id AND {} \
             WHERE r.company_id = ? AND r.accepted_at >= ? AND r.accepted_at <= ? \
             ORDER BY r.accepted_at DESC, r.id DESC LIMIT ?",
            readable.sql
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for value in &readable.binds {
            query = query.bind(value.clone());
        }
        let rows = query
            .bind(company.to_string())
            .bind(from.unwrap_or("").to_owned())
            .bind(to.unwrap_or(LAST_DAY).to_owned())
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(entry_json).collect()
    }
}

/// The text, or nothing when it cannot be read whether to trust it.
fn said_in(row: &AnyRow, body: String) -> StoreResult<Said> {
    let trust = opt_text(row, "source_trust")?;
    let trust = trust.map(|trust| serde_json::from_str(&trust)).transpose();
    Ok(match trust {
        Ok(trust) => Said { body, trust },
        Err(_) => Said {
            body: String::new(),
            trust: None,
        },
    })
}

/// Whether what is acknowledged still waits, and the company still lets this
/// agent and this person use what was opened for it.
async fn may_go_on(
    conn: &mut AnyConnection,
    request: &FastRequest,
    opened: &Opened<'_>,
) -> StoreResult<bool> {
    let (company, connection) = (request.company, &opened.account.connection_id);
    Ok(is_current_on(&mut *conn, request).await?
        && is_same_on(&mut *conn, TABLE, company, opened).await?
        && is_given_on(&mut *conn, company, connection, request.agent).await?)
}

/// Whether what is acknowledged still waits for its agent: the task and the
/// comment are as they were, the run goes on, and the agent said nothing
/// itself. Always so for a test.
async fn is_current_on(conn: &mut AnyConnection, request: &FastRequest) -> StoreResult<bool> {
    let Some(issue) = request.issue else {
        return Ok(true);
    };
    let (Some(agent), Some(run)) = (request.agent, request.run) else {
        return Ok(false);
    };
    let (company, at) = (request.company, fmt_time(request.accepted_at));
    let comment = request.comment.map(|id| id.to_string()).unwrap_or_default();
    let found: Option<String> = sqlx::query_scalar(
        "SELECT i.id FROM issues i \
         JOIN companies c ON c.id = i.company_id \
         JOIN agents a ON a.id = i.assignee_agent_id AND a.company_id = i.company_id \
         JOIN heartbeat_runs r ON r.id = ? AND r.company_id = i.company_id \
           AND r.agent_id = a.id AND r.issue_id = i.id \
         WHERE i.id = ? AND i.company_id = ? AND a.id = ? AND i.hidden_at IS NULL \
           AND i.status NOT IN ('done', 'cancelled') AND c.status = 'active' \
           AND a.status NOT IN ('paused', 'terminated') AND r.status IN ('queued', 'running') \
           AND NOT EXISTS (SELECT 1 FROM issue_comments m \
             WHERE m.company_id = i.company_id AND m.issue_id = i.id \
               AND m.author_agent_id = a.id AND m.origin = 'comment' \
               AND m.deleted_at IS NULL AND m.created_at > ?) \
           AND (? = '' OR EXISTS (SELECT 1 FROM issue_comments s \
             WHERE s.id = ? AND s.company_id = i.company_id AND s.issue_id = i.id \
               AND s.origin = 'comment' AND s.deleted_at IS NULL AND s.updated_at <= ? \
               AND LTRIM(s.body, ' \t\r\n') NOT LIKE '/%'))",
    )
    .bind(run.to_string())
    .bind(issue.to_string())
    .bind(company.to_string())
    .bind(agent.to_string())
    .bind(at.clone())
    .bind(comment.clone())
    .bind(comment)
    .bind(at)
    .fetch_optional(&mut *conn)
    .await?;
    if found.is_none() || active_pause(&mut *conn, company, issue).await?.is_some() {
        return Ok(false);
    }
    let person = request.person.as_deref();
    Store::agent_may_work_for_on(conn, company, agent, person, issue).await
}

fn run_from(row: &AnyRow) -> StoreResult<FastRun> {
    let id = |column: &str| -> StoreResult<Option<Uuid>> {
        let id = opt_text(row, column)?;
        id.map(|id| parse_uuid(column, &id)).transpose()
    };
    let time = |column: &str| parse_time(column, &text(row, column)?);
    Ok(FastRun {
        request: FastRequest {
            id: parse_uuid("id", &text(row, "id")?)?,
            company: parse_uuid("company_id", &text(row, "company_id")?)?,
            person: opt_text(row, "responsible_user_id")?,
            agent: id("agent_id")?,
            issue: id("issue_id")?,
            comment: None,
            run: None,
            accepted_at: time("accepted_at")?,
            expires_at: time("expires_at")?,
        },
        model: text(row, "model")?,
        provider: text(row, "provider")?,
        started_at: time("started_at")?,
    })
}

fn entry_json(row: &AnyRow) -> StoreResult<Value> {
    let is_test = text(row, "source_key")?.starts_with(TEST);
    let cost = opt_text(row, "cost_status")?;
    let amount: Option<i64> = row.try_get("amount_sub_cents")?;
    let cents = amount.filter(|_| cost.as_deref() != Some("unpriced"));
    let number = |column: &str| row.try_get::<Option<i64>, _>(column);
    Ok(json!({
        "id": text(row, "id")?,
        "feature": if is_test { "settings.test" } else { "message" },
        "actorType": "user",
        "responsibleUserId": opt_text(row, "responsible_user_id")?,
        "userName": opt_text(row, "user_name")?,
        "issueId": opt_text(row, "issue")?,
        "issueIdentifier": opt_text(row, "identifier")?,
        "agentId": opt_text(row, "agent_id")?,
        "runId": null,
        "connectionId": opt_text(row, "connection_id")?.unwrap_or_default(),
        "connectionName": opt_text(row, "connection_name")?,
        "provider": opt_text(row, "provider")?.unwrap_or_default(),
        "model": opt_text(row, "model")?.unwrap_or_default(),
        "status": text(row, "status")?,
        "publicationStatus": text(row, "publication_status")?,
        "errorCode": opt_text(row, "error_code")?,
        "startedAt": text(row, "accepted_at")?,
        "finishedAt": opt_text(row, "finished_at")?,
        "durationMs": number("duration_ms")?,
        "inputTokens": number("input_tokens")?,
        "outputTokens": number("output_tokens")?,
        "costCents": cents.map(cost_exact_cents),
        "costStatus": cost,
    }))
}
