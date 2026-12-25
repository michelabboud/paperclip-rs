//! What a person can do with a card of the attention feed, whatever it is
//! about: take it, put it away, or give it to somebody else (W4-18; TS
//! `routes/attention.ts`). Plan: `docs/plans/parity/w4-17-attention.md`.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use paperclip_db::StoreError;
use paperclip_db::decision_queues::{Source, SourceKind, SourceReader};
use paperclip_domain::{ApprovalStatus, now};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::{normalize_human_role, resolve_actor_role};
use crate::routes_attention::viewer;
use crate::routes_core::withdraw_approval;
use crate::routes_decisions::withdraw_decision;
use crate::routes_mcp4::{canonical_stored_policy, fmt_time, withdraw_interaction};
use crate::routes_privacy::note_change;
use crate::services::attention::{Viewer, audience_for, can_answer};
use crate::services::attention_feed::Feed;
use crate::services::attention_receipts::Handled;
use crate::services::attention_rules::{Audience, Route, at};

type Answer = Result<Json<Value>, ApiError>;
type Body<T> = Result<Json<T>, JsonRejection>;
type CardPath = Path<(String, String, String)>;

const LONGEST_REASON: usize = 4000;
const LONGEST_PERSON: usize = 200;
const LONGEST_FINGERPRINT: usize = 200;
const LOCAL_BOARD: &str = "local-board";

pub fn routes() -> axum::Router<AppState> {
    let card = "/api/companies/{cid}/attention/{kind}/{id}";
    axum::Router::new()
        .route(&format!("{card}/claim"), post(claim))
        .route(&format!("{card}/close"), post(close))
        .route(&format!("{card}/transfer"), post(transfer))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CloseMode {
    /// Take back what was asked, for everybody.
    Withdraw,
    /// Put it away for oneself, until it changes.
    Archive,
    /// The same, and no longer than until a time.
    Snooze,
}

impl CloseMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Withdraw => "withdraw",
            Self::Archive => "archive",
            Self::Snooze => "snooze",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CloseBody {
    mode: CloseMode,
    reason: Option<String>,
    until: Option<String>,
    /// The card as the person saw it.
    fingerprint: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TransferBody {
    user_id: String,
    reason: Option<String>,
}

fn body_of<T>(body: Body<T>) -> Result<T, ApiError> {
    match body {
        Ok(Json(body)) => Ok(body),
        Err(err) => Err(ApiError::bad_request(err.body_text())),
    }
}

fn reason_of(reason: Option<String>) -> Result<Option<String>, ApiError> {
    let reason = reason.map(|reason| reason.trim().to_owned());
    if reason
        .as_ref()
        .is_some_and(|reason| reason.chars().count() > LONGEST_REASON)
    {
        return Err(ApiError::bad_request(format!(
            "reason must have at most {LONGEST_REASON} characters"
        )));
    }
    Ok(reason.filter(|reason| !reason.is_empty()))
}

fn no_card() -> ApiError {
    ApiError::not_found("Card not found")
}

fn unprocessable(message: &str, code: &str, details: Value) -> ApiError {
    ApiError::detailed(StatusCode::UNPROCESSABLE_ENTITY, message, code, details)
}

/// Whether what a card stands for is still open, and who closed it.
#[derive(Debug, Default)]
struct Standing {
    is_open: bool,
    status: String,
    by_user: Option<String>,
    by_agent: Option<String>,
    at: Option<String>,
    task: Option<String>,
    /// Of an approval: that somebody has to decide on a new agent.
    is_hire: bool,
}

/// A card that a person points at.
struct Card {
    state: AppState,
    actor: Actor,
    company: Uuid,
    viewer: Viewer,
    kind: SourceKind,
    id: Uuid,
}

impl Card {
    async fn at(
        state: AppState,
        actor: Actor,
        (cid, kind, id): (String, String, String),
    ) -> Result<Self, ApiError> {
        let (company, viewer) = viewer(&state, &actor, &cid).await?;
        let kind = SourceKind::parse(&kind).ok_or_else(|| {
            let all = SourceKind::ALL.map(SourceKind::as_str).join(", ");
            ApiError::bad_request(format!("sourceKind must be one of {all}"))
        })?;
        let id =
            Uuid::parse_str(&id).map_err(|_| ApiError::bad_request("sourceId must be a UUID"))?;
        Ok(Self {
            state,
            actor,
            company,
            viewer,
            kind,
            id,
        })
    }

    /// The open question it stands for, on a task that the person may read,
    /// and that task.
    async fn question(&self) -> Result<(Value, Value), ApiError> {
        let store = &self.state.store;
        let task = store.task_of_question(self.company, self.id).await?;
        let task = task.ok_or_else(no_card)?;
        let mut tasks = store
            .attention_tasks(
                self.company,
                &self.viewer.scope,
                std::slice::from_ref(&task),
            )
            .await?;
        let found = tasks.remove(&task).ok_or_else(no_card)?;
        let task = Uuid::parse_str(&task).map_err(|_| no_card())?;
        let row = store.get_interaction(self.company, task, self.id).await?;
        Ok((row.ok_or_else(no_card)?, found))
    }

    /// How it stands, or nothing when the person may not know of it.
    async fn standing(&self) -> Result<Option<Standing>, ApiError> {
        let store = &self.state.store;
        let source = Source {
            kind: self.kind,
            id: self.id.to_string(),
        };
        let reader = SourceReader {
            scope: self.viewer.scope.clone(),
            agent: None,
            sees_joins: self.viewer.sees_joins,
        };
        let text = |row: &Value, key: &str| row[key].as_str().map(str::to_owned);
        Ok(match self.kind {
            SourceKind::Interaction => match self.question().await {
                Ok((row, task)) => Some(Standing {
                    is_open: row["status"] == "pending",
                    status: text(&row, "status").unwrap_or_default(),
                    by_user: text(&row, "resolvedByUserId"),
                    by_agent: text(&row, "resolvedByAgentId"),
                    at: text(&row, "resolvedAt"),
                    task: text(&task, "id"),
                    is_hire: false,
                }),
                Err(ApiError::NotFound(_)) => None,
                Err(err) => return Err(err),
            },
            SourceKind::Approval | SourceKind::Decision
                if !store
                    .source_readable(self.company, &source, &reader)
                    .await? =>
            {
                None
            }
            SourceKind::Approval => {
                let approval = store.get_approval(self.id).await?;
                let (_, task) = store.origin_of_approval(self.company, self.id).await?;
                let open = [ApprovalStatus::Pending, ApprovalStatus::RevisionRequested];
                Some(Standing {
                    is_open: open.contains(&approval.status),
                    status: approval.status.as_str().to_owned(),
                    by_user: approval.decided_by_user_id,
                    by_agent: None,
                    at: approval.decided_at.map(fmt_time),
                    task,
                    is_hire: approval.approval_type.as_str() == "hire_agent",
                })
            }
            SourceKind::Decision => {
                let row = store.get_decision(self.id).await?;
                let is_open = row["status"] == "open";
                let when = text(&row, "decidedAt");
                Some(Standing {
                    is_open,
                    status: text(&row, "status").unwrap_or_default(),
                    by_user: text(&row, "decidedByUserId"),
                    by_agent: None,
                    at: when.or_else(|| text(&row, "updatedAt").filter(|_| !is_open)),
                    task: text(&row, "originIssueId"),
                    is_hire: false,
                })
            }
            _ => None,
        })
    }

    /// The answer to who comes too late.
    fn closed(&self, standing: Standing) -> ApiError {
        let code = "attention_already_closed";
        let details = json!({
            "code": code,
            "sourceKind": self.kind.as_str(),
            "sourceId": self.id,
            "status": standing.status,
            "resolvedByUserId": standing.by_user,
            "resolvedByAgentId": standing.by_agent,
            "resolvedAt": standing.at,
        });
        ApiError::detailed(StatusCode::CONFLICT, "Already answered", code, details)
    }

    /// It is closed by now, or else `other`.
    async fn closed_or(&self, other: ApiError) -> ApiError {
        match self.standing().await {
            Ok(Some(standing)) if !standing.is_open => self.closed(standing),
            _ => other,
        }
    }

    /// Whether the question can be given to somebody now.
    async fn require_free(&self, row: &Value, task: &Value) -> Result<(), ApiError> {
        if let Some(agent) = row["addresseeAgentId"].as_str() {
            let agents = self.state.store.attention_agents(self.company).await?;
            if can_answer(&agents, agent) {
                return Err(ApiError::conflict(
                    "This request is for an agent that can still answer it",
                ));
            }
        }
        if ["done", "cancelled"].contains(&task["status"].as_str().unwrap_or_default()) {
            return Err(ApiError::conflict(
                "Interaction is no longer actionable because the issue is closed",
            ));
        }
        Ok(())
    }

    /// Whether this person could answer the question if it were theirs. Those
    /// who asked are left out when somebody else has to answer.
    fn require_answerer(row: &Value, person: &str) -> Result<(), ApiError> {
        let word = |key: &str| row[key].as_str().unwrap_or_default();
        let policy = canonical_stored_policy(
            word("effectiveResolverPolicy"),
            word("resolverPolicyProvenance"),
        );
        if policy == "not_creator" && word("createdByUserId") == person {
            return Err(ApiError::forbidden(
                "interaction_creator_excluded: This issue-thread interaction requires a resolver other than its creator",
            ));
        }
        Ok(())
    }

    /// Whether this person is one of the company who may work in it.
    async fn is_worker(&self, person: &str) -> Result<bool, ApiError> {
        if person == LOCAL_BOARD {
            // Nobody else is there when nobody signs in.
            return Ok(self.viewer.user == LOCAL_BOARD);
        }
        let Ok(id) = Uuid::parse_str(person) else {
            return Ok(false);
        };
        let store = &self.state.store;
        match store.get_user(id).await {
            Ok(user) if user.is_instance_admin => return Ok(true),
            Ok(_) => {}
            Err(StoreError::NotFound(_)) => return Ok(false),
            Err(err) => return Err(err.into()),
        }
        let member = store.find_membership(self.company, "user", person).await?;
        Ok(member.is_some_and(|member| {
            let role = member["membershipRole"].as_str().unwrap_or_default();
            member["status"] == "active" && normalize_human_role(role) != "viewer"
        }))
    }

    /// Give the question to this person, if nobody was faster.
    async fn give(&self, row: &Value, person: &str, late: &str) -> Result<(), ApiError> {
        let seen = (
            row["addresseeUserId"].as_str(),
            row["addresseeAgentId"].as_str(),
        );
        let store = &self.state.store;
        if store
            .give_question(self.company, self.id, seen, person)
            .await?
        {
            return Ok(());
        }
        Err(self.closed_or(ApiError::conflict(late)).await)
    }

    async fn log(&self, action: &str, task: Option<&str>, details: &Value) {
        let task = task.and_then(|task| Uuid::parse_str(task).ok());
        let entity = match (self.kind, task) {
            // They can be about more tasks, which not everybody may read who
            // reads the first one.
            (SourceKind::Approval, _) => ("approval", self.id),
            (SourceKind::Decision, _) => ("decision", self.id),
            (_, Some(task)) => ("issue", task),
            (_, None) => ("company", self.company),
        };
        note_change(
            &self.state,
            &self.actor,
            self.company,
            action,
            entity,
            details,
        )
        .await;
    }

    /// Take back what was asked. Returns the task.
    async fn withdraw(&self, reason: Option<&str>) -> Result<Option<String>, ApiError> {
        let unsupported = |message: &str| {
            let code = "attention_close_mode_unsupported";
            let details = json!({ "code": code, "closeModes": ["archive", "snooze"] });
            unprocessable(message, code, details)
        };
        if let Some(instead) = instead_of_withdrawing(self.kind) {
            return Err(unsupported(instead));
        }
        let standing = self.standing().await?.ok_or_else(no_card)?;
        if standing.is_hire {
            return Err(unsupported(
                "Reject this hire request instead of withdrawing it.",
            ));
        }
        if !standing.is_open {
            return Err(self.closed(standing));
        }
        let (state, id) = (&self.state, self.id.to_string());
        let done = match self.kind {
            SourceKind::Approval => withdraw_approval(state, &self.actor, &id, reason)
                .await
                .map(|_| ()),
            SourceKind::Decision => {
                match withdraw_decision(state, &self.actor, &id, reason).await {
                    // Somebody else did it meanwhile.
                    Ok(false) => Err(ApiError::conflict("Already answered")),
                    Ok(true) => Ok(()),
                    Err(err) => Err(err),
                }
            }
            _ => {
                let task = standing.task.clone().unwrap_or_default();
                let body = reason.map_or_else(|| json!({}), |reason| json!({ "reason": reason }));
                let (state, path) = (State(state.clone()), Path((task, id)));
                withdraw_interaction(state, self.actor.clone(), path, Json(body))
                    .await
                    .map(|_| ())
            }
        };
        match done {
            Ok(()) => {}
            Err(err) if err.status() == StatusCode::CONFLICT => {
                return Err(self.closed_or(err).await);
            }
            Err(err) => return Err(err),
        }
        Ok(standing.task)
    }

    /// Hide it from this person, who saw it as `seen`. The card that leads is
    /// hidden for one that follows it. Returns the task, the key and the
    /// fingerprint.
    async fn hide(
        &self,
        until: Option<time::OffsetDateTime>,
        seen: Option<String>,
    ) -> Result<(Option<String>, String, String), ApiError> {
        let store = &self.state.store;
        let feed = Feed::read(store, self.company, &self.viewer, now()).await?;
        let id = self.id.to_string();
        let is_it = |source: &Source| source.kind == self.kind && source.id == id;
        let Some(card) = feed.cards().iter().find(|card| is_it(&card.source)) else {
            return Err(self.closed_or(no_card()).await);
        };
        let lead = card
            .follows()
            .and_then(|lead| feed.cards().iter().find(|card| card.id() == lead));
        let (card, fingerprint) = match lead {
            Some(lead) => (lead, lead.fingerprint.clone()),
            None => (card, seen.unwrap_or_else(|| card.fingerprint.clone())),
        };
        let key = card.hidden_key();
        store
            .set_inbox_dismissal(
                self.company,
                &self.viewer.user,
                &key,
                until,
                Some(&fingerprint),
            )
            .await?;
        Ok((card.work().map(str::to_owned), key, fingerprint))
    }
}

/// What to do with cards that are no request.
fn instead_of_withdrawing(kind: SourceKind) -> Option<&'static str> {
    Some(match kind {
        SourceKind::Interaction | SourceKind::Decision | SourceKind::Approval => return None,
        SourceKind::BudgetAlert => {
            "Budget cards are not withdrawn. Raise the limit or keep it paused, or archive the card for yourself."
        }
        SourceKind::RecoveryAction => {
            "Cancel this recovery on its task, where you also choose the task's next status."
        }
        SourceKind::FailedRun => {
            "A failed run is not a request. Retry the task, or archive the card for yourself."
        }
        SourceKind::AgentErrorAlert => {
            "Fix the agent on its page, or archive the alert for yourself."
        }
        SourceKind::Review => {
            "Approve the review or request changes, or archive the card for yourself."
        }
        SourceKind::BlockerAttention => {
            "Unblock the task on its page, or archive the card for yourself."
        }
        SourceKind::JoinRequest => {
            "Approve or reject the join request, or archive the card for yourself."
        }
        SourceKind::ProductivityReview => "This card has no request to withdraw.",
    })
}

/// Take a card that is for nobody.
async fn claim(State(state): State<AppState>, actor: Actor, Path(path): CardPath) -> Answer {
    let card = Card::at(state, actor, path).await?;
    if card.kind != SourceKind::Interaction {
        return Err(ApiError::validation(
            "This card has no addressee to claim. Open it to act on it.",
        ));
    }
    let (row, task) = card.question().await?;
    let me = card.viewer.user.as_str();
    let answer = |is_mine: bool| {
        Json(json!({
            "sourceKind": card.kind.as_str(),
            "sourceId": card.id,
            "claimedByUserId": me,
            "alreadyClaimed": is_mine,
        }))
    };
    if row["status"] != "pending" {
        return Err(card.closed_or(no_card()).await);
    }
    match row["addresseeUserId"].as_str() {
        Some(person) if person == me => return Ok(answer(true)),
        Some(_) => {
            return Err(ApiError::conflict(
                "This card is already for another person",
            ));
        }
        None => {}
    }
    let task_id = task["id"].as_str();
    let store = &card.state.store;
    let audience = audience_for(store, card.company, &Route::default(), task_id).await?;
    if matches!(audience, Audience::Person(..)) {
        return Err(ApiError::conflict("This card already has an owner"));
    }
    card.require_free(&row, &task).await?;
    Card::require_answerer(&row, me)?;
    card.give(&row, me, "Someone else claimed this card first")
        .await?;
    let details = json!({
        "sourceKind": card.kind.as_str(),
        "sourceId": card.id,
        "interactionId": card.id,
        "claimedByUserId": me,
        "previousAddresseeAgentId": row["addresseeAgentId"],
    });
    card.log("attention.claimed", task_id, &details).await;
    Ok(answer(false))
}

/// Put a card away: for everybody by taking back the request, or for oneself.
async fn close(
    State(state): State<AppState>,
    actor: Actor,
    Path(path): CardPath,
    body: Body<CloseBody>,
) -> Answer {
    let card = Card::at(state, actor, path).await?;
    let body = body_of(body)?;
    let reason = reason_of(body.reason)?;
    let until = match (body.mode, body.until) {
        (CloseMode::Snooze, None) => {
            return Err(ApiError::bad_request("Snooze requires until"));
        }
        (CloseMode::Snooze, Some(until)) => {
            let until = at(until.trim())
                .ok_or_else(|| ApiError::bad_request("until must be an ISO timestamp"))?;
            if until <= now() {
                return Err(ApiError::bad_request("until must be in the future"));
            }
            let until = until.checked_to_offset(time::UtcOffset::UTC);
            Some(until.ok_or_else(|| ApiError::bad_request("until is too far away"))?)
        }
        (_, Some(_)) => {
            return Err(ApiError::bad_request("Only snooze takes an until time"));
        }
        (_, None) => None,
    };
    let seen = body.fingerprint.map(|seen| seen.trim().to_owned());
    if let Some(seen) = &seen {
        if body.mode == CloseMode::Withdraw {
            return Err(ApiError::bad_request(
                "Withdraw does not take a fingerprint",
            ));
        }
        if seen.is_empty() || seen.chars().count() > LONGEST_FINGERPRINT {
            return Err(ApiError::bad_request(format!(
                "fingerprint must have 1 to {LONGEST_FINGERPRINT} characters"
            )));
        }
    }

    let me = card.viewer.user.clone();
    let until_text = until.map(fmt_time);
    let mut details = json!({
        "sourceKind": card.kind.as_str(),
        "sourceId": card.id,
        "mode": body.mode.as_str(),
        "reason": reason,
        "until": until_text,
        "closedByUserId": me,
    });
    let task = if body.mode == CloseMode::Withdraw {
        // The entry about the request itself says for whom it was.
        card.withdraw(reason.as_deref()).await?
    } else {
        let (task, key, fingerprint) = card.hide(until, seen).await?;
        details["itemKey"] = json!(key);
        details["fingerprint"] = json!(fingerprint);
        task
    };
    card.log("attention.closed", task.as_deref(), &details)
        .await;
    Ok(Json(json!({
        "sourceKind": card.kind.as_str(),
        "sourceId": card.id,
        "mode": body.mode.as_str(),
        "closedByUserId": me,
        "issueId": task,
        "until": until_text,
    })))
}

/// Give a card to somebody else.
async fn transfer(
    State(state): State<AppState>,
    actor: Actor,
    Path(path): CardPath,
    body: Body<TransferBody>,
) -> Answer {
    let card = Card::at(state, actor, path).await?;
    let body = body_of(body)?;
    let reason = reason_of(body.reason)?;
    let to = body.user_id.trim();
    if to.is_empty() || to.chars().count() > LONGEST_PERSON {
        return Err(ApiError::bad_request(format!(
            "userId must have 1 to {LONGEST_PERSON} characters"
        )));
    }
    if card.kind != SourceKind::Interaction {
        return Err(ApiError::validation(
            "This card has no addressee to transfer. Open it to act on it.",
        ));
    }
    let (row, task) = card.question().await?;
    let before = row["addresseeUserId"].as_str();
    let answer = |is_theirs: bool| {
        Json(json!({
            "sourceKind": card.kind.as_str(),
            "sourceId": card.id,
            "transferredToUserId": to,
            "previousAddresseeUserId": before,
            "alreadyTransferred": is_theirs,
        }))
    };
    if row["status"] != "pending" {
        return Err(card.closed_or(no_card()).await);
    }
    if before == Some(to) {
        return Ok(answer(true));
    }
    let me = card.viewer.user.as_str();
    if before.is_some_and(|person| person != me) {
        let role = resolve_actor_role(&card.state, &card.actor, card.company).await?;
        if !matches!(role.as_deref(), Some("owner" | "admin")) {
            return Err(ApiError::forbidden(
                "Only the addressed user or a routing administrator can transfer this request.",
            ));
        }
    }
    let is_chat =
        task["conversation_agent_id"].is_string() && task["conversation_user_id"].is_string();
    if row["kind"] == "ask_user_questions" && is_chat {
        let code = "interaction_chat_addressee_mismatch";
        return Err(unprocessable(
            "A chat question stays with the person in the chat.",
            code,
            json!({ "code": code }),
        ));
    }
    card.require_free(&row, &task).await?;
    let task_id = task["id"].as_str().unwrap_or_default().to_owned();
    if !card.is_worker(to).await? {
        let code = "interaction_addressee_user_unavailable";
        return Err(unprocessable(
            "addresseeUserId must identify a user authorized to respond in this company",
            code,
            json!({ "code": code }),
        ));
    }
    let store = &card.state.store;
    let issue = Uuid::parse_str(&task_id).ok();
    if !store
        .person_may_use_work(card.company, Some(to), issue, None)
        .await?
    {
        return Err(ApiError::validation("This person cannot access the task."));
    }
    Card::require_answerer(&row, to)?;
    card.give(&row, to, "Someone else routed this card first")
        .await?;
    let mut details = json!({
        "sourceKind": card.kind.as_str(),
        "sourceId": card.id,
        "interactionId": card.id,
        "transferredToUserId": to,
        "transferredByUserId": me,
        "previousAddresseeUserId": before,
        "previousAddresseeAgentId": row["addresseeAgentId"],
        "reason": reason,
    });
    let agent = row["addresseeAgentId"].as_str();
    let asked = (
        before.map(str::to_owned),
        agent.and_then(|agent| agent.parse().ok()),
    );
    let (id, reason) = (card.id, reason.as_deref());
    Handled::question(id, task_id.clone(), asked, "transferred", reason)
        .given_to(to)
        .note_in(store, card.company, &card.actor, &mut details)
        .await;
    card.log("attention.transferred", Some(&task_id), &details)
        .await;
    Ok(answer(false))
}

#[cfg(test)]
mod tests {
    use time::Duration;

    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        fn path_of(&self, kind: &str, id: &str) -> CardPath {
            Path((self.company.to_string(), kind.to_owned(), id.to_owned()))
        }

        async fn claim(&self, by: &Actor, id: &str) -> Answer {
            let path = self.path_of("issue_thread_interaction", id);
            claim(State(self.state.clone()), by.clone(), path).await
        }

        async fn put_away(&self, by: &Actor, (kind, id): (&str, &str), body: Value) -> Answer {
            let body = serde_json::from_value(body).unwrap();
            let path = self.path_of(kind, id);
            close(State(self.state.clone()), by.clone(), path, Ok(Json(body))).await
        }

        async fn give(&self, by: &Actor, id: &str, to: &str) -> Answer {
            let body = json!({ "userId": to, "reason": "You know this" });
            let body = serde_json::from_value(body).unwrap();
            let path = self.path_of("issue_thread_interaction", id);
            transfer(State(self.state.clone()), by.clone(), path, Ok(Json(body))).await
        }

        /// A task that belongs to no person.
        async fn nobodys(&self, title: &str) -> Uuid {
            let task = self.task(title, "todo", &self.ann, false).await;
            self.run(
                "UPDATE issues SET created_by_user_id = NULL, created_by_agent_id = ? WHERE id = ?",
                &[&self.writer.to_string(), &task.to_string()],
            )
            .await;
            task
        }

        /// What the person hears of others.
        async fn receipts(&self, by: &Actor) -> Vec<Value> {
            let feed = self.view(by, "mine").await;
            feed["receipts"].as_array().unwrap().clone()
        }

        pub(crate) async fn entries(&self, action: &str) -> Vec<Value> {
            let rows: Vec<String> =
                sqlx::query_scalar("SELECT details FROM activity_log WHERE action = ? ORDER BY id")
                    .bind(action.to_owned())
                    .fetch_all(self.state.store.pool())
                    .await
                    .unwrap();
            let read = |text: &String| serde_json::from_str(text).unwrap();
            rows.iter().map(read).collect()
        }
    }

    const QUESTION: &str = "issue_thread_interaction";

    #[tokio::test]
    async fn the_first_who_takes_a_card_has_it() {
        let w = World::new().await;
        let ann = board_user_id(&w.ann);
        let task = w.nobodys("Open").await;
        let ask = json!({ "title": "Who knows?", "payload": {} });
        let id = w.question(task, "suggest_tasks", ask.clone()).await;
        assert_eq!(w.titles(&w.ben, "unassigned").await, ["Who knows?"]);

        let taken = w.claim(&w.ann, &id).await.unwrap();
        assert_eq!(taken["claimedByUserId"], json!(ann));
        assert_eq!(taken["alreadyClaimed"], false);
        assert_eq!(w.claim(&w.ann, &id).await.unwrap()["alreadyClaimed"], true);
        assert_eq!(status_of(w.claim(&w.ben, &id).await), 409);
        assert_eq!(w.titles(&w.ann, "mine").await, ["Who knows?"]);
        assert!(w.titles(&w.ben, "all").await.is_empty());
        assert_eq!(w.entries("attention.claimed").await.len(), 1);

        // Something that is somebody's already, and a closed task.
        let own = w.task("Of ann", "todo", &w.ann, false).await;
        let other = w.question(own, "suggest_tasks", ask.clone()).await;
        assert_eq!(status_of(w.claim(&w.ben, &other).await), 409);
        let done = w.nobodys("Done").await;
        let late = w.question(done, "suggest_tasks", ask).await;
        w.run(
            "UPDATE issues SET status = 'done' WHERE id = ?",
            &[&done.to_string()],
        )
        .await;
        assert_eq!(status_of(w.claim(&w.ben, &late).await), 409);
    }

    #[tokio::test]
    async fn who_may_not_take_a_card() {
        let w = World::new().await;
        let ben = board_user_id(&w.ben);
        let task = w.nobodys("Open").await;
        let ask = json!({ "title": "Who knows?", "payload": {} });
        let id = w.question(task, "suggest_tasks", ask.clone()).await;
        assert_eq!(status_of(w.claim(&w.viewer(), &id).await), 403);
        let agent = Actor::None;
        assert_eq!(status_of(w.claim(&agent, &id).await), 401);
        let nothing = Uuid::now_v7().to_string();
        assert_eq!(status_of(w.claim(&w.ben, &nothing).await), 404);
        assert_eq!(status_of(w.claim(&w.ben, "x").await), 400);

        // Only somebody else than who asked may answer.
        w.run(
            "UPDATE issue_thread_interactions SET effective_resolver_policy = 'not_creator', \
             created_by_user_id = ? WHERE id = ?",
            &[&ben, &id],
        )
        .await;
        assert_eq!(status_of(w.claim(&w.ben, &id).await), 403);

        // An agent that works answers itself.
        w.run(
            "UPDATE issue_thread_interactions SET addressee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &id],
        )
        .await;
        assert_eq!(status_of(w.claim(&w.ann, &id).await), 409);
        w.run("UPDATE agents SET status = 'paused'", &[]).await;
        assert_eq!(status_of(w.claim(&w.ann, &id).await), 200);

        // What is on a private task is not there for others.
        let own = w.task("Own", "todo", &w.ann, true).await;
        let private = w.question(own, "suggest_tasks", ask).await;
        assert_eq!(status_of(w.claim(&w.ben, &private).await), 404);
        let body = json!({ "mode": "withdraw" });
        let card = (QUESTION, private.as_str());
        assert_eq!(status_of(w.put_away(&w.ben, card, body).await), 404);
        assert_eq!(status_of(w.give(&w.ben, &private, &ben).await), 404);
        // And nobody can be given what they may not read.
        assert_eq!(status_of(w.give(&w.ann, &private, &ben).await), 422);
    }

    #[tokio::test]
    async fn a_card_goes_from_one_to_another() {
        let w = World::new().await;
        let (ann, ben) = (board_user_id(&w.ann), board_user_id(&w.ben));
        let task = w.task("Open", "todo", &w.ann, false).await;
        let ask = json!({ "title": "For ann", "for": ann, "payload": {} });
        let id = w.question(task, "suggest_tasks", ask).await;
        let nobody = Uuid::now_v7().to_string();
        for wrong in [nobody.as_str(), "local-board", "x"] {
            assert_eq!(status_of(w.give(&w.ann, &id, wrong).await), 422, "{wrong}");
        }
        let given = w.give(&w.ann, &id, &ben).await.unwrap();
        assert_eq!(given["previousAddresseeUserId"], json!(ann));
        let again = w.give(&w.ann, &id, &ben).await.unwrap();
        assert_eq!(again["alreadyTransferred"], true);
        let feed = w.view(&w.ben, "mine").await;
        let audience = &feed["items"][0]["audience"];
        assert_eq!(audience["transferredByUserId"], json!(ann));
        // Ann gave it away, and needs no word about it.
        assert!(w.receipts(&w.ann).await.is_empty());

        // It is Ben's now, and only who runs the company can take it away.
        w.run(
            "UPDATE company_memberships SET membership_role = 'operator'",
            &[],
        )
        .await;
        assert_eq!(status_of(w.give(&w.ann, &id, &ann).await), 403);
        w.run(
            "UPDATE company_memberships SET membership_role = 'admin' WHERE principal_id = ?",
            &[&ann],
        )
        .await;
        let _ = w.give(&w.ann, &id, &ann).await.unwrap();
        let heard = w.receipts(&w.ben).await;
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0]["outcome"], "transferred");
        assert_eq!(heard[0]["title"], "For ann");
        assert_eq!(heard[0]["reason"], "You know this");
        assert_eq!(heard[0]["transferredToUserId"], json!(ann));
        assert_eq!(heard[0]["issue"]["title"], "Open");

        // Who only looks on can be given nothing.
        w.run(
            "UPDATE company_memberships SET membership_role = 'viewer' WHERE principal_id = ?",
            &[&ben],
        )
        .await;
        assert_eq!(status_of(w.give(&w.ann, &id, &ben).await), 422);
    }

    #[tokio::test]
    async fn a_request_is_taken_back_once() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let ask = json!({ "title": "For ann", "payload": {} });
        let id = w.question(task, "suggest_tasks", ask).await;
        let back = json!({ "mode": "withdraw", "reason": " Not needed " });
        let card = (QUESTION, id.as_str());
        let closed = w.put_away(&w.ben, card, back.clone()).await.unwrap();
        assert_eq!(closed["issueId"], json!(task));
        assert!(w.titles(&w.ann, "all").await.is_empty());
        let Err(ApiError::Detailed { code, details, .. }) =
            w.put_away(&w.ann, card, back.clone()).await
        else {
            panic!("it was closed before");
        };
        assert_eq!(code, "attention_already_closed");
        assert_eq!(details["resolvedByUserId"], json!(board_user_id(&w.ben)));
        let heard = w.receipts(&w.ann).await;
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0]["outcome"], "withdrawn");
        assert_eq!(heard[0]["reason"], "Not needed");
        // No title in the log, and what was put away stays away.
        let entry = w.entries("issue.thread_interaction_withdrawn").await;
        assert_eq!(entry[0]["receipt"]["title"], Value::Null);
        let key = heard[0]["dismissalKey"].as_str().unwrap();
        let store = &w.state.store;
        let ann = board_user_id(&w.ann);
        store
            .set_inbox_dismissal(w.company, &ann, key, None, None)
            .await
            .unwrap();
        assert!(w.receipts(&w.ann).await.is_empty());

        let approval = w.approval(None).await;
        let card = ("approval", approval.as_str());
        let _ = w.put_away(&w.ben, card, back.clone()).await.unwrap();
        let kept = store.get_approval(approval.parse().unwrap()).await.unwrap();
        assert_eq!(kept.status, ApprovalStatus::Cancelled);
        assert_eq!(status_of(w.put_away(&w.ben, card, back.clone()).await), 409);

        // A new agent is decided on, and other cards are no requests.
        let hire = w.approval(None).await;
        w.run(
            "UPDATE approvals SET type = 'hire_agent' WHERE id = ?",
            &[&hire],
        )
        .await;
        let card = ("approval", hire.as_str());
        assert_eq!(status_of(w.put_away(&w.ben, card, back.clone()).await), 422);
        let task = task.to_string();
        let card = ("review", task.as_str());
        assert_eq!(status_of(w.put_away(&w.ben, card, back).await), 422);
    }

    #[tokio::test]
    async fn a_card_is_hidden_for_one_person() {
        let w = World::new().await;
        let task = w.nobodys("Open").await;
        let ask = json!({ "title": "Who knows?", "payload": {} });
        let id = w.question(task, "suggest_tasks", ask).await;
        let card = (QUESTION, id.as_str());
        let _ = w
            .put_away(&w.ann, card, json!({ "mode": "archive" }))
            .await
            .unwrap();
        assert!(w.titles(&w.ann, "all").await.is_empty());
        assert_eq!(w.titles(&w.ann, "archived").await, ["Who knows?"]);
        assert_eq!(w.titles(&w.ben, "all").await, ["Who knows?"]);

        let later = fmt_time(now() + Duration::hours(1));
        let snooze = json!({ "mode": "snooze", "until": later });
        let closed = w.put_away(&w.ben, card, snooze).await.unwrap();
        assert_eq!(closed["until"], json!(later));
        assert_eq!(w.titles(&w.ben, "waiting").await, ["Who knows?"]);

        let before = fmt_time(now() - Duration::hours(1));
        for wrong in [
            json!({ "mode": "snooze" }),
            json!({ "mode": "snooze", "until": before }),
            json!({ "mode": "snooze", "until": "9999-12-31T23:59:59-01:00" }),
            json!({ "mode": "archive", "until": later }),
            json!({ "mode": "withdraw", "fingerprint": "x" }),
            json!({ "mode": "archive", "fingerprint": " " }),
            json!({ "mode": "archive", "reason": "x".repeat(LONGEST_REASON + 1) }),
        ] {
            assert_eq!(
                status_of(w.put_away(&w.ann, card, wrong.clone()).await),
                400,
                "{wrong}"
            );
        }
        let nothing = Uuid::now_v7().to_string();
        let card = (QUESTION, nothing.as_str());
        let answer = w.put_away(&w.ann, card, json!({ "mode": "archive" })).await;
        assert_eq!(status_of(answer), 404);
    }
}
