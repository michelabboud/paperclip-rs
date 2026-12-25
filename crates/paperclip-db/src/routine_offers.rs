//! Making a routine of a task (W4-29; TS `services/routine-suggestions.ts`).
//! Plan: `docs/plans/parity/w4-29-routine-offers.md`.
//!
//! The agent of a finished task may offer once to repeat it, on a card. A
//! person accepts that, or makes a routine of a task without an offer.

use std::collections::BTreeSet;

use paperclip_domain::IssuePriority;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::dashboard_talks::{
    Offer, Refusal, bad_payload, newest_on, offer_on, settle_on, touch_on, waiting_card_on,
};
use super::resource_visibility::{ReadScope, readable_issue_ids_on};
use super::responsibility_work::{WorkKind, link_on};
use super::routine_changes::{NewRoutine, default_person_on, insert_routine_on};
use super::routine_revisions::{
    NewRoutineTrigger, RoutineTrigger, add_trigger_on, check_places_on,
};
use super::{IssueCreator, Store, StoreResult, int, opt_text, parse_uuid, text};

/// What kind of card an offer is.
pub const OFFER: &str = "suggest_routine";

/// Where such a routine comes from. Its origin is the task.
pub(super) const ORIGIN: &str = "repeated_task";

/// What an offer says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offered {
    pub version: u8,
    pub title: String,
    /// What each run does.
    pub instructions: String,
    pub message: Option<String>,
    /// How often, as the agent said it.
    pub cadence: Value,
    pub cadence_label: String,
    pub cron_expression: String,
    pub assignee_agent_id: Uuid,
    pub project_id: Option<Uuid>,
}

/// A task that may be repeated.
#[derive(Debug, Clone)]
pub struct Repeated {
    pub status: String,
    pub agent: Option<Uuid>,
    pub project: Option<Uuid>,
    pub identifier: Option<String>,
    pub title: String,
    pub description: Option<String>,
    /// Not everybody in the company can read it.
    pub is_private: bool,
    /// Where it and the tasks above it come from.
    pub origins: Vec<String>,
}

/// A routine to make of a task.
#[derive(Debug)]
pub struct NewRepeat<'a> {
    pub title: &'a str,
    pub instructions: &'a str,
    pub agent: Uuid,
    pub project: Option<Uuid>,
    /// How often, in words.
    pub label: &'a str,
    pub cron_expression: &'a str,
    pub timezone: &'a str,
    pub next_run_at: time::OffsetDateTime,
}

/// The offer that a new routine settles.
#[derive(Debug, Clone, Copy)]
pub enum Settles {
    /// This one, which has to wait.
    Card(Uuid),
    /// The one that waits on a finished task, if there is one. Its
    /// instructions are used then.
    Any,
}

/// Why nothing was offered or made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    Missing,
    Cancelled,
    /// The task of the offer was cancelled.
    Closed,
    /// It is another agent's task.
    NotYours,
    Private,
    /// There was an offer before, whatever came of it.
    Offered(String),
    Settled,
    NotDone,
    /// This routine repeats it already.
    Repeats(String),
}

/// A responsibility that a routine is under now.
#[derive(Debug, Clone)]
pub struct Filed {
    pub responsibility: String,
    pub link: String,
    pub is_new: bool,
}

#[derive(Debug)]
pub struct Made {
    pub routine: Uuid,
    pub trigger: RoutineTrigger,
    /// The revision that the trigger made.
    pub revision: Value,
    pub filed: Vec<Filed>,
    /// The offer that it settled.
    pub card: Option<Uuid>,
}

impl Made {
    /// The responsibilities that it is under.
    pub fn under(&self) -> Vec<&str> {
        let filed = self.filed.iter();
        filed.map(|one| one.responsibility.as_str()).collect()
    }
}

/// Whether everybody in the company can read a task.
pub(super) async fn is_open_on(
    conn: &mut AnyConnection,
    company: Uuid,
    issue: Uuid,
) -> StoreResult<bool> {
    let task = task_on(conn, company, issue).await?;
    Ok(task.is_some_and(|task| !task.is_private))
}

pub(super) async fn task_on(
    conn: &mut AnyConnection,
    company: Uuid,
    issue: Uuid,
) -> StoreResult<Option<Repeated>> {
    let row = sqlx::query(
        "SELECT i.status, i.assignee_agent_id, i.project_id, i.identifier, i.title, \
           i.description, i.reads_open_only FROM issues i WHERE i.id = ? AND i.company_id = ?",
    )
    .bind(issue.to_string())
    .bind(company.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    // Those seen already are not followed again, so it ends in a circle too.
    let origins = sqlx::query_scalar(
        "WITH RECURSIVE above (id, parent_id, origin_kind) AS ( \
           SELECT i.id, i.parent_id, i.origin_kind FROM issues i \
             WHERE i.id = ? AND i.company_id = ? \
           UNION SELECT p.id, p.parent_id, p.origin_kind FROM above a \
             JOIN issues p ON p.id = a.parent_id WHERE p.company_id = ?) \
         SELECT DISTINCT origin_kind FROM above WHERE origin_kind IS NOT NULL",
    )
    .bind(issue.to_string())
    .bind(company.to_string())
    .bind(company.to_string())
    .fetch_all(&mut *conn)
    .await?;
    // Whoever reads routines is anybody in the company. What was written with
    // the eyes of nobody in particular was told more than it shows.
    let everybody = ReadScope::User(String::new());
    let ids = BTreeSet::from([issue]);
    let open = readable_issue_ids_on(conn, company, &everybody, &ids).await?;
    let is_open = open.contains(&issue) && int(&row, "reads_open_only")? == 0;
    let named = |column: &str| -> StoreResult<Option<Uuid>> {
        let id = opt_text(&row, column)?;
        id.map(|id| parse_uuid(column, &id)).transpose()
    };
    Ok(Some(Repeated {
        status: text(&row, "status")?,
        agent: named("assignee_agent_id")?,
        project: named("project_id")?,
        identifier: opt_text(&row, "identifier")?,
        title: text(&row, "title")?,
        description: opt_text(&row, "description")?,
        is_private: !is_open,
        origins,
    }))
}

/// A responsibility of a person that a task is under, itself or with its
/// project.
pub(super) struct Over {
    pub id: String,
    pub title: String,
    pub run_by: Option<String>,
}

/// Those that are proposed or active, in their order.
pub(super) async fn over_on(
    conn: &mut AnyConnection,
    company: Uuid,
    issue: Uuid,
    user: &str,
) -> StoreResult<Vec<Over>> {
    let rows = sqlx::query(
        "SELECT r.id, r.title, r.run_by_agent_id FROM responsibilities r \
         WHERE r.company_id = ? AND r.owner_user_id = ? \
         AND r.status IN ('proposed', 'active') AND r.id IN ( \
           SELECT l.responsibility_id FROM responsibility_links l WHERE l.issue_id = ? \
           UNION SELECT l.responsibility_id FROM issues i JOIN responsibility_links l \
             ON l.project_id = i.project_id AND l.company_id = i.company_id WHERE i.id = ?) \
         ORDER BY r.sort_order, r.created_at, r.id",
    )
    .bind(company.to_string())
    .bind(user.to_owned())
    .bind(issue.to_string())
    .bind(issue.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let over = |row: &AnyRow| {
        Ok(Over {
            id: text(row, "id")?,
            title: text(row, "title")?,
            run_by: opt_text(row, "run_by_agent_id")?,
        })
    };
    rows.iter().map(over).collect()
}

/// The routine that was made of a task, unless it is archived.
pub(super) async fn made_of_on(
    conn: &mut AnyConnection,
    company: Uuid,
    issue: Uuid,
) -> StoreResult<Option<String>> {
    let there = sqlx::query_scalar(
        "SELECT id FROM routines WHERE company_id = ? AND origin_kind = ? AND origin_id = ? \
         AND status <> 'archived' LIMIT 1",
    )
    .bind(company.to_string())
    .bind(ORIGIN)
    .bind(issue.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(there)
}

/// A routine to make of a task, and what starts it.
pub(super) struct NewAutomated<'a> {
    pub title: &'a str,
    pub instructions: &'a str,
    pub agent: Uuid,
    pub project: Option<Uuid>,
    pub trigger: &'a NewRoutineTrigger<'a>,
}

/// Make it, under the responsibilities of this person that the task is under.
/// Answers with the routine that the task has already, if there is one. The
/// caller checks the task.
pub(super) async fn automate_on(
    conn: &mut AnyConnection,
    (company, issue): (Uuid, Uuid),
    new: &NewAutomated<'_>,
    (user, scope, by): (&str, &ReadScope, &IssueCreator),
) -> StoreResult<Result<Made, String>> {
    if let Some(there) = made_of_on(conn, company, issue).await? {
        return Ok(Err(there));
    }
    let place = json!({ "projectId": new.project });
    check_places_on(conn, company, scope, &place).await?;
    let routine = NewRoutine {
        company_id: company,
        title: new.title,
        description: Some(new.instructions),
        project_id: new.project,
        goal_id: None,
        parent_issue_id: None,
        assignee_agent_id: Some(new.agent),
        priority: IssuePriority::Medium,
        status: "active",
        folder_id: None,
        concurrency_policy: "coalesce_if_active",
        catch_up_policy: "skip_missed",
        activity_gate_policy: "always",
        activity_gate_scope: "company",
        variables: &[],
        env: None,
    };
    let person = default_person_on(conn, company, None, by).await?;
    let routine = insert_routine_on(conn, &routine, person, by).await?;
    sqlx::query("UPDATE routines SET origin_kind = ?, origin_id = ? WHERE id = ?")
        .bind(ORIGIN)
        .bind(issue.to_string())
        .bind(routine.to_string())
        .execute(&mut *conn)
        .await?;
    let (trigger, revision) = add_trigger_on(conn, company, routine, new.trigger, by).await?;
    let mut filed = Vec::new();
    for over in over_on(conn, company, issue, user).await? {
        let id = parse_uuid("id", &over.id)?;
        let (link, is_new) = link_on(conn, company, id, WorkKind::Routine, routine).await?;
        filed.push(Filed {
            responsibility: over.id,
            link: link["id"].as_str().unwrap_or_default().to_owned(),
            is_new,
        });
    }
    Ok(Ok(Made {
        routine,
        trigger,
        revision,
        filed,
        card: None,
    }))
}

/// The offer on a card that waits for a person.
async fn waiting_on(
    conn: &mut AnyConnection,
    company: Uuid,
    issue: Uuid,
    card: Uuid,
) -> StoreResult<Result<Offered, Refused>> {
    match waiting_card_on(conn, company, issue, (card, OFFER)).await? {
        Ok((payload, _)) => serde_json::from_value(payload).map(Ok).map_err(bad_payload),
        Err(Refusal::Settled) => Ok(Err(Refused::Settled)),
        Err(_) => Ok(Err(Refused::Missing)),
    }
}

/// What stops a task from being repeated by an answer to this offer.
fn stops(task: &Repeated) -> Option<Refused> {
    match task.status.as_str() {
        "cancelled" => Some(Refused::Closed),
        "done" => None,
        _ => Some(Refused::NotDone),
    }
}

impl Store {
    /// A task that may be repeated, as it is now.
    pub async fn task_to_repeat(
        &self,
        company: Uuid,
        issue: Uuid,
    ) -> StoreResult<Option<Repeated>> {
        let mut conn = self.pool().acquire().await?;
        task_on(&mut conn, company, issue).await
    }

    /// Put an offer on a task, once in its life.
    pub async fn offer_routine(
        &self,
        company: Uuid,
        issue: Uuid,
        by: (Uuid, Option<Uuid>),
        offered: &Offered,
    ) -> StoreResult<Result<Uuid, Refused>> {
        let payload = serde_json::to_value(offered).map_err(bad_payload)?;
        let title = format!("Repeat \"{}\"?", offered.title);
        let mut tx = self.begin_tree_write(company).await?;
        let Some(task) = task_on(&mut tx, company, issue).await? else {
            return Ok(Err(Refused::Missing));
        };
        if task.status == "cancelled" {
            return Ok(Err(Refused::Cancelled));
        }
        if task.agent != Some(by.0) {
            return Ok(Err(Refused::NotYours));
        }
        if task.is_private {
            return Ok(Err(Refused::Private));
        }
        if let Some((there, _)) = newest_on(&mut tx, company, issue, OFFER).await? {
            return Ok(Err(Refused::Offered(there.to_string())));
        }
        let offer = Offer {
            company,
            issue,
            kind: OFFER,
            title: &title,
            summary: Some(&offered.cadence_label),
            by,
            payload: &payload,
        };
        let (card, _) = offer_on(&mut tx, &offer).await?;
        tx.commit().await?;
        Ok(Ok(card))
    }

    /// A person does not want it repeated.
    pub async fn decline_routine(
        &self,
        company: Uuid,
        issue: Uuid,
        card: Uuid,
        user: &str,
    ) -> StoreResult<Result<(), Refused>> {
        let mut tx = self.begin_tree_write(company).await?;
        if let Err(refused) = waiting_on(&mut tx, company, issue, card).await? {
            return Ok(Err(refused));
        }
        let task = task_on(&mut tx, company, issue).await?;
        if let Some(refused) = task.as_ref().map_or(Some(Refused::Missing), stops) {
            return Ok(Err(refused));
        }
        let result = json!({ "version": 1, "outcome": "declined" });
        if !settle_on(&mut tx, card, "rejected", &result, user).await? {
            return Ok(Err(Refused::Settled));
        }
        touch_on(&mut tx, issue).await?;
        tx.commit().await?;
        Ok(Ok(()))
    }

    /// Make a routine of a task, with its schedule, under the
    /// responsibilities of this person that the task is under, and settle the
    /// offer, all or nothing.
    pub async fn repeat_task(
        &self,
        company: Uuid,
        issue: Uuid,
        new: &NewRepeat<'_>,
        settles: Settles,
        (user, scope, by): (&str, &ReadScope, &IssueCreator),
    ) -> StoreResult<Result<Made, Refused>> {
        let mut tx = self.begin_tree_write(company).await?;
        self.lock_dashboard(&mut tx, company, user).await?;
        let Some(task) = task_on(&mut tx, company, issue).await? else {
            return Ok(Err(Refused::Missing));
        };
        let (card, offered) = match settles {
            Settles::Card(card) => match waiting_on(&mut tx, company, issue, card).await? {
                Err(refused) => return Ok(Err(refused)),
                Ok(offered) => (Some(card), Some(offered)),
            },
            Settles::Any if task.status == "done" => {
                match newest_on(&mut tx, company, issue, OFFER).await? {
                    Some((card, status)) if status == "pending" => {
                        let offered = waiting_on(&mut tx, company, issue, card).await?.ok();
                        (offered.is_some().then_some(card), offered)
                    }
                    _ => (None, None),
                }
            }
            Settles::Any => (None, None),
        };
        let refused = match settles {
            Settles::Card(_) => stops(&task),
            Settles::Any => (task.status == "cancelled").then_some(Refused::Cancelled),
        };
        if let Some(refused) = refused {
            return Ok(Err(refused));
        }
        if task.is_private {
            return Ok(Err(Refused::Private));
        }
        let instructions = offered.as_ref().map(|offered| &offered.instructions);
        let schedule = NewRoutineTrigger {
            kind: "schedule",
            label: Some(new.label),
            cron_expression: Some(new.cron_expression),
            timezone: Some(new.timezone),
            next_run_at: Some(new.next_run_at),
            ..NewRoutineTrigger::default()
        };
        let automated = NewAutomated {
            title: new.title,
            instructions: instructions.map_or(new.instructions, String::as_str),
            agent: new.agent,
            project: new.project,
            trigger: &schedule,
        };
        let made = automate_on(&mut tx, (company, issue), &automated, (user, scope, by)).await?;
        let made = match made {
            Ok(made) => Made { card, ..made },
            Err(there) => return Ok(Err(Refused::Repeats(there))),
        };
        if let Some(card) = card {
            let under = made.under();
            let result = json!({
                "version": 1, "outcome": "accepted", "routineId": made.routine,
                "routineTitle": new.title, "cadenceLabel": new.label, "timezone": new.timezone,
                "responsibilityIds": under,
            });
            // It was taken back meanwhile. Nothing of this is kept then.
            if !settle_on(&mut tx, card, "accepted", &result, user).await? {
                return Ok(Err(Refused::Settled));
            }
            touch_on(&mut tx, issue).await?;
        }
        tx.commit().await?;
        Ok(Ok(made))
    }
}
