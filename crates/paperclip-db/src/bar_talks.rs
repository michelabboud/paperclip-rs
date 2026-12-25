//! The conversation in which an agent and a person agree how one of the
//! person's responsibilities is measured (W4-26; TS
//! `services/responsibility-bars.ts`). Plan:
//! `docs/plans/parity/w4-26-bar-conversations.md`.
//!
//! The conversation is a private task of the person. The agent proposes a bar
//! on a card, and nothing changes until the person accepts it.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::dashboard_talks::{
    Offer, Refusal, bad_payload, newest_on, offer_on, reader_of, settle_on, touch_on,
    waiting_card_on,
};
use super::responsibility_metrics::{
    Bar, Chooser, NewMetric, carrier, end_history, replace_supporting, responsibility_on,
};
use super::{
    IssueCreator, NewIssue, Store, StoreError, StoreResult, new_id, opt_text, parse_uuid, text,
};

/// What kind of card a proposal is.
pub const PROPOSAL: &str = "propose_responsibility_bar";

const CLOSED: &str =
    "This responsibility is no longer proposed or active, so its bar cannot change";

const TALK: &str =
    "id, company_id, identifier, title, status, assignee_agent_id, origin_id, created_at";

/// A bar as a card holds it: what its template does not use is `None`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposedBar {
    pub standard: String,
    pub metric_kind: String,
    pub metric_name: String,
    pub metric_unit: Option<String>,
    pub metric_direction: Option<String>,
    pub metric_target: Option<f64>,
    pub metric_low: Option<f64>,
    pub metric_high: Option<f64>,
}

/// What a card proposes, and the words that it is shown in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Proposal {
    pub version: u8,
    pub responsibility_id: Uuid,
    pub responsibility_title: String,
    pub bar: ProposedBar,
    /// Yes is 1 and no is 0.
    pub metric_current: Option<f64>,
    /// How that was read.
    pub current_evidence: Option<String>,
    pub message: Option<String>,
    pub template_label: String,
    pub target_label: String,
    pub reading_label: Option<String>,
    pub status_rule: String,
    /// How the responsibility stands with this bar and reading.
    pub preview: Option<Value>,
    pub primary_display: Option<String>,
    /// To replace the metrics beside the bar's own. `None` leaves those.
    pub metrics: Option<Vec<NewMetric>>,
}

/// A conversation about a bar.
#[derive(Debug, Clone)]
pub struct Talk {
    pub id: Uuid,
    pub company: Uuid,
    pub identifier: Option<String>,
    pub title: String,
    pub status: String,
    pub agent: Option<Uuid>,
    pub responsibility: Uuid,
    pub created_at: String,
}

impl Talk {
    pub fn is_closed(&self) -> bool {
        matches!(self.status.as_str(), "done" | "cancelled")
    }
}

/// A conversation to begin.
#[derive(Debug)]
pub struct NewTalk<'a> {
    pub agent: Uuid,
    pub title: &'a str,
    pub description: &'a str,
    pub by: &'a IssueCreator,
}

/// What accepting a proposal did.
#[derive(Debug)]
pub struct Applied {
    /// The responsibility.
    pub before: Value,
    pub after: Value,
    /// The metrics set beside the bar's own, when the proposal had any say in
    /// that.
    pub metrics: Option<Vec<NewMetric>>,
    /// The titles of those that the person dropped.
    pub dropped: Vec<String>,
    pub display: Option<String>,
}

fn talk_from(row: &AnyRow) -> StoreResult<Talk> {
    let agent = opt_text(row, "assignee_agent_id")?;
    let agent = agent.map(|id| parse_uuid("assignee_agent_id", &id));
    Ok(Talk {
        id: parse_uuid("id", &text(row, "id")?)?,
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        identifier: opt_text(row, "identifier")?,
        title: text(row, "title")?,
        status: text(row, "status")?,
        agent: agent.transpose()?,
        responsibility: parse_uuid("origin_id", &text(row, "origin_id")?)?,
        created_at: text(row, "created_at")?,
    })
}

async fn latest_on(
    conn: &mut AnyConnection,
    company: Uuid,
    responsibility: Uuid,
) -> StoreResult<Option<Talk>> {
    let sql = format!(
        "SELECT {TALK} FROM issues WHERE company_id = ? AND origin_id = ? \
         AND origin_kind = 'responsibility_bar' AND status <> 'cancelled' \
         ORDER BY created_at DESC, id DESC LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(responsibility.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(talk_from).transpose()
}

async fn talk_on(conn: &mut AnyConnection, issue: Uuid) -> StoreResult<Option<Talk>> {
    let sql = format!(
        "SELECT {TALK} FROM issues WHERE id = ? AND origin_id IS NOT NULL \
         AND origin_kind = 'responsibility_bar'"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(issue.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(talk_from).transpose()
}

/// The responsibility, while its bar can change.
async fn open_on(
    conn: &mut AnyConnection,
    company: Uuid,
    id: Uuid,
) -> StoreResult<Result<Value, Refusal>> {
    let row = match responsibility_on(conn, company, id).await {
        Ok(row) => row,
        Err(StoreError::NotFound(_)) => return Ok(Err(Refusal::Missing)),
        Err(err) => return Err(err),
    };
    Ok(match row["status"].as_str() {
        Some("proposed" | "active") => Ok(row),
        _ => Err(Refusal::Stale(CLOSED.to_owned())),
    })
}

/// Whether a reading of the one is a reading of the other.
fn reads_the_same(has: Option<&Bar>, new: &Bar) -> bool {
    has.is_some_and(|has| {
        has.kind == new.kind
            && has.title.to_lowercase() == new.title.to_lowercase()
            && has.unit == new.unit
    })
}

/// Put a bar on a responsibility. A reading of what it measured until now
/// goes, unless the new one measures the same.
async fn put_bar_on(
    conn: &mut AnyConnection,
    company: Uuid,
    before: &Value,
    proposal: &Proposal,
    chooser: Chooser<'_>,
) -> StoreResult<Value> {
    let bar = &proposal.bar;
    let id = proposal.responsibility_id;
    let mut set = json!({
        "standard": bar.standard,
        "metricKind": bar.metric_kind,
        "metricName": bar.metric_name,
        "metricUnit": bar.metric_unit,
        "metricTarget": bar.metric_target,
        "metricLow": bar.metric_low,
        "metricHigh": bar.metric_high,
    });
    // The column always holds one, and the other templates do not read it.
    if let Some(direction) = &bar.metric_direction {
        set["metricDirection"] = json!(direction);
    }
    let new = Bar::of(&set).ok_or_else(|| {
        StoreError::InvalidData("payload".to_owned(), "a bar without a metric".to_owned())
    })?;
    let is_same = reads_the_same(Bar::of(before).as_ref(), &new);
    if !is_same {
        end_history(conn, &id.to_string()).await?;
    }
    if proposal.metric_current.is_some() || !is_same {
        set["metricCurrent"] = json!(proposal.metric_current);
    }
    let by = chooser.reads(proposal.current_evidence.clone());
    Store::update_responsibility_on(conn, company, id, &set, &by, None).await
}

impl Store {
    /// The newest conversation about a bar that was not cancelled.
    pub async fn latest_bar_talk(
        &self,
        company: Uuid,
        responsibility: Uuid,
    ) -> StoreResult<Option<Talk>> {
        let mut conn = self.pool().acquire().await?;
        latest_on(&mut conn, company, responsibility).await
    }

    /// The conversation about a bar that this task is, if it is one.
    pub async fn bar_talk(&self, issue: Uuid) -> StoreResult<Option<Talk>> {
        let mut conn = self.pool().acquire().await?;
        talk_on(&mut conn, issue).await
    }

    /// The newest proposal in a conversation, and how it stands.
    pub async fn latest_bar_proposal(&self, talk: &Talk) -> StoreResult<Option<(Uuid, String)>> {
        let mut conn = self.pool().acquire().await?;
        newest_on(&mut conn, talk.company, talk.id, PROPOSAL).await
    }

    /// The last proposals in a conversation, the newest first: what each says,
    /// how it stands, and its result.
    pub async fn bar_proposals(
        &self,
        talk: &Talk,
        most: i64,
    ) -> StoreResult<Vec<(Value, String, Value)>> {
        self.last_cards(talk.company, talk.id, PROPOSAL, most).await
    }

    /// Begin a conversation, unless one is open or has a proposal that waits.
    /// Returns it, and whether it is new.
    pub async fn begin_bar_talk(
        &self,
        (company, owner): (Uuid, &str),
        responsibility: Uuid,
        new: &NewTalk<'_>,
    ) -> StoreResult<Result<(Talk, bool), Refusal>> {
        let id = new_id();
        let issue = NewIssue {
            project_id: None,
            goal_id: None,
            parent_id: None,
            title: new.title.to_owned(),
            description: Some(new.description.to_owned()),
            priority: paperclip_domain::IssuePriority::Medium,
            assignee_agent_id: Some(new.agent),
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let by = IssueCreator {
            private: true,
            ..new.by.clone()
        };
        let mut tx = self.begin_tree_write(company).await?;
        self.lock_dashboard(&mut tx, company, owner).await?;
        if let Err(refusal) = open_on(&mut tx, company, responsibility).await? {
            return Ok(Err(refusal));
        }
        if let Some(talk) = latest_on(&mut tx, company, responsibility).await? {
            let latest = newest_on(&mut tx, company, talk.id, PROPOSAL).await?;
            if !talk.is_closed() || latest.is_some_and(|(_, status)| status == "pending") {
                return Ok(Ok((talk, false)));
            }
        }
        Self::create_issue_in_tx(&mut tx, company, id, &issue, &by, None).await?;
        // One before it can be opened again and run beside it, and of the same
        // origin only one task runs, so each is an origin of its own.
        sqlx::query(
            "UPDATE issues SET status = 'todo', origin_kind = 'responsibility_bar', \
             origin_id = ?, origin_fingerprint = ?, personal_to = ? WHERE id = ?",
        )
        .bind(responsibility.to_string())
        .bind(id.to_string())
        .bind(reader_of(owner))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        let talk = talk_on(&mut tx, id).await?;
        let talk = talk.ok_or_else(|| StoreError::NotFound(format!("issue {id}")))?;
        tx.commit().await?;
        Ok(Ok((talk, true)))
    }

    /// Put a proposal in a conversation, in place of one that waits. Returns
    /// the card and those that it replaces.
    pub async fn propose_bar(
        &self,
        talk: &Talk,
        by: (Uuid, Option<Uuid>),
        proposal: &Proposal,
    ) -> StoreResult<Result<(Uuid, Vec<String>), Refusal>> {
        let payload = serde_json::to_value(proposal).map_err(bad_payload)?;
        let company = talk.company;
        let mut tx = self.begin_tree_write(company).await?;
        let talk = match talk_on(&mut tx, talk.id).await? {
            Some(talk) if talk.responsibility == proposal.responsibility_id => talk,
            _ => return Ok(Err(Refusal::Missing)),
        };
        if talk.status == "cancelled" {
            return Ok(Err(Refusal::Cancelled));
        }
        if talk.agent != Some(by.0) {
            return Ok(Err(Refusal::NotYours));
        }
        if let Err(refusal) = open_on(&mut tx, company, talk.responsibility).await? {
            return Ok(Err(refusal));
        }
        let offer = Offer {
            company,
            issue: talk.id,
            kind: PROPOSAL,
            title: "Proposed bar",
            summary: Some(&proposal.bar.standard),
            by,
            payload: &payload,
        };
        let offered = offer_on(&mut tx, &offer).await?;
        tx.commit().await?;
        Ok(Ok(offered))
    }

    /// The person says that a proposal is not right.
    pub async fn decline_bar(
        &self,
        talk: &Talk,
        card: Uuid,
        user: &str,
    ) -> StoreResult<Result<(), Refusal>> {
        let mut tx = self.begin_tree_write(talk.company).await?;
        if let Err(refusal) = waiting_on(&mut tx, talk, card).await? {
            return Ok(Err(refusal));
        }
        let result = json!({ "version": 1, "outcome": "declined" });
        if !settle_on(&mut tx, card, "rejected", &result, user).await? {
            return Ok(Err(Refusal::Settled));
        }
        touch_on(&mut tx, talk.id).await?;
        tx.commit().await?;
        Ok(Ok(()))
    }

    /// Put the proposed bar on its responsibility, with the metrics beside it
    /// that the person keeps, and settle the card, all or nothing. `keep`
    /// names them by their place in the proposal; all when it is `None`.
    pub async fn accept_bar(
        &self,
        talk: &Talk,
        owner: &str,
        card: Uuid,
        keep: Option<&BTreeSet<usize>>,
    ) -> StoreResult<Result<Applied, Refusal>> {
        let (company, id) = (talk.company, talk.responsibility);
        let mut tx = self.begin_tree_write(company).await?;
        self.lock_dashboard(&mut tx, company, owner).await?;
        let (proposal, agent) = match waiting_on(&mut tx, talk, card).await? {
            Ok(waiting) => waiting,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let before = match open_on(&mut tx, company, id).await? {
            Ok(row) => row,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let chooser = agent.map_or(Chooser::User(owner), Chooser::Agent);
        let after = put_bar_on(&mut tx, company, &before, &proposal, chooser).await?;
        let mut dropped = Vec::new();
        let metrics = proposal.metrics.map(|proposed| {
            let is_kept = |at: &usize| keep.is_none_or(|keep| keep.contains(at));
            let (kept, gone): (Vec<_>, Vec<_>) = proposed
                .into_iter()
                .enumerate()
                .partition(|(at, _)| is_kept(at));
            dropped = gone.into_iter().map(|(_, metric)| metric.title).collect();
            kept.into_iter()
                .map(|(_, metric)| metric)
                .collect::<Vec<_>>()
        });
        if let Some(metrics) = &metrics {
            replace_supporting(&mut tx, company, &id.to_string(), metrics, chooser).await?;
        }
        let display = proposal.primary_display;
        if metrics.is_some() || display.is_some() {
            let bar = Bar::of(&after).ok_or_else(|| {
                StoreError::InvalidData("responsibility".to_owned(), "no metric".to_owned())
            })?;
            let (conn, drawn) = (&mut tx, display.as_deref());
            carrier(conn, company, &id.to_string(), &bar, drawn, Some(chooser)).await?;
        }
        let mut result = json!({ "version": 1, "outcome": "accepted", "responsibilityId": id });
        if !dropped.is_empty() {
            result["droppedMetrics"] = json!(dropped);
        }
        // It was withdrawn meanwhile. Nothing of this is kept then.
        if !settle_on(&mut tx, card, "accepted", &result, owner).await? {
            return Ok(Err(Refusal::Settled));
        }
        touch_on(&mut tx, talk.id).await?;
        tx.commit().await?;
        Ok(Ok(Applied {
            before,
            after,
            metrics,
            dropped,
            display,
        }))
    }
}

type Waiting = Result<(Proposal, Option<Uuid>), Refusal>;

/// The proposal on a card that waits for its person, and who made it.
async fn waiting_on(conn: &mut AnyConnection, talk: &Talk, card: Uuid) -> StoreResult<Waiting> {
    let Some(now) = talk_on(conn, talk.id).await? else {
        return Ok(Err(Refusal::Missing));
    };
    let found = waiting_card_on(conn, talk.company, talk.id, (card, PROPOSAL)).await?;
    let (payload, agent) = match found {
        Ok(found) => found,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if now.status == "cancelled" {
        return Ok(Err(Refusal::Cancelled));
    }
    let proposal: Proposal = serde_json::from_value(payload).map_err(bad_payload)?;
    let about = talk.responsibility;
    if now.responsibility != about || proposal.responsibility_id != about {
        return Ok(Err(Refusal::Missing));
    }
    Ok(Ok((proposal, agent)))
}
