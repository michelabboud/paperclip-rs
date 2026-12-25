//! Talking with an agent about automating a task (W4-21; TS
//! `routes/responsibility-automation.ts`). Plan:
//! `docs/plans/parity/w4-21-automation-talks.md`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::automation::AUTOMATION_PROPOSAL;
use paperclip_db::automation_talks::{Automation, Halt, NewTalk, ProposedStart, Talk};
use paperclip_db::routine_offers::{Refused, Repeated};
use paperclip_db::routine_revisions::{NewRoutineTrigger, TriggerSecret};
use paperclip_db::standing_checks::STANDING_CHECK;
use paperclip_domain::Issue;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::automation_rules::hint;
use crate::error::ApiError;
use crate::routes_access::can_assign_agent;
use crate::routes_dashboard_talks::{can_talk, is_board, wrong};
use crate::routes_issues::{load_issue_by_ref, sync_issue_title_description};
use crate::routes_mcp4::interaction_shown;
use crate::routes_privacy::note_change;
use crate::routes_responsibility::assert_enabled;
use crate::routes_responsibility_metrics::words;
use crate::routes_responsibility_work::{sent, wake_assigned};
use crate::routes_routine_offers::{
    self as offers, Cadence, MOST_INSTRUCTIONS, MOST_MESSAGE, assert_repeatable, conflict, person,
    plain, tell_made, zone_of,
};
use crate::routes_routines::{
    check_assignee, named_missing, new_trigger_secret, or_null, warn_unlogged, webhook_url,
};
use crate::services::authorization::{issue_creator, require_read_scope};
use crate::services::routines::next_fire_after;
use crate::services::trust_preset::agent_has_standard_trust;

type Answer = Result<Json<Value>, ApiError>;
type Made = Result<(StatusCode, Json<Value>), ApiError>;

/// So long is the title of a task at most, in characters.
const MOST_TITLE: usize = 200;
const MOST_CALLER: usize = 500;
const MOST_CHECK: usize = 1000;
/// So long is the label of a webhook at most, in characters.
const MOST_LABEL: usize = 120;
/// How another system proves itself. Most can send a secret as it is.
const SIGNING: &str = "bearer";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/issues/{id}/automation-conversation",
            get(read_state).post(begin),
        )
        .route("/api/issues/{id}/automation-proposals", post(propose))
        .route(
            "/api/issues/{id}/automation-proposals/{interactionId}/accept",
            post(accept),
        )
        .route(
            "/api/issues/{id}/automation-proposals/{interactionId}/decline",
            post(decline),
        )
}

fn halted(halt: Halt) -> ApiError {
    match halt {
        Halt::Missing => ApiError::not_found("Interaction not found"),
        Halt::TaskCancelled => conflict(
            "A cancelled task cannot be automated",
            "routine_from_task_cancelled",
            json!({}),
        ),
        Halt::Private => offers::refused(Refused::Private),
        Halt::Automated(routine) => conflict(
            "This task is already automated",
            "automation_exists",
            json!({ "routineId": routine }),
        ),
        Halt::Cancelled => conflict(
            "This automation conversation was cancelled",
            "automation_conversation_cancelled",
            json!({}),
        ),
        Halt::NotYours => ApiError::forbidden(
            "Only the agent in this automation conversation can propose an automation",
        ),
        Halt::Settled => offers::refused(Refused::Settled),
    }
}

/// The text, cut to so many characters with a sign that there was more.
fn clip(text: &str, most: usize) -> String {
    if text.chars().count() <= most {
        return text.to_owned();
    }
    let start: String = text.chars().take(most.saturating_sub(1)).collect();
    format!("{start}…")
}

/// The person who asks, by the id that their responsibilities are under.
fn asker(actor: &Actor) -> Result<String, ApiError> {
    is_board(actor)?;
    match actor {
        Actor::Board { user_id, .. } => Ok(user_id.to_string()),
        _ => Err(ApiError::forbidden("board access required")),
    }
}

/// The task to automate, for who may read it.
async fn source(
    state: &AppState,
    actor: &Actor,
    issue: &str,
) -> Result<(Issue, Repeated), ApiError> {
    assert_enabled(state).await?;
    let issue = load_issue_by_ref(state, actor, issue).await?;
    let task = state.store.task_to_repeat(issue.company_id, issue.id);
    let task = task.await?;
    let task = task.ok_or_else(|| ApiError::not_found("Issue not found"))?;
    Ok((issue, task))
}

/// The agent that a new conversation is with, when nobody names one. It has
/// standard trust, as no other may hold the conversation.
async fn usual_agent(
    state: &AppState,
    (issue, task): (&Issue, &Repeated),
    person: &str,
    from: Option<Uuid>,
) -> Result<Option<Uuid>, ApiError> {
    let (store, company) = (&state.store, issue.company_id);
    let asked = store.automation_talk_agents((company, person), (issue.id, task.agent), from);
    for agent in asked.await? {
        if agent_has_standard_trust(store, company, agent, None).await? {
            return Ok(Some(agent));
        }
    }
    Ok(None)
}

async fn read_state(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue): Path<String>,
) -> Answer {
    let (issue, task) = source(&state, &actor, &issue).await?;
    let person = asker(&actor)?;
    Ok(Json(state_of(&state, (&issue, &task), &person).await?))
}

/// How the conversation of this person about a task stands.
async fn state_of(
    state: &AppState,
    (issue, task): (&Issue, &Repeated),
    person: &str,
) -> Result<Value, ApiError> {
    let (store, company) = (&state.store, issue.company_id);
    let talk = store.latest_automation_talk(company, person, issue.id);
    let talk = talk.await?;
    let latest = match &talk {
        Some(talk) => store.latest_automation_proposal(talk).await?,
        None => None,
    };
    let is = |status: &str| latest.as_ref().is_some_and(|(_, is)| is == status);
    let stands = match &talk {
        None => "none",
        Some(_) if is("pending") => "proposal_waiting",
        Some(talk) if !talk.is_closed() && !is("accepted") => "discussing",
        Some(_) => "settled",
    };
    let proposal = match (&talk, &latest) {
        (Some(talk), Some((card, status))) if status == "pending" => {
            interaction_shown(state, company, talk.id, *card).await?
        }
        _ => Value::Null,
    };
    let talk = talk.map(|talk| {
        json!({
            "issueId": talk.id,
            "identifier": talk.identifier,
            "title": talk.title,
            "status": talk.status,
            "agentId": talk.agent,
            "createdAt": talk.created_at,
        })
    });
    Ok(json!({
        "sourceIssueId": issue.id,
        "state": stands,
        "defaultAgentId": usual_agent(state, (issue, task), person, None).await?,
        "conversation": talk,
        "proposal": proposal,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Begin {
    agent_id: Option<Uuid>,
    /// Where the person started from. Who runs that comes first.
    responsibility_id: Option<Uuid>,
}

/// Open the conversation about automating a task: the one that is open or has
/// a proposal that waits, else a new one.
async fn begin(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue): Path<String>,
    Json(body): Json<Value>,
) -> Made {
    let (issue, task) = source(&state, &actor, &issue).await?;
    let (store, company) = (&state.store, issue.company_id);
    let person = person(&state, &actor, company).await?;
    let body: Begin = sent(body)?;
    if task.status == "cancelled" {
        return Err(halted(Halt::TaskCancelled));
    }
    if task.is_private {
        return Err(halted(Halt::Private));
    }
    assert_repeatable(&task, false)?;
    let agent = match body.agent_id {
        Some(agent) => Some(agent),
        None => usual_agent(&state, (&issue, &task), &person, body.responsibility_id).await?,
    };
    if let Some(agent) = agent
        && !can_assign_agent(&state, &actor, company, agent).await?
    {
        return Err(ApiError::forbidden("You cannot assign work to this agent"));
    }
    if is_open(&state, (company, &person), issue.id).await? {
        let shown = state_of(&state, (&issue, &task), &person).await?;
        return Ok((StatusCode::OK, Json(shown)));
    }
    let agent = agent.ok_or_else(|| {
        wrong(
            "No agent in this organization can talk this through; set the automation up by hand",
            "automation_conversation_no_agent",
        )
    })?;
    if !can_talk(&state, company, agent).await?
        || !agent_has_standard_trust(store, company, agent, None).await?
    {
        return Err(wrong(
            "That agent is not taking work right now; choose another or set the automation up by \
             hand",
            "automation_conversation_agent_unavailable",
        ));
    }
    let prefix = store.get_company(company).await?.issue_prefix;
    let title = clip(&format!("Automate “{}”", task.title), MOST_TITLE);
    let description = opening(&prefix, issue.id, &task);
    let by = issue_creator(&actor);
    let new = NewTalk {
        agent,
        title: &title,
        description: &description,
        by: &by,
    };
    let begun = store.begin_automation_talk((company, &person), issue.id, &new);
    let (talk, is_new) = begun.await?.map_err(halted)?;
    if is_new {
        tell_of(&state, &actor, &talk).await?;
    }
    let shown = state_of(&state, (&issue, &task), &person).await?;
    let status = match is_new {
        true => StatusCode::CREATED,
        false => StatusCode::OK,
    };
    Ok((status, Json(shown)))
}

/// What the person says to open the conversation, with the way back.
fn opening(prefix: &str, id: Uuid, task: &Repeated) -> String {
    let title = &task.title;
    let name = match &task.identifier {
        Some(identifier) => format!("{identifier}, “{title}”"),
        None => format!("“{title}”"),
    };
    let guess = hint(title).map(|hint| {
        let why = hint.why;
        format!("\n\nQuick suggestion from its title (only a guess): {why}")
    });
    let back = task.identifier.as_deref().unwrap_or("the task");
    let to = task.identifier.clone().unwrap_or_else(|| id.to_string());
    format!(
        "I do {name} by hand at the moment. Help me turn it into an automation that runs without \
         me: say what you understand the task to be, ask me what you need, then propose one \
         automation I can accept with one tap.{}\n\n[Back to {back}](/{prefix}/issues/{to})",
        guess.unwrap_or_default()
    )
}

async fn is_open(
    state: &AppState,
    (company, person): (Uuid, &str),
    task: Uuid,
) -> Result<bool, ApiError> {
    let store = &state.store;
    let talk = store.latest_automation_talk(company, person, task);
    let Some(talk) = talk.await? else {
        return Ok(false);
    };
    if !talk.is_closed() {
        return Ok(true);
    }
    let latest = store.latest_automation_proposal(&talk).await?;
    Ok(latest.is_some_and(|(_, status)| status == "pending"))
}

/// The conversation is there: log it, and wake the agent.
async fn tell_of(state: &AppState, actor: &Actor, talk: &Talk) -> Result<(), ApiError> {
    let issue = state.store.get_issue(talk.id).await?;
    if let Err(err) = sync_issue_title_description(state, &issue).await {
        tracing::error!(?err, issue = %issue.id, "references of a conversation not kept");
    }
    let (company, about) = (talk.company, talk.task);
    let details = json!({
        "title": talk.title, "identifier": talk.identifier, "sourceIssueId": about,
    });
    let on = ("issue", talk.id);
    note_change(state, actor, company, "issue.created", on, &details).await;
    let details = json!({
        "sourceIssueId": about, "agentId": talk.agent,
    });
    // Not at the task, as only its person and its agent read the conversation.
    let action = "issue.automation_conversation_started";
    note_change(state, actor, company, action, on, &details).await;
    wake_assigned(
        state,
        actor,
        &issue,
        "responsibility.automation_conversation",
    )
    .await;
    Ok(())
}

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum StartBody {
    Schedule {
        cadence: Cadence,
    },
    Webhook {
        caller: String,
    },
    StandingCheck {
        look_for: String,
        when_found: String,
    },
}

impl StartBody {
    /// It as the card holds it, with words for how this agent is started.
    fn checked(self, agent: &str) -> Result<(ProposedStart, String), ApiError> {
        Ok(match self {
            Self::Schedule { cadence } => {
                let rhythm = cadence.checked()?;
                let start = ProposedStart::Schedule {
                    cadence: rhythm.cadence,
                    cadence_label: rhythm.label.clone(),
                    cron_expression: rhythm.cron,
                };
                (start, rhythm.label)
            }
            Self::Webhook { caller } => {
                let caller = plain("caller", &caller, MOST_CALLER)?;
                let label = "When another system calls it".to_owned();
                (ProposedStart::Webhook { caller }, label)
            }
            Self::StandingCheck {
                look_for,
                when_found,
            } => {
                let start = ProposedStart::StandingCheck {
                    look_for: plain("lookFor", &look_for, MOST_CHECK)?,
                    when_found: plain("whenFound", &when_found, MOST_CHECK)?,
                };
                (start, format!("Each time {agent} wakes up"))
            }
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposed {
    title: String,
    instructions: String,
    trigger: StartBody,
    message: Option<String>,
}

/// The conversation that a task is, for who may read it.
async fn conversation(
    state: &AppState,
    actor: &Actor,
    issue: &str,
) -> Result<Option<Talk>, ApiError> {
    assert_enabled(state).await?;
    let issue = load_issue_by_ref(state, actor, issue).await?;
    Ok(state.store.automation_talk(issue.id).await?)
}

fn not_a_talk() -> ApiError {
    wrong(
        "An automation can only be proposed in a task's automation conversation",
        "automation_not_automation_conversation",
    )
}

/// The agent proposes. Nothing is made by it.
async fn propose(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue): Path<String>,
    Json(body): Json<Value>,
) -> Made {
    let talk = conversation(&state, &actor, &issue).await?;
    let Actor::Agent {
        agent_id, run_id, ..
    } = &actor
    else {
        return Err(halted(Halt::NotYours));
    };
    let body: Proposed = sent(body)?;
    let talk = talk.ok_or_else(not_a_talk)?;
    if talk.status == "cancelled" {
        return Err(halted(Halt::Cancelled));
    }
    let (store, company) = (&state.store, talk.company);
    if talk.agent != Some(*agent_id)
        || !agent_has_standard_trust(store, company, *agent_id, *run_id).await?
    {
        return Err(halted(Halt::NotYours));
    }
    let title = plain("title", &body.title, MOST_TITLE)?;
    let instructions = plain("instructions", &body.instructions, MOST_INSTRUCTIONS)?;
    let message = body.message.as_deref();
    let message = message.map(|text| words("message", text, MOST_MESSAGE));
    let name = store.agent_name(&agent_id.to_string()).await?;
    let name = name.ok_or_else(|| ApiError::not_found("Agent not found"))?;
    let (trigger, start_label) = body.trigger.checked(&name)?;
    if matches!(trigger, ProposedStart::StandingCheck { .. })
        && store.wakes_each(company, *agent_id).await?.is_none()
    {
        return Err(wrong(
            "A standing check needs an agent that wakes up on its own, and you have no heartbeat; \
             propose a schedule or a webhook instead",
            "automation_standing_check_no_heartbeat",
        ));
    }
    let task = store.task_to_repeat(company, talk.task).await?;
    let task = task.ok_or_else(|| ApiError::not_found("Issue not found"))?;
    let proposal = Automation {
        version: 1,
        source_issue_id: talk.task,
        source_identifier: task.identifier,
        source_title: task.title,
        title,
        instructions,
        message: message.transpose()?,
        trigger,
        start_label,
        assignee_agent_id: *agent_id,
        agent_name: name,
        project_id: task.project,
        filed_under: store
            .duties_with_task(company, &talk.person, talk.task)
            .await?,
    };
    let made = store.propose_automation(&talk, (*agent_id, *run_id), &proposal);
    let (card, replaced) = made.await?.map_err(halted)?;
    let shown = interaction_shown(&state, company, talk.id, card).await?;
    let action = "issue.thread_interaction_created";
    let more = json!({ "replacedInteractionIds": replaced });
    tell_card(&state, &actor, &talk, (action, card, "pending"), more).await;
    Ok((StatusCode::CREATED, Json(shown)))
}

async fn tell_card(
    state: &AppState,
    actor: &Actor,
    talk: &Talk,
    (action, card, status): (&str, Uuid, &str),
    more: Value,
) {
    let mut details = json!({
        "interactionId": card,
        "interactionKind": AUTOMATION_PROPOSAL,
        "interactionStatus": status,
    });
    if let (Some(details), Value::Object(more)) = (details.as_object_mut(), more) {
        details.extend(more);
    }
    let on = ("issue", talk.id);
    note_change(state, actor, talk.company, action, on, &details).await;
}

/// The conversation of the caller that a card is in.
async fn own(
    state: &AppState,
    actor: &Actor,
    (issue, card): (&str, &str),
) -> Result<(Talk, Uuid, String), ApiError> {
    let talk = conversation(state, actor, issue).await?;
    let person = asker(actor)?;
    let talk = talk.ok_or_else(not_a_talk)?;
    // Who only looks answers for nobody.
    actor.require_company(talk.company)?;
    let missing = || halted(Halt::Missing);
    let card = Uuid::parse_str(card).map_err(|_| missing())?;
    if talk.person != person {
        return Err(missing());
    }
    Ok((talk, card, person))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Accept {
    /// For a schedule. The one that the person saved when it is left out.
    timezone: Option<String>,
}

/// What a trigger is made of, besides what the card says.
#[derive(Default)]
struct Ready {
    label: String,
    zone: Option<String>,
    next: Option<time::OffsetDateTime>,
    public_id: Option<String>,
    sealed: TriggerSecret,
    /// The address of a webhook and its secret, to show once.
    shown: Option<(String, String)>,
}

/// Make ready what starts a proposed routine.
async fn ready(
    state: &AppState,
    company: Uuid,
    start: &ProposedStart,
    (zone, person): (Option<&str>, &str),
) -> Result<Ready, ApiError> {
    Ok(match start {
        ProposedStart::Schedule {
            cadence_label,
            cron_expression,
            ..
        } => {
            let zone = zone_of(&state.store, zone, person).await?;
            let next = next_fire_after(cron_expression, &zone, paperclip_domain::now());
            let next = next.ok_or_else(|| {
                ApiError::validation("invalid cron expression or no upcoming fire time")
            })?;
            Ready {
                label: cadence_label.clone(),
                zone: Some(zone),
                next: Some(next),
                ..Ready::default()
            }
        }
        ProposedStart::Webhook { caller } => {
            let (secret, sealed) = new_trigger_secret(state, company)?;
            let public_id = format!("rt_{}", Uuid::new_v4().simple());
            let address = webhook_url(state, &public_id);
            Ready {
                label: clip(&format!("Webhook: {caller}"), MOST_LABEL),
                public_id: Some(public_id),
                sealed: TriggerSecret::Own(sealed),
                shown: Some((address, secret)),
                ..Ready::default()
            }
        }
        ProposedStart::StandingCheck { .. } => Ready {
            label: "Standing check on each wake-up".to_owned(),
            ..Ready::default()
        },
    })
}

/// The person accepts: the routine is made, with what starts it.
async fn accept(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue, card)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let (talk, card, _) = own(&state, &actor, (&issue, &card)).await?;
    let (store, company) = (&state.store, talk.company);
    let person = person(&state, &actor, company).await?;
    let body: Accept = sent(body)?;
    let task = store.task_to_repeat(company, talk.task).await?;
    let task = task.ok_or_else(|| ApiError::not_found("Issue not found"))?;
    assert_repeatable(&task, false)?;
    let found = store.get_interaction(company, talk.id, card).await?;
    let found = found.filter(|found| found["kind"] == AUTOMATION_PROPOSAL);
    let found = found.ok_or_else(|| halted(Halt::Missing))?;
    if found["status"] != "pending" {
        return Err(halted(Halt::Settled));
    }
    let proposal: Automation = serde_json::from_value(found["payload"].clone())
        .map_err(|err| ApiError::internal(format!("stored proposal: {err}")))?;
    check_assignee(&state, company, proposal.assignee_agent_id).await?;
    let asked = (body.timezone.as_deref(), person.as_str());
    let ready = ready(&state, company, &proposal.trigger, asked).await?;
    let (kind, cron, signing) = match &proposal.trigger {
        ProposedStart::Schedule {
            cron_expression, ..
        } => ("schedule", Some(cron_expression.as_str()), None),
        ProposedStart::Webhook { .. } => ("webhook", None, Some(SIGNING)),
        ProposedStart::StandingCheck { .. } => (STANDING_CHECK, None, None),
    };
    let trigger = NewRoutineTrigger {
        kind,
        label: Some(&ready.label),
        cron_expression: cron,
        timezone: ready.zone.as_deref(),
        next_run_at: ready.next,
        public_id: ready.public_id.as_deref(),
        secret: ready.sealed,
        signing_mode: signing,
        ..NewRoutineTrigger::default()
    };
    let (scope, by) = (require_read_scope(&actor)?, issue_creator(&actor));
    let address = ready.shown.as_ref().map(|(address, _)| address.as_str());
    let made = store.accept_automation(&talk, card, (&trigger, address), (&person, &scope, &by));
    let made = made.await.map_err(named_missing)?;
    let made = made.map_err(|halt| match halt {
        Halt::Automated(routine) => offers::refused(Refused::Repeats(routine)),
        halt => halted(halt),
    })?;
    // It is made, and a secret is shown only here, so nothing that fails from
    // here on keeps the answer back.
    let routine = json!({
        "id": made.routine,
        "companyId": company,
        "title": proposal.title,
        "assigneeAgentId": proposal.assignee_agent_id,
        "projectId": proposal.project_id,
        "status": "active",
    });
    let details = json!({
        "title": proposal.title,
        "assigneeAgentId": proposal.assignee_agent_id,
        "sourceIssueId": talk.task,
        "automationProposalInteractionId": card,
    });
    warn_unlogged(tell_made(&state, &actor, (&routine, &made), details).await);
    let action = "issue.thread_interaction_accepted";
    let more = json!({
        "routineId": made.routine, "triggerKind": kind, "responsibilityIds": made.under(),
    });
    tell_card(&state, &actor, &talk, (action, card, "accepted"), more).await;
    let shown = json!({
        "interaction": or_null(interaction_shown(&state, company, talk.id, card).await),
        "routine": {
            "id": made.routine,
            "title": proposal.title,
            "assigneeAgentId": proposal.assignee_agent_id,
            "projectId": proposal.project_id,
            "status": "active",
        },
        "webhook": ready.shown.map(|(address, secret)| json!({
            "url": address, "secret": secret, "signingMode": SIGNING,
        })),
    });
    let mut answer = Json(shown).into_response();
    let headers = answer.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(answer)
}

async fn decline(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue, card)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Answer {
    let (talk, card, person) = own(&state, &actor, (&issue, &card)).await?;
    if body.is_some_and(|Json(body)| body != json!({})) {
        return Err(ApiError::validation("request body must be empty"));
    }
    let done = state.store.decline_automation(&talk, card, &person);
    done.await?.map_err(halted)?;
    let shown = interaction_shown(&state, talk.company, talk.id, card).await?;
    let action = "issue.thread_interaction_rejected";
    tell_card(&state, &actor, &talk, (action, card, "rejected"), json!({})).await;
    Ok(Json(shown))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_mcp4::read_issue_interactions;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::automation_guidance::{self, AS_CHECK, BY_WEBHOOK, ON_SCHEDULE};

    const WAKES: &str = r#"{"heartbeat":{"enabled":true,"intervalSec":1800}}"#;

    fn example(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    impl World {
        async fn talks_over(&self, by: &Actor, task: Uuid, body: Value) -> Made {
            let (state, path) = (State(self.state.clone()), Path(task.to_string()));
            begin(state, by.clone(), path, Json(body)).await
        }

        async fn seen_talk(&self, by: &Actor, task: Uuid) -> Answer {
            let (state, path) = (State(self.state.clone()), Path(task.to_string()));
            read_state(state, by.clone(), path).await
        }

        async fn plans(&self, by: &Actor, talk: Uuid, body: Value) -> Made {
            let (state, path) = (State(self.state.clone()), Path(talk.to_string()));
            propose(state, by.clone(), path, Json(body)).await
        }

        async fn takes_plan(
            &self,
            by: &Actor,
            (talk, card): (Uuid, Uuid),
            body: Value,
        ) -> Result<Value, ApiError> {
            let state = State(self.state.clone());
            let path = Path((talk.to_string(), card.to_string()));
            let answer = accept(state, by.clone(), path, Json(body)).await?;
            assert_eq!(answer.headers()[header::CACHE_CONTROL], "no-store");
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
            Ok(serde_json::from_slice(&body.unwrap()).unwrap())
        }

        async fn leaves_plan(&self, by: &Actor, (talk, card): (Uuid, Uuid)) -> Answer {
            let state = State(self.state.clone());
            let path = Path((talk.to_string(), card.to_string()));
            decline(state, by.clone(), path, None).await
        }

        /// Ann begins to talk about automating this task, which wakes the
        /// agent. The conversation, and the agent in a run on it.
        async fn planning(&self, task: Uuid) -> (Uuid, Actor) {
            let begun = self.talks_over(&self.ann, task, json!({})).await;
            let (status, Json(shown)) = begun.unwrap();
            assert_eq!(
                (status, &shown["state"]),
                (StatusCode::CREATED, &json!("discussing"))
            );
            let talk = id_in(&shown["conversation"]["issueId"]);
            let store = &self.state.store;
            let run = store.claim_next_run(self.writer).await.unwrap().unwrap();
            assert_eq!(run.issue_id, Some(talk));
            self.end_runs().await;
            (talk, self.at_work(talk, &self.ann).await)
        }

        /// What the agent is told in this conversation.
        async fn briefed(&self, agent: &Actor, talk: Uuid) -> Option<String> {
            let Actor::Agent { run_id, .. } = agent else {
                unreachable!("an agent is at work");
            };
            let store = &self.state.store;
            let run = store.get_run(run_id.unwrap()).await.unwrap();
            let told = automation_guidance::for_run(store, &run, talk).await;
            told.unwrap()
        }
    }

    #[tokio::test]
    async fn a_task_is_talked_about_and_automated() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Support", "active").await;
        let task = w.task("Triage tickets", "todo", &w.ann, false).await;
        let item = json!({ "items": [{ "kind": "task", "id": task }] });
        let _ = w.put_under(&w.ann, duty, item).await.unwrap();
        assert_eq!(w.seen_talk(&w.ann, task).await.unwrap()["state"], "none");
        let (talk, agent) = w.planning(task).await;
        // Once more it is the same one.
        let (status, again) = w.talks_over(&w.ann, task, json!({})).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(id_in(&again["conversation"]["issueId"]), talk);
        assert_eq!(again["conversation"]["title"], "Automate “Triage tickets”");
        assert_eq!(again["defaultAgentId"], json!(w.writer));
        let told = w.briefed(&agent, talk).await.unwrap();
        assert!(told.contains("- Title: Triage tickets"), "{told}");
        assert!(told.contains("responsibilities: Support\n"), "{told}");
        assert!(told.contains("standing_check is not available"), "{told}");
        assert!(!told.contains("Your proposals"), "{told}");

        let first = w.plans(&agent, talk, example(ON_SCHEDULE)).await;
        let (_, Json(first)) = first.unwrap();
        assert_eq!(first["title"], "Proposed automation");
        assert_eq!(
            first["summary"],
            "Send the weekly investor update · Every Friday at 4 PM"
        );
        assert_eq!(
            first["payload"]["filedUnder"],
            json!([{ "id": duty, "title": "Support" }])
        );
        let second = w.plans(&agent, talk, example(BY_WEBHOOK)).await;
        let (_, Json(second)) = second.unwrap();
        let (first, second) = (id_in(&first["id"]), id_in(&second["id"]));
        let stale = w.takes_plan(&w.ann, (talk, first), json!({})).await;
        assert_eq!(status_of(stale), 409);
        // It stays when the agent is done.
        w.run(
            "UPDATE issues SET status = 'done' WHERE id = ?",
            &[&talk.to_string()],
        )
        .await;
        let shown = w.seen_talk(&w.ann, task).await.unwrap();
        assert_eq!(shown["state"], "proposal_waiting");
        assert_eq!(id_in(&shown["proposal"]["id"]), second);
        let issue = w.state.store.get_issue(talk).await.unwrap();
        let cards = read_issue_interactions(&w.state, &issue).await.unwrap();
        assert!(cards.iter().any(|card| card["status"] == "pending"));

        let done = w.takes_plan(&w.ann, (talk, second), json!({})).await;
        let done = done.unwrap();
        let secret = done["webhook"]["secret"].as_str().unwrap();
        assert_eq!(done["webhook"]["signingMode"], "bearer");
        let result = &done["interaction"]["result"];
        assert_eq!(result["webhookUrl"], done["webhook"]["url"]);
        assert_eq!(result["responsibilityIds"], json!([duty]));
        assert!(!result.to_string().contains(secret));
        let routine = id_in(&done["routine"]["id"]);
        let made = w.state.store.get_routine(routine).await.unwrap();
        assert_eq!(made["assigneeAgentId"], json!(w.writer));
        assert_eq!(made["status"], "active");
        let says = made["description"].as_str().unwrap();
        assert!(
            says.ends_with("\n\nStarted by a webhook: The help desk, each time a ticket is opened"),
            "{says}"
        );
        let trigger = id_in(&result["triggerId"]);
        let trigger = w.state.store.get_routine_trigger(trigger).await.unwrap();
        let trigger = trigger.unwrap();
        assert_eq!((trigger.kind.as_str(), trigger.enabled), ("webhook", true));
        assert!(!trigger.shown.to_string().contains(secret));

        assert_eq!(w.seen_talk(&w.ann, task).await.unwrap()["state"], "settled");
        for answer in [
            status_of(w.takes_plan(&w.ann, (talk, second), json!({})).await),
            status_of(w.plans(&agent, talk, example(ON_SCHEDULE)).await),
            status_of(w.talks_over(&w.ann, task, json!({})).await),
        ] {
            assert_eq!(answer, 409);
        }
    }

    #[tokio::test]
    async fn a_schedule_and_a_check_are_set_up() {
        let w = World::new().await;
        w.duties_on().await;
        let task = w.task("Report", "todo", &w.ann, false).await;
        let (talk, agent) = w.planning(task).await;
        let (_, Json(card)) = w.plans(&agent, talk, example(ON_SCHEDULE)).await.unwrap();
        let card = (talk, id_in(&card["id"]));
        let lost = w.takes_plan(&w.ann, card, json!({ "timezone": "Mars/Base" }));
        assert_eq!(status_of(lost.await), 422);
        let paris = json!({ "timezone": "Europe/Paris" });
        let done = w.takes_plan(&w.ann, card, paris).await.unwrap();
        assert_eq!(done["webhook"], Value::Null);
        let result = &done["interaction"]["result"];
        assert_eq!(
            [&result["cadenceLabel"], &result["timezone"]],
            ["Every Friday at 4 PM", "Europe/Paris"]
        );

        w.end_runs().await;
        let task = w.task("Chase them", "todo", &w.ann, false).await;
        let (talk, agent) = w.planning(task).await;
        let never = w.plans(&agent, talk, example(AS_CHECK)).await;
        assert_eq!(status_of(never), 422);
        w.run("UPDATE agents SET runtime_config = ?", &[WAKES])
            .await;
        let told = w.briefed(&agent, talk).await.unwrap();
        assert!(told.contains("wakes you (every 30 minutes)"), "{told}");
        assert!(told.contains(AS_CHECK), "{told}");
        let (_, Json(card)) = w.plans(&agent, talk, example(AS_CHECK)).await.unwrap();
        let start = card["payload"]["startLabel"].as_str().unwrap();
        assert!(start.starts_with("Each time ") && start.ends_with(" wakes up"));
        let card = (talk, id_in(&card["id"]));
        let _ = w.leaves_plan(&w.ann, card).await.unwrap();
        assert_eq!(
            w.seen_talk(&w.ann, task).await.unwrap()["state"],
            "discussing"
        );
        let told = w.briefed(&agent, talk).await.unwrap();
        assert!(told.contains("the person said it is not right"), "{told}");
        assert_eq!(status_of(w.leaves_plan(&w.ann, card).await), 409);
        let (_, Json(card)) = w.plans(&agent, talk, example(AS_CHECK)).await.unwrap();
        let card = (talk, id_in(&card["id"]));
        let done = w.takes_plan(&w.ann, card, json!({})).await.unwrap();
        let checks = w.state.store.standing_checks(w.company, w.writer).await;
        let checks: Vec<_> = checks.unwrap().into_iter().map(|one| one.routine).collect();
        assert_eq!(checks, [done["routine"]["id"].as_str().unwrap()]);
    }

    #[tokio::test]
    async fn an_automation_is_only_between_its_person_and_the_agent() {
        let w = World::new().await;
        let task = w.task("Report", "todo", &w.ann, false).await;
        assert_eq!(status_of(w.seen_talk(&w.ann, task).await), 404);
        w.duties_on().await;
        let (talk, agent) = w.planning(task).await;
        // Others see the task, and nothing of the conversation.
        let theirs = w.seen_talk(&w.ben, task).await.unwrap();
        assert_eq!(
            [&theirs["state"], &theirs["conversation"]],
            [&json!("none"), &Value::Null]
        );
        assert_eq!(status_of(w.seen_talk(&agent, task).await), 403);
        let by_hand = w.plans(&w.ann, talk, example(ON_SCHEDULE)).await;
        assert_eq!(status_of(by_hand), 403);
        let elsewhere = w.plans(&agent, task, example(ON_SCHEDULE)).await;
        assert_eq!(status_of(elsewhere), 422);
        let (_, Json(card)) = w.plans(&agent, talk, example(ON_SCHEDULE)).await.unwrap();
        let card = (talk, id_in(&card["id"]));
        assert_eq!(status_of(w.takes_plan(&w.ben, card, json!({})).await), 404);
        assert_eq!(status_of(w.leaves_plan(&w.ben, card).await), 404);
        assert_eq!(status_of(w.takes_plan(&agent, card, json!({})).await), 403);

        // The task is made private meanwhile: no routine, and nothing told.
        w.run(
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            &[&task.to_string()],
        )
        .await;
        assert_eq!(status_of(w.takes_plan(&w.ann, card, json!({})).await), 422);
        assert_eq!(w.briefed(&agent, talk).await, None);
        w.run(
            "UPDATE issues SET visibility = 'open', status = 'cancelled' WHERE id = ?",
            &[&task.to_string()],
        )
        .await;
        assert_eq!(status_of(w.takes_plan(&w.ann, card, json!({})).await), 409);
        w.distrust().await;
        let late = w.plans(&agent, talk, example(ON_SCHEDULE)).await;
        assert_eq!(status_of(late), 403);
    }

    #[tokio::test]
    async fn some_tasks_are_not_automated() {
        let w = World::new().await;
        w.duties_on().await;
        let secret = w.task("Secret", "todo", &w.ann, true).await;
        let gone = w.task("Gone", "cancelled", &w.ann, false).await;
        let made = w.task("Made", "todo", &w.ann, false).await;
        w.run(
            "UPDATE issues SET origin_kind = 'routine_execution' WHERE id = ?",
            &[&made.to_string()],
        )
        .await;
        for (task, status) in [(secret, 422), (gone, 409), (made, 422)] {
            let begun = w.talks_over(&w.ann, task, json!({})).await;
            assert_eq!(status_of(begun), status);
        }
        let task = w.task("Report", "todo", &w.ann, false).await;
        let nobody = json!({ "agentId": Uuid::now_v7() });
        let missing = status_of(w.talks_over(&w.ann, task, nobody).await);
        assert!(matches!(missing, 403 | 404), "{missing}");
        w.distrust().await;
        let none = w.talks_over(&w.ann, task, json!({})).await;
        assert_eq!(status_of(none), 422);
        assert_eq!(
            w.seen_talk(&w.ann, task).await.unwrap()["defaultAgentId"],
            Value::Null
        );
    }

    #[test]
    fn a_proposal_has_one_start_and_no_places() {
        let checked = |body: Value| {
            let body: Proposed = sent(body)?;
            plain("title", &body.title, MOST_TITLE)?;
            body.trigger.checked("Max").map(|(_, label)| label)
        };
        for (text, label) in [
            (ON_SCHEDULE, "Every Friday at 4 PM"),
            (BY_WEBHOOK, "When another system calls it"),
            (AS_CHECK, "Each time Max wakes up"),
        ] {
            assert_eq!(checked(example(text)).unwrap(), label);
        }
        let with =
            |trigger: Value| json!({ "title": "T", "instructions": "I", "trigger": trigger });
        for wrong in [
            json!({ "kind": "cron" }),
            json!({ "kind": "webhook" }),
            json!({ "kind": "webhook", "caller": " " }),
            json!({ "kind": "webhook", "caller": "The {{desk}}" }),
            json!({ "kind": "webhook", "caller": "Desk", "secret": "mine" }),
            json!({ "kind": "standing_check", "lookFor": "Late ones" }),
            json!({ "kind": "schedule", "cadence": { "frequency": "weekly", "time": "08:00" } }),
        ] {
            assert!(checked(with(wrong.clone())).is_err(), "{wrong}");
        }
        assert_eq!(clip("ééé", 3), "ééé");
        assert_eq!(clip("éééé", 3), "éé…");
    }
}
