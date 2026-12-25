//! Agreeing with an agent how a responsibility is measured (W4-26; TS
//! `routes/responsibility-bars.ts`). Plan:
//! `docs/plans/parity/w4-26-bar-conversations.md`.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use paperclip_db::bar_talks::{NewTalk, PROPOSAL, Proposal, ProposedBar, Talk};
use paperclip_db::dashboard_talks::Refusal;
use paperclip_db::responsibility_metrics::{MOST_SUPPORTING, NewMetric};
use paperclip_domain::Issue;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::responsibility_bars as bars;
use crate::routes_access::can_assign_agent;
use crate::routes_dashboard_talks::{can_talk, is_board, wrong};
use crate::routes_issues::{load_issue_by_ref, sync_issue_title_description};
use crate::routes_mcp4::interaction_shown;
use crate::routes_privacy::note_change;
use crate::routes_responsibility::{
    LoadedResponsibility, assert_enabled, detail_of, load_responsibility,
};
use crate::routes_responsibility_metrics::{
    Definition, Direction, Display, Sent, assert_drawn, bar_displays, beside, number, words,
};
use crate::routes_responsibility_work::{id_of, sent, wake_assigned};
use crate::services::authorization::issue_creator;
use crate::services::trust_preset::agent_has_standard_trust;

type Answer = Result<Json<Value>, ApiError>;
type Made = Result<(StatusCode, Json<Value>), ApiError>;

const MOST_STANDARD: usize = 1000;
const MOST_EVIDENCE: usize = 1000;
const MOST_MESSAGE: usize = 500;
/// So long is the title of a task at most, in characters.
const MOST_TITLE: usize = 200;

/// What a bar is made of, as the activity log names it.
const BAR_FIELDS: [&str; 8] = [
    "standard",
    "metricKind",
    "metricName",
    "metricUnit",
    "metricDirection",
    "metricTarget",
    "metricLow",
    "metricHigh",
];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/responsibilities/{id}/bar-conversation",
            get(read_state).post(begin),
        )
        .route("/api/issues/{id}/bar-proposals", post(propose))
        .route(
            "/api/issues/{id}/bar-proposals/{interactionId}/accept",
            post(accept),
        )
        .route(
            "/api/issues/{id}/bar-proposals/{interactionId}/decline",
            post(decline),
        )
}

fn conflict(what: &str, code: &str) -> ApiError {
    ApiError::detailed(StatusCode::CONFLICT, what, code, json!({}))
}

fn refused(refusal: Refusal) -> ApiError {
    match refusal {
        Refusal::Missing => ApiError::not_found("Interaction not found"),
        Refusal::Cancelled => conflict(
            "This bar conversation was cancelled",
            "responsibility_bar_conversation_cancelled",
        ),
        Refusal::NotYours => {
            ApiError::forbidden("Only the agent in this bar conversation can propose a bar")
        }
        Refusal::Settled => conflict(
            "Interaction has already been resolved",
            "interaction_already_resolved",
        ),
        Refusal::Stale(what) => conflict(&what, "responsibility_bar_responsibility_closed"),
    }
}

/// The agent that a new conversation is with, when nobody names one. It has
/// standard trust, as no other may hold the conversation.
async fn usual_agent(
    state: &AppState,
    loaded: &LoadedResponsibility,
) -> Result<Option<Uuid>, ApiError> {
    let runs_it = loaded.row["runByAgentId"].as_str();
    let runs_it = runs_it.and_then(|id| Uuid::parse_str(id).ok());
    let (store, company) = (&state.store, loaded.company_id);
    for agent in store.bar_talk_agents(company, runs_it).await? {
        if agent_has_standard_trust(store, company, agent, None).await? {
            return Ok(Some(agent));
        }
    }
    Ok(None)
}

async fn read_state(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Answer {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, false).await?;
    is_board(&actor)?;
    Ok(Json(state_of(&state, &loaded, id_of(&id)?).await?))
}

/// How the conversation about a bar stands.
async fn state_of(
    state: &AppState,
    loaded: &LoadedResponsibility,
    id: Uuid,
) -> Result<Value, ApiError> {
    let (store, company) = (&state.store, loaded.company_id);
    let talk = store.latest_bar_talk(company, id).await?;
    let latest = match &talk {
        Some(talk) => store.latest_bar_proposal(talk).await?,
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
        "responsibilityId": id,
        "state": stands,
        "defaultAgentId": usual_agent(state, loaded).await?,
        "conversation": talk,
        "proposal": proposal,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Begin {
    agent_id: Option<Uuid>,
}

/// Open the conversation about a bar: the one that is open or has a proposal
/// that waits, else a new one.
async fn begin(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Made {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, false).await?;
    is_board(&actor)?;
    let body: Begin = sent(body)?;
    let (store, company, id) = (&state.store, loaded.company_id, id_of(&id)?);
    if !matches!(loaded.row["status"].as_str(), Some("proposed" | "active")) {
        return Err(conflict(
            "This responsibility is no longer proposed or active, so its bar cannot change",
            "responsibility_bar_responsibility_closed",
        ));
    }
    let agent = match body.agent_id {
        Some(agent) => Some(agent),
        None => usual_agent(&state, &loaded).await?,
    };
    if let Some(agent) = agent
        && !can_assign_agent(&state, &actor, company, agent).await?
    {
        return Err(ApiError::forbidden("You cannot assign work to this agent"));
    }
    if is_open(&state, company, id).await? {
        let shown = state_of(&state, &loaded, id).await?;
        return Ok((StatusCode::OK, Json(shown)));
    }
    let agent = agent.ok_or_else(|| {
        wrong(
            "No agent in this company can talk this through; edit the bar by hand",
            "responsibility_bar_no_agent",
        )
    })?;
    if !can_talk(&state, company, agent).await?
        || !agent_has_standard_trust(store, company, agent, None).await?
    {
        return Err(wrong(
            "That agent is not taking work right now; choose another or edit the bar by hand",
            "responsibility_bar_agent_unavailable",
        ));
    }
    let said = |key: &str| loaded.row[key].as_str().map(str::trim).unwrap_or_default();
    let has_bar = !said("standard").is_empty() && !said("metricName").is_empty();
    let name = said("title");
    let (verb, wish) = match has_bar {
        true => (
            "Edit",
            format!(
                "Let's look again at how success is measured for **{name}**. Ask me what you \
                 need, then propose a new bar I can accept with one tap."
            ),
        ),
        false => (
            "Set",
            format!(
                "Let's agree how success is measured for **{name}**. Ask me what you need, then \
                 propose a bar I can accept with one tap."
            ),
        ),
    };
    let title = format!("{verb} the bar for {name}");
    let title: String = title.chars().take(MOST_TITLE).collect();
    let prefix = store.get_company(company).await?.issue_prefix;
    let description = format!("{wish}\n\n[Back to {name}](/{prefix}/responsibilities/{id})");
    let by = issue_creator(&actor);
    let new = NewTalk {
        agent,
        title: &title,
        description: &description,
        by: &by,
    };
    let begun = store.begin_bar_talk((company, &loaded.owner), id, &new);
    let (talk, is_new) = begun.await?.map_err(refused)?;
    if is_new {
        tell_of(&state, &actor, &talk).await?;
    }
    let shown = state_of(&state, &loaded, id).await?;
    let status = match is_new {
        true => StatusCode::CREATED,
        false => StatusCode::OK,
    };
    Ok((status, Json(shown)))
}

async fn is_open(state: &AppState, company: Uuid, id: Uuid) -> Result<bool, ApiError> {
    let store = &state.store;
    let Some(talk) = store.latest_bar_talk(company, id).await? else {
        return Ok(false);
    };
    if !talk.is_closed() {
        return Ok(true);
    }
    let latest = store.latest_bar_proposal(&talk).await?;
    Ok(latest.is_some_and(|(_, status)| status == "pending"))
}

/// The conversation is there: log it, and wake the agent.
async fn tell_of(state: &AppState, actor: &Actor, talk: &Talk) -> Result<(), ApiError> {
    let issue = state.store.get_issue(talk.id).await?;
    if let Err(err) = sync_issue_title_description(state, &issue).await {
        tracing::error!(?err, issue = %issue.id, "references of a conversation not kept");
    }
    let (company, about) = (talk.company, talk.responsibility);
    let details = json!({
        "title": talk.title, "identifier": talk.identifier, "responsibilityId": about,
    });
    let on = ("issue", talk.id);
    note_change(state, actor, company, "issue.created", on, &details).await;
    let details = json!({
        "issueId": talk.id, "identifier": talk.identifier, "agentId": talk.agent,
    });
    let action = "responsibility.bar_conversation_started";
    let on = ("responsibility", about);
    note_change(state, actor, company, action, on, &details).await;
    wake_assigned(state, actor, &issue, "responsibility.bar_conversation").await;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Proposed {
    /// The bar, as a sentence.
    standard: String,
    metric_kind: String,
    metric_name: String,
    metric_unit: Option<String>,
    metric_direction: Option<Direction>,
    metric_target: Option<f64>,
    metric_low: Option<f64>,
    metric_high: Option<f64>,
    metric_current: Option<Sent>,
    current_evidence: Option<String>,
    message: Option<String>,
    primary_display: Option<Display>,
    metrics: Option<Vec<Definition>>,
}

impl Proposed {
    /// The proposal for this responsibility, with the words it is shown in.
    fn on(self, id: Uuid, title: &str) -> Result<Proposal, ApiError> {
        let invalid = |what: &str| ApiError::validation(what.to_owned());
        let value = |key: &str, value: Option<f64>| -> Result<_, ApiError> {
            value.map(|value| number(key, value)).transpose()
        };
        let text = |key: &str, text: &Option<String>, most: usize| -> Result<_, ApiError> {
            let text = text.as_deref().map(|text| words(key, text, most));
            text.transpose()
        };
        let template = bars::template_for(&self.metric_kind).ok_or_else(|| {
            invalid("metricKind must be one of volume, percentage, yes_no, range")
        })?;
        let direction = self.metric_direction.map(|one| one.as_str().to_owned());
        let input = bars::NormalizedBarInput {
            standard: words("standard", &self.standard, MOST_STANDARD)?,
            metric_kind: self.metric_kind,
            metric_name: words("metricName", &self.metric_name, 200)?,
            metric_unit: text("metricUnit", &self.metric_unit, 40)?,
            metric_direction: direction,
            metric_target: value("metricTarget", self.metric_target)?,
            metric_low: value("metricLow", self.metric_low)?,
            metric_high: value("metricHigh", self.metric_high)?,
        };
        let reading = self.metric_current.map(|one| one.reading("metricCurrent"));
        let reading = reading.transpose()?;
        let problems = bars::bar_issues(
            &bars::BarInput {
                metric_kind: input.metric_kind.clone(),
                metric_unit: input.metric_unit.clone(),
                metric_direction: input.metric_direction.clone(),
                metric_target: input.metric_target,
                metric_low: input.metric_low,
                metric_high: input.metric_high,
                metric_current: reading,
            },
            true,
        );
        if !problems.is_empty() {
            let problems: Vec<String> = problems.into_iter().map(|one| one.message).collect();
            return Err(ApiError::validation(problems.join("; ")));
        }
        let evidence = text("currentEvidence", &self.current_evidence, MOST_EVIDENCE)?;
        if reading.is_some() && evidence.is_none() {
            return Err(invalid(
                "Say how you got the reading in currentEvidence, or leave metricCurrent out",
            ));
        }
        let display = self.primary_display.map(Display::as_str);
        if let Some(display) = display {
            assert_drawn("This bar's metric", display, bar_displays(template.kind))?;
        }
        let metrics = self
            .metrics
            .map(|all| beside(Some(&input.metric_name), all));
        let metrics = metrics.transpose()?;
        let is_unproven =
            |metric: &NewMetric| !metric.readings.is_empty() && metric.evidence.is_none();
        if metrics.iter().flatten().any(is_unproven) {
            return Err(invalid(
                "Say how you got the starting readings in readingsEvidence, or leave readings out",
            ));
        }
        let bar = bars::normalize_bar(&input);
        let metric = bars::BarMetric {
            kind: template.kind,
            name: bar.metric_name.clone(),
            unit: bar.metric_unit.clone(),
            direction: bar.metric_direction.clone(),
            target: bar.metric_target,
            low: bar.metric_low,
            high: bar.metric_high,
        };
        let incomplete = || invalid("The proposed bar is incomplete for its template");
        let current = bars::normalize_reading(reading);
        let preview = current.map(|current| {
            let share = bars::attainment(&metric, Some(current));
            json!({
                "health": bars::health_from_attainment(share),
                "statusSentence": bars::status_sentence(Some(&metric), Some(current)),
            })
        });
        Ok(Proposal {
            version: 1,
            responsibility_id: id,
            responsibility_title: title.to_owned(),
            metric_current: current,
            current_evidence: evidence.filter(|_| current.is_some()),
            message: text("message", &self.message, MOST_MESSAGE)?,
            template_label: template.label.to_owned(),
            target_label: bars::target_text(&metric).ok_or_else(incomplete)?,
            reading_label: current.map(|current| bars::reading_text(&metric, current)),
            status_rule: bars::status_rule(&metric).ok_or_else(incomplete)?,
            preview,
            primary_display: display.map(str::to_owned),
            metrics,
            bar: ProposedBar {
                standard: bar.standard,
                metric_kind: bar.metric_kind,
                metric_name: bar.metric_name,
                metric_unit: bar.metric_unit,
                metric_direction: bar.metric_direction,
                metric_target: bar.metric_target,
                metric_low: bar.metric_low,
                metric_high: bar.metric_high,
            },
        })
    }
}

/// The conversation that a task is, for who may read it.
async fn conversation(
    state: &AppState,
    actor: &Actor,
    issue: &str,
) -> Result<(Issue, Option<Talk>), ApiError> {
    assert_enabled(state).await?;
    let issue = load_issue_by_ref(state, actor, issue).await?;
    let talk = state.store.bar_talk(issue.id).await?;
    Ok((issue, talk))
}

fn not_a_talk() -> ApiError {
    wrong(
        "A bar can only be proposed in a responsibility's bar conversation",
        "responsibility_bar_not_bar_conversation",
    )
}

/// The agent proposes. Nothing changes by it.
async fn propose(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue): Path<String>,
    Json(body): Json<Value>,
) -> Made {
    let (_, talk) = conversation(&state, &actor, &issue).await?;
    let Actor::Agent {
        agent_id, run_id, ..
    } = &actor
    else {
        return Err(refused(Refusal::NotYours));
    };
    let body: Proposed = sent(body)?;
    let talk = talk.ok_or_else(not_a_talk)?;
    if talk.status == "cancelled" {
        return Err(refused(Refusal::Cancelled));
    }
    let store = &state.store;
    if talk.agent != Some(*agent_id)
        || !agent_has_standard_trust(store, talk.company, *agent_id, *run_id).await?
    {
        return Err(refused(Refusal::NotYours));
    }
    let row = store.get_responsibility(talk.responsibility).await;
    let row = row.map_err(crate::routes_responsibility_work::named_missing)?;
    let title = row["title"].as_str().unwrap_or_default();
    let proposal = body.on(talk.responsibility, title)?;
    let made = store.propose_bar(&talk, (*agent_id, *run_id), &proposal);
    let (card, replaced) = made.await?.map_err(refused)?;
    let details = json!({
        "interactionId": card,
        "interactionKind": PROPOSAL,
        "interactionStatus": "pending",
        "responsibilityId": talk.responsibility,
        "replacedInteractionIds": replaced,
    });
    let on = ("issue", talk.id);
    let action = "issue.thread_interaction_created";
    note_change(&state, &actor, talk.company, action, on, &details).await;
    let shown = interaction_shown(&state, talk.company, talk.id, card).await?;
    Ok((StatusCode::CREATED, Json(shown)))
}

/// The conversation about a responsibility of the caller's own.
async fn own(
    state: &AppState,
    actor: &Actor,
    (issue, card): (&str, &str),
) -> Result<(Talk, Uuid, LoadedResponsibility), ApiError> {
    let (_, talk) = conversation(state, actor, issue).await?;
    is_board(actor)?;
    let talk = talk.ok_or_else(not_a_talk)?;
    let id = talk.responsibility.to_string();
    let loaded = load_responsibility(state, actor, &id, true).await?;
    let card = Uuid::parse_str(card);
    let card = card.map_err(|_| refused(Refusal::Missing))?;
    Ok((talk, card, loaded))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Accept {
    /// The metrics beside the bar's own to set, by their place in the
    /// proposal. All when it is left out.
    keep_metrics: Option<Vec<usize>>,
}

/// The metrics to set. `there` is how many the proposal has, when it has a
/// say in them.
fn kept(there: Option<usize>, asked: Vec<usize>) -> Result<BTreeSet<usize>, ApiError> {
    let keep: BTreeSet<usize> = asked.iter().copied().collect();
    if keep.len() != asked.len() || keep.last().is_some_and(|last| *last >= MOST_SUPPORTING) {
        return Err(ApiError::validation(format!(
            "keepMetrics lists each kept metric once, by its place from 0 to {}",
            MOST_SUPPORTING - 1
        )));
    }
    let code = "responsibility_bar_keep_metrics_invalid";
    match (there, keep.last()) {
        (None, Some(_)) => Err(wrong(
            "This proposal carries no supporting metrics to keep",
            code,
        )),
        (Some(there), Some(last)) if *last >= there => Err(wrong(
            "keepMetrics names a supporting metric the proposal does not have",
            code,
        )),
        _ => Ok(keep),
    }
}

async fn accept(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue, card)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Answer {
    let (talk, card, loaded) = own(&state, &actor, (&issue, &card)).await?;
    let body: Accept = sent(body)?;
    let (store, company) = (&state.store, talk.company);
    let found = store.get_interaction(company, talk.id, card).await?;
    let found = found.filter(|found| found["kind"] == PROPOSAL);
    let found = found.ok_or_else(|| refused(Refusal::Missing))?;
    let there = found["payload"]["metrics"].as_array().map(Vec::len);
    let keep = body.keep_metrics.map(|asked| kept(there, asked));
    let keep = keep.transpose()?;
    let done = store.accept_bar(&talk, &loaded.owner, card, keep.as_ref());
    let done = done.await?.map_err(refused)?;
    let (before, after) = (&done.before, &done.after);
    let on = ("responsibility", talk.responsibility);
    let changed = BAR_FIELDS
        .iter()
        .filter(|key| before[**key] != after[**key]);
    let details = json!({
        "fields": changed.collect::<Vec<_>>(),
        "fromMetricKind": before["metricKind"],
        "toMetricKind": after["metricKind"],
        "standard": after["standard"],
        "source": "bar_conversation",
        "issueId": talk.id,
        "interactionId": card,
    });
    let action = "responsibility.bar_updated";
    note_change(&state, &actor, company, action, on, &details).await;
    if before["metricCurrent"] != after["metricCurrent"] {
        let details = json!({
            "metricName": after["metricName"],
            "from": before["metricCurrent"],
            "to": after["metricCurrent"],
        });
        let action = "responsibility.metric_updated";
        note_change(&state, &actor, company, action, on, &details).await;
    }
    if done.metrics.is_some() || done.display.is_some() {
        let named = done.metrics.iter().flatten();
        let named = named.map(|metric| json!({ "title": metric.title, "display": metric.display }));
        let details = json!({
            "source": "bar_conversation",
            "issueId": talk.id,
            "interactionId": card,
            "primaryDisplay": done.display,
            "metrics": named.collect::<Vec<_>>(),
            "droppedMetrics": done.dropped,
        });
        let action = "responsibility.metrics_set";
        note_change(&state, &actor, company, action, on, &details).await;
    }
    let action = "issue.thread_interaction_accepted";
    let shown = settled(&state, &actor, &talk, card, action).await?;
    let id = talk.responsibility.to_string();
    let loaded = load_responsibility(&state, &actor, &id, false).await?;
    let detail = detail_of(&state, &actor, &loaded).await?;
    Ok(Json(
        json!({ "interaction": shown, "responsibility": detail }),
    ))
}

async fn decline(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue, card)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Answer {
    let (talk, card, loaded) = own(&state, &actor, (&issue, &card)).await?;
    if body.is_some_and(|Json(body)| body != json!({})) {
        return Err(ApiError::validation("request body must be empty"));
    }
    let done = state.store.decline_bar(&talk, card, &loaded.owner);
    done.await?.map_err(refused)?;
    let action = "issue.thread_interaction_rejected";
    let shown = settled(&state, &actor, &talk, card, action).await?;
    Ok(Json(shown))
}

/// The card as it is now, with an entry in the log about what became of it.
async fn settled(
    state: &AppState,
    actor: &Actor,
    talk: &Talk,
    card: Uuid,
    action: &str,
) -> Result<Value, ApiError> {
    let shown = interaction_shown(state, talk.company, talk.id, card).await?;
    let details = json!({
        "interactionId": card,
        "interactionKind": PROPOSAL,
        "interactionStatus": shown["status"],
        "responsibilityId": talk.responsibility,
    });
    let on = ("issue", talk.id);
    note_change(state, actor, talk.company, action, on, &details).await;
    Ok(shown)
}

#[cfg(test)]
mod tests {
    use paperclip_domain::AgentRole;

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_issues::board_user_id;
    use crate::routes_mcp4::{self, read_issue_interactions};
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::bar_guidance;

    impl World {
        async fn weighs(&self, by: &Actor, duty: Uuid, body: Value) -> Made {
            let (state, path) = (State(self.state.clone()), Path(duty.to_string()));
            begin(state, by.clone(), path, Json(body)).await
        }

        async fn weighed(&self, by: &Actor, duty: Uuid) -> Answer {
            let (state, path) = (State(self.state.clone()), Path(duty.to_string()));
            read_state(state, by.clone(), path).await
        }

        async fn offers(&self, by: &Actor, talk: Uuid, body: Value) -> Made {
            let (state, path) = (State(self.state.clone()), Path(talk.to_string()));
            propose(state, by.clone(), path, Json(body)).await
        }

        async fn takes_bar(&self, by: &Actor, (talk, card): (Uuid, Uuid), body: Value) -> Answer {
            let state = State(self.state.clone());
            let path = Path((talk.to_string(), card.to_string()));
            accept(state, by.clone(), path, Json(body)).await
        }

        async fn leaves_bar(&self, by: &Actor, (talk, card): (Uuid, Uuid)) -> Answer {
            let state = State(self.state.clone());
            let path = Path((talk.to_string(), card.to_string()));
            decline(state, by.clone(), path, None).await
        }

        /// Ann begins to talk about the bar of "Mail", which wakes the agent.
        /// That, the task, and the agent in a run on it.
        async fn weighing(&self) -> (Uuid, Uuid, Actor) {
            self.duties_on().await;
            let duty = self.duty(&self.ann, "Mail", "active").await;
            let begun = self.weighs(&self.ann, duty, json!({})).await;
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
            (duty, talk, self.at_work(talk, &self.ann).await)
        }

        /// The metrics of a responsibility, each with the values read.
        async fn gauges(&self, duty: Uuid) -> Vec<(i64, String, Vec<f64>)> {
            let found = self.state.store.responsibility_metrics(duty).await.unwrap();
            let values = |readings: &[Value]| {
                let values = readings.iter().map(|one| one["value"].as_f64().unwrap());
                values.collect()
            };
            found
                .iter()
                .map(|(metric, readings)| (metric.position, metric.title.clone(), values(readings)))
                .collect()
        }
    }

    /// A bar with two metrics beside it.
    fn answered() -> Value {
        json!({
            "standard": "Mail is answered within a day", "metricKind": "percentage",
            "metricName": "Mail answered in a day", "metricTarget": 90,
            "metricCurrent": 72, "currentEvidence": "Counted 50 mails",
            "message": "Here", "primaryDisplay": "line",
            "metrics": [
                { "title": "Mails waiting", "description": "In the inbox", "display": "number" },
                { "title": "Mails sent", "description": "Each week", "display": "bar",
                  "target": 5,
                  "readings": [
                      { "value": 4, "recordedAt": "2026-01-09T00:00:00Z" },
                      { "value": 3, "recordedAt": "2026-01-02T02:00:00+02:00" },
                  ],
                  "readingsEvidence": "Counted" },
            ],
        })
    }

    #[tokio::test]
    async fn a_bar_is_talked_about_and_accepted() {
        let w = World::new().await;
        let (duty, talk, agent) = w.weighing().await;
        let store = &w.state.store;
        // Once more it is the same one.
        let (status, again) = w.weighs(&w.ann, duty, json!({})).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(id_in(&again["conversation"]["issueId"]), talk);
        assert_eq!(again["defaultAgentId"], json!(w.writer));
        let issue = store.get_issue(talk).await.unwrap();
        assert_eq!(issue.title, "Set the bar for Mail");
        let Actor::Agent { run_id, .. } = &agent else {
            unreachable!("an agent is at work");
        };
        let run = store.get_run(run_id.unwrap()).await.unwrap();
        let told = bar_guidance::for_run(store, &run, talk).await;
        let told = told.unwrap().unwrap();
        assert!(told.contains("- Title: Mail\n"), "{told}");
        assert!(!told.contains("Your proposals"), "{told}");

        let (_, first) = w.offers(&agent, talk, answered()).await.unwrap();
        assert_eq!(
            (
                &first["title"],
                &first["summary"],
                &first["continuationPolicy"]
            ),
            (
                &json!("Proposed bar"),
                &json!("Mail is answered within a day"),
                &json!("none")
            )
        );
        let payload = &first["payload"];
        assert_eq!(payload["targetLabel"], "At least 90%");
        assert_eq!(payload["readingLabel"], "72%");
        assert_eq!(payload["templateLabel"], "Percentage");
        assert_eq!(
            payload["statusRule"],
            "On track at 90% or more; at risk from 68%"
        );
        assert_eq!(payload["preview"]["health"], "at_risk");
        let (_, second) = w.offers(&agent, talk, answered()).await.unwrap();
        let (first, second) = (id_in(&first["id"]), id_in(&second["id"]));
        let shown = w.weighed(&w.ann, duty).await.unwrap();
        assert_eq!(shown["state"], "proposal_waiting");
        assert_eq!(shown["proposal"]["id"], json!(second));
        // Nothing changed by it.
        let row = store.get_responsibility(duty).await.unwrap();
        assert_ne!(row["metricName"], "Mail answered in a day");

        // The card is still there when the agent is done.
        w.run(
            "UPDATE issues SET status = 'done' WHERE id = ?",
            &[&talk.to_string()],
        )
        .await;
        let issue = store.get_issue(talk).await.unwrap();
        let cards = read_issue_interactions(&w.state, &issue).await.unwrap();
        let card = cards.iter().find(|one| one["id"] == json!(second)).unwrap();
        assert_eq!(card["status"], "pending");
        let gone = w.takes_bar(&w.ann, (talk, first), json!({})).await;
        assert_eq!(status_of(gone), 409);
        for keep in [json!([0, 0]), json!([2]), json!([-1]), json!("all")] {
            let body = json!({ "keepMetrics": keep });
            let done = w.takes_bar(&w.ann, (talk, second), body).await;
            assert_eq!(status_of(done), 422);
        }
        let body = json!({ "keepMetrics": [1] });
        let done = w.takes_bar(&w.ann, (talk, second), body).await.unwrap();
        let result = &done["interaction"]["result"];
        assert_eq!(result["droppedMetrics"], json!(["Mails waiting"]));
        assert_eq!(result["responsibilityId"], json!(duty));
        let now = &done["responsibility"];
        assert_eq!(
            (&now["metricUnit"], &now["metricCurrent"], &now["health"]),
            (&json!("%"), &json!(72.0), &json!("at_risk"))
        );
        assert_eq!(now["standard"], "Mail is answered within a day");
        let measured = w.gauges(duty).await;
        let expected = [
            (0, "Mail answered in a day".to_owned(), vec![72.0]),
            (1, "Mails sent".to_owned(), vec![3.0, 4.0]),
        ];
        assert_eq!(measured, expected);
        let metrics = store.responsibility_metrics(duty).await.unwrap();
        assert_eq!(metrics[0].0.display, "line");
        for (metric, readings) in &metrics {
            assert_eq!(metric.by_agent, Some(w.writer.to_string()));
            assert_eq!(readings[0]["recordedByAgentId"], json!(w.writer));
        }
        // How each was read is kept with it.
        let notes: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT note FROM responsibility_metric_readings WHERE note IS NOT NULL \
             ORDER BY note",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(notes, ["Counted", "Counted 50 mails"]);
        let entries = w.entries("responsibility.bar_updated").await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["interactionId"], json!(second));
        let entries = w.entries("responsibility.metric_updated").await;
        assert_eq!(entries[0]["to"], json!(72.0));
        let entries = w.entries("responsibility.metrics_set").await;
        assert_eq!(entries[0]["droppedMetrics"], json!(["Mails waiting"]));
        let shown = w.weighed(&w.ann, duty).await.unwrap();
        assert_eq!(
            (&shown["state"], &shown["proposal"]),
            (&json!("settled"), &Value::Null)
        );
        let twice = w.takes_bar(&w.ann, (talk, second), json!({})).await;
        assert_eq!(status_of(twice), 409);
        let told = bar_guidance::for_run(store, &run, talk).await.unwrap();
        let told = told.unwrap();
        for part in [
            "accepted and applied without \"Mails waiting\" (the person dropped it)",
            "(Percentage: At least 90%): replaced by a later proposal",
            "- Bar today: \"Mail is answered within a day\"; Percentage: Mail answered in a day \
             (at least 90%); reading 72%\n",
            "  - Mails sent (bar): Each week; latest 4 on 2026-01-09\n",
        ] {
            assert!(told.contains(part), "{part}\n---\n{told}");
        }
        // A new conversation can begin.
        let (status, _) = w.weighs(&w.ann, duty, json!({})).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(done["responsibility"]["links"], json!([]));
    }

    #[tokio::test]
    async fn a_reading_stays_while_the_same_is_measured() {
        let w = World::new().await;
        let (duty, talk, agent) = w.weighing().await;
        let take = async |change: Value| {
            let mut body = answered();
            for (key, value) in change.as_object().unwrap() {
                body[key] = value.clone();
            }
            let (_, card) = w.offers(&agent, talk, body).await.unwrap();
            let at = (talk, id_in(&card["id"]));
            let done = w.takes_bar(&w.ann, at, json!({})).await.unwrap();
            done["responsibility"].clone()
        };
        let _ = take(json!({})).await;
        // Another target for the same thing. The metrics beside it stay, as
        // the proposal does not speak of them.
        let quiet = json!({
            "metricCurrent": null, "currentEvidence": null, "metrics": null,
            "primaryDisplay": null, "metricTarget": 70, "metricName": "mail ANSWERED in a day",
        });
        let now = take(quiet.clone()).await;
        assert_eq!(
            (&now["metricCurrent"], &now["health"]),
            (&json!(72.0), &json!("on_track"))
        );
        assert_eq!(w.gauges(duty).await.len(), 3);
        // Another thing.
        let mut other = quiet;
        other["metricName"] = json!("Mail thrown away");
        let now = take(other.clone()).await;
        assert_eq!(
            (&now["metricCurrent"], &now["health"]),
            (&Value::Null, &json!("not_measured"))
        );
        // Its history starts anew, also when it comes back.
        let _ = take(json!({ "metrics": [], "metricCurrent": 10 })).await;
        let measured = w.gauges(duty).await;
        let expected = (0, "Mail answered in a day".to_owned(), vec![10.0]);
        assert_eq!(measured, [expected]);
        let yes = json!({
            "metricKind": "yes_no", "metricTarget": null, "metricCurrent": true,
            "primaryDisplay": "number",
        });
        let now = take(yes).await;
        assert_eq!(
            (&now["metricKind"], &now["metricUnit"], &now["health"]),
            (&json!("yes_no"), &Value::Null, &json!("on_track"))
        );
    }

    #[tokio::test]
    async fn a_bar_is_only_between_its_person_and_the_agent() {
        let w = World::new().await;
        let off = Uuid::now_v7();
        assert_eq!(status_of(w.weighed(&w.ann, off).await), 404);
        let (duty, talk, agent) = w.weighing().await;
        let (_, card) = w.offers(&agent, talk, answered()).await.unwrap();
        let card = (talk, id_in(&card["id"]));
        let mut admin = w.ben.clone();
        if let Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        for other in [&w.ben, &admin] {
            assert_eq!(status_of(w.weighed(other, duty).await), 404);
            assert_eq!(status_of(w.weighs(other, duty, json!({})).await), 404);
            assert_eq!(status_of(w.takes_bar(other, card, json!({})).await), 404);
            assert_eq!(status_of(w.leaves_bar(other, card).await), 404);
        }
        // Its agent proposes, and does no more.
        assert_eq!(status_of(w.weighs(&agent, duty, json!({})).await), 403);
        assert_eq!(status_of(w.takes_bar(&agent, card, json!({})).await), 403);
        assert_eq!(status_of(w.leaves_bar(&agent, card).await), 403);
        assert_eq!(status_of(w.offers(&w.ann, talk, answered()).await), 403);
        let for_ben = w.at_work(talk, &w.ben).await;
        assert_eq!(status_of(w.offers(&for_ben, talk, answered()).await), 404);
        // Another task is no such conversation.
        let task = w.task("Sort", "todo", &w.ann, false).await;
        assert_eq!(status_of(w.offers(&agent, task, answered()).await), 422);
        let elsewhere = (task, card.1);
        let done = w.takes_bar(&w.ann, elsewhere, json!({})).await;
        assert_eq!(status_of(done), 422);

        let shown = w.leaves_bar(&w.ann, card).await.unwrap();
        assert_eq!(shown["result"]["outcome"], "declined");
        assert_eq!(
            w.weighed(&w.ann, duty).await.unwrap()["state"],
            "discussing"
        );
        assert_eq!(status_of(w.takes_bar(&w.ann, card, json!({})).await), 409);
        // It is not theirs any more to change.
        let (_, again) = w.offers(&agent, talk, answered()).await.unwrap();
        let again = (talk, id_in(&again["id"]));
        w.run("UPDATE responsibilities SET status = 'let_go'", &[])
            .await;
        assert_eq!(status_of(w.takes_bar(&w.ann, again, json!({})).await), 409);
        assert_eq!(status_of(w.offers(&agent, talk, answered()).await), 409);
        assert_eq!(status_of(w.weighs(&w.ann, duty, json!({})).await), 409);
        w.run("UPDATE responsibilities SET status = 'active'", &[])
            .await;
        w.distrust().await;
        assert_eq!(status_of(w.offers(&agent, talk, answered()).await), 403);
        w.run("UPDATE issues SET status = 'cancelled'", &[]).await;
        assert_eq!(status_of(w.takes_bar(&w.ann, again, json!({})).await), 409);
        assert_eq!(status_of(w.weighs(&w.ann, duty, json!({})).await), 422);
        w.run("UPDATE agents SET status = 'paused'", &[]).await;
        assert_eq!(status_of(w.weighs(&w.ann, duty, json!({})).await), 422);
        let body = json!({ "agentId": Uuid::now_v7() });
        assert!(matches!(
            status_of(w.weighs(&w.ann, duty, body).await),
            403 | 404
        ));
    }

    #[tokio::test]
    async fn a_bar_is_accepted_nowhere_else() {
        let w = World::new().await;
        let (duty, talk, agent) = w.weighing().await;
        let store = &w.state.store;
        let before = store.get_responsibility(duty).await.unwrap();
        let (_, card) = w.offers(&agent, talk, answered()).await.unwrap();
        let card = (talk, id_in(&card["id"]));
        let path = || Path((talk.to_string(), card.1.to_string()));
        let state = || State(w.state.clone());
        let nothing = || Json(json!({}));
        let done = routes_mcp4::accept_interaction(state(), w.ann.clone(), path(), nothing());
        assert_ne!(status_of(done.await), 200);
        let shown = w.weighed(&w.ann, duty).await.unwrap();
        assert_eq!(shown["state"], "proposal_waiting");
        // It can be taken back there, and then not accepted any more.
        let done = routes_mcp4::withdraw_interaction(state(), w.ann.clone(), path(), nothing());
        assert_eq!(status_of(done.await), 200);
        assert_eq!(status_of(w.takes_bar(&w.ann, card, json!({})).await), 409);
        let after = store.get_responsibility(duty).await.unwrap();
        assert_eq!(after["standard"], before["standard"]);
        assert_eq!(after["metricName"], before["metricName"]);
        assert!(w.gauges(duty).await.is_empty());
        assert!(w.entries("responsibility.bar_updated").await.is_empty());
    }

    #[tokio::test]
    async fn the_usual_agent_can_hold_the_conversation() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        let kind = "claude_local".parse().unwrap();
        let (role, config) = (AgentRole::General, json!({}));
        let store = &w.state.store;
        let other = store
            .create_agent(w.company, "Other", role, &kind, &config, None, false)
            .await
            .unwrap()
            .id;
        let usual = async || w.weighed(&w.ann, duty).await.unwrap()["defaultAgentId"].clone();
        assert_eq!(usual().await, json!(w.writer));
        w.run(
            "UPDATE responsibilities SET run_by_agent_id = ?",
            &[&other.to_string()],
        )
        .await;
        assert_eq!(usual().await, json!(other));
        // One without standard trust could not propose anything.
        w.distrust().await;
        assert_eq!(usual().await, Value::Null);
        assert_eq!(status_of(w.weighs(&w.ann, duty, json!({})).await), 422);
        w.run(
            "UPDATE agents SET permissions = '{}' WHERE id = ?",
            &[&w.writer.to_string()],
        )
        .await;
        assert_eq!(usual().await, json!(w.writer));
        let (status, _) = w.weighs(&w.ann, duty, json!({})).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
    }

    #[test]
    fn a_proposal_is_whole() {
        let is_fine = |change: Value| {
            let mut body = answered();
            for (key, value) in change.as_object().unwrap() {
                body[key] = value.clone();
            }
            let body = sent::<Proposed>(body);
            body.and_then(|body| body.on(Uuid::nil(), "Mail")).is_ok()
        };
        for example in bar_guidance::examples() {
            let body = sent::<Proposed>(example.clone()).unwrap();
            assert!(body.on(Uuid::nil(), "Mail").is_ok(), "{example}");
        }
        assert!(is_fine(json!({ "metricUnit": "%" })));
        assert!(is_fine(json!({ "metricCurrent": null, "metrics": [] })));
        let same = json!([
            { "title": "mail answered IN A DAY", "description": "It", "display": "number" },
        ]);
        let unproven = json!([
            { "title": "Sent", "description": "It", "display": "number",
              "readings": [{ "value": 4, "recordedAt": "2026-01-09T00:00:00Z" }] },
        ]);
        let one = json!({ "title": "Sent", "description": "It", "display": "number" });
        for wrong in [
            json!({ "standard": " " }),
            json!({ "metricKind": "mood" }),
            json!({ "metricTarget": null }),
            json!({ "metricTarget": 101 }),
            json!({ "metricLow": 1 }),
            json!({ "metricUnit": "mails" }),
            json!({ "metricCurrent": true }),
            json!({ "currentEvidence": null }),
            json!({ "metricKind": "yes_no" }),
            json!({ "metrics": same }),
            json!({ "metrics": unproven }),
            json!({ "metrics": [one, one, one] }),
            json!({ "statusRule": "Always fine" }),
        ] {
            assert!(!is_fine(wrong.clone()), "{wrong}");
        }
        // A range is not drawn as a share.
        let range = json!({
            "metricKind": "range", "metricTarget": null, "metricLow": 1, "metricHigh": 100,
            "primaryDisplay": "percent",
        });
        assert!(!is_fine(range));
    }

    #[tokio::test]
    async fn the_local_operator_agrees_too() {
        let w = World::new().await;
        w.duties_on().await;
        let mut local = w.ann.clone();
        if let Actor::Board {
            user_id, source, ..
        } = &mut local
        {
            (*user_id, *source) = (Uuid::nil(), BoardSource::LocalImplicit);
        }
        assert_eq!(board_user_id(&local), "local-board");
        let duty = w.duty(&local, "Mail", "proposed").await;
        let (_, shown) = w.weighs(&local, duty, json!({})).await.unwrap();
        let talk = id_in(&shown["conversation"]["issueId"]);
        let read = load_issue_by_ref(&w.state, &w.ann, &talk.to_string()).await;
        assert_eq!(status_of(read), 404);
        let agent = w.at_work(talk, &local).await;
        let (_, card) = w.offers(&agent, talk, answered()).await.unwrap();
        let card = (talk, id_in(&card["id"]));
        let done = w.takes_bar(&local, card, json!({})).await.unwrap();
        assert_eq!(done["interaction"]["status"], "accepted");
        assert_eq!(w.gauges(duty).await.len(), 3);
    }
}
