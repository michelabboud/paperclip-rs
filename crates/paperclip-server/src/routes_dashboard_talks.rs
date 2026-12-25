//! Changing a dashboard by talking to an agent (W4-22; TS
//! `routes/responsibility-dashboard.ts`). Plan:
//! `docs/plans/parity/w4-22-dashboard-versions.md`.

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use paperclip_db::dashboard_talks::{Mode, NewTalk, PROPOSAL, Proposal, Refusal, Talk};
use paperclip_domain::{AgentStatus, Issue};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::can_assign_agent;
use crate::routes_issues::{load_issue_by_ref, sync_issue_title_description};
use crate::routes_mcp4::interaction_shown;
use crate::routes_privacy::note_change;
use crate::routes_responsibility::{assert_enabled, dashboard_owner};
use crate::routes_responsibility_work::{sent, wake_assigned};
use crate::services::authorization::issue_creator;
use crate::services::dashboard_changes::{MOST_CHANGES, Sent, unmet};
use crate::services::dashboard_guidance::interview;

type Answer = Result<Json<Value>, ApiError>;
type Made = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/responsibility-dashboard",
            get(read_state),
        )
        .route(
            "/api/companies/{cid}/responsibility-dashboard/conversation",
            post(begin),
        )
        .route("/api/issues/{id}/dashboard-changes", post(propose))
        .route(
            "/api/issues/{id}/dashboard-changes/{interactionId}/accept",
            post(accept),
        )
        .route(
            "/api/issues/{id}/dashboard-changes/{interactionId}/decline",
            post(decline),
        )
}

fn company_of(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

pub(crate) fn is_board(actor: &Actor) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::Agent { .. } => Err(ApiError::forbidden("board access required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

pub(crate) fn wrong(what: &str, code: &str) -> ApiError {
    ApiError::detailed(StatusCode::UNPROCESSABLE_ENTITY, what, code, json!({}))
}

async fn read_state(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    assert_enabled(&state).await?;
    let company = company_of(&company)?;
    actor.require_company(company)?;
    let asked = query.get("ownerUserId").map(String::as_str);
    let owner = dashboard_owner(&state, &actor, company, asked).await?;
    Ok(Json(state_of(&state, company, &owner).await?))
}

/// How a dashboard and the conversation about it stand.
async fn state_of(state: &AppState, company: Uuid, owner: &str) -> Result<Value, ApiError> {
    let store = &state.store;
    let dashboard = store.dashboard_now(company, owner).await?;
    let is_empty =
        dashboard.duties.is_empty() && dashboard.areas.iter().all(|area| area.status == "archived");
    let talk = store.latest_dashboard_talk(company, owner).await?;
    let latest = match &talk {
        Some(talk) => store.latest_dashboard_proposal(talk).await?,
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
            "mode": talk.mode,
            "createdAt": talk.created_at,
        })
    });
    Ok(json!({
        "ownerUserId": owner,
        "empty": is_empty,
        "state": stands,
        "defaultAgentId": store.dashboard_talk_agent(company).await?,
        "conversation": talk,
        "proposal": proposal,
        "latestChange": store.latest_dashboard_change(company, owner).await?,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Begin {
    mode: Mode,
    owner_user_id: Option<String>,
    agent_id: Option<Uuid>,
}

/// Open the conversation about the caller's dashboard: the one that is open or
/// has a proposal that waits, else a new one.
async fn begin(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Made {
    assert_enabled(&state).await?;
    is_board(&actor)?;
    let company = company_of(&company)?;
    actor.require_company(company)?;
    let body: Begin = sent(body)?;
    let owner = dashboard_owner(&state, &actor, company, body.owner_user_id.as_deref()).await?;
    let store = &state.store;
    let agent = match body.agent_id {
        Some(agent) => Some(agent),
        None => store.dashboard_talk_agent(company).await?,
    };
    let Some(agent) = agent else {
        // There can still be one from before.
        return match open_talk(&state, company, &owner).await? {
            true => Ok((
                StatusCode::OK,
                Json(state_of(&state, company, &owner).await?),
            )),
            false => Err(wrong(
                "No agent in this company can do this; add areas and responsibilities by hand",
                "responsibility_dashboard_no_agent",
            )),
        };
    };
    if !can_assign_agent(&state, &actor, company, agent).await? {
        return Err(ApiError::forbidden("You cannot assign work to this agent"));
    }
    if open_talk(&state, company, &owner).await? {
        let shown = state_of(&state, company, &owner).await?;
        return Ok((StatusCode::OK, Json(shown)));
    }
    if !can_talk(&state, company, agent).await? {
        return Err(wrong(
            "That agent is not taking work right now; choose another or edit the dashboard by hand",
            "responsibility_dashboard_agent_unavailable",
        ));
    }
    let prefix = store.get_company(company).await?.issue_prefix;
    let (title, wish) = match body.mode {
        Mode::Create => (
            "Create my dashboard",
            "Get to know me and draft my dashboard: the areas I care about and, in each, the few \
             things I own. Start with the questions below, then propose a first dashboard I can \
             accept with one tap.",
        ),
        Mode::Edit => (
            "Edit my dashboard",
            "Help me change my dashboard. Ask me what I want changed, or suggest changes from \
             what you have seen in the work, then propose them so I can accept with one tap.",
        ),
    };
    let description = format!("{wish}\n\n[Back to the Dashboard](/{prefix}/responsibilities)");
    let questions = (body.mode == Mode::Create).then(interview);
    let by = issue_creator(&actor);
    let new = NewTalk {
        mode: body.mode,
        agent,
        title,
        description: &description,
        questions: questions.as_ref(),
        by: &by,
    };
    let (talk, is_new) = store.begin_dashboard_talk(company, &owner, &new).await?;
    if is_new {
        tell_of(&state, &actor, &talk).await?;
    }
    let shown = state_of(&state, company, &owner).await?;
    let status = match is_new {
        true => StatusCode::CREATED,
        false => StatusCode::OK,
    };
    Ok((status, Json(shown)))
}

async fn open_talk(state: &AppState, company: Uuid, owner: &str) -> Result<bool, ApiError> {
    let store = &state.store;
    let Some(talk) = store.latest_dashboard_talk(company, owner).await? else {
        return Ok(false);
    };
    if !talk.is_closed() {
        return Ok(true);
    }
    let latest = store.latest_dashboard_proposal(&talk).await?;
    Ok(latest.is_some_and(|(_, status)| status == "pending"))
}

/// Whether an agent of this company can hold a conversation now.
pub(crate) async fn can_talk(
    state: &AppState,
    company: Uuid,
    agent: Uuid,
) -> Result<bool, ApiError> {
    let missing = || ApiError::not_found("Agent not found");
    let agent = match state.store.get_agent(agent).await {
        Ok(agent) if agent.company_id == company => agent,
        Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => return Err(missing()),
        Err(err) => return Err(err.into()),
    };
    Ok(!matches!(
        agent.status,
        AgentStatus::Paused | AgentStatus::PendingApproval | AgentStatus::Terminated
    ))
}

/// The conversation is there: log it, and wake the agent when it does not wait
/// for the answers of the interview.
async fn tell_of(state: &AppState, actor: &Actor, talk: &Talk) -> Result<(), ApiError> {
    let issue = state.store.get_issue(talk.id).await?;
    if let Err(err) = sync_issue_title_description(state, &issue).await {
        tracing::error!(?err, issue = %issue.id, "references of a conversation not kept");
    }
    let on = ("issue", talk.id);
    let (company, owner) = (talk.company, &talk.owner);
    let details =
        json!({ "title": talk.title, "identifier": talk.identifier, "ownerUserId": owner });
    note_change(state, actor, company, "issue.created", on, &details).await;
    let details = json!({
        "ownerUserId": owner, "mode": talk.mode, "identifier": talk.identifier,
        "agentId": talk.agent,
    });
    let action = "responsibility_dashboard.conversation_started";
    note_change(state, actor, company, action, on, &details).await;
    if talk.mode == Mode::Edit {
        wake_assigned(
            state,
            actor,
            &issue,
            "responsibility.dashboard_conversation",
        )
        .await;
    }
    Ok(())
}

/// The conversation that a task is, for who may read it.
async fn conversation(
    state: &AppState,
    actor: &Actor,
    issue: &str,
) -> Result<(Issue, Option<Talk>), ApiError> {
    assert_enabled(state).await?;
    let issue = load_issue_by_ref(state, actor, issue).await?;
    let talk = state.store.dashboard_talk(issue.id).await?;
    Ok((issue, talk))
}

fn not_a_talk() -> ApiError {
    wrong(
        "Dashboard changes can only be proposed in a person's dashboard conversation",
        "responsibility_dashboard_not_dashboard_conversation",
    )
}

fn refused(refusal: Refusal) -> ApiError {
    let conflict =
        |what: &str, code: &str| ApiError::detailed(StatusCode::CONFLICT, what, code, json!({}));
    match refusal {
        Refusal::Missing => ApiError::not_found("Interaction not found"),
        Refusal::Cancelled => conflict(
            "This dashboard conversation was cancelled",
            "responsibility_dashboard_conversation_cancelled",
        ),
        Refusal::NotYours => {
            ApiError::forbidden("Only the agent in this dashboard conversation can propose changes")
        }
        Refusal::Settled => conflict(
            "Interaction has already been resolved",
            "interaction_already_resolved",
        ),
        Refusal::Stale(what) => conflict(&what, "responsibility_dashboard_changes_stale"),
    }
}

/// The agent proposes. Nothing changes by it.
async fn propose(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue): Path<String>,
    Json(body): Json<Value>,
) -> Made {
    let (issue, talk) = conversation(&state, &actor, &issue).await?;
    let Actor::Agent {
        agent_id, run_id, ..
    } = &actor
    else {
        return Err(refused(Refusal::NotYours));
    };
    let invalid = |problems: Vec<String>| {
        ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "The proposed changes do not fit this dashboard: {}",
                problems.join("; ")
            ),
            "responsibility_dashboard_changes_invalid",
            json!({ "problems": problems }),
        )
    };
    let body: Sent = sent(body)?;
    let changes = body.checked().map_err(invalid)?;
    let talk = talk.ok_or_else(not_a_talk)?;
    if talk.status == "cancelled" {
        return Err(refused(Refusal::Cancelled));
    }
    if talk.agent != Some(*agent_id) {
        return Err(refused(Refusal::NotYours));
    }
    let store = &state.store;
    let dashboard = store.dashboard_now(talk.company, &talk.owner).await?;
    let proposal = changes.on(&dashboard, &talk.owner, talk.mode);
    let proposal = proposal.map_err(invalid)?;
    let made = store
        .propose_dashboard_changes(issue.id, (*agent_id, *run_id), &proposal)
        .await?;
    let (card, replaced) = made.map_err(refused)?;
    let details = json!({
        "interactionId": card,
        "interactionKind": PROPOSAL,
        "interactionStatus": "pending",
        "ownerUserId": talk.owner,
        "changes": proposal.changes.len(),
        "replacedInteractionIds": replaced,
    });
    let on = ("issue", issue.id);
    let action = "issue.thread_interaction_created";
    note_change(&state, &actor, talk.company, action, on, &details).await;
    let shown = interaction_shown(&state, talk.company, issue.id, card).await?;
    Ok((StatusCode::CREATED, Json(shown)))
}

/// The conversation about the caller's own dashboard. That of somebody else is
/// not found.
async fn own(
    state: &AppState,
    actor: &Actor,
    (issue, card): (&str, &str),
) -> Result<(Talk, Uuid, String), ApiError> {
    let (_, talk) = conversation(state, actor, issue).await?;
    is_board(actor)?;
    let talk = talk.ok_or_else(not_a_talk)?;
    let person = match actor {
        Actor::Board { user_id, .. } => user_id.to_string(),
        _ => String::new(),
    };
    if talk.owner != person {
        return Err(ApiError::not_found("Dashboard item not found"));
    }
    let card = Uuid::parse_str(card);
    let card = card.map_err(|_| refused(Refusal::Missing))?;
    Ok((talk, card, person))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Accept {
    /// The changes to do, by their index. All when it is left out.
    keep: Option<Vec<usize>>,
}

async fn accept(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue, card)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Answer {
    let (talk, card, person) = own(&state, &actor, (&issue, &card)).await?;
    let body: Accept = sent(body)?;
    let store = &state.store;
    let company = talk.company;
    let found = store.get_interaction(company, talk.id, card).await?;
    let found = found.filter(|found| found["kind"] == PROPOSAL);
    let found = found.ok_or_else(|| refused(Refusal::Missing))?;
    let proposal: Proposal = serde_json::from_value(found["payload"].clone())
        .map_err(|err| ApiError::internal(format!("stored proposal: {err}")))?;
    let keep = kept(&proposal, body.keep)?;
    let done = store.accept_dashboard_changes(&talk, card, &person, &keep);
    let done = done.await?.map_err(refused)?;
    for event in &done.events {
        note_change(
            &state,
            &actor,
            company,
            event.action,
            event.on,
            &event.details,
        )
        .await;
    }
    let details = json!({
        "ownerUserId": talk.owner, "issueId": talk.id, "interactionId": card,
        "summary": done.after.summary, "previousVersionId": done.before.id,
        "dropped": done.dropped,
    });
    let action = "responsibility_dashboard.changes_applied";
    let on = ("responsibility_dashboard_version", done.after.id);
    note_change(&state, &actor, company, action, on, &details).await;
    let action = "issue.thread_interaction_accepted";
    let shown = settled(&state, &actor, &talk, card, action).await?;
    Ok(Json(
        json!({ "interaction": shown, "version": done.after.shown }),
    ))
}

/// The changes to do. One cannot be kept without what it needs.
fn kept(proposal: &Proposal, asked: Option<Vec<usize>>) -> Result<BTreeSet<usize>, ApiError> {
    let all: BTreeSet<usize> = proposal.changes.iter().map(|one| one.index).collect();
    let Some(asked) = asked else {
        return Ok(all);
    };
    let keep: BTreeSet<usize> = asked.iter().copied().collect();
    if keep.is_empty() {
        return Err(ApiError::validation(
            "Keep at least one change, or say the proposal is not right",
        ));
    }
    if keep.len() != asked.len() || asked.len() > MOST_CHANGES {
        return Err(ApiError::validation("Each kept change is listed once"));
    }
    let unknown: Vec<_> = keep.difference(&all).collect();
    if !unknown.is_empty() {
        return Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "keep names a change the proposal does not have",
            "responsibility_dashboard_keep_invalid",
            json!({ "unknown": unknown }),
        ));
    }
    let missing = unmet(proposal, &keep);
    if missing.is_empty() {
        return Ok(keep);
    }
    let name = |index: usize| {
        let found = proposal.changes.iter().find(|one| one.index == index);
        found.map_or("", |one| &one.group_name)
    };
    let words: Vec<String> = missing
        .iter()
        .map(|(index, needs)| format!("change {index} needs change {needs} (\"{}\")", name(*needs)))
        .collect();
    let missing: Vec<Value> = missing
        .iter()
        .map(|(index, needs)| json!({ "index": index, "needs": needs }))
        .collect();
    Err(ApiError::detailed(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "Keep the area these changes are filed under, or drop them too: {}",
            words.join("; ")
        ),
        "responsibility_dashboard_keep_dependency",
        json!({ "missing": missing }),
    ))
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
    let done = state.store.decline_dashboard_changes(&talk, card, &person);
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
        "ownerUserId": talk.owner,
    });
    let on = ("issue", talk.id);
    note_change(state, actor, talk.company, action, on, &details).await;
    Ok(shown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_issues::board_user_id;
    use crate::routes_mcp4::{read_issue_interactions, respond_interaction};
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::dashboard_guidance;

    impl World {
        async fn talks(&self, by: &Actor, body: Value) -> Made {
            let (state, path) = (State(self.state.clone()), Path(self.company.to_string()));
            begin(state, by.clone(), path, Json(body)).await
        }

        async fn stands(&self, by: &Actor) -> Value {
            let (state, path) = (State(self.state.clone()), Path(self.company.to_string()));
            let shown = read_state(state, by.clone(), path, Query(HashMap::new())).await;
            shown.unwrap().0
        }

        async fn proposes(&self, by: &Actor, talk: Uuid, changes: Value) -> Made {
            let (state, path) = (State(self.state.clone()), Path(talk.to_string()));
            let body = json!({ "message": "Here", "changes": changes });
            propose(state, by.clone(), path, Json(body)).await
        }

        async fn agrees(&self, by: &Actor, talk: Uuid, card: Uuid, body: Value) -> Answer {
            let state = State(self.state.clone());
            let path = Path((talk.to_string(), card.to_string()));
            accept(state, by.clone(), path, Json(body)).await
        }

        async fn refuses(&self, by: &Actor, talk: Uuid, card: Uuid) -> Answer {
            let state = State(self.state.clone());
            let path = Path((talk.to_string(), card.to_string()));
            decline(state, by.clone(), path, None).await
        }

        /// Ann begins to talk about her dashboard. The task, and the agent in
        /// a run on it.
        async fn talking(&self, mode: &str) -> (Uuid, Actor) {
            self.duties_on().await;
            let begun = self.talks(&self.ann, json!({ "mode": mode })).await;
            let (status, Json(shown)) = begun.unwrap();
            assert_eq!(status, StatusCode::CREATED);
            let talk = id_in(&shown["conversation"]["issueId"]);
            (talk, self.at_work(talk, &self.ann).await)
        }

        /// The active responsibilities of Ann, each with its area.
        async fn owns(&self) -> Vec<(String, Option<String>)> {
            let store = &self.state.store;
            let owner = board_user_id(&self.ann);
            let now = store.dashboard_now(self.company, &owner).await.unwrap();
            let area = |id: &String| {
                let found = now.areas.iter().find(|area| area.id == *id);
                found.unwrap().title.clone()
            };
            let duties = now.duties.iter().filter(|duty| duty.status == "active");
            duties
                .map(|duty| (duty.sentence().to_owned(), duty.area_id.as_ref().map(area)))
                .collect()
        }
    }

    fn garden() -> Value {
        json!([
            { "op": "add_area", "ref": "g", "name": "Garden" },
            { "op": "add_responsibility", "areaRef": "g", "sentence": "Roses bloom" },
            { "op": "add_responsibility", "areaRef": "g", "sentence": "The gate is shut" },
        ])
    }

    fn with_area(sentence: &str, area: &str) -> (String, Option<String>) {
        (sentence.to_owned(), Some(area.to_owned()))
    }

    #[tokio::test]
    async fn a_first_dashboard_is_talked_about_and_accepted() {
        let w = World::new().await;
        let off = w.talks(&w.ann, json!({ "mode": "create" })).await;
        assert_eq!(status_of(off), 404);
        let (talk, _) = w.talking("create").await;
        let store = &w.state.store;
        let shown = w.stands(&w.ann).await;
        assert_eq!(
            (&shown["state"], &shown["empty"]),
            (&json!("discussing"), &json!(true))
        );
        assert_eq!(shown["defaultAgentId"], json!(w.writer));
        assert_eq!(shown["conversation"]["mode"], "create");
        // It waits for her answers, and is hers alone.
        assert!(store.claim_next_run(w.writer).await.unwrap().is_none());
        let issue = store.get_issue(talk).await.unwrap();
        let cards = read_issue_interactions(&w.state, &issue).await.unwrap();
        assert_eq!(cards[0]["kind"], "ask_user_questions");
        assert_eq!(cards[0]["createdByAgentId"], json!(w.writer));
        // Her answers wake it, and are told to it.
        w.end_runs().await;
        let card = cards[0]["id"].as_str().unwrap().to_owned();
        let answers = json!([{ "questionId": "role", "optionIds": ["investor"] }]);
        let (state, path) = (State(w.state.clone()), Path((talk.to_string(), card)));
        let body = Json(json!({ "answers": answers }));
        let _ = respond_interaction(state, w.ann.clone(), path, body)
            .await
            .unwrap();
        let run = store.claim_next_run(w.writer).await.unwrap().unwrap();
        assert_eq!(run.issue_id, Some(talk));
        let told = dashboard_guidance::for_run(store, w.writer, talk).await;
        assert!(told.unwrap().unwrap().contains("Investor or fund partner"));
        // What an agent answers itself is not what she said.
        w.run(
            "UPDATE issue_thread_interactions SET resolved_by_agent_id = ?, \
             resolved_by_user_id = NULL WHERE kind = 'ask_user_questions'",
            &[&w.writer.to_string()],
        )
        .await;
        let told = dashboard_guidance::for_run(store, w.writer, talk).await;
        assert!(!told.unwrap().unwrap().contains("Investor or fund partner"));
        w.end_runs().await;
        let agent = w.at_work(talk, &w.ann).await;
        // Once more it is the same one.
        let (status, again) = w.talks(&w.ann, json!({ "mode": "edit" })).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(id_in(&again["conversation"]["issueId"]), talk);

        let (_, first) = w.proposes(&agent, talk, garden()).await.unwrap();
        assert_eq!(first["continuationPolicy"], "none");
        assert_eq!(first["summary"], "Here");
        let (_, second) = w.proposes(&agent, talk, garden()).await.unwrap();
        let (first, second) = (id_in(&first["id"]), id_in(&second["id"]));
        let gone = store
            .get_interaction(w.company, talk, first)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gone["result"]["replacedByInteractionId"], json!(second));
        let shown = w.stands(&w.ann).await;
        assert_eq!(shown["state"], "proposal_waiting");
        assert_eq!(shown["proposal"]["id"], json!(second));
        assert!(w.owns().await.is_empty());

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
        assert_eq!(
            status_of(w.agrees(&w.ann, talk, first, json!({})).await),
            409
        );
        for wrong in [
            json!({ "keep": [] }),
            json!({ "keep": [1] }),
            json!({ "keep": [0, 0] }),
            json!({ "keep": [7] }),
            json!({ "all": true }),
        ] {
            assert_eq!(status_of(w.agrees(&w.ann, talk, second, wrong).await), 422);
        }
        let done = w.agrees(&w.ann, talk, second, json!({ "keep": [0, 1] }));
        let done = done.await.unwrap();
        assert_eq!(w.owns().await, [with_area("Roses bloom", "Garden")]);
        let result = &done["interaction"]["result"];
        assert_eq!(result["dropped"], json!([2]));
        assert_eq!(result["summary"], "Added 1 area and 1 responsibility");
        assert_eq!(done["version"]["interactionId"], json!(second));
        assert_eq!(done["version"]["actorAgentId"], json!(w.writer));
        let shown = w.stands(&w.ann).await;
        assert_eq!(shown["state"], "settled");
        assert_eq!(shown["latestChange"]["id"], done["version"]["id"]);
        assert_eq!(
            status_of(w.agrees(&w.ann, talk, second, json!({})).await),
            409
        );
        // A new conversation can begin.
        let (status, _) = w.talks(&w.ann, json!({ "mode": "edit" })).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert!(store.claim_next_run(w.writer).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn every_kind_of_change_is_done() {
        let w = World::new().await;
        let (talk, agent) = w.talking("edit").await;
        let (_, Json(card)) = w.proposes(&agent, talk, garden()).await.unwrap();
        let _ = w
            .agrees(&w.ann, talk, id_in(&card["id"]), json!({}))
            .await
            .unwrap();
        let _ = w.duty(&w.ann, "Mail", "active").await;
        let store = &w.state.store;
        let owner = board_user_id(&w.ann);
        let now = store.dashboard_now(w.company, &owner).await.unwrap();
        let duty = |title: &str| {
            let found = now.duties.iter().find(|duty| duty.title == title);
            found.unwrap().id.clone()
        };
        let area = &now.areas[0].id;
        let changes = json!([
            { "op": "rename_area", "areaId": area, "name": "Outside" },
            { "op": "reword_responsibility", "responsibilityId": duty("Mail"),
              "sentence": "Mail is answered" },
            { "op": "move_responsibility", "responsibilityId": duty("Mail"), "areaId": area },
            { "op": "remove_responsibility", "responsibilityId": duty("Roses bloom"),
              "reason": "They are gone" },
        ]);
        let (_, Json(card)) = w.proposes(&agent, talk, changes).await.unwrap();
        let _ = w
            .agrees(&w.ann, talk, id_in(&card["id"]), json!({}))
            .await
            .unwrap();
        let mut owns = w.owns().await;
        owns.sort();
        let expected = [
            with_area("Mail is answered", "Outside"),
            with_area("The gate is shut", "Outside"),
        ];
        assert_eq!(owns, expected);
        // The bar's own sentence changed, not the title.
        let row = store.get_responsibility(id_in(&json!(duty("Mail")))).await;
        assert_eq!(row.unwrap()["title"], "Mail");

        // Something changed since it was proposed: nothing is done.
        let changes = json!([
            { "op": "add_area", "ref": "n", "name": "New" },
            { "op": "reword_responsibility", "responsibilityId": duty("Mail"),
              "sentence": "Post is answered" },
        ]);
        let (_, Json(card)) = w.proposes(&agent, talk, changes).await.unwrap();
        w.run(
            "UPDATE responsibilities SET status = 'let_go' WHERE id = ?",
            &[&duty("Mail")],
        )
        .await;
        let stale = w.agrees(&w.ann, talk, id_in(&card["id"]), json!({})).await;
        assert_eq!(status_of(stale), 409);
        let now = store.dashboard_now(w.company, &owner).await.unwrap();
        assert_eq!(now.areas.len(), 1);
        assert_eq!(w.stands(&w.ann).await["state"], "proposal_waiting");

        // What the card shows is not what is there now.
        let gate = duty("The gate is shut");
        let _ = w.refuses(&w.ann, talk, id_in(&card["id"])).await.unwrap();
        for (changes, sql, back) in [
            (
                json!([{ "op": "reword_responsibility", "responsibilityId": gate,
                         "sentence": "It is locked" }]),
                "UPDATE responsibilities SET title = 'The gate is shut at night' WHERE title = 'The gate is shut'",
                "UPDATE responsibilities SET title = 'The gate is shut' WHERE title = 'The gate is shut at night'",
            ),
            (
                json!([{ "op": "rename_area", "areaId": area, "name": "Yard" }]),
                "UPDATE responsibility_areas SET title = 'Ground'",
                "UPDATE responsibility_areas SET title = 'Outside'",
            ),
            (
                json!([{ "op": "remove_area", "areaId": area, "reason": "Sold" }]),
                "UPDATE responsibilities SET status = 'active' WHERE title = 'Mail'",
                "UPDATE responsibilities SET status = 'let_go' WHERE title = 'Mail'",
            ),
        ] {
            let (_, Json(card)) = w.proposes(&agent, talk, changes).await.unwrap();
            w.run(sql, &[]).await;
            let stale = w.agrees(&w.ann, talk, id_in(&card["id"]), json!({})).await;
            assert_eq!(status_of(stale), 409, "{sql}");
            w.run(back, &[]).await;
        }

        // An area goes with what is in it.
        let changes = json!([{ "op": "remove_area", "areaId": area, "reason": "Sold" }]);
        let (_, Json(card)) = w.proposes(&agent, talk, changes).await.unwrap();
        let _ = w
            .agrees(&w.ann, talk, id_in(&card["id"]), json!({}))
            .await
            .unwrap();
        assert!(w.owns().await.is_empty());
        let now = store.dashboard_now(w.company, &owner).await.unwrap();
        assert_eq!(now.areas[0].status, "archived");
    }

    #[tokio::test]
    async fn a_conversation_is_between_its_person_and_its_agent() {
        let w = World::new().await;
        let (talk, agent) = w.talking("edit").await;
        let (_, Json(card)) = w.proposes(&agent, talk, garden()).await.unwrap();
        let card = id_in(&card["id"]);
        let mut admin = w.ben.clone();
        if let Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        let for_ben = w.at_work(talk, &w.ben).await;
        for other in [&w.ben, &admin, &for_ben, &w.viewer()] {
            let read = load_issue_by_ref(&w.state, other, &talk.to_string()).await;
            assert_eq!(status_of(read), 404);
            assert_eq!(status_of(w.agrees(other, talk, card, json!({})).await), 404);
            assert_eq!(status_of(w.refuses(other, talk, card).await), 404);
            assert_eq!(status_of(w.proposes(other, talk, garden()).await), 404);
        }
        assert!(w.stands(&w.ben).await["conversation"].is_null());
        // Each does only their part.
        assert_eq!(
            status_of(w.agrees(&agent, talk, card, json!({})).await),
            403
        );
        assert_eq!(status_of(w.proposes(&w.ann, talk, garden()).await), 403);
        assert_eq!(
            status_of(w.talks(&agent, json!({ "mode": "edit" })).await),
            403
        );
        let named = json!({ "mode": "edit", "ownerUserId": board_user_id(&w.ann) });
        assert_eq!(status_of(w.talks(&w.ben, named).await), 404);
        // Not in another task, and not when it was called off.
        let task = w.task("Other", "todo", &w.ann, false).await;
        assert_eq!(
            status_of(w.agrees(&w.ann, task, card, json!({})).await),
            422
        );
        let _ = w.refuses(&w.ann, talk, card).await.unwrap();
        assert_eq!(w.stands(&w.ann).await["state"], "discussing");
        let (_, Json(card)) = w.proposes(&agent, talk, garden()).await.unwrap();
        w.run(
            "UPDATE issues SET status = 'cancelled' WHERE id = ?",
            &[&talk.to_string()],
        )
        .await;
        let card = id_in(&card["id"]);
        assert_eq!(
            status_of(w.agrees(&w.ann, talk, card, json!({})).await),
            409
        );
        assert_eq!(status_of(w.proposes(&agent, talk, garden()).await), 409);
        assert_eq!(w.stands(&w.ann).await["state"], "none");
    }

    #[tokio::test]
    async fn an_agent_must_be_there_to_talk() {
        let w = World::new().await;
        w.duties_on().await;
        let with = |agent: Uuid| json!({ "mode": "edit", "agentId": agent });
        assert_eq!(status_of(w.talks(&w.ann, with(Uuid::now_v7())).await), 404);
        assert_eq!(
            status_of(w.talks(&w.ann, json!({ "mode": "other" })).await),
            422
        );
        w.run("UPDATE agents SET status = 'paused'", &[]).await;
        assert_eq!(status_of(w.talks(&w.ann, with(w.writer)).await), 422);
        let none = w.talks(&w.ann, json!({ "mode": "edit" })).await;
        assert_eq!(status_of(none), 422);
        assert!(w.stands(&w.ann).await["defaultAgentId"].is_null());
    }

    #[tokio::test]
    async fn the_local_operator_talks_too() {
        let w = World::new().await;
        w.duties_on().await;
        let mut local = w.ann.clone();
        if let Actor::Board {
            user_id, source, ..
        } = &mut local
        {
            (*user_id, *source) = (Uuid::nil(), BoardSource::LocalImplicit);
        }
        let (_, Json(shown)) = w.talks(&local, json!({ "mode": "edit" })).await.unwrap();
        let talk = id_in(&shown["conversation"]["issueId"]);
        let agent = w.at_work(talk, &local).await;
        let (_, Json(card)) = w.proposes(&agent, talk, garden()).await.unwrap();
        let read = load_issue_by_ref(&w.state, &w.ann, &talk.to_string()).await;
        assert_eq!(status_of(read), 404);
        assert_eq!(w.stands(&agent).await["state"], "proposal_waiting");
        let done = w.agrees(&local, talk, id_in(&card["id"]), json!({})).await;
        assert_eq!(done.unwrap()["interaction"]["status"], "accepted");
    }
}
