//! Making a routine of a task: the offer of its agent, and a person who does
//! it unasked (W4-29; TS `routes/routine-suggestions.ts`). Plan:
//! `docs/plans/parity/w4-29-routine-offers.md`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use paperclip_db::routine_offers::{Made, NewRepeat, OFFER, Offered, Refused, Repeated, Settles};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Issue, IssueStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_dashboard_talks::{is_board, wrong};
use crate::routes_issues::load_issue_by_ref;
use crate::routes_mcp4::interaction_shown;
use crate::routes_privacy::note_change;
use crate::routes_responsibility_metrics::words;
use crate::routes_responsibility_work::sent;
use crate::routes_routines::{
    check_assignee, checked_zone, log_revision, log_routine, log_trigger, named_missing,
};
use crate::services::authorization::{issue_creator, require_read_scope};
use crate::services::routines::next_fire_after;

type Answer = Result<Json<Value>, ApiError>;
type Created = Result<(StatusCode, Json<Value>), ApiError>;

pub(crate) const MOST_INSTRUCTIONS: usize = 10_000;
pub(crate) const MOST_MESSAGE: usize = 500;
/// Every month has this day.
const LAST_DAY: u8 = 28;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/issues/{id}/routine-suggestions", post(offer))
        .route(
            "/api/issues/{id}/routine-suggestions/{interactionId}/accept",
            post(accept),
        )
        .route(
            "/api/issues/{id}/routine-suggestions/{interactionId}/decline",
            post(decline),
        )
        .route("/api/issues/{id}/repeat-as-routine", post(repeat))
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Frequency {
    Daily,
    Weekdays,
    Weekly,
    Monthly,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Weekday {
    Sunday,
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
}

impl Weekday {
    /// Its number in a schedule, and its name.
    fn told(self) -> (u8, &'static str) {
        match self {
            Self::Sunday => (0, "Sunday"),
            Self::Monday => (1, "Monday"),
            Self::Tuesday => (2, "Tuesday"),
            Self::Wednesday => (3, "Wednesday"),
            Self::Thursday => (4, "Thursday"),
            Self::Friday => (5, "Friday"),
            Self::Saturday => (6, "Saturday"),
        }
    }
}

/// How often, and when on the clock of the person.
#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Cadence {
    pub(crate) frequency: Frequency,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) day_of_week: Option<Weekday>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) day_of_month: Option<u8>,
    /// `HH:MM`, from 00:00 to 23:59.
    pub(crate) time: String,
}

/// A cadence as it is kept, with the schedule and the words for it.
pub(crate) struct Rhythm {
    pub(crate) cadence: Value,
    pub(crate) cron: String,
    pub(crate) label: String,
}

fn clock_of(time: &str) -> Option<(u8, u8)> {
    let (hour, minute) = time.split_once(':')?;
    let part = |text: &str, most: u8| {
        let is_plain = text.len() == 2 && text.bytes().all(|one| one.is_ascii_digit());
        let number: u8 = is_plain.then(|| text.parse().ok())??;
        (number <= most).then_some(number)
    };
    Some((part(hour, 23)?, part(minute, 59)?))
}

fn ordinal(day: u8) -> String {
    let end = match (day, day % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{day}{end}")
}

impl Cadence {
    pub(crate) fn checked(mut self) -> Result<Rhythm, ApiError> {
        let invalid = |what: &str| ApiError::validation(what.to_owned());
        let (hour, minute) = clock_of(&self.time)
            .ok_or_else(|| invalid("time must be 24-hour HH:MM, for example 09:00"))?;
        if self
            .day_of_month
            .is_some_and(|day| !(1..=LAST_DAY).contains(&day))
        {
            return Err(invalid("dayOfMonth must be 1 to 28"));
        }
        let half = if hour < 12 { "AM" } else { "PM" };
        let shown = match hour % 12 {
            0 => 12,
            hour => hour,
        };
        let at = match minute {
            0 => format!("at {shown} {half}"),
            _ => format!("at {shown}:{minute:02} {half}"),
        };
        if self.frequency != Frequency::Weekly {
            self.day_of_week = None;
        }
        if self.frequency != Frequency::Monthly {
            self.day_of_month = None;
        }
        let (days, label) = match self.frequency {
            Frequency::Daily => ("* * *".to_owned(), format!("Every day {at}")),
            Frequency::Weekdays => ("* * 1-5".to_owned(), format!("Every weekday {at}")),
            Frequency::Weekly => {
                let day = self.day_of_week;
                let day = day.ok_or_else(|| invalid("A weekly routine needs dayOfWeek"))?;
                let (number, name) = day.told();
                (format!("* * {number}"), format!("Every {name} {at}"))
            }
            Frequency::Monthly => {
                let day = self.day_of_month;
                let day =
                    day.ok_or_else(|| invalid("A monthly routine needs dayOfMonth (1-28)"))?;
                let label = format!("On the {} of every month {at}", ordinal(day));
                (format!("{day} * *"), label)
            }
        };
        Ok(Rhythm {
            cadence: json!(self),
            cron: format!("{minute} {hour} {days}"),
            label,
        })
    }
}

/// Text without places to fill in, as nobody is asked when it runs.
pub(crate) fn plain(key: &str, text: &str, most: usize) -> Result<String, ApiError> {
    let text = words(key, text, most)?;
    if text.contains("{{") {
        return Err(ApiError::validation(
            "Write the text out in full; scheduled routines cannot use {{placeholders}}",
        ));
    }
    Ok(text)
}

pub(crate) fn conflict(what: &str, code: &str, more: Value) -> ApiError {
    ApiError::detailed(StatusCode::CONFLICT, what, code, more)
}

fn private() -> ApiError {
    wrong(
        "A private task cannot become a routine, because routines are visible to the whole company",
        "routine_from_task_private",
    )
}

/// What came of an answer to an offer, or of making a routine unasked.
pub(crate) fn refused(refusal: Refused) -> ApiError {
    match refusal {
        Refused::Missing => ApiError::not_found("Interaction not found"),
        Refused::Cancelled => conflict(
            "A cancelled task cannot become a routine",
            "routine_from_task_cancelled",
            json!({}),
        ),
        Refused::Closed => conflict(
            "This task was cancelled, so its offer is closed",
            "interaction_issue_closed",
            json!({}),
        ),
        Refused::NotYours => {
            ApiError::forbidden("Only the agent assigned to the task can offer a routine for it")
        }
        Refused::Private => private(),
        Refused::Offered(card) => conflict(
            "This task already has a routine offer",
            "routine_suggestion_exists",
            json!({ "interactionId": card }),
        ),
        Refused::Settled => conflict(
            "Interaction has already been resolved",
            "interaction_already_resolved",
            json!({}),
        ),
        Refused::NotDone => conflict(
            "This offer opens once the task is done",
            "routine_suggestion_task_not_done",
            json!({}),
        ),
        Refused::Repeats(routine) => conflict(
            "A routine already repeats this",
            "routine_origin_exists",
            json!({ "routineId": routine }),
        ),
    }
}

async fn assert_on(store: &Store) -> Result<(), ApiError> {
    let settings = store.get_instance_settings().await?;
    if settings["experimental"]["enableResponsibilities"] == true {
        return Ok(());
    }
    Err(ApiError::not_found("Routine suggestions are not enabled"))
}

/// The task, for who may read it.
async fn task(state: &AppState, actor: &Actor, issue: &str) -> Result<(Issue, Repeated), ApiError> {
    let issue = load_issue_by_ref(state, actor, issue).await?;
    assert_on(&state.store).await?;
    let task = state.store.task_to_repeat(issue.company_id, issue.id);
    let task = task.await?;
    let task = task.ok_or_else(|| ApiError::not_found("Issue not found"))?;
    Ok((issue, task))
}

/// Refuse a task that is no work that comes back, or that is below such a one.
/// Offers have some codes of their own.
pub(crate) fn assert_repeatable(task: &Repeated, is_offered: bool) -> Result<(), ApiError> {
    let kinds = [
        (
            "routine_execution",
            "This task already comes from a routine",
            "routine_suggestion_routine_task",
        ),
        (
            "onboarding_first_task",
            "The onboarding task cannot become a routine",
            "routine_suggestion_onboarding_task",
        ),
        (
            "responsibility_bar",
            "A bar conversation cannot become a routine",
            "routine_from_task_bar_conversation",
        ),
        (
            "automation_conversation",
            "An automation conversation cannot itself be automated",
            "routine_from_task_automation_conversation",
        ),
        (
            "responsibility_status_update",
            "A request for a status update cannot become a routine",
            match is_offered {
                true => "routine_suggestion_status_update",
                false => "routine_from_task_status_update",
            },
        ),
        (
            "responsibility_dashboard",
            "A dashboard conversation cannot become a routine",
            match is_offered {
                true => "routine_suggestion_dashboard_conversation",
                false => "routine_from_task_dashboard_conversation",
            },
        ),
    ];
    for (origin, what, code) in kinds {
        if task.origins.iter().any(|one| one == origin) {
            return Err(wrong(what, code));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfferBody {
    title: String,
    instructions: String,
    cadence: Cadence,
    message: Option<String>,
}

/// The agent of a task offers, once, to repeat it.
async fn offer(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue): Path<String>,
    Json(body): Json<Value>,
) -> Created {
    let (issue, task) = task(&state, &actor, &issue).await?;
    let Actor::Agent {
        agent_id, run_id, ..
    } = &actor
    else {
        return Err(ApiError::forbidden(
            "Only the agent that finished the task can offer a routine",
        ));
    };
    let body: OfferBody = sent(body)?;
    let title = plain("title", &body.title, 200)?;
    let instructions = plain("instructions", &body.instructions, MOST_INSTRUCTIONS)?;
    let message = body.message.as_deref();
    let message = message.map(|text| words("message", text, MOST_MESSAGE));
    let message = message.transpose()?;
    let rhythm = body.cadence.checked()?;
    if task.status == "cancelled" {
        return Err(conflict(
            "A routine cannot be offered for a cancelled task",
            "routine_suggestion_task_not_done",
            json!({}),
        ));
    }
    if task.agent.is_none() {
        return Err(wrong(
            "A routine needs an agent; this task has none",
            "routine_suggestion_no_agent",
        ));
    }
    if task.agent != Some(*agent_id) {
        return Err(refused(Refused::NotYours));
    }
    assert_repeatable(&task, true)?;
    let offered = Offered {
        version: 1,
        title,
        instructions,
        message,
        cadence: rhythm.cadence,
        cadence_label: rhythm.label,
        cron_expression: rhythm.cron,
        assignee_agent_id: *agent_id,
        project_id: task.project,
    };
    let company = issue.company_id;
    let made = state
        .store
        .offer_routine(company, issue.id, (*agent_id, *run_id), &offered);
    let card = made.await?.map_err(refused)?;
    let shown = interaction_shown(&state, company, issue.id, card).await?;
    let action = "issue.thread_interaction_created";
    tell_card(&state, &actor, &issue, (action, &shown), json!({})).await;
    Ok((StatusCode::CREATED, Json(shown)))
}

async fn tell_card(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    (action, shown): (&str, &Value),
    more: Value,
) {
    let mut details = json!({
        "interactionId": shown["id"],
        "interactionKind": OFFER,
        "interactionStatus": shown["status"],
    });
    if let (Some(details), Value::Object(more)) = (details.as_object_mut(), more) {
        details.extend(more);
    }
    let on = ("issue", issue.id);
    note_change(state, actor, issue.company_id, action, on, &details).await;
}

/// A person who may give work to agents.
pub(crate) async fn person(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<String, ApiError> {
    is_board(actor)?;
    assert_company_permission(state, actor, company, "tasks:assign").await?;
    match actor {
        Actor::Board { user_id, .. } => Ok(user_id.to_string()),
        _ => Err(ApiError::forbidden("board access required")),
    }
}

/// The zone that is asked for, else the one that this person saved.
pub(crate) async fn zone_of(
    store: &Store,
    asked: Option<&str>,
    user: &str,
) -> Result<String, ApiError> {
    if let Some(asked) = asked {
        return checked_zone(asked);
    }
    let user = Uuid::parse_str(user);
    let user = user.map_err(|_| ApiError::internal("a person without an id"))?;
    let saved = store.get_workspace_preference(user).await?;
    let zone = saved.and_then(|saved| saved.time_zone);
    Ok(zone.unwrap_or_else(|| "UTC".to_owned()))
}

/// Make the routine and log it.
async fn make(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    (wanted, settles, user): (Wanted<'_>, Settles, &str),
) -> Result<(Made, Value), ApiError> {
    let (store, company) = (&state.store, issue.company_id);
    check_assignee(state, company, wanted.agent).await?;
    let next = next_fire_after(wanted.cron, wanted.zone, paperclip_domain::now());
    let next = next
        .ok_or_else(|| ApiError::validation("invalid cron expression or no upcoming fire time"))?;
    let new = NewRepeat {
        title: wanted.title,
        instructions: wanted.instructions,
        agent: wanted.agent,
        project: wanted.project,
        label: wanted.label,
        cron_expression: wanted.cron,
        timezone: wanted.zone,
        next_run_at: next,
    };
    let scope = require_read_scope(actor)?;
    let by = issue_creator(actor);
    let made = store.repeat_task(company, issue.id, &new, settles, (user, &scope, &by));
    let made = made.await.map_err(named_missing)?.map_err(refused)?;
    let routine = store.get_routine(made.routine).await?;
    let details = json!({
        "title": routine["title"],
        "assigneeAgentId": routine["assigneeAgentId"],
        "sourceIssueId": issue.id,
        "routineSuggestionInteractionId": made.card,
    });
    tell_made(state, actor, (&routine, &made), details).await?;
    if let Some(card) = made.card {
        let shown = interaction_shown(state, company, issue.id, card).await?;
        let action = "issue.thread_interaction_accepted";
        let more = json!({ "routineId": made.routine, "responsibilityIds": made.under() });
        tell_card(state, actor, issue, (action, &shown), more).await;
    }
    Ok((made, routine))
}

/// Log a routine that was made of a task.
pub(crate) async fn tell_made(
    state: &AppState,
    actor: &Actor,
    (routine, made): (&Value, &Made),
    details: Value,
) -> Result<(), ApiError> {
    log_routine(state, actor, routine, "routine.created", details).await?;
    log_trigger(state, actor, &made.trigger, "routine.trigger_created").await?;
    log_revision(state, actor, routine, Some(&made.revision)).await?;
    for filed in made.filed.iter().filter(|filed| filed.is_new) {
        let Ok(id) = Uuid::parse_str(&filed.responsibility) else {
            continue;
        };
        let details = json!({
            "linkId": filed.link, "targetType": "routine", "targetId": made.routine,
        });
        let (action, on) = ("responsibility.linked", ("responsibility", id));
        let company = made.trigger.company_id;
        note_change(state, actor, company, action, on, &details).await;
    }
    Ok(())
}

struct Wanted<'a> {
    title: &'a str,
    instructions: &'a str,
    agent: Uuid,
    project: Option<Uuid>,
    label: &'a str,
    cron: &'a str,
    zone: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptBody {
    timezone: Option<String>,
}

fn card_of(card: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(card).map_err(|_| refused(Refused::Missing))
}

async fn accept(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue, card)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Answer {
    let (issue, _) = task(&state, &actor, &issue).await?;
    let company = issue.company_id;
    let user = person(&state, &actor, company).await?;
    let body: AcceptBody = sent(body)?;
    let card = card_of(&card)?;
    let store = &state.store;
    let zone = zone_of(store, body.timezone.as_deref(), &user).await?;
    let found = store.get_interaction(company, issue.id, card).await?;
    let found = found.filter(|found| found["kind"] == OFFER);
    let found = found.ok_or_else(|| refused(Refused::Missing))?;
    if found["status"] != "pending" {
        return Err(refused(Refused::Settled));
    }
    let offered: Offered = serde_json::from_value(found["payload"].clone())
        .map_err(|err| ApiError::internal(format!("stored offer: {err}")))?;
    let wanted = Wanted {
        title: &offered.title,
        instructions: &offered.instructions,
        agent: offered.assignee_agent_id,
        project: offered.project_id,
        label: &offered.cadence_label,
        cron: &offered.cron_expression,
        zone: &zone,
    };
    let asked = (wanted, Settles::Card(card), user.as_str());
    let (_, routine) = make(&state, &actor, &issue, asked).await?;
    let shown = interaction_shown(&state, company, issue.id, card).await?;
    Ok(Json(json!({ "interaction": shown, "routine": routine })))
}

async fn decline(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue, card)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Answer {
    let (issue, _) = task(&state, &actor, &issue).await?;
    is_board(&actor)?;
    let company = issue.company_id;
    // Who only looks answers for nobody.
    actor.require_company(company)?;
    if body.is_some_and(|Json(body)| body != json!({})) {
        return Err(ApiError::validation("request body must be empty"));
    }
    let user = match &actor {
        Actor::Board { user_id, .. } => user_id.to_string(),
        _ => String::new(),
    };
    let card = card_of(&card)?;
    let done = state.store.decline_routine(company, issue.id, card, &user);
    done.await?.map_err(refused)?;
    let shown = interaction_shown(&state, company, issue.id, card).await?;
    let action = "issue.thread_interaction_rejected";
    tell_card(&state, &actor, &issue, (action, &shown), json!({})).await;
    Ok(Json(shown))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RepeatBody {
    title: String,
    cadence: Cadence,
    assignee_agent_id: Uuid,
    timezone: Option<String>,
}

/// What each run of a routine does that is made of a task: its own words,
/// but for places to fill in.
fn instructions_of(task: &Repeated) -> String {
    let name = task.identifier.as_ref().map(|name| format!("{name}: "));
    let title = task.title.replace("{{", "{ {");
    let lead = format!("Repeats {}{title}.", name.unwrap_or_default());
    let body = task.description.as_deref().map(str::trim);
    match body.filter(|body| !body.is_empty() && !body.contains("{{")) {
        Some(body) => format!("{lead}\n\n{body}"),
        None => lead,
    }
}

/// A person makes a routine of a task. An offer that waits there is accepted
/// with it.
async fn repeat(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue): Path<String>,
    Json(body): Json<Value>,
) -> Created {
    let (issue, task) = task(&state, &actor, &issue).await?;
    let user = person(&state, &actor, issue.company_id).await?;
    let body: RepeatBody = sent(body)?;
    let title = plain("title", &body.title, 200)?;
    let rhythm = body.cadence.checked()?;
    if task.status == "cancelled" {
        return Err(refused(Refused::Cancelled));
    }
    if task.is_private {
        return Err(private());
    }
    assert_repeatable(&task, false)?;
    let zone = zone_of(&state.store, body.timezone.as_deref(), &user).await?;
    let instructions = instructions_of(&task);
    let wanted = Wanted {
        title: &title,
        instructions: &instructions,
        agent: body.assignee_agent_id,
        project: task.project,
        label: &rhythm.label,
        cron: &rhythm.cron,
        zone: &zone,
    };
    let asked = (wanted, Settles::Any, user.as_str());
    let (made, routine) = make(&state, &actor, &issue, asked).await?;
    let answer = json!({
        "routine": {
            "id": routine["id"],
            "title": routine["title"],
            "assigneeAgentId": routine["assigneeAgentId"],
            "projectId": routine["projectId"],
            "status": routine["status"],
        },
        "cadenceLabel": rhythm.label,
        "timezone": zone,
        "responsibilityIds": made.under(),
        "acceptedOfferId": made.card,
    });
    Ok((StatusCode::CREATED, Json(answer)))
}

/// What the agent of a task that may come back is told, to offer that.
pub(crate) async fn guidance(
    store: &Store,
    agent: Uuid,
    issue: &Issue,
) -> Result<Option<String>, StoreError> {
    let is_over = issue.status == IssueStatus::Cancelled;
    if issue.assignee_agent_id != Some(agent) || is_over {
        return Ok(None);
    }
    let Some(purpose) = store.task_purpose(issue.id).await? else {
        return Ok(None);
    };
    let is_other = matches!(
        purpose.origin.as_str(),
        "routine_execution"
            | "onboarding_first_task"
            | "responsibility_bar"
            | "automation_conversation"
            | "responsibility_status_update"
            | "responsibility_dashboard"
    );
    if is_other || !purpose.is_standard || purpose.is_private || purpose.personal_to.is_some() {
        return Ok(None);
    }
    let settings = store.get_instance_settings().await?;
    if settings["experimental"]["enableResponsibilities"] != true {
        return Ok(None);
    }
    Ok(Some(GUIDANCE.replace("{issue}", &issue.id.to_string())))
}

const GUIDANCE: &str = "When you finish this task, decide whether the person will plausibly want \
     the same work again on a schedule: a recurring report, check, digest, follow-up or \
     reconciliation, output that goes stale, or they asked for it periodically. If so, offer once \
     to repeat it as a routine with POST /api/issues/{issue}/routine-suggestions and { title, \
     instructions, cadence: { frequency: daily | weekdays | weekly | monthly, dayOfWeek for weekly \
     (monday..sunday), dayOfMonth for monthly (1-28), time \"HH:MM\" in the person's local time }, \
     message }. Do it right after your completion message and marking the task done. instructions \
     must say in full what each run should do; message is one plain sentence in your voice that \
     says task and routine, never issue or scheduling internals. Do not offer for one-off work (a \
     fix, build, migration, single document or decision, one-time research, setup) or when unsure. \
     The person accepts or declines in the task conversation and you are not woken by the answer. \
     A 409, 404 or 422 means no offer is possible here; carry on without it.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_issues::board_user_id;
    use crate::routes_mcp4::read_issue_interactions;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    fn offered() -> Value {
        json!({
            "title": "Water the roses", "instructions": "Take the can and water them all",
            "cadence": { "frequency": "weekly", "dayOfWeek": "monday", "time": "09:05" },
            "message": "Shall I do this each week?",
        })
    }

    impl World {
        async fn suggests(&self, by: &Actor, issue: Uuid, body: Value) -> Created {
            let (state, path) = (State(self.state.clone()), Path(issue.to_string()));
            offer(state, by.clone(), path, Json(body)).await
        }

        async fn wants(&self, by: &Actor, (issue, card): (Uuid, Uuid), body: Value) -> Answer {
            let state = State(self.state.clone());
            let path = Path((issue.to_string(), card.to_string()));
            accept(state, by.clone(), path, Json(body)).await
        }

        async fn spurns(&self, by: &Actor, (issue, card): (Uuid, Uuid)) -> Answer {
            let state = State(self.state.clone());
            let path = Path((issue.to_string(), card.to_string()));
            decline(state, by.clone(), path, None).await
        }

        async fn repeats(&self, by: &Actor, issue: Uuid, body: Value) -> Created {
            let (state, path) = (State(self.state.clone()), Path(issue.to_string()));
            repeat(state, by.clone(), path, Json(body)).await
        }

        /// A task of Ann that the agent has in hand, and the agent on it.
        async fn in_hand(&self, title: &str, private: bool) -> (Uuid, Actor) {
            let issue = self.task(title, "in_progress", &self.ann, private).await;
            self.run(
                "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
                &[&self.writer.to_string(), &issue.to_string()],
            )
            .await;
            (issue, self.at_work(issue, &self.ann).await)
        }

        async fn turns(&self, issue: Uuid, status: &str) {
            let id = issue.to_string();
            self.run("UPDATE issues SET status = ? WHERE id = ?", &[status, &id])
                .await;
        }

        async fn cards_on(&self, issue: Uuid) -> usize {
            let issue = self.state.store.get_issue(issue).await.unwrap();
            let cards = read_issue_interactions(&self.state, &issue).await;
            cards.unwrap().len()
        }
    }

    #[test]
    fn a_cadence_has_its_schedule_and_words() {
        let told = |body: Value| {
            let cadence = sent::<Cadence>(body)?.checked()?;
            Ok::<_, ApiError>((cadence.cron, cadence.label))
        };
        for (body, cron, label) in [
            (
                json!({ "frequency": "daily", "time": "00:00", "dayOfMonth": 3 }),
                "0 0 * * *",
                "Every day at 12 AM",
            ),
            (
                json!({ "frequency": "weekdays", "time": "12:30" }),
                "30 12 * * 1-5",
                "Every weekday at 12:30 PM",
            ),
            (
                json!({ "frequency": "weekly", "time": "17:05", "dayOfWeek": "sunday" }),
                "5 17 * * 0",
                "Every Sunday at 5:05 PM",
            ),
            (
                json!({ "frequency": "monthly", "time": "09:00", "dayOfMonth": 22 }),
                "0 9 22 * *",
                "On the 22nd of every month at 9 AM",
            ),
        ] {
            assert_eq!(told(body).unwrap(), (cron.to_owned(), label.to_owned()));
        }
        let ends = [1, 2, 3, 4, 11, 12, 13, 21, 23].map(ordinal);
        let words = [
            "1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "23rd",
        ];
        assert_eq!(ends, words);
        for wrong in [
            json!({ "frequency": "hourly", "time": "09:00" }),
            json!({ "frequency": "weekly", "time": "09:00" }),
            json!({ "frequency": "monthly", "time": "09:00" }),
            json!({ "frequency": "monthly", "time": "09:00", "dayOfMonth": 29 }),
            json!({ "frequency": "daily", "time": "9:00" }),
            json!({ "frequency": "daily", "time": "24:00" }),
            json!({ "frequency": "daily", "time": "+9:00" }),
            json!({ "frequency": "daily", "time": "09:00", "zone": "UTC" }),
        ] {
            assert!(told(wrong.clone()).is_err(), "{wrong}");
        }
    }

    #[tokio::test]
    async fn an_offer_becomes_a_routine() {
        let w = World::new().await;
        let (issue, agent) = w.in_hand("Water", false).await;
        let off = w.suggests(&agent, issue, offered()).await;
        assert_eq!(status_of(off), 404);
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Garden", "active").await;
        let item = json!({ "items": [{ "kind": "task", "id": issue }] });
        let _ = w.put_under(&w.ann, duty, item).await.unwrap();
        let store = &w.state.store;
        let task = store.get_issue(issue).await.unwrap();
        let told = guidance(store, w.writer, &task).await.unwrap().unwrap();
        assert!(told.contains(&format!("/api/issues/{issue}/routine-suggestions")));

        // It is held back until the task is done.
        let (_, Json(card)) = w.suggests(&agent, issue, offered()).await.unwrap();
        assert_eq!(card["title"], "Repeat \"Water the roses\"?");
        assert_eq!(card["summary"], "Every Monday at 9:05 AM");
        let at = (issue, id_in(&card["id"]));
        assert_eq!(w.cards_on(issue).await, 0);
        assert_eq!(status_of(w.wants(&w.ann, at, json!({})).await), 409);
        assert_eq!(status_of(w.spurns(&w.ann, at).await), 409);
        // Once is enough.
        let twice = w.suggests(&agent, issue, offered()).await;
        assert_eq!(status_of(twice), 409);
        w.turns(issue, "done").await;
        assert_eq!(w.cards_on(issue).await, 1);
        assert_eq!(status_of(w.wants(&agent, at, json!({})).await), 403);
        assert_eq!(status_of(w.wants(&w.viewer(), at, json!({})).await), 403);
        assert_eq!(status_of(w.spurns(&w.viewer(), at).await), 403);
        let nowhere = json!({ "timezone": "Mars/Base" });
        assert_eq!(status_of(w.wants(&w.ann, at, nowhere).await), 422);

        let body = json!({ "timezone": "Europe/Berlin" });
        let done = w.wants(&w.ann, at, body).await.unwrap();
        let result = &done["interaction"]["result"];
        assert_eq!(result["cadenceLabel"], "Every Monday at 9:05 AM");
        assert_eq!(result["responsibilityIds"], json!([duty]));
        let routine = id_in(&done["routine"]["id"]);
        assert_eq!(result["routineId"], json!(routine));
        let made = store.get_routine(routine).await.unwrap();
        assert_eq!(made["title"], "Water the roses");
        assert_eq!(made["description"], "Take the can and water them all");
        assert_eq!(made["status"], "active");
        assert_eq!(made["assigneeAgentId"], json!(w.writer));
        assert_eq!(made["responsibleUserId"], json!(board_user_id(&w.ann)));
        let triggers = store.list_routine_triggers(routine).await.unwrap();
        assert_eq!(triggers.len(), 1);
        assert_eq!(triggers[0]["cronExpression"], "5 9 * * 1");
        assert_eq!(triggers[0]["timezone"], "Europe/Berlin");
        assert!(triggers[0]["nextRunAt"].is_string());
        assert_eq!(status_of(w.wants(&w.ann, at, json!({})).await), 409);
        // It repeats already.
        let again = json!({
            "title": "Water", "assigneeAgentId": w.writer,
            "cadence": { "frequency": "daily", "time": "08:00" },
        });
        let twice = w.repeats(&w.ann, issue, again.clone()).await;
        assert_eq!(status_of(twice), 409);
        w.run("UPDATE routines SET status = 'archived'", &[]).await;
        let (status, shown) = w.repeats(&w.ann, issue, again).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(shown["acceptedOfferId"], Value::Null);
        assert_eq!(shown["timezone"], "UTC");
    }

    #[tokio::test]
    async fn a_person_repeats_a_task_unasked() {
        let w = World::new().await;
        w.duties_on().await;
        let (issue, agent) = w.in_hand("Water {{it}}", false).await;
        let (_, Json(card)) = w.suggests(&agent, issue, offered()).await.unwrap();
        w.turns(issue, "done").await;
        let wanted = json!({
            "title": "Roses", "assigneeAgentId": w.writer, "timezone": "UTC",
            "cadence": { "frequency": "monthly", "dayOfMonth": 2, "time": "08:00" },
        });
        assert_eq!(
            status_of(w.repeats(&agent, issue, wanted.clone()).await),
            403
        );
        let mut nobody = wanted.clone();
        nobody["assigneeAgentId"] = json!(Uuid::now_v7());
        assert_ne!(status_of(w.repeats(&w.ann, issue, nobody).await), 200);
        let (_, shown) = w.repeats(&w.ann, issue, wanted.clone()).await.unwrap();
        assert_eq!(shown["cadenceLabel"], "On the 2nd of every month at 8 AM");
        assert_eq!(shown["acceptedOfferId"], card["id"]);
        assert_eq!(shown["routine"]["projectId"], json!(w.project));
        let store = &w.state.store;
        let made = store.get_routine(id_in(&shown["routine"]["id"])).await;
        let made = made.unwrap();
        assert_eq!(made["title"], "Roses");
        assert_eq!(made["description"], "Take the can and water them all");
        // Without an offer it is the words of the task.
        let (other, _) = w.in_hand("Cut {{it}}", false).await;
        w.run(
            "UPDATE issues SET description = 'All of it' WHERE id = ?",
            &[&other.to_string()],
        )
        .await;
        let (_, shown) = w.repeats(&w.ann, other, wanted).await.unwrap();
        let made = store.get_routine(id_in(&shown["routine"]["id"])).await;
        let task = store.get_issue(other).await.unwrap();
        let name = task.identifier.unwrap();
        let words = format!("Repeats {name}: Cut {{ {{it}}}}.\n\nAll of it");
        assert_eq!(made.unwrap()["description"], json!(words));
        assert_eq!(task.status, IssueStatus::InProgress);
        // So may the local operator.
        let mut local = w.ann.clone();
        if let Actor::Board {
            user_id, source, ..
        } = &mut local
        {
            (*user_id, *source) = (Uuid::nil(), BoardSource::LocalImplicit);
        }
        let (third, agent) = w.in_hand("Prune", false).await;
        let (_, Json(card)) = w.suggests(&agent, third, offered()).await.unwrap();
        w.turns(third, "done").await;
        let at = (third, id_in(&card["id"]));
        let done = w.wants(&local, at, json!({})).await.unwrap();
        assert_eq!(done["interaction"]["status"], "accepted");
    }

    #[tokio::test]
    async fn not_every_task_is_repeated() {
        let w = World::new().await;
        w.duties_on().await;
        let wanted = json!({
            "title": "Again", "assigneeAgentId": w.writer,
            "cadence": { "frequency": "daily", "time": "08:00" },
        });
        let (secret, agent) = w.in_hand("Secret", true).await;
        let store = &w.state.store;
        let task = store.get_issue(secret).await.unwrap();
        assert!(guidance(store, w.writer, &task).await.unwrap().is_none());
        assert_eq!(status_of(w.suggests(&agent, secret, offered()).await), 422);
        assert_eq!(
            status_of(w.repeats(&w.ann, secret, wanted.clone()).await),
            422
        );
        assert_eq!(
            status_of(w.repeats(&w.ben, secret, wanted.clone()).await),
            404
        );

        // Nor one that comes from a routine, also by the task above it.
        let (above, _) = w.in_hand("Above", false).await;
        let (below, agent) = w.in_hand("Below", false).await;
        w.run(
            "UPDATE issues SET origin_kind = 'routine_execution' WHERE id = ?",
            &[&above.to_string()],
        )
        .await;
        w.run(
            "UPDATE issues SET parent_id = ? WHERE id = ?",
            &[&above.to_string(), &below.to_string()],
        )
        .await;
        assert_eq!(status_of(w.suggests(&agent, below, offered()).await), 422);
        assert_eq!(
            status_of(w.repeats(&w.ann, below, wanted.clone()).await),
            422
        );

        let (plain, agent) = w.in_hand("Plain", false).await;
        assert_eq!(status_of(w.suggests(&w.ann, plain, offered()).await), 403);
        for (key, wrong) in [
            ("title", json!("Water {{what}}")),
            ("instructions", json!(" ")),
            ("cronExpression", json!("* * * * *")),
        ] {
            let mut body = offered();
            body[key] = wrong;
            assert_eq!(status_of(w.suggests(&agent, plain, body).await), 422);
        }
        // What is declined stays so.
        let (_, Json(card)) = w.suggests(&agent, plain, offered()).await.unwrap();
        w.turns(plain, "done").await;
        let at = (plain, id_in(&card["id"]));
        let shown = w.spurns(&w.ann, at).await.unwrap();
        assert_eq!(shown["result"]["outcome"], "declined");
        assert_eq!(status_of(w.wants(&w.ann, at, json!({})).await), 409);
        assert_eq!(status_of(w.suggests(&agent, plain, offered()).await), 409);
        w.turns(plain, "cancelled").await;
        assert_eq!(status_of(w.repeats(&w.ann, plain, wanted).await), 409);
        // Below a private task, from before children were marked for that.
        let secret = w.task("Secret", "todo", &w.ann, true).await;
        let (below, agent) = w.in_hand("Below", false).await;
        w.run(
            "UPDATE issues SET privacy_parent_issue_id = ? WHERE id = ?",
            &[&secret.to_string(), &below.to_string()],
        )
        .await;
        assert_eq!(status_of(w.suggests(&agent, below, offered()).await), 422);
        // Another agent's task.
        let (theirs, agent) = w.in_hand("Theirs", false).await;
        w.run(
            "UPDATE issues SET assignee_agent_id = NULL WHERE id = ?",
            &[&theirs.to_string()],
        )
        .await;
        assert_eq!(status_of(w.suggests(&agent, theirs, offered()).await), 422);
        let routines: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM routines")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(routines, 0);
    }
}
