//! Talking with an agent about automating a task that a person does by hand
//! (W4-21; TS `services/responsibility-automation-conversations.ts`). Plan:
//! `docs/plans/parity/w4-21-automation-talks.md`.
//!
//! A conversation is a task of the origin `automation_conversation`, with the
//! task that it is about as origin id, and only its person can read it. The
//! agent proposes on a card, and the person accepts or declines that.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::automation::{AUTOMATION_PROPOSAL, AUTOMATION_TALK};
use super::dashboard_talks::{
    Offer, Refusal, bad_payload, newest_on, offer_on, owner_of, reader_of, settle_on, touch_on,
    waiting_card_on,
};
use super::resource_visibility::ReadScope;
use super::routine_offers::{
    Made, NewAutomated, Repeated, automate_on, made_of_on, over_on, task_on,
};
use super::routine_revisions::NewRoutineTrigger;
use super::{
    IssueCreator, NewIssue, Store, StoreError, StoreResult, new_id, opt_text, parse_uuid, text,
};

const TALK: &str = "id, company_id, identifier, title, status, assignee_agent_id, origin_id, \
     personal_to, created_at";

/// What starts a proposed routine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProposedStart {
    Schedule {
        /// How often, as the agent said it.
        cadence: Value,
        cadence_label: String,
        cron_expression: String,
    },
    Webhook {
        /// In words, what is to call and when.
        caller: String,
    },
    /// The agent does it each time it wakes up by itself.
    StandingCheck {
        look_for: String,
        when_found: String,
    },
}

/// A responsibility, as a card names it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Under {
    pub id: String,
    pub title: String,
}

/// What a card proposes, and the words that it is shown in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Automation {
    pub version: u8,
    pub source_issue_id: Uuid,
    pub source_identifier: Option<String>,
    pub source_title: String,
    pub title: String,
    /// What each run does.
    pub instructions: String,
    pub message: Option<String>,
    pub trigger: ProposedStart,
    pub start_label: String,
    pub assignee_agent_id: Uuid,
    pub agent_name: String,
    pub project_id: Option<Uuid>,
    /// Where the task is, and the routine will be.
    pub filed_under: Vec<Under>,
}

impl Automation {
    /// What the routine says that each run does.
    fn description(&self) -> String {
        let instructions = &self.instructions;
        match &self.trigger {
            ProposedStart::Schedule { .. } => instructions.clone(),
            ProposedStart::Webhook { caller } => {
                format!("{instructions}\n\nStarted by a webhook: {caller}")
            }
            ProposedStart::StandingCheck {
                look_for,
                when_found,
            } => format!(
                "{instructions}\n\nWhat to look for: {look_for}\nWhen you find it: {when_found}"
            ),
        }
    }
}

/// A conversation about automating a task.
#[derive(Debug, Clone)]
pub struct Talk {
    pub id: Uuid,
    pub company: Uuid,
    pub identifier: Option<String>,
    pub title: String,
    pub status: String,
    pub agent: Option<Uuid>,
    /// The task that it is about.
    pub task: Uuid,
    /// Whose conversation it is.
    pub person: String,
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

/// Why nothing was begun, proposed or made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Halt {
    Missing,
    /// The task that it is about was cancelled.
    TaskCancelled,
    /// Not everybody in the company can read that task.
    Private,
    /// This routine was made of that task already.
    Automated(String),
    /// The conversation was cancelled.
    Cancelled,
    /// It is with another agent.
    NotYours,
    Settled,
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
        task: parse_uuid("origin_id", &text(row, "origin_id")?)?,
        person: owner_of(text(row, "personal_to")?),
        created_at: text(row, "created_at")?,
    })
}

async fn latest_on(
    conn: &mut AnyConnection,
    (company, person): (Uuid, &str),
    task: Uuid,
) -> StoreResult<Option<Talk>> {
    let sql = format!(
        "SELECT {TALK} FROM issues WHERE company_id = ? AND origin_id = ? \
         AND origin_kind = '{AUTOMATION_TALK}' AND personal_to = ? AND status <> 'cancelled' \
         ORDER BY created_at DESC, id DESC LIMIT 1"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(task.to_string())
        .bind(reader_of(person))
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(talk_from).transpose()
}

async fn talk_on(conn: &mut AnyConnection, issue: Uuid) -> StoreResult<Option<Talk>> {
    let sql = format!(
        "SELECT {TALK} FROM issues WHERE id = ? AND origin_id IS NOT NULL \
         AND origin_kind = '{AUTOMATION_TALK}' AND personal_to IS NOT NULL"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(issue.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(talk_from).transpose()
}

/// The task, while a routine can be made of it.
async fn open_on(
    conn: &mut AnyConnection,
    company: Uuid,
    task: Uuid,
) -> StoreResult<Result<Repeated, Halt>> {
    let Some(found) = task_on(conn, company, task).await? else {
        return Ok(Err(Halt::Missing));
    };
    if found.status == "cancelled" {
        return Ok(Err(Halt::TaskCancelled));
    }
    if found.is_private {
        return Ok(Err(Halt::Private));
    }
    let there = made_of_on(conn, company, task).await?;
    Ok(match there {
        Some(there) => Err(Halt::Automated(there)),
        None => Ok(found),
    })
}

/// The proposal on a card that waits for this person.
async fn waiting_on(
    conn: &mut AnyConnection,
    talk: &Talk,
    card: Uuid,
    person: &str,
) -> StoreResult<Result<Automation, Halt>> {
    let Some(now) = talk_on(conn, talk.id).await? else {
        return Ok(Err(Halt::Missing));
    };
    let found = waiting_card_on(conn, now.company, now.id, (card, AUTOMATION_PROPOSAL)).await?;
    let payload = match found {
        Ok((payload, _)) => payload,
        Err(Refusal::Settled) => return Ok(Err(Halt::Settled)),
        Err(_) => return Ok(Err(Halt::Missing)),
    };
    if now.status == "cancelled" {
        return Ok(Err(Halt::Cancelled));
    }
    let proposal: Automation = serde_json::from_value(payload).map_err(bad_payload)?;
    let is_same = now.task == talk.task && proposal.source_issue_id == talk.task;
    if !is_same || now.person != person {
        return Ok(Err(Halt::Missing));
    }
    Ok(Ok(proposal))
}

impl Store {
    /// The newest conversation of a person about automating a task that was
    /// not cancelled.
    pub async fn latest_automation_talk(
        &self,
        company: Uuid,
        person: &str,
        task: Uuid,
    ) -> StoreResult<Option<Talk>> {
        let mut conn = self.pool().acquire().await?;
        latest_on(&mut conn, (company, person), task).await
    }

    /// The conversation about automating a task that this task is, if it is
    /// one.
    pub async fn automation_talk(&self, issue: Uuid) -> StoreResult<Option<Talk>> {
        let mut conn = self.pool().acquire().await?;
        talk_on(&mut conn, issue).await
    }

    /// The newest proposal in a conversation, and how it stands.
    pub async fn latest_automation_proposal(
        &self,
        talk: &Talk,
    ) -> StoreResult<Option<(Uuid, String)>> {
        let mut conn = self.pool().acquire().await?;
        newest_on(&mut conn, talk.company, talk.id, AUTOMATION_PROPOSAL).await
    }

    /// The last proposals in a conversation, the newest first: what each says,
    /// how it stands, and its result.
    pub async fn automation_proposals(
        &self,
        talk: &Talk,
        most: i64,
    ) -> StoreResult<Vec<(Value, String, Value)>> {
        let (company, id) = (talk.company, talk.id);
        self.last_cards(company, id, AUTOMATION_PROPOSAL, most)
            .await
    }

    /// The responsibilities of a person that a task is under.
    pub async fn duties_with_task(
        &self,
        company: Uuid,
        person: &str,
        task: Uuid,
    ) -> StoreResult<Vec<Under>> {
        let mut conn = self.pool().acquire().await?;
        let over = over_on(&mut conn, company, task, person).await?;
        let under = over.into_iter().map(|one| Under {
            id: one.id,
            title: one.title,
        });
        Ok(under.collect())
    }

    /// The agents that such a conversation may be with, the best one first:
    /// that of the task, then who runs a responsibility that the task is
    /// under, beginning with `from`, then the others by their age. All take
    /// work.
    pub async fn automation_talk_agents(
        &self,
        (company, person): (Uuid, &str),
        (task, agent): (Uuid, Option<Uuid>),
        from: Option<Uuid>,
    ) -> StoreResult<Vec<Uuid>> {
        let working = self.working_agents(company).await?;
        let mut conn = self.pool().acquire().await?;
        let over = over_on(&mut conn, company, task, person).await?;
        let named: Option<Option<String>> = sqlx::query_scalar(
            "SELECT run_by_agent_id FROM responsibilities \
             WHERE id = ? AND company_id = ? AND owner_user_id = ?",
        )
        .bind(from.map(|id| id.to_string()))
        .bind(company.to_string())
        .bind(person.to_owned())
        .fetch_optional(&mut *conn)
        .await?;
        let runs = named
            .flatten()
            .into_iter()
            .chain(over.into_iter().filter_map(|one| one.run_by));
        let mut best: Vec<Uuid> = agent.into_iter().collect();
        for id in runs {
            best.push(parse_uuid("run_by_agent_id", &id)?);
        }
        best.retain(|id| working.contains(id));
        let mut found: Vec<Uuid> = Vec::with_capacity(working.len());
        for id in best.into_iter().chain(working) {
            if !found.contains(&id) {
                found.push(id);
            }
        }
        Ok(found)
    }

    /// Begin a conversation, unless one is open or has a proposal that waits.
    /// Returns it, and whether it is new.
    pub async fn begin_automation_talk(
        &self,
        (company, person): (Uuid, &str),
        task: Uuid,
        new: &NewTalk<'_>,
    ) -> StoreResult<Result<(Talk, bool), Halt>> {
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
        self.lock_dashboard(&mut tx, company, person).await?;
        if let Err(halt) = open_on(&mut tx, company, task).await? {
            return Ok(Err(halt));
        }
        if let Some(talk) = latest_on(&mut tx, (company, person), task).await? {
            let latest = newest_on(&mut tx, company, talk.id, AUTOMATION_PROPOSAL).await?;
            if !talk.is_closed() || latest.is_some_and(|(_, status)| status == "pending") {
                return Ok(Ok((talk, false)));
            }
        }
        Self::create_issue_in_tx(&mut tx, company, id, &issue, &by, None).await?;
        // Each is an origin of its own, as for the conversations about bars.
        sqlx::query(
            "UPDATE issues SET status = 'todo', origin_kind = ?, origin_id = ?, \
             origin_fingerprint = ?, personal_to = ? WHERE id = ?",
        )
        .bind(AUTOMATION_TALK)
        .bind(task.to_string())
        .bind(id.to_string())
        .bind(reader_of(person))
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
    pub async fn propose_automation(
        &self,
        talk: &Talk,
        by: (Uuid, Option<Uuid>),
        proposal: &Automation,
    ) -> StoreResult<Result<(Uuid, Vec<String>), Halt>> {
        let payload = serde_json::to_value(proposal).map_err(bad_payload)?;
        let summary = format!("{} · {}", proposal.title, proposal.start_label);
        let company = talk.company;
        let mut tx = self.begin_tree_write(company).await?;
        let talk = match talk_on(&mut tx, talk.id).await? {
            Some(talk) if talk.task == proposal.source_issue_id => talk,
            _ => return Ok(Err(Halt::Missing)),
        };
        if talk.status == "cancelled" {
            return Ok(Err(Halt::Cancelled));
        }
        if talk.agent != Some(by.0) {
            return Ok(Err(Halt::NotYours));
        }
        if let Err(halt) = open_on(&mut tx, company, talk.task).await? {
            return Ok(Err(halt));
        }
        let offer = Offer {
            company,
            issue: talk.id,
            kind: AUTOMATION_PROPOSAL,
            title: "Proposed automation",
            summary: Some(&summary),
            by,
            payload: &payload,
        };
        let offered = offer_on(&mut tx, &offer).await?;
        tx.commit().await?;
        Ok(Ok(offered))
    }

    /// The person says that a proposal is not right.
    pub async fn decline_automation(
        &self,
        talk: &Talk,
        card: Uuid,
        person: &str,
    ) -> StoreResult<Result<(), Halt>> {
        let mut tx = self.begin_tree_write(talk.company).await?;
        if let Err(halt) = waiting_on(&mut tx, talk, card, person).await? {
            return Ok(Err(halt));
        }
        let result = json!({ "version": 1, "outcome": "declined" });
        if !settle_on(&mut tx, card, "rejected", &result, person).await? {
            return Ok(Err(Halt::Settled));
        }
        touch_on(&mut tx, talk.id).await?;
        tx.commit().await?;
        Ok(Ok(()))
    }

    /// Make the proposed routine with what starts it, under the
    /// responsibilities of the person that the task is under, and settle the
    /// card, all or nothing. `trigger` is what the card proposes, made ready
    /// by the caller, with the address of a webhook.
    pub async fn accept_automation(
        &self,
        talk: &Talk,
        card: Uuid,
        (trigger, address): (&NewRoutineTrigger<'_>, Option<&str>),
        (person, scope, by): (&str, &ReadScope, &IssueCreator),
    ) -> StoreResult<Result<Made, Halt>> {
        let company = talk.company;
        let mut tx = self.begin_tree_write(company).await?;
        self.lock_dashboard(&mut tx, company, person).await?;
        let proposal = match waiting_on(&mut tx, talk, card, person).await? {
            Ok(proposal) => proposal,
            Err(halt) => return Ok(Err(halt)),
        };
        if let Err(halt) = open_on(&mut tx, company, talk.task).await? {
            return Ok(Err(halt));
        }
        let new = NewAutomated {
            title: &proposal.title,
            instructions: &proposal.description(),
            agent: proposal.assignee_agent_id,
            project: proposal.project_id,
            trigger,
        };
        let of = (company, talk.task);
        let made = match automate_on(&mut tx, of, &new, (person, scope, by)).await? {
            Ok(made) => made,
            Err(there) => return Ok(Err(Halt::Automated(there))),
        };
        let label = match &proposal.trigger {
            ProposedStart::Schedule { cadence_label, .. } => Some(cadence_label),
            _ => None,
        };
        let result = json!({
            "version": 1, "outcome": "accepted", "routineId": made.routine,
            "routineTitle": proposal.title, "triggerId": made.trigger.id,
            "cadenceLabel": label, "timezone": trigger.timezone, "webhookUrl": address,
            "signingMode": trigger.signing_mode, "responsibilityIds": made.under(),
        });
        // It was withdrawn meanwhile. Nothing of this is kept then.
        if !settle_on(&mut tx, card, "accepted", &result, person).await? {
            return Ok(Err(Halt::Settled));
        }
        touch_on(&mut tx, talk.id).await?;
        tx.commit().await?;
        Ok(Ok(Made {
            card: Some(card),
            ..made
        }))
    }
}
