//! Questions of programs on tasks, which wait for the answer, and answers in
//! one line (P60; TS `services/headless-events-schedules-interactions.ts`).

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use paperclip_db::board_events::{ProgramComment, event_cursor};
use paperclip_db::task_claims::{ClaimEnd, ClaimProof};
use paperclip_db::task_questions::{Answered, NewAnswer, NewQuestion};
use paperclip_domain::{Issue, new_id};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_issues::{
    CommentBody, board_user_id, comment_refused, program_task, ready_comment, refuse_to_resume,
    require_trust_of, tell_of_comment,
};
use crate::routes_mcp4::{
    canonical_stored_policy, interaction_row_from_value, log_activity_best_effort, log_resolution,
    resolver_stamp, wake_after_resolution, went_on,
};
use crate::routes_program_channels::agent_meant;
use crate::routes_program_posts::{event_actor, wrong};
use crate::routes_task_claims::{Ending, filled, may_work_on, proof};
use crate::services::agent_files::to_the_end;
use crate::services::attention::is_governed;
use crate::services::programs::{Caller, Program};

/// As a question on the board can have.
const LONGEST_QUESTION: usize = 4000;
const LONGEST_CHOICE: usize = 1000;
const LONGEST_ANSWER: usize = 20_000;
const LONGEST_REASON: usize = 4000;
const MOST_CHOICES: usize = 129;
const LONGEST_KEY: usize = 255;
/// So much of a question is its title.
const TITLE: usize = 140;

const QUESTION: &str = "ask_user_questions";
const CONFIRMATION: &str = "request_confirmation";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/issues/{id}/ask", post(ask))
        .route("/api/issues/{id}/confirm", post(confirm))
        .route("/api/issues/{id}/approve", post(approve))
        .route("/api/issues/{id}/reject", post(reject))
}

/// What happens with the task once there is an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Then {
    None,
    WakeAssignee,
    WakeAssigneeOnAccept,
    RequeueOnResolve,
}

impl Then {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::WakeAssignee => "wake_assignee",
            Self::WakeAssigneeOnAccept => "wake_assignee_on_accept",
            Self::RequeueOnResolve => "requeue_on_resolve",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AskBody {
    question: String,
    #[serde(default)]
    choices: Vec<String>,
    #[serde(default)]
    human_only: bool,
    /// The name or id of who is to answer.
    agent: Option<String>,
    continuation_policy: Option<Then>,
    idempotency_key: Option<String>,
    claim_token: Option<String>,
    claim_epoch: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfirmBody {
    prompt: String,
    #[serde(default)]
    human_only: bool,
    #[serde(default)]
    wake_on_accept: bool,
    continuation_policy: Option<Then>,
    idempotency_key: Option<String>,
    claim_token: Option<String>,
    claim_epoch: Option<i64>,
}

/// A text that has to be there and can only be so long.
fn a_text(text: &str, what: &str, most: usize) -> Result<String, ApiError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > most {
        return Err(wrong(&format!("{what} must have 1 to {most} characters")));
    }
    Ok(text.to_owned())
}

fn key_of(key: Option<String>) -> Result<Option<String>, ApiError> {
    key.map(|key| a_text(&key, "idempotencyKey", LONGEST_KEY))
        .transpose()
}

fn who_answers(human_only: bool) -> &'static str {
    if human_only { "human_only" } else { "anyone" }
}

/// Somebody who asks something on a task.
struct Asking {
    state: AppState,
    caller: Caller,
    program: Program,
    issue: Issue,
}

impl Asking {
    async fn begin(state: AppState, caller: Caller, named: &str) -> Result<Self, ApiError> {
        let action = "interactions.create";
        let (issue, program) = program_task(&state, &caller, named, action).await?;
        Ok(Self {
            state,
            caller,
            program,
            issue,
        })
    }

    /// What can be told of a question already, before it is said what it is.
    fn blank(&self, kind: &'static str, text: String) -> NewQuestion {
        let actor = &self.caller.actor;
        let person = matches!(actor, Actor::Board { .. }).then(|| board_user_id(actor));
        let is_question = kind == QUESTION;
        NewQuestion {
            id: new_id(),
            kind,
            word: if is_question { "question" } else { "prompt" },
            waits_for: if is_question {
                "awaiting_interaction"
            } else {
                "awaiting_confirmation"
            },
            title: text.chars().take(TITLE).collect(),
            text,
            payload: Value::Null,
            then: None,
            who_answers: "anyone",
            for_agent: None,
            key: None,
            by: (
                self.program.agent.as_ref().map(|agent| agent.0),
                person.filter(|_| self.program.agent.is_none()),
            ),
            run: actor.run_id(),
        }
    }

    /// The question that was asked with the same key, if it is the same.
    async fn before(&self, new: &NewQuestion) -> Result<Option<Value>, ApiError> {
        let Some(key) = &new.key else { return Ok(None) };
        let on = (self.issue.company_id, self.issue.id);
        let Some(before) = self.state.store.question_asked_with(on, key).await? else {
            return Ok(None);
        };
        let is_same = before["kind"] == new.kind
            && before["payload"] == new.payload
            && before["requestedResolverPolicy"] == new.who_answers
            && before["addresseeAgentId"] == json!(new.for_agent)
            && new
                .then
                .is_none_or(|then| before["continuationPolicy"] == then)
            && before["createdByAgentId"] == json!(new.by.0)
            && before["createdByUserId"] == json!(new.by.1);
        if is_same {
            return Ok(Some(before));
        }
        Err(ApiError::detailed(
            StatusCode::CONFLICT,
            "idempotencyKey was already used with a different request",
            "idempotency_conflict",
            json!({}),
        ))
    }

    async fn save(self, new: NewQuestion, proof: ClaimProof) -> Result<Json<Value>, ApiError> {
        // First, as the claim has ended by then.
        if let Some(before) = self.before(&new).await? {
            return view(&self.state, &self.issue, &before, None).await;
        }
        let actor = &self.caller.actor;
        may_work_on(&self.state, actor, &self.issue, false).await?;
        let (state, issue, actor) = (self.state, self.issue.clone(), actor.clone());
        let id = new.id;
        let ending = Ending {
            by: event_actor(&self.caller, &self.program),
            proof,
            says: Some(new.text.clone()),
            end: ClaimEnd::Ask(Box::new(new)),
            issue: self.issue,
            caller: self.caller,
        };
        to_the_end(async move {
            let (_, seq) = ending.save(&state).await?;
            let on = (issue.company_id, issue.id);
            let question = state.store.get_interaction(on.0, on.1, id).await?;
            let question = question
                .ok_or_else(|| ApiError::internal("a question that was asked is not there"))?;
            let details = json!({
                "interactionId": id,
                "kind": question["kind"],
                "status": question["status"],
                "continuationPolicy": question["continuationPolicy"],
                "addresseeAgentId": question["addresseeAgentId"],
                "addresseeUserId": question["addresseeUserId"],
            });
            let (action, entity) = (
                "issue.thread_interaction_created",
                "issue_thread_interaction",
            );
            log_activity_best_effort(&state, &actor, on.0, action, entity, id, details).await;
            view(&state, &issue, &question, Some(seq)).await
        })
        .await
    }
}

/// A question as programs see it.
async fn view(
    state: &AppState,
    issue: &Issue,
    question: &Value,
    seq: Option<i64>,
) -> Result<Json<Value>, ApiError> {
    let seq = match seq {
        Some(seq) => seq,
        None => state.store.last_event(issue.company_id).await?,
    };
    Ok(Json(shown(issue, question, seq)))
}

pub(crate) fn shown(issue: &Issue, question: &Value, seq: i64) -> Value {
    let (payload, result) = (&question["payload"], &question["result"]);
    let is_question = question["kind"] == QUESTION;
    let first = &payload["questions"][0];
    let prompt = if is_question {
        &first["prompt"]
    } else {
        &payload["prompt"]
    };
    let name = issue.identifier.clone();
    let mut view = json!({
        "id": question["id"],
        "issueId": issue.id,
        "identifier": name.unwrap_or_else(|| issue.id.to_string()),
        "kind": question["kind"],
        "status": question["status"],
        "prompt": prompt.as_str().or(question["title"].as_str()).unwrap_or_default(),
        "resolverPolicy": question["effectiveResolverPolicy"],
        "continuationPolicy": question["continuationPolicy"],
        "cursor": event_cursor(seq),
        "createdAt": question["createdAt"],
        "resolvedAt": question["resolvedAt"],
    });
    let labels = first["options"].as_array().into_iter().flatten();
    let choices: Vec<&str> = labels
        .filter_map(|option| option["label"].as_str())
        .collect();
    if is_question && !choices.is_empty() {
        view["choices"] = json!(choices);
    }
    if !result.is_null() {
        if is_question {
            let said = [
                &result["summaryMarkdown"],
                &result["answers"][0]["otherText"],
            ];
            let said = said.into_iter().find_map(|text| text.as_str());
            view["answer"] = json!(said.or(result["reason"].as_str()));
        }
        view["note"] = result["reason"].clone();
    }
    view
}

async fn ask(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let asking = Asking::begin(state, caller, &id).await?;
    let body: AskBody = parsed(body)?;
    if body.continuation_policy == Some(Then::WakeAssigneeOnAccept) {
        return Err(wrong("A question is not accepted or rejected"));
    }
    if body.choices.len() > MOST_CHOICES {
        return Err(wrong(&format!(
            "choices can have at most {MOST_CHOICES} entries"
        )));
    }
    let mut options = Vec::new();
    for (at, choice) in body.choices.iter().enumerate() {
        let label = a_text(choice, "A choice", LONGEST_CHOICE)?;
        options.push(json!({ "id": format!("opt_{}", at + 1), "label": label }));
    }
    let text = a_text(&body.question, "question", LONGEST_QUESTION)?;
    let for_agent = match &body.agent {
        Some(name) => Some(agent_meant(&asking.state, asking.issue.company_id, name.trim()).await?),
        None => None,
    };
    let mut new = asking.blank(QUESTION, text);
    if for_agent.is_some() && for_agent == new.by.0 {
        return Err(wrong("An agent cannot ask itself"));
    }
    new.payload = json!({
        "version": 1,
        "title": null,
        "questions": [{
            "id": "q1",
            "prompt": new.text,
            "selectionMode": "single",
            "required": true,
            "allowOther": true,
            "options": options,
        }],
    });
    new.for_agent = for_agent;
    new.then = body.continuation_policy.map(Then::as_str);
    new.who_answers = who_answers(body.human_only);
    new.key = key_of(body.idempotency_key)?;
    let proof = proof(&headers, body.claim_token.as_deref(), body.claim_epoch).1;
    asking.save(new, proof).await
}

async fn confirm(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let asking = Asking::begin(state, caller, &id).await?;
    let body: ConfirmBody = parsed(body)?;
    let text = a_text(&body.prompt, "prompt", LONGEST_QUESTION)?;
    let mut new = asking.blank(CONFIRMATION, text);
    new.payload = json!({ "version": 1, "prompt": new.text, "allowDeclineReason": true });
    let on_yes = body.wake_on_accept.then_some(Then::WakeAssigneeOnAccept);
    new.then = body.continuation_policy.or(on_yes).map(Then::as_str);
    new.who_answers = who_answers(body.human_only);
    new.key = key_of(body.idempotency_key)?;
    let proof = proof(&headers, body.claim_token.as_deref(), body.claim_epoch).1;
    asking.save(new, proof).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AnswerBody {
    note: Option<String>,
    reason: Option<String>,
    answer: Option<String>,
    /// Else what was asked last.
    interaction_id: Option<Uuid>,
}

fn not_theirs(code: &str, why: &str) -> ApiError {
    ApiError::detailed(StatusCode::FORBIDDEN, why, code, json!({}))
}

fn answered_already(status: &Value) -> ApiError {
    ApiError::detailed(
        StatusCode::CONFLICT,
        "Interaction is already resolved",
        "interaction_already_resolved",
        json!({ "status": status }),
    )
}

/// Whether this is theirs to answer. Without a run of its own, an agent can too,
/// as a program works without one.
fn may_answer(actor: &Actor, question: &Value) -> Result<(), ApiError> {
    let word = |name: &str| question[name].as_str().unwrap_or_default();
    let policy = canonical_stored_policy(
        word("effectiveResolverPolicy"),
        word("resolverPolicyProvenance"),
    );
    let (agent, person) = match actor {
        Actor::Agent { agent_id, .. } => (agent_id.to_string(), String::new()),
        Actor::Board { .. } => (String::new(), board_user_id(actor)),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    let is_agent = !agent.is_empty();
    if is_governed(&question["payload"]) || (policy == "human_only" && is_agent) {
        return Err(not_theirs(
            "human_resolver_required",
            "This has to be decided by a person, on the board",
        ));
    }
    let (for_person, for_agent) = (word("addresseeUserId"), word("addresseeAgentId"));
    if (!for_person.is_empty() && for_person != person)
        || (is_agent && !for_agent.is_empty() && for_agent != agent)
    {
        return Err(not_theirs(
            "interaction_addressee_mismatch",
            "Somebody else was asked this",
        ));
    }
    let run = actor.run_id().map(|run| run.to_string());
    let is_creator = if is_agent {
        word("createdByAgentId") == agent
            || run.is_some_and(|run| word("sourceRunId") == run.as_str())
    } else {
        word("createdByUserId") == person
    };
    if policy == "not_creator" && is_creator {
        return Err(not_theirs(
            "creator_cannot_resolve",
            "Who asked this cannot answer it",
        ));
    }
    Ok(())
}

/// What is saved as the answer.
fn answer_of(question: &Value, is_yes: bool, text: Option<&str>) -> Result<Value, ApiError> {
    let payload = &question["payload"];
    if question["kind"] != QUESTION {
        if !is_yes && text.is_none() && payload["rejectRequiresReason"] == true {
            return Err(ApiError::validation(
                "A decline reason is required for this confirmation",
            ));
        }
        let outcome = if is_yes { "accepted" } else { "rejected" };
        return Ok(json!({ "version": 1, "outcome": outcome, "reason": text }));
    }
    if !is_yes {
        return Ok(json!({
            "version": 1, "outcome": "skipped", "reason": text, "answers": [],
        }));
    }
    let questions = payload["questions"].as_array().map_or(0, Vec::len);
    if questions > 1 {
        return Err(ApiError::validation(
            "This asks more than one thing. Answer it at \
             /api/issues/:id/interactions/:interactionId/respond",
        ));
    }
    let id = payload["questions"][0]["id"].as_str().unwrap_or("q1");
    let answers: Vec<Value> = text
        .iter()
        .map(|text| json!({ "questionId": id, "optionIds": [], "otherText": text }))
        .collect();
    Ok(json!({ "version": 1, "answers": answers, "summaryMarkdown": text }))
}

async fn approve(
    state: State<AppState>,
    caller: Caller,
    id: Path<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    answer(state, caller, id, body, true).await
}

async fn reject(
    state: State<AppState>,
    caller: Caller,
    id: Path<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    answer(state, caller, id, body, false).await
}

async fn answer(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
    is_yes: bool,
) -> Result<Json<Value>, ApiError> {
    let (issue, program) = program_task(&state, &caller, &id, "interactions.resolve").await?;
    let body: AnswerBody = parsed(body.map_or_else(|| json!({}), |Json(body)| body))?;
    let (actor, on) = (caller.actor.clone(), (issue.company_id, issue.id));
    // It can have others go on.
    require_trust_of(&state, &actor, &issue, refuse_to_resume).await?;
    let store = &state.store;
    let question = match body.interaction_id {
        Some(id) => store.get_interaction(on.0, on.1, id).await?,
        None => store.last_open_question(on).await?,
    };
    let question = question.ok_or_else(|| {
        ApiError::not_found(match body.interaction_id {
            Some(_) => "Interaction not found",
            None => "No pending interaction found on issue",
        })
    })?;
    if question["status"] != "pending" {
        return Err(answered_already(&question["status"]));
    }
    if question["kind"] != QUESTION && question["kind"] != CONFIRMATION {
        return Err(ApiError::validation(
            "Only questions and confirmations can be answered in one line",
        ));
    }
    may_answer(&actor, &question)?;
    if issue.status.is_terminal() {
        return Err(ApiError::conflict(
            "Cannot resolve an interaction on a closed issue",
        ));
    }
    let first = if is_yes { body.answer } else { body.reason };
    let text = filled(first).or(filled(body.note));
    let (what, most) = match is_yes {
        true => ("An answer", LONGEST_ANSWER),
        false => ("A reason", LONGEST_REASON),
    };
    let text = text.map(|text| a_text(&text, what, most)).transpose()?;
    let said = match (is_yes, &text) {
        (true, Some(text)) => text.clone(),
        (true, None) => "Approved".to_owned(),
        (false, Some(text)) => format!("Rejected: {text}"),
        (false, None) => "Rejected".to_owned(),
    };
    let new = NewAnswer {
        question: question["id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| ApiError::internal("a question has no id"))?,
        status: match (is_yes, question["kind"] == QUESTION) {
            (true, true) => "answered",
            (true, false) => "accepted",
            (false, _) => "rejected",
        },
        result: answer_of(&question, is_yes, text.as_deref())?,
        by: resolver_stamp(&actor),
    };
    let by = event_actor(&caller, &program);
    let words = ProgramComment {
        actor: by.clone(),
        ..ProgramComment::default()
    };
    let words = CommentBody::on_claim(said, words, false).quietly();
    let ready = ready_comment(&state, &actor, &issue, words).await?;
    to_the_end(async move {
        let how = Answered {
            by: &by,
            is_yes,
            note: text.as_deref(),
            comment: None,
            is_hidden: ready.is_quarantined(),
            by_program: true,
        };
        let comment = ready.of(&issue);
        let settled = state
            .store
            .settle_question(on, &new, Some(&comment), how)
            .await
            .map_err(comment_refused)?;
        let settled = settled.ok_or_else(|| answered_already(&Value::Null))?;
        if let Some(id) = settled.comment {
            let told = tell_of_comment(&state, &actor, &issue, (id, ready), false).await;
            if let Err(err) = told {
                tracing::warn!(?err, issue = %issue.id, "a comment is not told of");
            }
        }
        let row = interaction_row_from_value(&settled.question)?;
        let (action, source) = match new.status {
            "answered" => (
                "issue.thread_interaction_answered",
                "issue.interaction.respond",
            ),
            "accepted" => (
                "issue.thread_interaction_accepted",
                "issue.interaction.accept",
            ),
            _ => (
                "issue.thread_interaction_rejected",
                "issue.interaction.reject",
            ),
        };
        // The words are in the comment, which can be deleted.
        log_resolution(&state, &actor, &issue, &row, action, None).await;
        // Else its agent is woken by the answer itself.
        let is_queued = settled.question["continuationPolicy"] == "requeue_on_resolve";
        let how = (settled.goes_on, is_queued);
        went_on(&state, &actor, &issue, how).await;
        wake_after_resolution(&state, &actor, &issue, &row, source).await;
        view(&state, &issue, &settled.question, Some(settled.seq)).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use paperclip_db::board_events::EventActor;

    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};

    /// A company with a key of Ann, an agent from outside and a task that it
    /// can take.
    struct Hall {
        w: World,
        ann: String,
        tool: String,
        agent: Uuid,
        task: Uuid,
    }

    impl Hall {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let told = w.connects(&plain(&w.ann), json!({ "name": "Tool" })).await;
            let told = told.unwrap();
            let at = format!("/api/companies/{}/channels/posts", w.company);
            let post = json!({ "channel": "team/a", "title": "One", "status": "todo" });
            let filed = asks(&w, Some(&ann), ("POST", &at), post).await;
            assert_eq!(filed.0, 201, "{}", filed.1);
            Self {
                ann,
                tool: told["apiKey"].as_str().unwrap().to_owned(),
                agent: id_in(&told["agentId"]),
                task: id_in(&filed.1["id"]),
                w,
            }
        }

        async fn does(&self, key: &str, what: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/issues/{}/{what}", self.task);
            asks(&self.w, Some(key), ("POST", &at), body).await
        }

        async fn claims(&self, key: &str) -> (u16, Value) {
            let at = format!("/api/companies/{}/tasks/claim", self.w.company);
            asks(&self.w, Some(key), ("POST", &at), json!({})).await
        }

        async fn status(&self) -> &'static str {
            let task = self.w.state.store.get_issue(self.task).await.unwrap();
            task.status.as_str()
        }

        async fn told(&self) -> Vec<String> {
            let sql = "SELECT event_type FROM board_events ORDER BY seq";
            let pool = self.w.state.store.pool();
            sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
        }

        /// Whether the log says this to nobody in particular.
        async fn logs(&self, words: &str) -> bool {
            let sql = "SELECT COUNT(*) FROM board_events WHERE payload LIKE ?";
            let count: i64 = sqlx::query_scalar(sql)
                .bind(format!("%{words}%"))
                .fetch_one(self.w.state.store.pool())
                .await
                .unwrap();
            count > 0
        }
    }

    #[tokio::test]
    async fn a_task_waits_for_an_answer_and_is_taken_again() {
        let h = Hall::new().await;
        let mine = h.claims(&h.tool).await.1;
        let ask = json!({
            "question": "Which one?", "choices": ["Red", "Blue"], "idempotencyKey": "k",
            "claimToken": mine["claimToken"],
        });
        let asked = h.does(&h.tool, "ask", ask.clone()).await;
        assert_eq!(asked.0, 200, "{}", asked.1);
        assert_eq!(asked.1["status"], "pending");
        assert_eq!(asked.1["choices"], json!(["Red", "Blue"]));
        assert_eq!(asked.1["continuationPolicy"], "requeue_on_resolve");
        assert_eq!(h.status().await, "blocked");
        assert_eq!(h.claims(&h.tool).await.0, 204);
        // The answer to that can be lost.
        let again = h.does(&h.tool, "ask", ask).await;
        assert_eq!((again.0, &again.1["id"]), (200, &asked.1["id"]));
        let other = json!({ "question": "Another?", "idempotencyKey": "k" });
        assert_eq!(h.does(&h.ann, "ask", other).await.0, 409);
        let old = json!({ "claimToken": mine["claimToken"] });
        assert_eq!(h.does(&h.tool, "claim/complete", old).await.0, 409);

        let told = h.does(&h.ann, "approve", json!({ "answer": "Red" })).await;
        assert_eq!(told.0, 200, "{}", told.1);
        assert_eq!(
            (&told.1["status"], &told.1["answer"]),
            (&json!("answered"), &json!("Red"))
        );
        assert_eq!(h.status().await, "todo");
        let kinds = h.told().await;
        for kind in [
            "interaction.created",
            "task.blocked",
            "interaction.resolved",
            "task.unblocked",
        ] {
            assert!(kinds.iter().any(|one| one == kind), "{kind}: {kinds:?}");
        }
        assert_eq!(kinds.last().unwrap(), "task.ready");
        let said = h.w.state.store.list_comments(h.task).await.unwrap();
        assert_eq!((said.len(), &said[1]["body"]), (2, &json!("Red")));
        assert_eq!(id_in(&h.claims(&h.tool).await.1["issue"]["id"]), h.task);
        let none = h.does(&h.ann, "approve", json!({})).await;
        assert_eq!(none.0, 404);
        let twice = json!({ "interactionId": asked.1["id"] });
        let twice = h.does(&h.ann, "reject", twice).await;
        assert_eq!(
            (twice.0, &twice.1["code"]),
            (409, &json!("interaction_already_resolved"))
        );
    }

    #[tokio::test]
    async fn a_no_leaves_the_task_and_the_board_lets_it_go_on() {
        let h = Hall::new().await;
        let prompt = json!({ "prompt": "Ship it?" });
        let asked = h.does(&h.ann, "confirm", prompt.clone()).await;
        assert_eq!(asked.0, 200, "{}", asked.1);
        let no = h.does(&h.ann, "reject", json!({ "reason": "Late" })).await;
        assert_eq!(
            (&no.1["status"], &no.1["note"]),
            (&json!("rejected"), &json!("Late")),
            "{}",
            no.1
        );
        assert_eq!(h.status().await, "blocked");
        let said = h.w.state.store.list_comments(h.task).await.unwrap();
        assert_eq!(said[1]["body"], "Rejected: Late");
        for (answer, body) in [("accept", json!({})), ("reject", json!({ "reason": "No" }))] {
            let asked = h.does(&h.ann, "confirm", prompt.clone()).await.1;
            let id = asked["id"].as_str().unwrap();
            let at = format!("interactions/{id}/{answer}");
            let done = h.does(&h.ann, &at, body).await;
            assert_eq!(done.0, 200, "{}", done.1);
            assert_eq!(h.status().await, "todo", "{answer}");
        }
        let asked = h.does(&h.ann, "ask", json!({ "question": "Why?" })).await.1;
        let at = format!("interactions/{}/respond", asked["id"].as_str().unwrap());
        let body = json!({ "answers": [
            { "questionId": "q1", "optionIds": [], "otherText": "So" },
        ] });
        let done = h.does(&h.ann, &at, body).await;
        assert_eq!(done.0, 200, "{}", done.1);
        assert_eq!(h.status().await, "todo");
    }

    #[tokio::test]
    async fn a_task_goes_on_only_when_it_waits_for_nothing_else() {
        let h = Hall::new().await;
        let ask = |text: &str| json!({ "question": text });
        let first = h.does(&h.ann, "ask", ask("First?")).await.1;
        let then = h.does(&h.ann, "ask", ask("Then?")).await.1;
        let last = h.does(&h.ann, "approve", json!({})).await.1;
        assert_eq!(last["id"], then["id"]);
        assert_eq!(h.status().await, "blocked");
        let more = json!({ "title": "Before", "status": "todo" });
        let more = h.w.files_task(&h.w.ann, more).await;
        let blockers = json!({ "blockedByIssueIds": [more] });
        h.w.alters(&h.w.ann, h.task, blockers).await;
        let first = json!({ "interactionId": first["id"] });
        assert_eq!(h.does(&h.ann, "approve", first).await.0, 200);
        assert_eq!(h.status().await, "blocked");
    }

    /// What the task waited for before is done, which would wake its agent when
    /// somebody blocks it.
    #[tokio::test]
    async fn nobody_works_on_before_there_is_an_answer() {
        let h = Hall::new().await;
        let before = json!({ "title": "Before", "status": "todo" });
        let before = h.w.files_task(&h.w.ann, before).await;
        let blockers = json!({ "blockedByIssueIds": [before] });
        h.w.alters(&h.w.ann, h.task, blockers).await;
        let done = json!({ "status": "done" });
        h.w.alters(&h.w.ann, before, done).await;
        h.w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&h.w.writer.to_string(), &h.task.to_string()],
        )
        .await;
        let asked = h.does(&h.ann, "ask", json!({ "question": "Now?" })).await;
        assert_eq!(asked.0, 200, "{}", asked.1);
        assert_eq!(asked.1["continuationPolicy"], "wake_assignee");
        assert_eq!(h.status().await, "blocked");
        assert!(h.w.awaits(h.task).await.is_empty());
        assert_eq!(h.does(&h.ann, "approve", json!({})).await.0, 200);
        assert_eq!(h.status().await, "todo");
        assert_eq!(h.w.awaits(h.task).await.len(), 1);
    }

    #[tokio::test]
    async fn an_answer_ends_no_other_question() {
        let h = Hall::new().await;
        let first = h.does(&h.ann, "ask", json!({ "question": "A?" })).await.1;
        let then = h.does(&h.ann, "confirm", json!({ "prompt": "B?" })).await.1;
        h.w.run(
            "UPDATE issue_thread_interactions \
             SET payload = json_set(payload, '$.supersedeOnUserComment', json('true')) \
             WHERE id = ?",
            &[then["id"].as_str().unwrap()],
        )
        .await;
        let first = json!({ "interactionId": first["id"] });
        assert_eq!(h.does(&h.ann, "approve", first).await.0, 200);
        assert_eq!(h.status().await, "blocked");
        let yes = h.does(&h.ann, "approve", json!({})).await;
        assert_eq!((yes.0, &yes.1["id"]), (200, &then["id"]));
        assert_eq!(h.status().await, "todo");
    }

    /// The task is closed after it was looked at.
    #[tokio::test]
    async fn a_closed_task_takes_no_answer() {
        let h = Hall::new().await;
        let asked = h.does(&h.ann, "ask", json!({ "question": "A?" })).await.1;
        h.w.run(
            "UPDATE issues SET status = 'done' WHERE id = ?",
            &[&h.task.to_string()],
        )
        .await;
        let by = EventActor::default();
        let answer = NewAnswer {
            question: id_in(&asked["id"]),
            status: "answered",
            result: json!({ "version": 1, "answers": [] }),
            by: (None, None, None),
        };
        let how = Answered {
            by: &by,
            is_yes: true,
            note: None,
            comment: None,
            is_hidden: false,
            by_program: true,
        };
        let store = &h.w.state.store;
        let on = (h.w.company, h.task);
        assert!(store.settle_question(on, &answer, None, how).await.is_err());
        let still = store.last_open_question(on).await.unwrap().unwrap();
        assert_eq!(still["id"], asked["id"]);
    }

    #[tokio::test]
    async fn only_who_is_asked_can_answer() {
        let h = Hall::new().await;
        let person = json!({ "prompt": "Pay?", "humanOnly": true });
        assert_eq!(h.does(&h.ann, "confirm", person).await.0, 200);
        let refused = h.does(&h.tool, "approve", json!({})).await;
        assert_eq!(
            (refused.0, &refused.1["code"]),
            (403, &json!("human_resolver_required"))
        );
        assert_eq!(h.does(&h.ann, "approve", json!({})).await.0, 200);
        let other = json!({ "question": "And?", "agent": h.w.writer });
        assert_eq!(h.does(&h.ann, "ask", other).await.0, 200);
        let refused = h.does(&h.tool, "approve", json!({})).await;
        assert_eq!(
            (refused.0, &refused.1["code"]),
            (403, &json!("interaction_addressee_mismatch"))
        );
        h.w.run(
            "UPDATE issue_thread_interactions SET effective_resolver_policy = 'not_creator', \
             addressee_agent_id = NULL WHERE status = 'pending' AND issue_id = ?",
            &[&h.task.to_string()],
        )
        .await;
        let refused = h.does(&h.ann, "approve", json!({})).await;
        assert_eq!(
            (refused.0, &refused.1["code"]),
            (403, &json!("creator_cannot_resolve"))
        );
        // What stands for a tool that waits is decided on the board only.
        h.w.run(
            "UPDATE issue_thread_interactions SET kind = 'request_confirmation', \
             payload = '{\"prompt\":\"x\",\"toolAction\":{}}', effective_resolver_policy = 'anyone' \
             WHERE status = 'pending' AND issue_id = ?",
            &[&h.task.to_string()],
        )
        .await;
        assert_eq!(h.does(&h.ann, "approve", json!({})).await.0, 403);
    }

    #[tokio::test]
    async fn an_agent_without_trust_asks_but_does_not_answer() {
        let h = Hall::new().await;
        let to = json!({ "assigneeAgentId": h.agent });
        h.w.alters(&h.w.ann, h.task, to).await;
        // Without a boundary it may write nowhere.
        let bound = json!({
            "trustPreset": "low_trust_review",
            "authorizationPolicy": { "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": h.w.company,
                "issueIds": [h.task],
            } },
        });
        let may = "UPDATE agents SET permissions = ?";
        h.w.run(may, &[&bound.to_string()]).await;
        let says = json!({ "question": "Do as I say?" });
        let asked = h.does(&h.tool, "ask", says).await;
        assert_eq!(asked.0, 200, "{}", asked.1);
        let sql = "SELECT payload FROM board_events WHERE event_type = 'interaction.created'";
        let pool = h.w.state.store.pool();
        let told: String = sqlx::query_scalar(sql).fetch_one(pool).await.unwrap();
        let told: Value = serde_json::from_str(&told).unwrap();
        assert_eq!(told["quarantined"], true, "{told}");
        assert_eq!(h.does(&h.tool, "approve", json!({})).await.0, 403);
        assert_eq!(h.status().await, "blocked");
        let yes = h.does(&h.ann, "approve", json!({ "answer": "Yes" })).await;
        assert_eq!(yes.0, 200, "{}", yes.1);
        // It has an agent, which goes on with it.
        assert_eq!(h.status().await, "todo");
    }

    #[tokio::test]
    async fn the_log_forgets_a_question_with_its_comment() {
        let h = Hall::new().await;
        let ask = json!({ "question": "My secret?" });
        assert_eq!(h.does(&h.ann, "ask", ask).await.0, 200);
        let answer = json!({ "answer": "My answer" });
        assert_eq!(h.does(&h.ann, "approve", answer).await.0, 200);
        assert!(h.logs("My secret").await && h.logs("My answer").await);
        for said in h.w.state.store.list_comments(h.task).await.unwrap() {
            let comment = said["id"].as_str().unwrap();
            let at = format!("/api/issues/{}/comments/{comment}", h.task);
            let gone = asks(&h.w, Some(&h.ann), ("DELETE", &at), json!({})).await;
            assert!((200..300).contains(&gone.0), "{}", gone.1);
        }
        assert!(!h.logs("My secret").await && !h.logs("My answer").await);
    }

    #[tokio::test]
    async fn what_is_asked_is_read_strictly() {
        let h = Hall::new().await;
        for (what, body, status) in [
            ("ask", json!({ "question": " " }), 400),
            ("ask", json!({ "question": "x".repeat(4001) }), 400),
            ("ask", json!({ "question": "A?", "choices": [""] }), 400),
            ("ask", json!({ "question": "A?", "agent": "nobody" }), 404),
            ("ask", json!({ "question": "A?", "other": 1 }), 422),
            (
                "ask",
                json!({ "question": "A?", "claimToken": "clm_x" }),
                409,
            ),
            ("confirm", json!({}), 422),
            (
                "confirm",
                json!({ "prompt": "A?", "idempotencyKey": "" }),
                400,
            ),
        ] {
            let done = h.does(&h.ann, what, body.clone()).await;
            assert_eq!(done.0, status, "{what} {body}: {}", done.1);
        }
        assert_eq!(h.status().await, "todo");
        assert!(
            h.w.state
                .store
                .list_comments(h.task)
                .await
                .unwrap()
                .is_empty()
        );
        let ask = json!({ "prompt": "A?", "idempotencyKey": "k" });
        assert_eq!(h.does(&h.ann, "confirm", ask.clone()).await.0, 200);
        let mut other = ask.clone();
        other["wakeOnAccept"] = json!(true);
        assert_eq!(h.does(&h.ann, "confirm", ask).await.0, 200);
        assert_eq!(h.does(&h.ann, "confirm", other).await.0, 409);
        for (what, body) in [
            ("approve", json!({ "answer": "x".repeat(20_001) })),
            ("reject", json!({ "reason": "x".repeat(4001) })),
        ] {
            assert_eq!(h.does(&h.ann, what, body).await.0, 400, "{what}");
        }
        assert_eq!(h.does(&h.ann, "cancel", json!({})).await.0, 200);
        let closed = h.does(&h.ann, "ask", json!({ "question": "A?" })).await;
        assert_eq!(closed.0, 409, "{}", closed.1);
        let scopes = json!({ "actions": ["interactions.create"] });
        let key = h.w.limited_key(Some(scopes), None).await;
        assert_eq!(h.does(&key, "approve", json!({})).await.0, 403);
    }
}
