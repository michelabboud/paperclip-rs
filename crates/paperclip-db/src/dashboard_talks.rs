//! The conversation in which an agent and a person work on the person's
//! dashboard, and the changes proposed there (W4-22; TS
//! `services/responsibility-dashboard.ts`). Plan:
//! `docs/plans/parity/w4-22-dashboard-versions.md`.
//!
//! The conversation is a private task of the person. The agent proposes on a
//! card, and nothing changes until the person accepts it.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::Duration;
use uuid::Uuid;

use super::responsibility_versions::{
    Cause, Event, NewArea, Version, archive_empty_on, checkpoint_on, save_on, snapshot_on,
};
use super::workspace_repositories::LOCAL_BOARD;
use super::{
    IssueCreator, NewIssue, Store, StoreError, StoreResult, fmt_time, new_id, now, opt_text,
    parse_uuid, text,
};

/// How long the last change is offered to be taken back.
const UNDO: Duration = Duration::hours(24);

/// What kind of card a proposal is.
pub const PROPOSAL: &str = "propose_dashboard_changes";

const TALK: &str = "id, company_id, identifier, title, status, assignee_agent_id, origin_id, \
     origin_fingerprint, created_at";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Get to know the person, then draft a first dashboard.
    Create,
    /// Change the one they have.
    Edit,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Edit => "edit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    AddArea,
    RenameArea,
    RemoveArea,
    AddResponsibility,
    RewordResponsibility,
    MoveResponsibility,
    RemoveResponsibility,
}

/// A responsibility as a card names it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Named {
    pub id: String,
    pub sentence: String,
}

/// One change as the card shows it, in the words of when it was proposed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    pub index: usize,
    pub op: Op,
    pub reason: Option<String>,
    /// The changes that this one needs.
    pub depends_on: Vec<usize>,
    /// The area it is shown under. A new one has only a `group_ref`.
    pub group_area_id: Option<String>,
    pub group_ref: Option<String>,
    pub group_name: String,
    pub name: Option<String>,
    pub from_name: Option<String>,
    pub responsibility_id: Option<String>,
    pub sentence: Option<String>,
    pub from_sentence: Option<String>,
    pub from_area_id: Option<String>,
    pub from_area_name: Option<String>,
    /// What is let go with an area, unless another change keeps it.
    pub letting_go: Vec<Named>,
    /// Areas belong to one person, so this is always 0.
    pub shared_with: u32,
}

/// What a card proposes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Proposal {
    pub version: u8,
    pub owner_user_id: String,
    pub mode: Mode,
    pub message: Option<String>,
    pub changes: Vec<Edit>,
}

/// A conversation about a dashboard.
#[derive(Debug, Clone)]
pub struct Talk {
    pub id: Uuid,
    pub company: Uuid,
    pub identifier: Option<String>,
    pub title: String,
    pub status: String,
    pub agent: Option<Uuid>,
    /// Whose dashboard it is about.
    pub owner: String,
    pub mode: Mode,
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
    pub mode: Mode,
    pub agent: Uuid,
    pub title: &'a str,
    pub description: &'a str,
    /// What the agent asks first.
    pub questions: Option<&'a Value>,
    pub by: &'a IssueCreator,
}

#[derive(Debug, Clone)]
pub struct HeldArea {
    pub id: String,
    pub title: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct HeldDuty {
    pub id: String,
    pub title: String,
    pub standard: Option<String>,
    pub area_id: Option<String>,
    /// `active` or `proposed`.
    pub status: String,
}

impl HeldDuty {
    /// The one sentence that it reads as.
    pub fn sentence(&self) -> &str {
        let standard = self.standard.as_deref().map(str::trim);
        standard
            .filter(|text| !text.is_empty())
            .unwrap_or(&self.title)
    }
}

/// All areas of a person, archived ones too, and what they are responsible
/// for or were proposed.
#[derive(Debug, Clone, Default)]
pub struct Dashboard {
    pub areas: Vec<HeldArea>,
    pub duties: Vec<HeldDuty>,
}

/// Why a proposal was not made or settled. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// There is no such conversation, or no such card in it.
    Missing,
    /// The conversation was cancelled.
    Cancelled,
    /// It is another agent's conversation.
    NotYours,
    /// The card was settled before.
    Settled,
    /// The dashboard changed since, and this no longer fits.
    Stale(String),
}

/// What accepting a proposal did.
#[derive(Debug)]
pub struct Applied {
    pub before: Version,
    pub after: Version,
    pub dropped: Vec<usize>,
    pub events: Vec<Event>,
}

/// The conversations of the local operator are kept under the id that they
/// read by, as those are found that way everywhere.
pub(super) fn reader_of(owner: &str) -> String {
    if owner == Uuid::nil().to_string() {
        return LOCAL_BOARD.to_owned();
    }
    owner.to_owned()
}

pub(super) fn owner_of(reader: String) -> String {
    if reader == LOCAL_BOARD {
        return Uuid::nil().to_string();
    }
    reader
}

fn talk_from(row: &AnyRow) -> StoreResult<Talk> {
    let agent = opt_text(row, "assignee_agent_id")?;
    let agent = agent.map(|id| parse_uuid("assignee_agent_id", &id));
    let mode = opt_text(row, "origin_fingerprint")?;
    Ok(Talk {
        id: parse_uuid("id", &text(row, "id")?)?,
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        identifier: opt_text(row, "identifier")?,
        title: text(row, "title")?,
        status: text(row, "status")?,
        agent: agent.transpose()?,
        owner: owner_of(text(row, "origin_id")?),
        mode: match mode.as_deref() {
            Some("edit") => Mode::Edit,
            _ => Mode::Create,
        },
        created_at: text(row, "created_at")?,
    })
}

async fn latest_on(
    conn: &mut AnyConnection,
    company: Uuid,
    owner: &str,
) -> StoreResult<Option<Talk>> {
    let sql = format!(
        "SELECT {TALK} FROM issues WHERE company_id = ? AND origin_id = ? \
         AND origin_kind = 'responsibility_dashboard' AND status <> 'cancelled' \
         ORDER BY created_at DESC, id DESC LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(reader_of(owner))
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(talk_from).transpose()
}

async fn talk_on(conn: &mut AnyConnection, issue: Uuid) -> StoreResult<Option<Talk>> {
    let sql = format!(
        "SELECT {TALK} FROM issues WHERE id = ? AND origin_id IS NOT NULL \
         AND origin_kind = 'responsibility_dashboard'"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(issue.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(talk_from).transpose()
}

async fn proposal_on(conn: &mut AnyConnection, talk: &Talk) -> StoreResult<Option<(Uuid, String)>> {
    newest_on(conn, talk.company, talk.id, PROPOSAL).await
}

/// The newest card of a kind on a task, and how it stands.
pub(super) async fn newest_on(
    conn: &mut AnyConnection,
    company: Uuid,
    issue: Uuid,
    kind: &str,
) -> StoreResult<Option<(Uuid, String)>> {
    let row = sqlx::query(
        "SELECT id, status FROM issue_thread_interactions \
         WHERE company_id = ? AND issue_id = ? AND kind = ? \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(company.to_string())
    .bind(issue.to_string())
    .bind(kind.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        let id = parse_uuid("id", &text(&row, "id")?)?;
        Ok((id, text(&row, "status")?))
    })
    .transpose()
}

struct Card<'a> {
    talk: Uuid,
    company: Uuid,
    kind: &'a str,
    continuation: &'a str,
    policy: (&'a str, &'a str),
    key: Option<String>,
    run: Option<Uuid>,
    title: Option<&'a str>,
    summary: Option<&'a str>,
    agent: Uuid,
    payload: &'a Value,
}

async fn card_on(conn: &mut AnyConnection, card: &Card<'_>) -> StoreResult<Uuid> {
    let (id, at) = (new_id(), fmt_time(now()));
    let (resolver, provenance) = card.policy;
    sqlx::query(
        "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
         continuation_policy, requested_resolver_policy, effective_resolver_policy, \
         resolver_policy_provenance, effective_resolver_policy_source, idempotency_key, \
         source_run_id, title, summary, created_by_agent_id, payload, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'pending', ?, ?, ?, ?, 'requested', ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(card.company.to_string())
    .bind(card.talk.to_string())
    .bind(card.kind.to_owned())
    .bind(card.continuation.to_owned())
    .bind(resolver.to_owned())
    .bind(resolver.to_owned())
    .bind(provenance.to_owned())
    .bind(card.key.clone())
    .bind(card.run.map(|id| id.to_string()))
    .bind(card.title.map(str::to_owned))
    .bind(card.summary.map(str::to_owned))
    .bind(card.agent.to_string())
    .bind(card.payload.to_string())
    .bind(at.clone())
    .bind(at)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// What an agent proposes to a person on a task.
pub(super) struct Offer<'a> {
    pub company: Uuid,
    pub issue: Uuid,
    pub kind: &'a str,
    pub title: &'a str,
    pub summary: Option<&'a str>,
    pub by: (Uuid, Option<Uuid>),
    pub payload: &'a Value,
}

/// Put a proposal on a task, in place of one that waits. Returns the card and
/// those that it replaces.
pub(super) async fn offer_on(
    conn: &mut AnyConnection,
    offer: &Offer<'_>,
) -> StoreResult<(Uuid, Vec<String>)> {
    let (agent, run) = offer.by;
    let its_run: Option<String> = sqlx::query_scalar(
        "SELECT id FROM heartbeat_runs WHERE id = ? AND company_id = ? AND agent_id = ?",
    )
    .bind(run.map(|id| id.to_string()))
    .bind(offer.company.to_string())
    .bind(agent.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let card = Card {
        talk: offer.issue,
        company: offer.company,
        kind: offer.kind,
        continuation: "none",
        policy: ("human_only", "explicit"),
        key: None,
        run: run.filter(|_| its_run.is_some()),
        title: Some(offer.title),
        summary: offer.summary,
        agent,
        payload: offer.payload,
    };
    let id = card_on(conn, &card).await?;
    let at = fmt_time(now());
    let result = json!({
        "version": 1, "outcome": "replaced", "replacedByInteractionId": id,
    });
    let replaced: Vec<String> = sqlx::query_scalar(
        "UPDATE issue_thread_interactions SET status = 'expired', result = ?, \
         resolved_at = ?, updated_at = ? \
         WHERE company_id = ? AND issue_id = ? AND kind = ? \
           AND status = 'pending' AND id <> ? RETURNING id",
    )
    .bind(result.to_string())
    .bind(at.clone())
    .bind(at)
    .bind(offer.company.to_string())
    .bind(offer.issue.to_string())
    .bind(offer.kind.to_owned())
    .bind(id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    touch_on(conn, offer.issue).await?;
    Ok((id, replaced))
}

/// What a card that waits for its person proposes, and who made it.
pub(super) async fn waiting_card_on(
    conn: &mut AnyConnection,
    company: Uuid,
    issue: Uuid,
    (card, kind): (Uuid, &str),
) -> StoreResult<Result<(Value, Option<Uuid>), Refusal>> {
    let row = sqlx::query(
        "SELECT status, payload, created_by_agent_id FROM issue_thread_interactions \
         WHERE id = ? AND company_id = ? AND issue_id = ? AND kind = ?",
    )
    .bind(card.to_string())
    .bind(company.to_string())
    .bind(issue.to_string())
    .bind(kind.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(Err(Refusal::Missing));
    };
    if text(&row, "status")? != "pending" {
        return Ok(Err(Refusal::Settled));
    }
    let payload: Value = serde_json::from_str(&text(&row, "payload")?).map_err(bad_payload)?;
    let agent = opt_text(&row, "created_by_agent_id")?;
    let agent = agent.map(|id| parse_uuid("created_by_agent_id", &id));
    Ok(Ok((payload, agent.transpose()?)))
}

pub(super) fn bad_payload(err: serde_json::Error) -> StoreError {
    StoreError::InvalidData("payload".to_owned(), err.to_string())
}

pub(super) async fn touch_on(conn: &mut AnyConnection, issue: Uuid) -> StoreResult<()> {
    sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ?")
        .bind(fmt_time(now()))
        .bind(issue.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

impl Store {
    /// The newest conversation about a dashboard that was not cancelled.
    pub async fn latest_dashboard_talk(
        &self,
        company: Uuid,
        owner: &str,
    ) -> StoreResult<Option<Talk>> {
        let mut conn = self.pool().acquire().await?;
        latest_on(&mut conn, company, owner).await
    }

    /// The conversation about a dashboard that this task is, if it is one.
    pub async fn dashboard_talk(&self, issue: Uuid) -> StoreResult<Option<Talk>> {
        let mut conn = self.pool().acquire().await?;
        talk_on(&mut conn, issue).await
    }

    /// The newest proposal in a conversation, and how it stands.
    pub async fn latest_dashboard_proposal(
        &self,
        talk: &Talk,
    ) -> StoreResult<Option<(Uuid, String)>> {
        let mut conn = self.pool().acquire().await?;
        proposal_on(&mut conn, talk).await
    }

    /// The last proposals in a conversation, the newest first: how many
    /// changes, how it stands, and its result.
    pub async fn dashboard_proposals(
        &self,
        talk: &Talk,
        most: i64,
    ) -> StoreResult<Vec<(usize, String, Value)>> {
        let cards = self.last_cards(talk.company, talk.id, PROPOSAL, most);
        let told = cards.await?.into_iter().map(|(payload, status, result)| {
            let changes = payload["changes"].as_array().map_or(0, Vec::len);
            (changes, status, result)
        });
        Ok(told.collect())
    }

    /// The last cards of a kind on a task, the newest first: what each says,
    /// how it stands, and its result.
    pub(super) async fn last_cards(
        &self,
        company: Uuid,
        issue: Uuid,
        kind: &str,
        most: i64,
    ) -> StoreResult<Vec<(Value, String, Value)>> {
        let rows = sqlx::query(
            "SELECT status, payload, result FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id = ? AND kind = ? \
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(company.to_string())
        .bind(issue.to_string())
        .bind(kind.to_owned())
        .bind(most)
        .fetch_all(self.pool())
        .await?;
        let parsed = |text: Option<String>| -> Value {
            text.and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default()
        };
        let told = rows.iter().map(|row| {
            Ok((
                parsed(opt_text(row, "payload")?),
                text(row, "status")?,
                parsed(opt_text(row, "result")?),
            ))
        });
        told.collect()
    }

    /// The newest cards in a conversation that a person answered: what was
    /// asked, and what the answer is. An agent can answer its own card, and
    /// that says nothing about what the person wants.
    pub async fn answered_questions(
        &self,
        issue: Uuid,
        most: i64,
    ) -> StoreResult<Vec<(Value, Value)>> {
        let rows = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT payload, result FROM issue_thread_interactions WHERE issue_id = ? \
             AND kind = 'ask_user_questions' AND status = 'answered' \
               AND resolved_by_user_id IS NOT NULL AND resolved_by_agent_id IS NULL \
             ORDER BY resolved_at DESC, id DESC LIMIT ?",
        )
        .bind(issue.to_string())
        .bind(most)
        .fetch_all(self.pool())
        .await?;
        let parsed = |text: &str| {
            serde_json::from_str::<Value>(text)
                .map_err(|err| StoreError::InvalidData("interaction".to_owned(), err.to_string()))
        };
        let both = |(asked, answer): &(String, Option<String>)| {
            let answer = answer.as_deref().map(parsed).transpose()?;
            Ok((parsed(asked)?, answer.unwrap_or_default()))
        };
        rows.iter().map(both).collect()
    }

    /// What is on a dashboard, and what was proposed for it.
    pub async fn dashboard_now(&self, company: Uuid, owner: &str) -> StoreResult<Dashboard> {
        let rows = sqlx::query(
            "SELECT id, title, status FROM responsibility_areas \
             WHERE company_id = ? AND owner_user_id = ? ORDER BY sort_order, lower(title), id",
        )
        .bind(company.to_string())
        .bind(owner.to_owned())
        .fetch_all(self.pool())
        .await?;
        let area = |row: &AnyRow| {
            Ok(HeldArea {
                id: text(row, "id")?,
                title: text(row, "title")?,
                status: text(row, "status")?,
            })
        };
        let areas = rows.iter().map(area).collect::<StoreResult<_>>()?;
        let rows = sqlx::query(
            "SELECT id, title, standard, area_id, status FROM responsibilities \
             WHERE company_id = ? AND owner_user_id = ? AND status IN ('active', 'proposed') \
             ORDER BY sort_order, created_at, id",
        )
        .bind(company.to_string())
        .bind(owner.to_owned())
        .fetch_all(self.pool())
        .await?;
        let duty = |row: &AnyRow| {
            Ok(HeldDuty {
                id: text(row, "id")?,
                title: text(row, "title")?,
                standard: opt_text(row, "standard")?,
                area_id: opt_text(row, "area_id")?,
                status: text(row, "status")?,
            })
        };
        let duties = rows.iter().map(duty).collect::<StoreResult<_>>()?;
        Ok(Dashboard { areas, duties })
    }

    /// The newest version, as the API shows it, when an agent's change or a
    /// restore made it not long ago, so that it can be taken back.
    pub async fn latest_dashboard_change(
        &self,
        company: Uuid,
        owner: &str,
    ) -> StoreResult<Option<Value>> {
        let newest = self.dashboard_versions_up_to(company, owner, 1).await?;
        let since = fmt_time(now() - UNDO);
        let is_offered = |one: &Value| {
            one["cause"] != "person"
                && one["previousVersionId"].is_string()
                && one["createdAt"].as_str().is_some_and(|at| at >= &*since)
        };
        Ok(newest.into_iter().next().filter(is_offered))
    }

    /// Begin a conversation, unless one is open or has a proposal that waits.
    /// Returns it, and whether it is new.
    pub async fn begin_dashboard_talk(
        &self,
        company: Uuid,
        owner: &str,
        new: &NewTalk<'_>,
    ) -> StoreResult<(Talk, bool)> {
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
        if let Some(talk) = latest_on(&mut tx, company, owner).await? {
            let waits = |found: &(Uuid, String)| found.1 == "pending";
            if !talk.is_closed()
                || proposal_on(&mut tx, &talk)
                    .await?
                    .as_ref()
                    .is_some_and(waits)
            {
                return Ok((talk, false));
            }
        }
        Self::create_issue_in_tx(&mut tx, company, id, &issue, &by, None).await?;
        sqlx::query(
            "UPDATE issues SET status = 'todo', origin_kind = 'responsibility_dashboard', \
             origin_id = ?, origin_fingerprint = ?, personal_to = ? WHERE id = ?",
        )
        .bind(reader_of(owner))
        .bind(new.mode.as_str())
        .bind(reader_of(owner))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        if let Some(questions) = new.questions {
            let card = Card {
                talk: id,
                company,
                kind: "ask_user_questions",
                continuation: "wake_assignee",
                policy: ("anyone", "inherited"),
                key: Some(format!("responsibility-dashboard:{id}:interview")),
                run: None,
                title: None,
                summary: None,
                agent: new.agent,
                payload: questions,
            };
            card_on(&mut tx, &card).await?;
        }
        let talk = talk_on(&mut tx, id).await?;
        let talk = talk.ok_or_else(|| StoreError::NotFound(format!("issue {id}")))?;
        tx.commit().await?;
        Ok((talk, true))
    }

    /// Put a proposal in a conversation, in place of one that waits. Returns
    /// the card and those that it replaces.
    pub async fn propose_dashboard_changes(
        &self,
        issue: Uuid,
        (agent, run): (Uuid, Option<Uuid>),
        proposal: &Proposal,
    ) -> StoreResult<Result<(Uuid, Vec<String>), Refusal>> {
        let payload = serde_json::to_value(proposal).map_err(bad_payload)?;
        let Some(company) = self.dashboard_talk(issue).await?.map(|talk| talk.company) else {
            return Ok(Err(Refusal::Missing));
        };
        let mut tx = self.begin_tree_write(company).await?;
        let talk = match talk_on(&mut tx, issue).await? {
            Some(talk) if talk.owner == proposal.owner_user_id => talk,
            _ => return Ok(Err(Refusal::Missing)),
        };
        if talk.status == "cancelled" {
            return Ok(Err(Refusal::Cancelled));
        }
        if talk.agent != Some(agent) {
            return Ok(Err(Refusal::NotYours));
        }
        let offer = Offer {
            company,
            issue,
            kind: PROPOSAL,
            title: "Proposed dashboard changes",
            summary: proposal.message.as_deref(),
            by: (agent, run),
            payload: &payload,
        };
        let (id, replaced) = offer_on(&mut tx, &offer).await?;
        tx.commit().await?;
        Ok(Ok((id, replaced)))
    }

    /// The person says that a proposal is not right.
    pub async fn decline_dashboard_changes(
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

    /// Do what the person keeps of a proposal, save the dashboard before and
    /// after, and settle the card, all or nothing. `keep` holds every change
    /// that another kept one needs.
    pub async fn accept_dashboard_changes(
        &self,
        talk: &Talk,
        card: Uuid,
        user: &str,
        keep: &BTreeSet<usize>,
    ) -> StoreResult<Result<Applied, Refusal>> {
        let company = talk.company;
        let owner = talk.owner.as_str();
        let mut tx = self.begin_tree_write(company).await?;
        self.lock_dashboard(&mut tx, company, owner).await?;
        let (proposal, agent) = match waiting_on(&mut tx, talk, card).await? {
            Ok(waiting) => waiting,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let named = proposal.changes.iter().flat_map(|change| {
            let going = change.letting_go.iter().map(|one| &one.id);
            going.chain(&change.responsibility_id)
        });
        let named: HashSet<String> = named.cloned().collect();
        let (kept, dropped): (Vec<_>, Vec<_>) = proposal
            .changes
            .into_iter()
            .partition(|change| keep.contains(&change.index));
        let touched = kept
            .iter()
            .flat_map(|change| [&change.group_area_id, &change.from_area_id]);
        let touched: BTreeSet<Uuid> = touched.flatten().filter_map(|id| id.parse().ok()).collect();
        let touched: Vec<Uuid> = touched.into_iter().collect();
        let by_hand = Cause {
            cause: "person",
            user: Some(user),
            ..Cause::default()
        };
        let (before, _) = checkpoint_on(&mut tx, company, owner, &touched, &by_hand).await?;
        let mut work = Work {
            conn: &mut tx,
            company,
            owner,
            agent,
            source: json!({
                "source": "dashboard_conversation", "issueId": talk.id, "interactionId": card,
            }),
            areas: HashMap::new(),
            named,
            events: Vec::new(),
        };
        match work.apply(&kept).await {
            Ok(()) => {}
            Err(Stop::Stale(why)) => return Ok(Err(Refusal::Stale(why))),
            Err(Stop::Store(err)) => return Err(err),
        }
        let events = work.events;
        let after = snapshot_on(&mut tx, company, owner, &touched).await?;
        let cause = Cause {
            cause: "change_set",
            user: Some(user),
            agent,
            restored: None,
            card: Some((talk.id, card)),
        };
        let (after, is_changed) = save_on(&mut tx, company, owner, after, &cause).await?;
        let dropped: Vec<usize> = dropped.iter().map(|change| change.index).collect();
        let result = json!({
            "version": 1,
            "outcome": "accepted",
            "dropped": (!dropped.is_empty()).then_some(&dropped),
            "versionId": after.id,
            "previousVersionId": before.id,
            "summary": if is_changed { after.summary.as_str() } else { "No changes" },
        });
        // It was withdrawn meanwhile. Nothing of this is kept then.
        if !settle_on(&mut tx, card, "accepted", &result, user).await? {
            return Ok(Err(Refusal::Settled));
        }
        touch_on(&mut tx, talk.id).await?;
        tx.commit().await?;
        Ok(Ok(Applied {
            before,
            after,
            dropped,
            events,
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
    if now.owner != talk.owner || proposal.owner_user_id != talk.owner {
        return Ok(Err(Refusal::Missing));
    }
    Ok(Ok((proposal, agent)))
}

/// Whether the card still waited.
pub(super) async fn settle_on(
    conn: &mut AnyConnection,
    card: Uuid,
    status: &str,
    result: &Value,
    user: &str,
) -> StoreResult<bool> {
    let at = fmt_time(now());
    let done = sqlx::query(
        "UPDATE issue_thread_interactions SET status = ?, result = ?, resolved_by_user_id = ?, \
         resolved_at = ?, updated_at = ? WHERE id = ? AND status = 'pending'",
    )
    .bind(status.to_owned())
    .bind(result.to_string())
    .bind(reader_of(user))
    .bind(at.clone())
    .bind(at)
    .bind(card.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

enum Stop {
    Store(StoreError),
    Stale(String),
}

impl From<StoreError> for Stop {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<sqlx::Error> for Stop {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

fn stale<T>(what: String) -> Result<T, Stop> {
    Err(Stop::Stale(format!("{what}. Ask for the proposal again.")))
}

struct AreaNow {
    title: String,
    status: String,
}

/// Does what a proposal says, against the dashboard as it is now.
struct Work<'a> {
    conn: &'a mut AnyConnection,
    company: Uuid,
    owner: &'a str,
    /// Who proposed it.
    agent: Option<Uuid>,
    source: Value,
    /// The new areas, by the name that the proposal gives them.
    areas: HashMap<String, String>,
    /// The responsibilities that the card names, and those it adds.
    named: HashSet<String>,
    events: Vec<Event>,
}

impl Work<'_> {
    /// New and renamed areas first, then what goes in them, then what is let
    /// go, and the areas that go last.
    async fn apply(&mut self, kept: &[Edit]) -> Result<(), Stop> {
        let of = |op: Op| kept.iter().filter(move |change| change.op == op);
        for change in of(Op::AddArea) {
            self.add_area(change).await?;
        }
        for change in of(Op::RenameArea) {
            self.rename_area(change).await?;
        }
        for change in of(Op::AddResponsibility) {
            self.add(change).await?;
        }
        for change in of(Op::RewordResponsibility) {
            self.reword(change).await?;
        }
        for change in of(Op::MoveResponsibility) {
            self.shift(change).await?;
        }
        for change in of(Op::RemoveResponsibility) {
            // One that is gone already needs nothing.
            if let Some(id) = &change.responsibility_id {
                self.let_go(id).await?;
            }
        }
        for change in of(Op::RemoveArea) {
            self.remove_area(change).await?;
        }
        Ok(())
    }

    fn note(
        &mut self,
        action: &'static str,
        on: &'static str,
        id: &str,
        mut details: Value,
    ) -> StoreResult<()> {
        if let (Some(details), Some(source)) = (details.as_object_mut(), self.source.as_object()) {
            details.extend(source.clone());
        }
        self.events.push(Event {
            action,
            on: (on, parse_uuid("id", id)?),
            details,
        });
        Ok(())
    }

    async fn area(&mut self, id: &str) -> StoreResult<Option<AreaNow>> {
        let row = sqlx::query(
            "SELECT title, status FROM responsibility_areas \
             WHERE id = ? AND company_id = ? AND owner_user_id = ? AND status <> 'archived'",
        )
        .bind(id.to_owned())
        .bind(self.company.to_string())
        .bind(self.owner.to_owned())
        .fetch_optional(&mut *self.conn)
        .await?;
        row.map(|row| {
            Ok(AreaNow {
                title: text(&row, "title")?,
                status: text(&row, "status")?,
            })
        })
        .transpose()
    }

    /// An active responsibility of this person.
    async fn duty(&mut self, change: &Edit) -> Result<(String, HeldDuty), Stop> {
        let id = change.responsibility_id.clone().unwrap_or_default();
        let row = sqlx::query(
            "SELECT id, title, standard, area_id, status FROM responsibilities \
             WHERE id = ? AND company_id = ? AND owner_user_id = ? AND status = 'active'",
        )
        .bind(id.clone())
        .bind(self.company.to_string())
        .bind(self.owner.to_owned())
        .fetch_optional(&mut *self.conn)
        .await?;
        let Some(row) = row else {
            let what = change.from_sentence.as_deref().unwrap_or_default();
            return stale(format!("\"{what}\" is no longer on the dashboard"));
        };
        let duty = HeldDuty {
            id: text(&row, "id")?,
            title: text(&row, "title")?,
            standard: opt_text(&row, "standard")?,
            area_id: opt_text(&row, "area_id")?,
            status: text(&row, "status")?,
        };
        Ok((id, duty))
    }

    /// The area that a change goes to. One that was only proposed is active
    /// from then on.
    async fn place(&mut self, change: &Edit) -> Result<String, Stop> {
        let name = &change.group_name;
        let id = match &change.group_ref {
            Some(key) => self.areas.get(key).cloned(),
            None => change.group_area_id.clone(),
        };
        let Some(id) = id else {
            return stale(format!("\"{name}\" is not on the dashboard any more"));
        };
        let Some(area) = self.area(&id).await? else {
            return stale(format!("\"{name}\" was removed since this was proposed"));
        };
        if area.status == "proposed" {
            sqlx::query(
                "UPDATE responsibility_areas SET status = 'active', updated_at = ? WHERE id = ?",
            )
            .bind(fmt_time(now()))
            .bind(id.clone())
            .execute(&mut *self.conn)
            .await?;
            let details = json!({ "title": area.title });
            let on = "responsibility_area";
            self.note("responsibility_area.activated", on, &id, details)?;
        }
        Ok(id)
    }

    async fn add_area(&mut self, change: &Edit) -> Result<(), Stop> {
        let new = NewArea {
            title: change.name.as_deref().unwrap_or_default(),
            description: None,
            sort_order: 0,
            status: "active",
            source: "manual",
            by_agent: self.agent,
        };
        let made =
            Store::create_responsibility_area_on(self.conn, self.company, self.owner, &new).await?;
        let (area, is_new) = made;
        let id = area["id"].as_str().unwrap_or_default().to_owned();
        if is_new {
            let details = json!({ "title": area["title"], "status": "active", "source": "manual" });
            let on = "responsibility_area";
            self.note("responsibility_area.created", on, &id, details)?;
        }
        if let Some(key) = &change.group_ref {
            self.areas.insert(key.clone(), id);
        }
        Ok(())
    }

    async fn rename_area(&mut self, change: &Edit) -> Result<(), Stop> {
        let id = change.group_area_id.clone().unwrap_or_default();
        let title = change.name.clone().unwrap_or_default();
        let Some(area) = self.area(&id).await? else {
            let was = change.from_name.as_deref().unwrap_or_default();
            return stale(format!("\"{was}\" was removed since this was proposed"));
        };
        if change
            .from_name
            .as_ref()
            .is_some_and(|was| *was != area.title)
        {
            let was = change.from_name.as_deref().unwrap_or_default();
            return stale(format!("\"{was}\" was renamed since this was proposed"));
        }
        let other: Option<String> = sqlx::query_scalar(
            "SELECT id FROM responsibility_areas WHERE company_id = ? AND owner_user_id = ? \
             AND status <> 'archived' AND lower(title) = lower(?) AND id <> ? LIMIT 1",
        )
        .bind(self.company.to_string())
        .bind(self.owner.to_owned())
        .bind(title.clone())
        .bind(id.clone())
        .fetch_optional(&mut *self.conn)
        .await?;
        if other.is_some() {
            return stale(format!("Another area is now called \"{title}\""));
        }
        sqlx::query("UPDATE responsibility_areas SET title = ?, updated_at = ? WHERE id = ?")
            .bind(title.clone())
            .bind(fmt_time(now()))
            .bind(id.clone())
            .execute(&mut *self.conn)
            .await?;
        let details = json!({ "fields": ["title"], "fromTitle": area.title, "toTitle": title });
        let on = "responsibility_area";
        self.note("responsibility_area.updated", on, &id, details)?;
        Ok(())
    }

    async fn add(&mut self, change: &Edit) -> Result<(), Stop> {
        let area = self.place(change).await?;
        let new = json!({
            "title": change.sentence, "areaId": area, "status": "active", "source": "manual",
            "proposedByAgentId": self.agent,
        });
        let made =
            Store::create_responsibility_on(self.conn, self.company, self.owner, &new).await?;
        let id = made["id"].as_str().unwrap_or_default().to_owned();
        self.named.insert(id.clone());
        let details = json!({
            "title": made["title"], "ownerUserId": self.owner, "status": "active",
            "source": "manual", "areaId": area,
        });
        self.note("responsibility.created", "responsibility", &id, details)?;
        Ok(())
    }

    /// The sentence that is shown: that of the bar when there is one, else
    /// the title.
    async fn reword(&mut self, change: &Edit) -> Result<(), Stop> {
        let (id, duty) = self.duty(change).await?;
        let was = change.from_sentence.as_deref();
        if let Some(was) = was.filter(|was| *was != duty.sentence()) {
            return stale(format!("\"{was}\" was reworded since this was proposed"));
        }
        let has_bar = duty.standard.is_some_and(|text| !text.trim().is_empty());
        let (field, sql) = match has_bar {
            true => (
                "standard",
                "UPDATE responsibilities SET standard = ?, updated_at = ? WHERE id = ?",
            ),
            false => (
                "title",
                "UPDATE responsibilities SET title = ?, updated_at = ? WHERE id = ?",
            ),
        };
        sqlx::query(sql)
            .bind(change.sentence.clone())
            .bind(fmt_time(now()))
            .bind(id.clone())
            .execute(&mut *self.conn)
            .await?;
        let details = json!({ "fields": [field] });
        self.note("responsibility.updated", "responsibility", &id, details)?;
        Ok(())
    }

    async fn shift(&mut self, change: &Edit) -> Result<(), Stop> {
        let (id, duty) = self.duty(change).await?;
        let area = self.place(change).await?;
        if duty.area_id.as_ref() == Some(&area) {
            return Ok(());
        }
        sqlx::query("UPDATE responsibilities SET area_id = ?, updated_at = ? WHERE id = ?")
            .bind(area.clone())
            .bind(fmt_time(now()))
            .bind(id.clone())
            .execute(&mut *self.conn)
            .await?;
        let details = json!({ "fields": ["areaId"], "fromAreaId": duty.area_id, "toAreaId": area });
        self.note("responsibility.updated", "responsibility", &id, details)?;
        Ok(())
    }

    async fn let_go(&mut self, id: &str) -> StoreResult<()> {
        let gone: Option<String> = sqlx::query_scalar(
            "UPDATE responsibilities SET status = 'let_go', updated_at = ? \
             WHERE id = ? AND company_id = ? AND owner_user_id = ? AND status = 'active' \
             RETURNING id",
        )
        .bind(fmt_time(now()))
        .bind(id.to_owned())
        .bind(self.company.to_string())
        .bind(self.owner.to_owned())
        .fetch_optional(&mut *self.conn)
        .await?;
        if gone.is_some() {
            let details =
                json!({ "fields": ["status"], "fromStatus": "active", "toStatus": "let_go" });
            self.note("responsibility.updated", "responsibility", id, details)?;
        }
        Ok(())
    }

    async fn remove_area(&mut self, change: &Edit) -> Result<(), Stop> {
        let id = change.group_area_id.clone().unwrap_or_default();
        if self.area(&id).await?.is_none() {
            return Ok(());
        }
        let left: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM responsibilities WHERE area_id = ? AND company_id = ? \
             AND owner_user_id = ? AND status = 'active' ORDER BY id",
        )
        .bind(id.clone())
        .bind(self.company.to_string())
        .bind(self.owner.to_owned())
        .fetch_all(&mut *self.conn)
        .await?;
        if left.iter().any(|duty| !self.named.contains(duty)) {
            let name = &change.group_name;
            return stale(format!(
                "\"{name}\" holds more now than when this was proposed"
            ));
        }
        for duty in &left {
            self.let_go(duty).await?;
        }
        if let Some(title) = archive_empty_on(self.conn, self.company, self.owner, &id).await? {
            let details = json!({ "fields": ["status"], "toStatus": "archived", "title": title });
            let on = "responsibility_area";
            self.note("responsibility_area.updated", on, &id, details)?;
        }
        Ok(())
    }
}
