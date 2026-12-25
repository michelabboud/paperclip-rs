//! How much of the work under a person's responsibilities runs by itself, and
//! what an agent found in a standing check (W4-21; TS
//! `routes/responsibility-automation.ts`). Plan:
//! `docs/plans/parity/w4-21-automation.md`.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use paperclip_db::automation::{ActiveDuty, AutomationWork, Start, WorkRoutine};
use paperclip_db::fmt_time;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::standing_checks::{CheckRefused, CheckReport, STANDING_CHECK};
use serde::Deserialize;
use serde_json::{Value, json};
use time::Duration;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::automation_rules::{
    Candidate, LEVELS, MOST_LISTED, RECENT_DAYS, hint, level, rank, reason, share, usual_cadence,
};
use crate::error::ApiError;
use crate::routes_dashboard_talks::wrong;
use crate::routes_privacy::note_change;
use crate::routes_responsibility::{assert_enabled, dashboard_owner};
use crate::routes_responsibility_metrics::words;
use crate::routes_responsibility_work::sent;
use crate::routes_routines::webhook_url;
use crate::services::authorization::require_read_scope;
use crate::services::trust_preset::agent_has_standard_trust;

const MOST_NOTE: usize = 1000;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/responsibilities/automation",
            get(overview),
        )
        .route("/api/routines/{id}/standing-check-results", post(report))
}

/// What the rows are read with.
struct Facts<'a> {
    state: &'a AppState,
    work: &'a AutomationWork,
    /// Who takes work and could talk about a task, the oldest first.
    working: Vec<String>,
    /// Who wakes up by itself.
    waking: HashSet<String>,
    checks: HashMap<String, Value>,
}

/// A trigger in the order in which it tells best how a routine starts.
fn first_start(routine: &WorkRoutine) -> Option<&Start> {
    [STANDING_CHECK, "schedule", "webhook"]
        .into_iter()
        .find_map(|kind| routine.starts.iter().find(|one| one.kind == kind))
}

fn start_kind(routine: &WorkRoutine) -> &'static str {
    match first_start(routine).map(|start| start.kind.as_str()) {
        None => "on_request",
        Some(STANDING_CHECK) => "standing_check",
        Some("webhook") => "webhook",
        Some(_) => "schedule",
    }
}

impl Facts<'_> {
    /// Why a routine does not run.
    fn stalled(&self, routine: &WorkRoutine) -> Option<&'static str> {
        let is_check = !routine.starts.is_empty()
            && routine.starts.iter().all(|one| one.kind == STANDING_CHECK);
        match &routine.agent {
            _ if routine.status == "paused" => Some("paused"),
            Some(agent) if routine.status == "active" => {
                (is_check && !self.waking.contains(agent)).then_some("no_wakeups")
            }
            _ => Some("no_agent"),
        }
    }

    fn start(&self, routine: &WorkRoutine) -> Value {
        let kind = start_kind(routine);
        let Some(start) = first_start(routine) else {
            return json!({ "kind": kind });
        };
        match kind {
            "standing_check" => json!({
                "kind": kind,
                "lastResult": self.checks.get(&routine.id),
            }),
            "webhook" => json!({
                "kind": kind,
                "webhookUrl": start.public_id.as_ref().map(|id| webhook_url(self.state, id)),
                "signingMode": start.signing_mode,
                "lastDeliveryAt": start.called_at,
            }),
            _ => {
                let label = start.label.as_deref().map(str::trim);
                json!({
                    "kind": kind,
                    "cadenceLabel": label.filter(|label| !label.is_empty()),
                    "timezone": start.timezone,
                    "nextRunAt": start.next_run_at,
                })
            }
        }
    }

    fn item(&self, routine: &WorkRoutine) -> Value {
        json!({
            "id": routine.id,
            "title": routine.title,
            "assigneeAgentId": routine.agent,
            "start": self.start(routine),
            "otherStarts": routine.starts.len().saturating_sub(1),
            "lastRunAt": routine.last_run_at,
        })
    }

    /// Who a conversation about this task would be with: its agent, else one
    /// that works under the responsibility, else the oldest.
    fn agent_for(&self, candidate: &Candidate<'_>, under: &[String]) -> Option<String> {
        let takes_work = |id: &&String| self.working.contains(id);
        let talk = self.work.talks.get(&candidate.task.id);
        let own = talk
            .and_then(|talk| talk.agent.as_ref())
            .filter(takes_work)
            .or_else(|| candidate.task.agent.as_ref().filter(takes_work));
        let found = own
            .or_else(|| under.iter().find(takes_work))
            .or_else(|| self.working.first());
        found.cloned()
    }

    fn candidate(&self, candidate: &Candidate<'_>, under: &[String]) -> Value {
        let task = candidate.task;
        let offer = self.work.offers.get(&task.id);
        let offer = offer.filter(|_| candidate.is_offered);
        let hint = candidate.hint.as_ref();
        let named = hint.and_then(|hint| hint.cadence.clone());
        let (cadence, source) = match (offer, named) {
            (Some(offer), _) => (offer.payload["cadence"].clone(), "offer"),
            (None, Some(cadence)) => (json!(cadence), "title"),
            (None, None) => (json!(usual_cadence()), "default"),
        };
        json!({
            "issueId": task.id,
            "identifier": task.identifier,
            "title": task.title,
            "status": task.status,
            "assigneeAgentId": task.agent,
            "assigneeUserId": task.user,
            "completedAt": task.completed_at,
            "updatedAt": task.updated_at,
            "reason": reason(task, candidate.is_offered, hint.is_some()),
            "hint": hint.map(|hint| hint.shown()),
            "pendingOffer": offer.map(|offer| json!({
                "interactionId": offer.card,
                "agentId": offer.agent,
                "title": offer.payload["title"],
                "cadence": offer.payload["cadence"],
                "cadenceLabel": offer.payload["cadenceLabel"],
            })),
            "suggestedCadence": cadence,
            "cadenceSource": source,
            "responsibleAgentId": self.agent_for(candidate, under),
            "conversation": self.work.talks.get(&task.id).map(|talk| json!({
                "issueId": talk.issue,
                "identifier": talk.identifier,
                "agentId": talk.agent,
                "state": match talk.is_waiting {
                    true => "proposal_waiting",
                    false => "discussing",
                },
            })),
        })
    }
}

/// The routines that run and the tasks by hand under a responsibility.
struct Under<'a> {
    duty: &'a ActiveDuty,
    running: Vec<&'a WorkRoutine>,
    stalled: Vec<(&'a WorkRoutine, &'static str)>,
    manual: Vec<Candidate<'a>>,
    /// The agents that work there, each once.
    agents: Vec<String>,
}

fn under<'a>(facts: &'a Facts<'_>, duty: &'a ActiveDuty) -> Under<'a> {
    let routines = facts.work.routines.iter();
    let routines: Vec<&WorkRoutine> = routines.filter(|one| one.duty == duty.id).collect();
    let tasks = || facts.work.tasks.iter().filter(|one| one.duty == duty.id);
    let mut agents: Vec<String> = Vec::new();
    let named = duty.run_by.iter();
    let named = named.chain(routines.iter().filter_map(|one| one.agent.as_ref()));
    for agent in named.chain(tasks().filter_map(|one| one.agent.as_ref())) {
        if !agents.contains(agent) {
            agents.push(agent.clone());
        }
    }
    let (mut running, mut stalled) = (Vec::new(), Vec::new());
    for routine in routines {
        match facts.stalled(routine) {
            None => running.push(routine),
            Some(why) => stalled.push((routine, why)),
        }
    }
    let manual = tasks().filter(|task| task.is_manual).map(|task| Candidate {
        task,
        hint: hint(&task.title),
        // It is shown once the task is done.
        is_offered: task.status == "done" && facts.work.offers.contains_key(&task.id),
    });
    let mut manual: Vec<Candidate<'_>> = manual.collect();
    rank(&mut manual);
    Under {
        duty,
        running,
        stalled,
        manual,
        agents,
    }
}

fn row(facts: &Facts<'_>, one: &Under<'_>) -> Value {
    let (running, manual) = (one.running.len(), one.manual.len());
    let open = one.manual.iter().filter(|one| one.task.status != "done");
    let stalled = one.stalled.iter().map(|(routine, why)| {
        json!({
            "id": routine.id,
            "title": routine.title,
            "status": routine.status,
            "assigneeAgentId": routine.agent,
            "startKind": start_kind(routine),
            "reason": why,
        })
    });
    let shown = one.running.iter().take(MOST_LISTED);
    let first = one.manual.iter().take(MOST_LISTED);
    let ids = one.manual.iter().map(|one| &one.task.id);
    json!({
        "responsibilityId": one.duty.id,
        "areaId": one.duty.area,
        "level": level(running, manual),
        "share": share(running, manual),
        "automationCount": running,
        "manualTaskCount": manual,
        "openManualTaskCount": open.count(),
        "nothingFiled": !one.duty.has_links,
        "automations": shown.map(|routine| facts.item(routine)).collect::<Vec<_>>(),
        "stalledAutomations": stalled.collect::<Vec<_>>(),
        "candidates": first.map(|task| facts.candidate(task, &one.agents)).collect::<Vec<_>>(),
        "candidateTotal": manual,
        "manualTaskIds": ids.collect::<Vec<_>>(),
    })
}

/// What is under several responsibilities, each thing once.
fn total(all: &[&Under<'_>]) -> Value {
    let running = all.iter().flat_map(|one| &one.running);
    let running: HashSet<&str> = running.map(|routine| routine.id.as_str()).collect();
    let manual = all.iter().flat_map(|one| &one.manual);
    let manual: HashSet<&str> = manual.map(|one| one.task.id.as_str()).collect();
    json!({
        "automations": running.len(),
        "manualTasks": manual.len(),
        "share": share(running.len(), manual.len()),
    })
}

/// What of the work under an active responsibility runs by itself, from 0 to
/// 1, as this reader may see it. `None` without any work.
pub(crate) async fn automated_share(
    state: &AppState,
    company: Uuid,
    (owner, duty): (&str, Uuid),
    scope: &ReadScope,
) -> Result<Option<f64>, ApiError> {
    let since = fmt_time(paperclip_domain::now() - Duration::days(RECENT_DAYS));
    let work = state.store.automation_work(company, owner, &since, scope);
    let work = work.await?;
    let waking = state.store.waking_agents(company).await?;
    let facts = Facts {
        state,
        work: &work,
        working: Vec::new(),
        waking: waking.iter().map(Uuid::to_string).collect(),
        checks: HashMap::new(),
    };
    let duty = duty.to_string();
    let Some(duty) = work.duties.iter().find(|one| one.id == duty) else {
        return Ok(None);
    };
    let under = under(&facts, duty);
    Ok(share(under.running.len(), under.manual.len()))
}

async fn overview(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    assert_enabled(&state).await?;
    let company =
        Uuid::parse_str(&company).map_err(|_| ApiError::not_found("company not found"))?;
    actor.require_company(company)?;
    let asked = query.get("ownerUserId").map(String::as_str);
    let owner = dashboard_owner(&state, &actor, company, asked).await?;
    let (store, scope) = (&state.store, require_read_scope(&actor)?);
    let since = fmt_time(paperclip_domain::now() - Duration::days(RECENT_DAYS));
    let work = store.automation_work(company, &owner, &since, &scope);
    let work = work.await?;
    let checks = work.routines.iter();
    let checks = checks.filter(|one| start_kind(one) == "standing_check");
    let checks: Vec<String> = checks.map(|one| one.id.clone()).collect();
    // Who could hold the conversation about a task, as that needs trust.
    let mut working = Vec::new();
    for agent in store.working_agents(company).await? {
        if agent_has_standard_trust(store, company, agent, None).await? {
            working.push(agent.to_string());
        }
    }
    let waking = store.waking_agents(company).await?;
    let facts = Facts {
        state: &state,
        work: &work,
        working,
        waking: waking.iter().map(Uuid::to_string).collect(),
        checks: store.last_checks(company, &checks, &scope).await?,
    };
    let all: Vec<Under<'_>> = work.duties.iter().map(|duty| under(&facts, duty)).collect();
    let mut by_area: BTreeMap<Option<&String>, Vec<&Under<'_>>> = BTreeMap::new();
    for one in &all {
        by_area.entry(one.duty.area.as_ref()).or_default().push(one);
    }
    let areas = by_area.iter().map(|(area, members)| {
        let mut area_total = total(members);
        area_total["areaId"] = json!(area);
        area_total
    });
    let levels: Vec<&str> = all
        .iter()
        .map(|one| level(one.running.len(), one.manual.len()))
        .collect();
    let by_level = LEVELS.map(|level| {
        let count = levels.iter().filter(|one| **one == level).count();
        (level.to_owned(), json!(count))
    });
    let mut totals = total(&all.iter().collect::<Vec<_>>());
    totals["responsibilities"] = json!(all.len());
    totals["byLevel"] = Value::Object(by_level.into_iter().collect());
    Ok(Json(json!({
        "ownerUserId": owner,
        "recentDays": RECENT_DAYS,
        "responsibilities": all.iter().map(|one| row(&facts, one)).collect::<Vec<_>>(),
        "areas": areas.collect::<Vec<_>>(),
        "totals": totals,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReportBody {
    outcome: Outcome,
    note: Option<String>,
    issue_id: Option<Uuid>,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    NothingNeeded,
    Acted,
}

fn refused(why: CheckRefused) -> ApiError {
    match why {
        CheckRefused::Missing => ApiError::not_found("Routine not found"),
        CheckRefused::NotYours => {
            ApiError::forbidden("Only the agent that runs this standing check can report on it")
        }
        CheckRefused::NotACheck => wrong(
            "This routine is not a standing check",
            "standing_check_not_standing_check",
        ),
        CheckRefused::NotActive => ApiError::detailed(
            StatusCode::CONFLICT,
            "This standing check is paused or removed; there is nothing to report",
            "standing_check_not_active",
            json!({}),
        ),
        CheckRefused::NoTask => wrong(
            "issueId is not a task in this organization",
            "standing_check_unknown_issue",
        ),
    }
}

/// The agent of a standing check says what it found.
async fn report(
    State(state): State<AppState>,
    actor: Actor,
    Path(routine): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let Actor::Agent {
        agent_id,
        company_id,
        ..
    } = &actor
    else {
        return Err(refused(CheckRefused::NotYours));
    };
    assert_enabled(&state).await?;
    let routine = Uuid::parse_str(&routine).map_err(|_| refused(CheckRefused::Missing))?;
    let body: ReportBody = sent(body)?;
    let note = body.note.as_deref();
    let note = note
        .map(|note| words("note", note, MOST_NOTE))
        .transpose()?;
    let acted = body.outcome == Outcome::Acted;
    if acted && note.is_none() {
        return Err(ApiError::validation(
            "Say in note what you found and what you did",
        ));
    }
    let found = CheckReport {
        routine,
        agent: *agent_id,
        acted,
        note: note.as_deref(),
        issue: body.issue_id,
    };
    let scope = require_read_scope(&actor)?;
    let kept = state.store.report_check(*company_id, &found, &scope);
    let (run, at) = kept.await?.map_err(refused)?;
    let outcome = if acted { "acted" } else { "nothing_needed" };
    let details = json!({ "runId": run, "outcome": outcome, "issueId": body.issue_id });
    let (action, on) = ("routine.standing_check_reported", ("routine", routine));
    note_change(&state, &actor, *company_id, action, on, &details).await;
    let shown = json!({
        "routineId": routine,
        "runId": run,
        "checkedAt": at,
        "outcome": outcome,
        "note": note,
        "issueId": body.issue_id,
    });
    Ok((StatusCode::CREATED, Json(shown)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_routines::{create_trigger, list_runs};
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::standing_checks;

    const WAKES: &str = r#"{"heartbeat":{"enabled":true,"intervalSec":600}}"#;

    impl World {
        async fn automated(&self, by: &Actor) -> Answer {
            let (state, path) = (State(self.state.clone()), Path(self.company.to_string()));
            overview(state, by.clone(), path, Query(HashMap::new())).await
        }

        async fn found(
            &self,
            by: &Actor,
            routine: Uuid,
            body: Value,
        ) -> Result<(StatusCode, Json<Value>), ApiError> {
            let (state, path) = (State(self.state.clone()), Path(routine.to_string()));
            report(state, by.clone(), path, Json(body)).await
        }

        /// A routine of the agent.
        async fn run_routine(&self, title: &str) -> Uuid {
            let id = self.routine().await;
            self.run(
                "UPDATE routines SET title = ?, status = 'active', assignee_agent_id = ? \
                 WHERE id = ?",
                &[title, &self.writer.to_string(), &id.to_string()],
            )
            .await;
            id
        }

        /// Let the agent do this routine each time it wakes up.
        async fn check_at(&self, routine: Uuid) -> u16 {
            let body = json!({ "kind": "heartbeat", "label": "Each time" });
            let body = Json(serde_json::from_value(body).unwrap());
            let (state, path) = (State(self.state.clone()), Path(routine.to_string()));
            status_of(create_trigger(state, self.ann.clone(), path, body).await)
        }

        async fn put_here(&self, duty: Uuid, kind: &str, id: Uuid) {
            let body = json!({ "items": [{ "kind": kind, "id": id }] });
            let _ = self.put_under(&self.ann, duty, body).await.unwrap();
        }
    }

    #[tokio::test]
    async fn each_responsibility_has_its_level() {
        let w = World::new().await;
        assert_eq!(status_of(w.automated(&w.ann).await), 404);
        w.duties_on().await;
        let pricing = w.duty(&w.ann, "Pricing", "active").await;
        let ops = w.duty(&w.ann, "Ops", "active").await;
        let nothing = w.duty(&w.ann, "Nothing", "active").await;
        w.duty(&w.ann, "Idea", "proposed").await;
        w.duty(&w.ben, "Theirs", "active").await;

        let weekly = w.task("Weekly prices", "done", &w.ann, false).await;
        let fix = w.task("Fix the button", "todo", &w.ann, false).await;
        let old = w.task("Old one", "done", &w.ann, false).await;
        let made = w.task("Run of it", "todo", &w.ann, false).await;
        let below = w.task("Below it", "todo", &w.ann, false).await;
        let gone = w.task("Gone", "cancelled", &w.ann, false).await;
        let secret = w.task("Secret", "todo", &w.ben, true).await;
        w.run(
            "UPDATE issues SET completed_at = '2020-01-01T00:00:00.000Z' WHERE id = ?",
            &[&old.to_string()],
        )
        .await;
        w.run(
            "UPDATE issues SET origin_kind = 'routine_execution' WHERE id = ?",
            &[&made.to_string()],
        )
        .await;
        w.run(
            "UPDATE issues SET parent_id = ? WHERE id = ?",
            &[&made.to_string(), &below.to_string()],
        )
        .await;
        // Filed by hand, as Ann could not file a task that she cannot read.
        for task in [weekly, fix, old, made, below, gone, secret] {
            w.run(
                "INSERT INTO responsibility_links (id, company_id, responsibility_id, issue_id, \
                 created_at) VALUES (?, ?, ?, ?, '2026-01-01T00:00:00.000Z')",
                &[
                    &Uuid::now_v7().to_string(),
                    &w.company.to_string(),
                    &pricing.to_string(),
                    &task.to_string(),
                ],
            )
            .await;
        }
        let runs = w.run_routine("Daily").await;
        let paused = w.run_routine("Audit").await;
        let nobodys = w.run_routine("List").await;
        w.run(
            "UPDATE routines SET status = 'paused' WHERE id = ?",
            &[&paused.to_string()],
        )
        .await;
        w.run(
            "UPDATE routines SET assignee_agent_id = NULL WHERE id = ?",
            &[&nobodys.to_string()],
        )
        .await;
        for routine in [runs, paused, nobodys] {
            w.put_here(pricing, "routine", routine).await;
        }
        w.put_here(ops, "routine", runs).await;

        let shown = w.automated(&w.ann).await.unwrap();
        let rows = shown["responsibilities"].as_array().unwrap();
        let ids: Vec<Uuid> = rows
            .iter()
            .map(|row| id_in(&row["responsibilityId"]))
            .collect();
        assert_eq!(ids, [pricing, ops, nothing]);
        let row = &rows[0];
        assert_eq!(
            [
                &row["level"],
                &row["automationCount"],
                &row["manualTaskCount"]
            ],
            [&json!("some_automated"), &json!(1), &json!(2)]
        );
        assert_eq!(row["openManualTaskCount"], 1);
        assert_eq!(row["manualTaskIds"], json!([weekly, fix]));
        assert_eq!(
            row["automations"][0]["start"],
            json!({ "kind": "on_request" })
        );
        let stalled = row["stalledAutomations"].as_array().unwrap();
        let stalled: Vec<_> = stalled
            .iter()
            .map(|one| (&one["title"], &one["reason"]))
            .collect();
        assert_eq!(
            stalled,
            [
                (&json!("Audit"), &json!("paused")),
                (&json!("List"), &json!("no_agent")),
            ]
        );
        let first = &row["candidates"][0];
        assert_eq!(
            [
                &first["reason"],
                &first["cadenceSource"],
                &first["hint"]["trigger"]
            ],
            [&json!("hint"), &json!("title"), &json!("schedule")]
        );
        assert_eq!(first["suggestedCadence"]["dayOfWeek"], "monday");
        assert_eq!(first["responsibleAgentId"], json!(w.writer));
        assert_eq!(row["candidates"][1]["cadenceSource"], "default");
        assert_eq!(
            [&rows[1]["level"], &rows[1]["share"]],
            [&json!("automated"), &json!(1.0)]
        );
        assert_eq!(
            [
                &rows[2]["level"],
                &rows[2]["share"],
                &rows[2]["nothingFiled"]
            ],
            [&json!("manual"), &Value::Null, &json!(true)]
        );
        // The same routine is under two of them.
        let totals = &shown["totals"];
        assert_eq!(
            [
                &totals["automations"],
                &totals["manualTasks"],
                &totals["responsibilities"]
            ],
            [&json!(1), &json!(2), &json!(3)]
        );
        assert_eq!(totals["byLevel"]["automated"], 1);
        assert_eq!(shown["areas"][0]["areaId"], Value::Null);
        // One of them is made a routine.
        w.run(
            "UPDATE routines SET origin_kind = 'repeated_task', origin_id = ? WHERE id = ?",
            &[&weekly.to_string(), &runs.to_string()],
        )
        .await;
        let shown = w.automated(&w.ann).await.unwrap();
        let row = &shown["responsibilities"][0];
        assert_eq!(row["manualTaskIds"], json!([fix]));
        assert_eq!(row["level"], "mostly_automated");
    }

    #[tokio::test]
    async fn an_offer_and_a_conversation_are_shown() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Garden", "active").await;
        let task = w.task("Water", "done", &w.ann, false).await;
        w.put_here(duty, "task", task).await;
        let talk = w.task("Automate it", "todo", &w.ann, true).await;
        let ann = crate::routes_issues::board_user_id(&w.ann);
        w.run(
            "UPDATE issues SET origin_kind = 'automation_conversation', origin_id = ?, \
             personal_to = ? WHERE id = ?",
            &[&task.to_string(), &ann, &talk.to_string()],
        )
        .await;
        let payload = json!({
            "title": "Water them", "cadence": { "frequency": "daily", "time": "08:00" },
            "cadenceLabel": "Every day at 8 AM",
        });
        w.run(
            "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
             payload, created_at, updated_at) VALUES ('offer', ?, ?, 'suggest_routine', \
             'pending', ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            &[
                &w.company.to_string(),
                &task.to_string(),
                &payload.to_string(),
            ],
        )
        .await;
        let shown = w.automated(&w.ann).await.unwrap();
        let first = &shown["responsibilities"][0]["candidates"][0];
        assert_eq!(
            [&first["reason"], &first["cadenceSource"]],
            [&json!("pending_offer"), &json!("offer")]
        );
        assert_eq!(first["suggestedCadence"]["time"], "08:00");
        assert_eq!(first["pendingOffer"]["interactionId"], "offer");
        assert_eq!(first["conversation"]["issueId"], json!(talk));
        assert_eq!(first["conversation"]["state"], "discussing");
        w.run(
            "UPDATE issue_thread_interactions SET status = 'accepted'",
            &[],
        )
        .await;
        let shown = w.automated(&w.ann).await.unwrap();
        assert_eq!(shown["responsibilities"][0]["manualTaskCount"], 0);
    }

    #[tokio::test]
    async fn a_standing_check_is_done_and_reported() {
        let w = World::new().await;
        let check = w.run_routine("Look at the mail").await;
        assert_eq!(w.check_at(check).await, 422);
        w.duties_on().await;
        assert_eq!(w.check_at(check).await, 200);
        let duty = w.duty(&w.ann, "Mail", "active").await;
        w.put_here(duty, "routine", check).await;
        let reason = async |list: &str, key: &str| {
            let shown = w.automated(&w.ann).await.unwrap();
            shown["responsibilities"][0][list][0][key].clone()
        };
        // Its agent does not wake up by itself yet.
        assert_eq!(reason("stalledAutomations", "reason").await, "no_wakeups");
        w.run("UPDATE agents SET runtime_config = ?", &[WAKES])
            .await;
        let start = reason("automations", "start").await;
        assert_eq!(
            start,
            json!({ "kind": "standing_check", "lastResult": null })
        );

        let task = w.task("Answer", "todo", &w.ann, false).await;
        let agent = w.at_work(task, &w.ann).await;
        let nothing = json!({ "outcome": "nothing_needed" });
        for wrong in [
            json!({ "outcome": "acted" }),
            json!({ "outcome": "acted", "note": " " }),
            json!({ "outcome": "looked" }),
            json!({ "outcome": "nothing_needed", "issueId": Uuid::now_v7() }),
        ] {
            let said = w.found(&agent, check, wrong.clone()).await;
            assert_eq!(status_of(said), 422, "{wrong}");
        }
        assert_eq!(
            status_of(w.found(&w.ann, check, nothing.clone()).await),
            403
        );
        let none = w.found(&agent, Uuid::now_v7(), nothing.clone()).await;
        assert_eq!(status_of(none), 404);
        // It cannot name a task that it cannot read.
        let secret = w.task("Secret", "todo", &w.ben, true).await;
        let body = json!({ "outcome": "acted", "note": "Did it", "issueId": secret });
        assert_eq!(status_of(w.found(&agent, check, body).await), 422);
        let body = json!({ "outcome": "acted", "note": "Did it", "issueId": task });
        let (status, _) = w.found(&agent, check, body).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        let last = reason("automations", "start").await["lastResult"].clone();
        assert_eq!(
            [&last["outcome"], &last["note"], &last["issue"]["id"]],
            [&json!("acted"), &json!("Did it"), &json!(task)]
        );

        let store = &w.state.store;
        let Actor::Agent { run_id, .. } = &agent else {
            unreachable!("an agent is at work");
        };
        let run = store.get_run(run_id.unwrap()).await.unwrap();
        let told = standing_checks::for_run(store, &run)
            .await
            .unwrap()
            .unwrap();
        let part = format!("1. Look at the mail (routine {check})\n");
        assert!(told.contains(&part), "{told}");
        assert!(told.contains("acted (Did it)."), "{told}");
        // Not while it is paused, nor for a routine that is no such check.
        w.run("UPDATE routines SET status = 'paused'", &[]).await;
        assert!(
            standing_checks::for_run(store, &run)
                .await
                .unwrap()
                .is_none()
        );
        let said = w.found(&agent, check, nothing.clone()).await;
        assert_eq!(status_of(said), 409);
        let other = w.run_routine("Other").await;
        assert_eq!(status_of(w.found(&agent, other, nothing).await), 422);
    }

    #[tokio::test]
    async fn what_a_check_says_of_a_private_task_is_for_its_readers() {
        let w = World::new().await;
        w.duties_on().await;
        let routine = w.run_routine("Watch").await;
        assert_eq!(w.check_at(routine).await, 200);
        let secret = w.task("Secret", "todo", &w.ann, true).await;
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &secret.to_string()],
        )
        .await;
        let agent = w.at_work(secret, &w.ann).await;
        let body = json!({ "outcome": "acted", "note": "Pay rise", "issueId": secret });
        let _ = w.found(&agent, routine, body).await.unwrap();
        let store = &w.state.store;
        let kept: String = sqlx::query_scalar("SELECT last_result FROM routine_triggers")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(kept, "Acted");
        let ids = [routine.to_string()];
        for (reader, note, task) in [
            (&w.ann, json!("Pay rise"), json!(secret)),
            (&w.ben, Value::Null, Value::Null),
        ] {
            let scope = require_read_scope(reader).unwrap();
            let last = store.last_checks(w.company, &ids, &scope).await.unwrap();
            let last = &last[&ids[0]];
            assert_eq!(last["outcome"], "acted");
            assert_eq!([&last["note"], &last["issue"]["id"]], [&note, &task]);
            let (state, path) = (State(w.state.clone()), Path(ids[0].clone()));
            let runs = list_runs(state, reader.clone(), path, Query(HashMap::new())).await;
            let Json(runs) = runs.unwrap();
            assert_eq!(runs[0]["status"], "completed");
            assert_eq!(runs[0]["triggerPayload"]["outcome"], "acted");
            assert_eq!(runs[0]["triggerPayload"]["note"], note);
        }
        // Nor does it open up when the task is deleted.
        w.run("UPDATE routine_runs SET linked_issue_id = NULL", &[])
            .await;
        let scope = require_read_scope(&w.ben).unwrap();
        let last = store.last_checks(w.company, &ids, &scope).await.unwrap();
        assert_eq!(last[&ids[0]]["note"], Value::Null);
        let (state, path) = (State(w.state.clone()), Path(ids[0].clone()));
        let runs = list_runs(state, w.ben.clone(), path, Query(HashMap::new())).await;
        assert_eq!(runs.unwrap().0[0]["triggerPayload"]["note"], Value::Null);
    }

    #[tokio::test]
    async fn a_check_that_found_nothing_starts_no_other_routine() {
        let w = World::new().await;
        w.duties_on().await;
        let (check, waits) = (w.run_routine("Watch").await, w.run_routine("Waits").await);
        assert_eq!(w.check_at(check).await, 200);
        w.run(
            "INSERT INTO routine_runs (id, company_id, routine_id, source, status, triggered_at, \
             created_at, updated_at) VALUES ('r', ?, ?, 'schedule', 'completed', ?, ?, ?)",
            &[
                &w.company.to_string(),
                &waits.to_string(),
                &fmt_time(paperclip_domain::now()),
                "2026-01-01T00:00:00.000Z",
                "2026-01-01T00:00:00.000Z",
            ],
        )
        .await;
        let quiet = async || {
            let until = paperclip_domain::now() + Duration::minutes(1);
            let store = &w.state.store;
            let since = store.routine_quiet_since(w.company, waits, until).await;
            since.unwrap().is_some()
        };
        let task = w.task("Look", "todo", &w.ann, false).await;
        let agent = w.at_work(task, &w.ann).await;
        // Nothing but reports from here on.
        w.run(
            "UPDATE routine_runs SET triggered_at = ? WHERE id = 'r'",
            &[&fmt_time(paperclip_domain::now())],
        )
        .await;
        let nothing = json!({ "outcome": "nothing_needed" });
        let _ = w.found(&agent, check, nothing).await.unwrap();
        assert!(quiet().await);
        let acted = json!({ "outcome": "acted", "note": "Sent it" });
        let _ = w.found(&agent, check, acted).await.unwrap();
        assert!(!quiet().await);
    }
}
