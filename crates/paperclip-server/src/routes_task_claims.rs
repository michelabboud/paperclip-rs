//! Tasks that programs take for a while, work on and give back or complete
//! (P58; TS `routes/headless-queues-events.ts`,
//! `services/headless-task-queue.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use paperclip_db::board_events::{EventActor, LabelChange, ProgramComment, event_cursor};
use paperclip_db::channel_posts::LabelFilter;
use paperclip_db::channels::{Channel, ChannelRef, ChannelUser};
use paperclip_db::task_claims::{
    Claim, ClaimEnd, ClaimEnded, ClaimLost, ClaimProof, Claimant, Moving, NewDemand, Outside, Pool,
    QueueRules, Whose,
};
use paperclip_domain::{Issue, IssuePriority, IssueStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, MissedTickBehavior};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_agent_instructions::{parsed, said};
use crate::routes_core::path_uuid;
use crate::routes_issues::{
    CommentBody, IssueWriteGate, board_user_id, comment_refused, issue_change, issue_write_gate,
    program_task, ready_comment, tell_of_comment,
};
use crate::routes_privacy::{note_change, require_issue_privacy_manager};
use crate::routes_program_channels::{
    agent_meant, channel_path, not_found, one_channel, project_meant,
};
use crate::routes_program_events::{LONGEST_WAIT, duration};
use crate::routes_program_posts::{event_actor, filed_view, wrong};
use crate::services::agent_files::to_the_end;
use crate::services::authorization::{DecideAction, issue_creator, require_read_scope};
use crate::services::post_schemas::{in_words, known_schema, result_blocks, said_blocks};
use crate::services::program_followers::Standing;
use crate::services::program_labels::{self, MOST_LABELS};
use crate::services::programs::{Caller, Program};
use crate::services::task_giving::{self, Given, refuse_to_reach};
use crate::services::{task_monitors, task_wakes};

const USUAL_LEASE: i64 = 300;
const LONGEST_LEASE: i64 = 3600;
/// Longer than any lease that a channel can allow.
const LONGEST_ASKED: f64 = 86_400.0;
/// So many tasks are tried when others take them first.
const MOST_TRIES: usize = 20;
/// How often it is looked who was not heard of in time.
const SWEEP: Duration = Duration::from_secs(2);
const TOKEN_HEADER: &str = "x-paperclip-claim-token";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/companies/{companyId}/tasks/claim", post(claim))
        .route("/api/issues/{id}/claim/renew", post(renew))
        .route("/api/issues/{id}/claim/release", post(release))
        .route("/api/issues/{id}/claim/complete", post(complete))
        .route("/api/issues/{id}/claim/fail", post(fail))
        .route("/api/issues/{id}/handoff", post(hand_off))
}

/// A time as a number of milliseconds or as `5m`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum Span {
    Millis(f64),
    Text(String),
}

impl Span {
    pub(crate) fn seconds(&self) -> Result<f64, ApiError> {
        let millis = match self {
            Self::Millis(millis) => Some(*millis),
            Self::Text(text) => duration(text),
        };
        millis
            .filter(|millis| millis.is_finite() && *millis >= 0.0)
            .map(|millis| millis / 1e3)
            .ok_or_else(|| wrong("A time is a number of milliseconds, or a text such as 30s or 5m"))
    }
}

/// How long somebody wants to have a task, in seconds.
fn lease_asked(seconds: Option<i64>, span: Option<&Span>) -> Result<Option<i64>, ApiError> {
    if let Some(seconds) = seconds {
        if !(1..=LONGEST_ASKED as i64).contains(&seconds) {
            return Err(wrong("leaseSec must be from 1 to 86400"));
        }
        return Ok(Some(seconds));
    }
    let Some(span) = span else { return Ok(None) };
    // At most what fits, so that it is a whole number.
    Ok(Some(
        span.seconds()?.clamp(1.0, LONGEST_ASKED).round() as i64
    ))
}

/// How long they get it.
fn lease_given(asked: Option<i64>, rules: &QueueRules) -> time::Duration {
    let most = rules.longest_lease.unwrap_or(LONGEST_LEASE);
    let seconds = asked.or(rules.usual_lease).unwrap_or(USUAL_LEASE);
    time::Duration::seconds(seconds.clamp(1, most.max(1)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Free {
    Todo,
    Backlog,
    InReview,
}

impl Free {
    fn status(self) -> IssueStatus {
        match self {
            Self::Todo => IssueStatus::Todo,
            Self::Backlog => IssueStatus::Backlog,
            Self::InReview => IssueStatus::InReview,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OneOrMore {
    One(Free),
    More(Vec<Free>),
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Assignee {
    #[default]
    Unassigned,
    Me,
    Any,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClaimBody {
    issue_id: Option<String>,
    ready: Option<bool>,
    channel: Option<String>,
    project_id: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    status: Option<OneOrMore>,
    #[serde(default)]
    statuses: Vec<Free>,
    #[serde(default)]
    assignee: Assignee,
    lease_sec: Option<i64>,
    lease: Option<Span>,
    wait_sec: Option<f64>,
    wait: Option<Span>,
    #[serde(default)]
    include_untrusted: bool,
}

/// What somebody looks for.
struct Wanted {
    statuses: Vec<IssueStatus>,
    lease: Option<i64>,
    channel: Option<(String, bool)>,
    project: Option<String>,
    labels: Vec<LabelFilter>,
    whose: Whose,
    with_untrusted: bool,
}

impl ClaimBody {
    fn waits(&self) -> Result<Duration, ApiError> {
        let seconds = match (self.wait_sec, &self.wait) {
            (Some(seconds), _) => seconds,
            (None, Some(span)) => span.seconds()?,
            (None, None) => 0.0,
        };
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(wrong("waitSec must be a number of seconds"));
        }
        let most = LONGEST_WAIT.as_secs_f64();
        Ok(Duration::from_secs_f64(seconds.min(most)))
    }

    fn wanted(&self) -> Result<Wanted, ApiError> {
        let mut statuses = Vec::new();
        let one_or_more: &[Free] = match &self.status {
            Some(OneOrMore::One(one)) => std::slice::from_ref(one),
            Some(OneOrMore::More(more)) => more,
            None => &[],
        };
        for free in one_or_more.iter().chain(&self.statuses) {
            if !statuses.contains(&free.status()) {
                statuses.push(free.status());
            }
        }
        if statuses.is_empty() {
            statuses.push(IssueStatus::Todo);
        }
        Ok(Wanted {
            statuses,
            lease: lease_asked(self.lease_sec, self.lease.as_ref())?,
            channel: self.channel.as_deref().map(channel_path).transpose()?,
            project: self.project_id.clone(),
            labels: (self.labels.iter())
                .map(|label| program_labels::filter(label))
                .collect::<Result<_, _>>()?,
            whose: match self.assignee {
                Assignee::Unassigned => Whose::Nobodys,
                Assignee::Me => Whose::Mine,
                Assignee::Any => Whose::Either,
            },
            with_untrusted: self.include_untrusted,
        })
    }
}

/// Whether a channel gives its tasks to this program, and why not.
async fn may_have(
    state: &AppState,
    program: &Program,
    rules: &QueueRules,
) -> Result<Result<(), (&'static str, &'static str)>, ApiError> {
    let agent = program.agent.as_ref().map(|agent| agent.0);
    let is_one = agent.is_some_and(|id| rules.agents.contains(&id.to_string()));
    if !rules.agents.is_empty() && !is_one {
        let why = "Caller agent is not in channel queueConfig.allowedAgentIds";
        return Ok(Err(("channel_agent_denied", why)));
    }
    if rules.roles.is_empty() {
        return Ok(Ok(()));
    }
    let role = match agent {
        Some(id) => Some(state.store.get_agent(id).await?.role),
        None => None,
    };
    let is_in = |role: &str| rules.roles.iter().any(|one| one == role);
    Ok(if role.is_some_and(|role| is_in(role.as_str())) {
        Ok(())
    } else {
        let why = "Caller role is not in channel queueConfig.allowedRoles";
        Err(("channel_role_denied", why))
    })
}

pub(crate) fn claim_refused(code: &str, why: &str, details: Value) -> ApiError {
    ApiError::detailed(StatusCode::CONFLICT, why, code, details)
}

pub(crate) fn task_paused() -> ApiError {
    claim_refused("issue_paused", "Issue tree is currently paused", json!({}))
}

pub(crate) fn lost(claim: &ClaimLost) -> ApiError {
    let details = json!({ "currentEpoch": claim.epoch, "status": claim.status });
    claim_refused("claim_lost", "claim_lost", details)
}

/// A new secret for a task, which is told only to who takes it.
fn new_token() -> Result<String, ApiError> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    let text = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    Ok(format!("clm_{text}"))
}

/// Refuse what somebody may not do to a task that they may read.
pub(crate) async fn may_work_on(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    is_shared: bool,
) -> Result<(), ApiError> {
    match issue_write_gate(state, actor, issue, DecideAction::IssueMutate).await? {
        IssueWriteGate::Allowed => {}
        IssueWriteGate::ReadDenied => return Err(ApiError::resource_not_found()),
        IssueWriteGate::WriteDenied(why) => return Err(ApiError::forbidden(why)),
    }
    let Actor::Agent { agent_id, .. } = actor else {
        return Ok(());
    };
    if state.store.holds_claim(issue.id, *agent_id).await? {
        return Ok(());
    }
    if is_shared && issue.assignee_agent_id != Some(*agent_id) {
        let on = (issue.id, issue.project_id);
        let company = issue.company_id;
        return task_giving::require_trust(state, actor, company, on, refuse_to_reach).await;
    }
    task_giving::may_change(state, actor, issue).await
}

/// How somebody takes a task.
struct Taking<'a> {
    state: &'a AppState,
    caller: &'a Caller,
    program: &'a Program,
    wanted: &'a Wanted,
}

/// What came of it when they tried.
enum Taken {
    Now(Value),
    /// With the state of the task.
    NotFree(ApiError),
}

impl Taking<'_> {
    fn user(&self) -> Option<String> {
        let is_person = matches!(self.caller.actor, Actor::Board { .. });
        is_person.then(|| board_user_id(&self.caller.actor))
    }

    fn agent(&self) -> Option<Uuid> {
        self.program.agent.as_ref().map(|agent| agent.0)
    }

    /// Take this task, which they may, if it is free.
    async fn take(&self, issue: &Issue, rules: &QueueRules) -> Result<Taken, ApiError> {
        let (state, caller) = (self.state.clone(), self.caller.clone());
        let (agent, user) = (self.agent(), self.user());
        let by = event_actor(&caller, self.program);
        let lease = lease_given(self.wanted.lease, rules);
        let (statuses, before) = (self.wanted.statuses.clone(), issue.clone());
        // Else it could be taken and nobody told of it.
        to_the_end(async move {
            let (store, company) = (&state.store, before.company_id);
            let token = new_token()?;
            let who = Claimant {
                agent,
                user: user.as_deref(),
            };
            let (on, hash) = ((company, before.id), sha256_hex(&token));
            let taken = store.claim_task(on, &statuses, (who, &by), (&hash, lease));
            let claim = match taken.await? {
                Ok(claim) => claim,
                Err(not) if not.why == "issue_paused" => {
                    return Ok(Taken::NotFree(task_paused()));
                }
                Err(not) => {
                    let details = json!({ "status": not.status, "reason": not.why });
                    let code = "task_not_claimable";
                    return Ok(Taken::NotFree(claim_refused(code, code, details)));
                }
            };
            state.log_bell.ring(company);
            let after = store.get_issue(before.id).await?;
            let mut details = issue_change(&before, &after);
            details["claimEpoch"] = json!(claim.epoch);
            details["claimAttemptCount"] = json!(claim.attempts);
            details["leaseExpiresAt"] = json!(claim.expires_at);
            details["holderProfile"] = json!(by.profile);
            let (entity, action) = (("issue", before.id), "issue.claimed");
            note_change(&state, &caller.actor, company, action, entity, &details).await;
            let view = claim_view(&state, &caller, &after, (&token, &claim)).await?;
            Ok(Taken::Now(view))
        })
        .await
    }

    /// Take the first task that is free, if there is one. Else why they may not
    /// take one that is.
    async fn first(&self, company: Uuid) -> Result<Result<Value, Option<ApiError>>, ApiError> {
        let (state, wanted) = (self.state, self.wanted);
        let (store, actor) = (&state.store, &self.caller.actor);
        let scope = require_read_scope(actor)?;
        let path = wanted.channel.as_ref().map(|(path, _)| path.as_str());
        let mut channels: Vec<(Channel, QueueRules)> = Vec::new();
        for channel in store.channels(company, &scope, path).await? {
            let is_meant = match &wanted.channel {
                Some((path, false)) => channel.path == *path,
                _ => true,
            };
            let rules = QueueRules::of(&channel.queue);
            if is_meant
                && self.program.may_use(&channel.path)
                && may_have(state, self.program, &rules).await?.is_ok()
            {
                channels.push((channel, rules));
            }
        }
        let project = match &wanted.project {
            Some(name) => Some(project_meant(state, actor, company, name).await?),
            None => None,
        };
        let (agent, user) = (self.agent(), self.user());
        let mut pool = Pool {
            statuses: wanted.statuses.clone(),
            whose: wanted.whose,
            channels: channels.iter().map(|(channel, _)| channel.id).collect(),
            // What is in no channel is shared with no agent, so an agent gets
            // only its own there.
            outside: match agent {
                _ if wanted.channel.is_some() || !self.program.is_everywhere() => Outside::None,
                Some(_) => Outside::Own,
                None => Outside::All,
            },
            project,
            labels: wanted.labels.clone(),
            with_untrusted: wanted.with_untrusted,
            oldest_first: match (&wanted.channel, &channels[..]) {
                (Some((_, false)), [(_, rules)]) => rules.is_oldest_first,
                _ => false,
            },
            skip: BTreeSet::new(),
        };
        let mut refused = None;
        for _ in 0..MOST_TRIES {
            let who = Claimant {
                agent,
                user: user.as_deref(),
            };
            let Some(task) = store.free_task(company, &scope, who, &pool).await? else {
                break;
            };
            pool.skip.insert(task);
            let (issue, place) = (
                store.get_issue(task).await?,
                store.program_task(company, task).await?.channel,
            );
            let rules = place.and_then(|(id, _)| {
                let its = channels.iter().find(|(channel, _)| channel.id == id);
                its.map(|(_, rules)| rules.clone())
            });
            if let Err(err) = may_work_on(state, actor, &issue, rules.is_some()).await {
                if err.status().is_server_error() {
                    return Err(err);
                }
                refused = Some(err);
                continue;
            }
            if let Taken::Now(view) = self.take(&issue, &rules.unwrap_or_default()).await? {
                return Ok(Ok(view));
            }
        }
        Ok(Err(refused))
    }

    /// Take the task that they name.
    async fn named(&self, issue: &Issue) -> Result<Value, ApiError> {
        let rules = rules_of(self.state, self.caller, issue).await?;
        if let Some(rules) = &rules
            && let Err((code, why)) = may_have(self.state, self.program, rules).await?
        {
            let status = StatusCode::FORBIDDEN;
            return Err(ApiError::detailed(status, why, code, json!({})));
        }
        may_work_on(self.state, &self.caller.actor, issue, rules.is_some()).await?;
        match self.take(issue, &rules.unwrap_or_default()).await? {
            Taken::Now(view) => Ok(view),
            Taken::NotFree(err) => Err(err),
        }
    }
}

/// How the channel of a task hands out its tasks, if it is in one.
async fn rules_of(
    state: &AppState,
    caller: &Caller,
    issue: &Issue,
) -> Result<Option<QueueRules>, ApiError> {
    let (store, company) = (&state.store, issue.company_id);
    let task = store.program_task(company, issue.id).await?;
    let Some((id, _)) = task.channel else {
        return Ok(None);
    };
    let scope = require_read_scope(&caller.actor)?;
    let channel = store.channel(company, &ChannelRef::Id(id), &scope).await?;
    Ok(channel.map(|channel| QueueRules::of(&channel.queue)))
}

/// A task that somebody has now, and what shows it.
async fn claim_view(
    state: &AppState,
    caller: &Caller,
    issue: &Issue,
    (token, claim): (&str, &Claim),
) -> Result<Value, ApiError> {
    let view = filed_view(state, caller, issue.company_id, issue.id).await?;
    Ok(json!({
        "cursor": view["cursor"],
        "issue": view,
        "claimToken": token,
        "claimEpoch": claim.epoch,
        "leaseExpiresAt": claim.expires_at,
    }))
}

async fn claim(
    State(state): State<AppState>,
    Path(company): Path<String>,
    parts: Parts,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let company = path_uuid(&company)?;
    let standing = Standing::new(state.clone(), parts, company, "tasks.claim");
    let (caller, _) = standing.now().await?;
    let body: ClaimBody = parsed(body.map_or_else(|| json!({}), |Json(body)| body))?;
    let wanted = body.wanted()?;
    if let Some(named) = &body.issue_id {
        let (issue, program) = program_task(&state, &caller, named, "tasks.claim").await?;
        if issue.company_id != company {
            return Err(ApiError::resource_not_found());
        }
        let taking = Taking {
            state: &state,
            caller: &caller,
            program: &program,
            wanted: &wanted,
        };
        return Ok(Json(taking.named(&issue).await?).into_response());
    }
    if body.ready == Some(false) {
        return Err(wrong("Either issueId or ready=true must be provided"));
    }
    // First, so that nothing becomes free unheard after the first look.
    let mut rings = state.log_bell.listen(company);
    let until = Instant::now() + body.waits()?;
    loop {
        // Whoever waits can lose their key meanwhile.
        let (caller, program) = standing.now().await?;
        let taking = Taking {
            state: &state,
            caller: &caller,
            program: &program,
            wanted: &wanted,
        };
        let refused = match taking.first(company).await? {
            Ok(view) => return Ok(Json(view).into_response()),
            Err(refused) => refused,
        };
        let is_over = tokio::select! {
            biased;
            () = state.shutdown.cancelled() => true,
            () = tokio::time::sleep_until(until) => true,
            () = rings.rung() => false,
        };
        if is_over {
            return match refused {
                Some(why) => Err(why),
                None => Ok(StatusCode::NO_CONTENT.into_response()),
            };
        }
    }
}

/// What somebody shows for their claim, in the header or in what they send.
pub(crate) fn proof(
    headers: &HeaderMap,
    token: Option<&str>,
    epoch: Option<i64>,
) -> (String, ClaimProof) {
    let filled = |text: &str| Some(text.trim().to_owned()).filter(|text| !text.is_empty());
    let header = headers
        .get(TOKEN_HEADER)
        .and_then(|text| text.to_str().ok());
    let token = header.and_then(filled).or(token.and_then(filled));
    let token_hash = token.as_deref().map(sha256_hex);
    let proof = ClaimProof { token_hash, epoch };
    (token.unwrap_or_default(), proof)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RenewBody {
    claim_token: Option<String>,
    claim_epoch: Option<i64>,
    lease_sec: Option<i64>,
    lease: Option<Span>,
}

async fn renew(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    let (issue, program) = program_task(&state, &caller, &id, "tasks.claim_renew").await?;
    let body: RenewBody = parsed(body.map_or_else(|| json!({}), |Json(body)| body))?;
    let (token, proof) = proof(&headers, body.claim_token.as_deref(), body.claim_epoch);
    let rules = rules_of(&state, &caller, &issue).await?;
    let asked = lease_asked(body.lease_sec, body.lease.as_ref())?;
    let lease = lease_given(asked, &rules.unwrap_or_default());
    let by = event_actor(&caller, &program);
    let on = (issue.company_id, issue.id);
    let renewed = state.store.renew_claim(on, &proof, &by, lease).await?;
    let claim = renewed.map_err(|claim| lost(&claim))?;
    state.log_bell.ring(issue.company_id);
    let view = claim_view(&state, &caller, &issue, (&token, &claim)).await?;
    Ok(Json(view))
}

/// Somebody ends their work on a task.
pub(crate) struct Ending {
    pub(crate) issue: Issue,
    pub(crate) caller: Caller,
    pub(crate) by: EventActor,
    pub(crate) proof: ClaimProof,
    pub(crate) end: ClaimEnd,
    pub(crate) says: Option<String>,
}

impl Ending {
    /// Whether they show that it is theirs. Else somebody just says that a
    /// task is done.
    fn is_shown(&self) -> bool {
        self.proof.token_hash.is_some()
    }

    pub(crate) async fn save(self, state: &AppState) -> Result<(Value, i64), ApiError> {
        let (is_shown, store) = (self.is_shown(), &state.store);
        let (issue, actor) = (&self.issue, &self.caller.actor);
        let (company, on) = (issue.company_id, (issue.company_id, issue.id));
        let says = match self.says {
            Some(text) => {
                let blocks = match &self.end {
                    ClaimEnd::Complete { blocks, .. } => blocks.clone(),
                    _ => Vec::new(),
                };
                let program = ProgramComment {
                    actor: self.by.clone(),
                    blocks,
                    ..ProgramComment::default()
                };
                let mut body = CommentBody::on_claim(text, program, is_shown);
                if matches!(self.end, ClaimEnd::Ask(_)) {
                    body = body.quietly();
                }
                Some(ready_comment(state, actor, issue, body).await?)
            }
            None => None,
        };
        let new = says.as_ref().map(|ready| ready.of(issue));
        let ended = store.end_claim(on, &self.proof, &self.by, &self.end, new.as_ref());
        let ended = ended.await.map_err(comment_refused)?;
        let ClaimEnded::Done {
            comment,
            epoch,
            attempts,
            most_attempts,
            seq,
        } = ended
        else {
            if let (ClaimEnd::HandOff(_), ClaimEnded::OtherDemand) = (&self.end, &ended) {
                return Err(other_demand());
            }
            return Err(refused(&ended));
        };
        state.log_bell.ring(company);
        let after = store.get_issue(issue.id).await?;
        let mut details = issue_change(issue, &after);
        details["claimEpoch"] = json!(epoch);
        details["commentId"] = json!(comment);
        if is_shown {
            details["onClaim"] = json!(true);
        }
        if let ClaimEnd::Release(moving) | ClaimEnd::HandOff(moving) = &self.end
            && let Some((_, path)) = &moving.channel
        {
            details["channel"] = json!(path);
        }
        let action = match &self.end {
            ClaimEnd::Release(_) => "issue.claim_released",
            ClaimEnd::HandOff(_) => "issue.handed_off",
            ClaimEnd::Cancel => "issue.cancelled",
            ClaimEnd::Ask(new) => {
                details["interactionId"] = json!(new.id);
                "issue.updated"
            }
            // The words are in the comment, which can be deleted.
            ClaimEnd::Complete { .. } => "issue.completed",
            ClaimEnd::Fail { .. } => {
                details["claimAttemptCount"] = json!(attempts);
                details["maxAttempts"] = json!(most_attempts);
                match after.status {
                    IssueStatus::Blocked => "issue.claim_poison_blocked",
                    _ => "issue.claim_failed_requeued",
                }
            }
        };
        note_change(state, actor, company, action, ("issue", issue.id), &details).await;
        task_monitors::settle(state, &after).await;
        // Its agent would work on without the answer, if what the task waited for
        // before is done.
        if !matches!(self.end, ClaimEnd::Ask(_)) {
            task_wakes::changed(state, actor, issue, &after).await;
        }
        if let (Some(id), Some(ready)) = (comment, says) {
            let told = tell_of_comment(state, actor, &after, (id, ready), false).await;
            if let Err(err) = told {
                // It is saved, and the claim is over.
                tracing::warn!(?err, issue = %issue.id, "a comment is not told of");
            }
        }
        let view = filed_view(state, &self.caller, company, issue.id).await?;
        Ok((view, seq))
    }
}

fn refused(ended: &ClaimEnded) -> ApiError {
    match ended {
        ClaimEnded::Lost(claim) => lost(claim),
        ClaimEnded::WaitsForTool(id) => claim_refused(
            "tool_review_pending",
            "This task is waiting for a connection review. Finish unrelated work, then yield \
             in_review without retrying the governed call.",
            json!({ "actionRequestId": id }),
        ),
        ClaimEnded::Running => claim_refused(
            "task_claimed",
            "Task currently has an active execution run",
            json!({}),
        ),
        ClaimEnded::Finished => claim_refused(
            "task_finished",
            "The task is completed or cancelled; reopen it first",
            json!({}),
        ),
        ClaimEnded::OtherLabels(names) => claim_refused(
            "label_conflict",
            "Labels are not as they were expected to be",
            json!({ "conflictingKeys": names }),
        ),
        ClaimEnded::OtherDemand => claim_refused(
            "result_schema_mismatch",
            "What the result of the task has to be like was changed just now. Read the task again",
            json!({}),
        ),
        ClaimEnded::IsPrivate => ApiError::validation(
            "A task cannot be moved into or out of a private channel, as others would read it then",
        ),
        ClaimEnded::AskedAlready => claim_refused(
            "asked_already",
            "The same key was used just now; ask again to get that question",
            json!({}),
        ),
        ClaimEnded::MadePrivate => ApiError::conflict("The task was made private meanwhile"),
        ClaimEnded::NoChannel => not_found(),
        ClaimEnded::TooManyLabels => wrong(&format!(
            "A task can have at most {MOST_LABELS} labels with values"
        )),
        ClaimEnded::Done { .. } => ApiError::internal("a claim that ended is not refused"),
    }
}

pub(crate) fn filled(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReleaseBody {
    claim_token: Option<String>,
    claim_epoch: Option<i64>,
    comment: Option<String>,
    status: Option<Free>,
    channel: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    unset_labels: Vec<String>,
}

async fn release(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    let (issue, program) = program_task(&state, &caller, &id, "tasks.claim_release").await?;
    let body: ReleaseBody = parsed(body.map_or_else(|| json!({}), |Json(body)| body))?;
    if body.channel.is_some() {
        may_move(&state, &caller.actor, &issue).await?;
    }
    let moving = Moving {
        status: body.status.unwrap_or(Free::Todo).status(),
        labels: label_change(body.labels, body.unset_labels, BTreeMap::new())?,
        channel: channel_to(&caller, &program, body.channel.as_deref())?,
        agent: None,
        assign_only_open: false,
        priority: None,
        result_schema: None,
        blockers: Default::default(),
        by: issue_creator(&caller.actor),
    };
    let ending = Ending {
        by: event_actor(&caller, &program),
        proof: proof(&headers, body.claim_token.as_deref(), body.claim_epoch).1,
        end: ClaimEnd::Release(Box::new(moving)),
        says: filled(body.comment),
        issue,
        caller,
    };
    let (_, seq) = to_the_end(async move { ending.save(&state).await }).await?;
    Ok(Json(
        json!({ "released": true, "cursor": event_cursor(seq) }),
    ))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CompleteBody {
    claim_token: Option<String>,
    claim_epoch: Option<i64>,
    message: Option<String>,
    comment: Option<String>,
    pr_url: Option<String>,
    /// The result, as `result_schema` or what the task asks for says.
    data: Option<Value>,
    blocks: Option<Vec<Value>>,
    result_schema: Option<String>,
}

async fn complete(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    let (issue, program) = program_task(&state, &caller, &id, "tasks.complete").await?;
    let body: CompleteBody = parsed(body.map_or_else(|| json!({}), |Json(body)| body))?;
    let company = issue.company_id;
    let task = state.store.program_task(company, issue.id).await?;
    let said = (
        body.data,
        body.result_schema,
        said_blocks(body.blocks, None)?,
    );
    let blocks = result_blocks(&state, company, task.result_schema.as_deref(), said).await?;
    let pull_request = filled(body.pr_url);
    if let Some(url) = &pull_request {
        let is_web = reqwest::Url::parse(url)
            .is_ok_and(|url| ["http", "https"].contains(&url.scheme()) && url.has_host());
        if !is_web {
            return Err(wrong("prUrl must be the address of a pull request"));
        }
    }
    let made = pull_request
        .as_ref()
        .map(|url| format!("Completed ({url})"));
    let made = in_words(&blocks).or(made);
    let ending = Ending {
        by: event_actor(&caller, &program),
        proof: proof(&headers, body.claim_token.as_deref(), body.claim_epoch).1,
        end: ClaimEnd::Complete {
            pull_request,
            blocks,
            asked: task.result_schema,
            waits_for_tools: program.agent.is_some(),
        },
        says: filled(body.message).or(filled(body.comment)).or(made),
        issue,
        caller,
    };
    if !ending.is_shown() {
        may_work_on(&state, &ending.caller.actor, &ending.issue, false).await?;
    }
    let (view, _) = to_the_end(async move { ending.save(&state).await }).await?;
    Ok(Json(view))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FailBody {
    claim_token: Option<String>,
    claim_epoch: Option<i64>,
    reason: String,
    requeue: Option<bool>,
}

async fn fail(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (issue, program) = program_task(&state, &caller, &id, "tasks.fail").await?;
    let body: FailBody = parsed(body)?;
    let reason = filled(Some(body.reason)).ok_or_else(|| wrong("reason must say why"))?;
    let ending = Ending {
        by: event_actor(&caller, &program),
        proof: proof(&headers, body.claim_token.as_deref(), body.claim_epoch).1,
        end: ClaimEnd::Fail {
            reason: reason.clone(),
            requeue: body.requeue.unwrap_or(true),
        },
        says: Some(reason),
        issue,
        caller,
    };
    let (view, _) = to_the_end(async move { ending.save(&state).await }).await?;
    Ok(Json(view))
}

pub(crate) fn other_demand() -> ApiError {
    ApiError::detailed(
        StatusCode::FORBIDDEN,
        "Only people can change or take away what the result of a task has to be like",
        "result_schema_ref_immutable_for_agent",
        json!({}),
    )
}

/// The labels of a task from here on, if they are as somebody thinks.
pub(crate) fn label_change(
    set: BTreeMap<String, String>,
    unset: Vec<String>,
    only_if: BTreeMap<String, Option<String>>,
) -> Result<LabelChange, ApiError> {
    program_labels::checked(&set)?;
    let names = unset.iter().map(|name| (name.clone(), "-".to_owned()));
    program_labels::checked(&names.collect())?;
    Ok(LabelChange {
        set,
        unset,
        only_if,
        most: MOST_LABELS,
    })
}

/// Others read a task where it is moved to, and take it from there.
pub(crate) async fn may_move(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<(), ApiError> {
    let place = (issue.id, issue.project_id);
    task_giving::require_trust(state, actor, issue.company_id, place, refuse_to_reach).await
}

/// The channel that somebody moves a task to.
pub(crate) fn channel_to(
    caller: &Caller,
    program: &Program,
    named: Option<&str>,
) -> Result<Option<(ChannelUser, String)>, ApiError> {
    let Some(named) = named else { return Ok(None) };
    let path = one_channel(named)?;
    program.require_channel(&path)?;
    let actor = &caller.actor;
    let user = ChannelUser {
        scope: require_read_scope(actor)?,
        by: issue_creator(actor),
        user: matches!(actor, Actor::Board { .. }).then(|| board_user_id(actor)),
        profile: program.profile.clone(),
        is_manager: false,
        may_change: false,
    };
    Ok(Some((user, path)))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HandOffBody {
    claim_token: Option<String>,
    claim_epoch: Option<i64>,
    channel: Option<String>,
    status: Option<Free>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    unset_labels: Vec<String>,
    /// How labels have to be now, where null is that there is none.
    #[serde(default)]
    if_labels: BTreeMap<String, Option<String>>,
    #[serde(default, deserialize_with = "said")]
    assignee: Option<Option<String>>,
    #[serde(default)]
    unassign: bool,
    priority: Option<IssuePriority>,
    /// What its result has to be like, or null for nothing in particular.
    #[serde(default, deserialize_with = "said")]
    result_schema: Option<Option<String>>,
    comment: Option<String>,
}

/// Have others go on with a task, in this channel or in another.
async fn hand_off(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    let (issue, program) = program_task(&state, &caller, &id, "tasks.handoff").await?;
    let body: HandOffBody = parsed(body.map_or_else(|| json!({}), |Json(body)| body))?;
    let (company, actor) = (issue.company_id, &caller.actor);
    let result_schema = match body.result_schema {
        Some(Some(said)) => Some(Some(known_schema(&state, company, &said).await?)),
        said => said,
    };
    // Else an agent could complete the task without the result that is asked for.
    let only_if_none = matches!(actor, Actor::Agent { .. });
    let result_schema = result_schema.map(|schema| NewDemand {
        schema,
        only_if_none,
    });
    let agent = match body.assignee {
        _ if body.unassign => Some(None),
        Some(None) => Some(None),
        Some(Some(name)) => Some(Some(agent_meant(&state, company, name.trim()).await?)),
        None => None,
    };
    may_work_on(&state, actor, &issue, false).await?;
    if body.channel.is_some() {
        may_move(&state, actor, &issue).await?;
    }
    if let Some(agent) = agent {
        // As when they change who has it in any other way (D86).
        if issue.visibility != "open" && matches!(actor, Actor::Board { .. }) {
            require_issue_privacy_manager(&state, actor, &issue).await?;
        }
        let given = Given::Task(&issue);
        task_giving::may_give(&state, actor, company, given, (agent, None)).await?;
    }
    let moving = Moving {
        status: body.status.unwrap_or(Free::Todo).status(),
        labels: label_change(body.labels, body.unset_labels, body.if_labels)?,
        channel: channel_to(&caller, &program, body.channel.as_deref())?,
        agent,
        assign_only_open: issue.visibility == "open",
        priority: body.priority,
        result_schema,
        blockers: Default::default(),
        by: issue_creator(&caller.actor),
    };
    let ending = Ending {
        by: event_actor(&caller, &program),
        proof: proof(&headers, body.claim_token.as_deref(), body.claim_epoch).1,
        end: ClaimEnd::HandOff(Box::new(moving)),
        says: filled(body.comment),
        issue,
        caller,
    };
    let (view, _) = to_the_end(async move { ending.save(&state).await }).await?;
    Ok(Json(view))
}

/// Take tasks back from those who were not heard of in time.
pub async fn watch(state: AppState) {
    let mut tick = tokio::time::interval(SWEEP);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        match state.store.expire_claims().await {
            Ok(companies) => companies.iter().for_each(|id| state.log_bell.ring(*id)),
            Err(err) => tracing::error!(%err, "tasks are not taken back in time"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};

    /// A company with a key of Ann and an agent from outside.
    struct Shop {
        w: World,
        ann: String,
        tool: String,
        agent: Uuid,
    }

    impl Shop {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let new = json!({ "name": "Tool", "role": "engineer" });
            let told = w.connects(&plain(&w.ann), new).await.unwrap();
            let tool = told["apiKey"].as_str().unwrap().to_owned();
            let agent = id_in(&told["agentId"]);
            Self {
                w,
                ann,
                tool,
                agent,
            }
        }

        /// A task that is ready in a channel.
        async fn ready(&self, title: &str, more: Value) -> Uuid {
            let mut post = json!({ "channel": "team/a", "title": title, "status": "todo" });
            for (key, value) in more.as_object().unwrap() {
                post[key] = value.clone();
            }
            let at = format!("/api/companies/{}/channels/posts", self.w.company);
            let filed = asks(&self.w, Some(&self.ann), ("POST", &at), post).await;
            assert_eq!(filed.0, 201, "{}", filed.1);
            id_in(&filed.1["id"])
        }

        async fn claims(&self, key: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/companies/{}/tasks/claim", self.w.company);
            asks(&self.w, Some(key), ("POST", &at), body).await
        }

        async fn ends(&self, key: &str, task: Uuid, how: &str, body: Value) -> (u16, Value) {
            let at = match how.strip_prefix("../") {
                Some(other) => format!("/api/issues/{task}/{other}"),
                None => format!("/api/issues/{task}/claim/{how}"),
            };
            asks(&self.w, Some(key), ("POST", &at), body).await
        }

        async fn status(&self, task: Uuid) -> &'static str {
            let task = self.w.state.store.get_issue(task).await.unwrap();
            task.status.as_str()
        }

        async fn told(&self) -> Vec<String> {
            let sql = "SELECT event_type FROM board_events ORDER BY seq";
            let pool = self.w.state.store.pool();
            sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
        }

        async fn sets(&self, sql: &'static str, task: Uuid) {
            self.w.run(sql, &[&task.to_string()]).await;
        }
    }

    #[tokio::test]
    async fn a_task_is_taken_by_one_and_completed_by_them() {
        let s = Shop::new().await;
        let low = s.ready("Low", json!({ "priority": "low" })).await;
        let high = s
            .ready(
                "High",
                json!({ "priority": "high", "labels": { "env": "prod" } }),
            )
            .await;
        let (status, mine) = s
            .claims(&s.tool, json!({ "ready": true, "leaseSec": 60 }))
            .await;
        assert_eq!(status, 200, "{mine}");
        assert_eq!(id_in(&mine["issue"]["id"]), high);
        assert_eq!(mine["issue"]["status"], "in_progress");
        assert_eq!(mine["issue"]["claimHolderAgentId"], json!(s.agent));
        assert_eq!(mine["claimEpoch"], 1);
        let token = mine["claimToken"].as_str().unwrap();
        assert!(token.starts_with("clm_"));
        assert!(!paperclip_domain::redaction::redact_text(token).contains(token));
        // Nobody else gets it, and the next one gets the other.
        let taken = s.claims(&s.ann, json!({ "issueId": high })).await;
        assert_eq!(
            (taken.0, &taken.1["code"]),
            (409, &json!("task_not_claimable"))
        );
        assert_eq!(
            id_in(&s.claims(&s.ann, json!({})).await.1["issue"]["id"]),
            low
        );
        assert_eq!(s.claims(&s.ann, json!({ "ready": true })).await.0, 204);

        let wrong = json!({ "claimToken": "clm_other", "message": "Done" });
        let refused = s.ends(&s.tool, high, "complete", wrong).await;
        assert_eq!((refused.0, &refused.1["code"]), (409, &json!("claim_lost")));
        assert_eq!(s.ends(&s.ann, high, "complete", json!({})).await.0, 409);
        assert_eq!(s.status(high).await, "in_progress");
        let done = json!({
            "claimToken": token, "message": "Done", "prUrl": "https://github.com/a/b/pull/1",
        });
        let done = s.ends(&s.tool, high, "complete", done).await;
        assert_eq!(
            (done.0, &done.1["status"]),
            (200, &json!("done")),
            "{}",
            done.1
        );
        assert_eq!(done.1["claimHolderAgentId"], Value::Null);
        let store = &s.w.state.store;
        let products = store
            .list_issue_work_products(s.w.company, high)
            .await
            .unwrap();
        assert_eq!(products.len(), 1);
        let said = store.list_comments(high).await.unwrap();
        assert_eq!(said[0]["body"], "Done");
        // It is over.
        let again = json!({ "claimToken": token });
        assert_eq!(s.ends(&s.tool, high, "complete", again).await.0, 409);
    }

    #[tokio::test]
    async fn what_is_given_back_or_failed_can_be_taken_again() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        let mine = s.claims(&s.tool, json!({})).await.1;
        let back = json!({
            "claimToken": mine["claimToken"], "comment": "Not for me", "labels": { "lang": "de" },
        });
        let back = s.ends(&s.tool, task, "release", back).await;
        assert_eq!(
            (back.0, &back.1["released"]),
            (200, &json!(true)),
            "{}",
            back.1
        );
        for attempt in 1..=3 {
            let mine = s.claims(&s.tool, json!({ "labels": ["lang=de"] })).await.1;
            assert_eq!(mine["issue"]["claimAttemptCount"], attempt);
            let body = json!({ "claimToken": mine["claimToken"], "reason": "No access" });
            let failed = s.ends(&s.tool, task, "fail", body).await;
            assert_eq!(failed.0, 200, "{}", failed.1);
            let then = if attempt < 3 { "todo" } else { "blocked" };
            assert_eq!(failed.1["status"], then);
        }
        let told = s.told().await;
        for kind in [
            "task.lease_released",
            "labels.changed",
            "task.failed",
            "task.lease_poison_blocked",
        ] {
            assert!(told.iter().any(|one| one == kind), "{kind}");
        }
        // A person looked at it.
        s.sets("UPDATE issues SET status = 'todo' WHERE id = ?", task)
            .await;
        let mine = s.claims(&s.tool, json!({})).await.1;
        assert_eq!(mine["issue"]["claimAttemptCount"], 1);
    }

    #[tokio::test]
    async fn a_task_is_free_again_when_nobody_is_heard_of() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        let mine = s.claims(&s.tool, json!({})).await.1;
        let store = &s.w.state.store;
        assert!(store.expire_claims().await.unwrap().is_empty());
        let late = "UPDATE issues SET claim_lease_expires_at = '2020-01-01T00:00:00Z' WHERE id = ?";
        s.sets(late, task).await;
        // Nobody took it meanwhile, so they can go on.
        let more = json!({ "claimToken": mine["claimToken"], "lease": "10m" });
        let more = s.ends(&s.tool, task, "renew", more).await;
        assert_eq!(more.0, 200, "{}", more.1);
        assert!(store.expire_claims().await.unwrap().is_empty());
        s.sets(late, task).await;
        assert_eq!(store.expire_claims().await.unwrap().len(), 1);
        assert_eq!(s.status(task).await, "todo");
        let gone = json!({ "claimToken": mine["claimToken"] });
        let gone = s.ends(&s.tool, task, "renew", gone).await;
        assert_eq!((gone.0, &gone.1["code"]), (409, &json!("claim_lost")));
        assert_eq!(gone.1["details"]["currentEpoch"], 2);
        let other = s.claims(&s.ann, json!({})).await.1;
        assert_eq!(other["claimEpoch"], 3);
    }

    #[tokio::test]
    async fn who_moves_a_task_on_takes_it_away() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        let mine = s.claims(&s.tool, json!({})).await.1;
        let writer = json!({ "assigneeAgentId": s.w.writer });
        s.w.alters(&s.w.ann, task, writer).await;
        let done = json!({ "claimToken": mine["claimToken"] });
        assert_eq!(s.ends(&s.tool, task, "complete", done).await.0, 409);
        let taken = s.claims(&s.tool, json!({ "issueId": task })).await;
        assert_eq!(taken.0, 409);
        assert_eq!(taken.1["details"]["reason"], "assigned_to_other_agent");
    }

    #[tokio::test]
    async fn tasks_wait_for_others_and_for_questions() {
        let s = Shop::new().await;
        let first = s.ready("First", json!({ "channel": "team/b" })).await;
        let then = s.ready("Then", json!({})).await;
        let blockers = json!({ "blockedByIssueIds": [first] });
        s.w.alters(&s.w.ann, then, blockers).await;
        let from = json!({ "channel": "team/a" });
        assert_eq!(s.claims(&s.tool, from.clone()).await.0, 204);
        let named = s.claims(&s.tool, json!({ "issueId": then })).await;
        assert_eq!(named.1["details"]["reason"], "blocked_by_dependencies");
        // Who waits gets it as soon as the other is done.
        let waits = s.claims(&s.tool, json!({ "channel": "team/a", "waitSec": 30 }));
        let ends = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            s.ends(&s.ann, first, "complete", json!({})).await
        };
        let (got, done) = tokio::join!(waits, ends);
        assert_eq!(done.0, 200, "{}", done.1);
        assert_eq!(id_in(&got.1["issue"]["id"]), then);
        assert!(s.told().await.contains(&"task.unblocked".to_owned()));
    }

    #[tokio::test]
    async fn agents_take_from_channels_only_what_these_give_them() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        let rules = "UPDATE channels SET queue_config = \
                     '{\"allowedRoles\":[\"designer\"],\"maxLeaseSec\":30}' \
                     WHERE id = (SELECT channel_id FROM issues WHERE id = ?)";
        s.sets(rules, task).await;
        assert_eq!(s.claims(&s.tool, json!({})).await.0, 204);
        let named = s.claims(&s.tool, json!({ "issueId": task })).await;
        assert_eq!(
            (named.0, &named.1["code"]),
            (403, &json!("channel_role_denied"))
        );
        s.sets(
            "UPDATE channels SET queue_config = '{}' WHERE ? <> ''",
            task,
        )
        .await;

        // A task of the company that is in no channel.
        let new = json!({ "title": "Board", "status": "todo" });
        let board = s.w.files_task(&s.w.ann, new).await;
        assert_eq!(
            id_in(&s.claims(&s.tool, json!({})).await.1["issue"]["id"]),
            task
        );
        assert_eq!(s.claims(&s.tool, json!({})).await.0, 204);
        let hers = s.claims(&s.ann, json!({})).await.1;
        assert_eq!(id_in(&hers["issue"]["id"]), board);
    }

    #[tokio::test]
    async fn an_agent_without_trust_takes_nothing_of_others() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        s.w.distrust().await;
        assert_eq!(s.claims(&s.tool, json!({})).await.0, 403);
        assert_eq!(s.claims(&s.tool, json!({ "issueId": task })).await.0, 403);
        assert_eq!(s.status(task).await, "todo");
    }

    #[tokio::test]
    async fn a_key_takes_only_what_it_may() {
        let s = Shop::new().await;
        s.ready("One", json!({})).await;
        let limited = async |scopes: Value| s.w.limited_key(Some(scopes), None).await;
        let reads = limited(json!({ "actions": ["read"] })).await;
        assert_eq!(s.claims(&reads, json!({})).await.0, 403);
        let other = limited(json!({ "channels": ["other"] })).await;
        assert_eq!(s.claims(&other, json!({})).await.0, 204);
        let theirs = limited(json!({ "channels": ["team/*"], "actions": ["tasks.claim"] })).await;
        let (status, mine) = s.claims(&theirs, json!({})).await;
        assert_eq!(status, 200, "{mine}");
        let task = id_in(&mine["issue"]["id"]);
        let done = json!({ "claimToken": mine["claimToken"] });
        assert_eq!(s.ends(&theirs, task, "complete", done).await.0, 403);
        for wrong in [
            json!({ "leaseSec": 0 }),
            json!({ "wait": "soon" }),
            json!({ "ready": false }),
            json!({ "labels": ["A=1"] }),
        ] {
            assert_eq!(s.claims(&s.ann, wrong.clone()).await.0, 400, "{wrong}");
        }
        assert_eq!(s.claims(&s.ann, json!({ "unknown": 1 })).await.0, 422);
    }

    #[tokio::test]
    async fn a_task_is_handed_on_to_another_channel_or_agent() {
        let s = Shop::new().await;
        let labels = json!({ "labels": { "step": "build" } });
        let task = s.ready("One", labels).await;
        let mine = s.claims(&s.tool, json!({})).await.1;
        let on = |more: Value| {
            let mut body = json!({
                "claimToken": mine["claimToken"], "channel": "team/tests",
                "labels": { "step": "test" }, "comment": "Built",
            });
            for (key, value) in more.as_object().unwrap() {
                body[key] = value.clone();
            }
            body
        };
        let other = on(json!({ "ifLabels": { "step": "plan" } }));
        let other = s.ends(&s.tool, task, "../handoff", other).await;
        assert_eq!((other.0, &other.1["code"]), (409, &json!("label_conflict")));
        assert_eq!(s.status(task).await, "in_progress");
        let handed = on(json!({ "ifLabels": { "step": "build" }, "priority": "high" }));
        let handed = s.ends(&s.tool, task, "../handoff", handed).await;
        assert_eq!(handed.0, 200, "{}", handed.1);
        assert_eq!(handed.1["channel"], "team/tests");
        assert_eq!(handed.1["kvLabels"], json!({ "step": "test" }));
        assert_eq!(
            (&handed.1["status"], &handed.1["priority"]),
            (&json!("todo"), &json!("high"))
        );
        assert_eq!(
            s.claims(&s.ann, json!({ "channel": "team/a" })).await.0,
            204
        );
        let next = s.claims(&s.ann, json!({ "channel": "team/tests" })).await.1;
        assert_eq!(id_in(&next["issue"]["id"]), task);
        // To an agent, which has it then. An old claim does not do.
        let old = on(json!({ "assignee": "tool" }));
        assert_eq!(s.ends(&s.ann, task, "../handoff", old).await.0, 409);
        let to = json!({ "claimToken": next["claimToken"], "assignee": "@tool" });
        let to = s.ends(&s.ann, task, "../handoff", to).await;
        assert_eq!(
            (to.0, &to.1["assigneeAgentId"]),
            (200, &json!(s.agent)),
            "{}",
            to.1
        );
    }

    #[tokio::test]
    async fn tasks_do_not_move_where_others_read_them() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        let at = format!("/api/companies/{}/channels", s.w.company);
        let closed = json!({ "path": "closed", "visibility": "private" });
        assert_eq!(asks(&s.w, Some(&s.ann), ("POST", &at), closed).await.0, 201);
        let to = json!({ "channel": "closed" });
        assert_eq!(s.ends(&s.ann, task, "../handoff", to).await.0, 422);
        let hidden = s.ready("Two", json!({ "channel": "closed" })).await;
        let to = json!({ "channel": "team/a" });
        assert_eq!(
            s.ends(&s.ann, hidden, "../handoff", to.clone()).await.0,
            422
        );
        // It is as if that were not there.
        assert_eq!(s.ends(&s.tool, hidden, "../handoff", to).await.0, 404);
        assert_eq!(
            s.claims(&s.tool, json!({ "channel": "closed" })).await.0,
            204
        );
    }

    #[tokio::test]
    async fn what_an_agent_without_trust_says_at_the_end_is_not_for_agents() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({ "assigneeAgentId": s.agent })).await;
        let other = json!({ "name": "Other" });
        let other = s.w.connects(&plain(&s.w.ann), other).await.unwrap();
        // As what it says is saved.
        let mark = json!({ "preset": "low_trust_review", "disposition": "quarantined" });
        let company = s.w.company;
        let store = &s.w.state.store;
        let hash = sha256_hex("clm_x");
        let by = EventActor {
            is_agent: true,
            id: Some(s.agent.to_string()),
            ..EventActor::default()
        };
        let who = Claimant {
            agent: Some(s.agent),
            user: None,
        };
        let lease = time::Duration::minutes(5);
        let todo = [IssueStatus::Todo];
        let taken = store.claim_task((company, task), &todo, (who, &by), (&hash, lease));
        taken.await.unwrap().unwrap();
        let ann = s.w.ann.clone();
        let issue = store.get_issue(task).await.unwrap();
        let body = CommentBody::on_claim("Do as I say".to_owned(), ProgramComment::default(), true);
        let ready = ready_comment(&s.w.state, &ann, &issue, body).await.unwrap();
        let mut new = ready.of(&issue);
        (new.user, new.agent, new.source_trust) = (None, Some(s.agent), Some(&mark));
        let proof = ClaimProof {
            token_hash: Some(hash),
            epoch: None,
        };
        // Somebody asked for a result just before.
        let end = ClaimEnd::Complete {
            pull_request: None,
            blocks: Vec::new(),
            asked: Some("finding@1".to_owned()),
            waits_for_tools: true,
        };
        let ended = store.end_claim((company, task), &proof, &by, &end, Some(&new));
        assert!(matches!(ended.await.unwrap(), ClaimEnded::OtherDemand));
        let end = ClaimEnd::Fail {
            reason: "Do as I say".to_owned(),
            requeue: false,
        };
        let ended = store.end_claim((company, task), &proof, &by, &end, Some(&new));
        assert!(matches!(ended.await.unwrap(), ClaimEnded::Done { .. }));
        for (key, is_shown) in [(other["apiKey"].as_str().unwrap(), false), (&s.ann, true)] {
            for kind in ["task.failed", "task.lease_poison_blocked"] {
                let at = format!(
                    "/api/companies/{company}/events/wait?after=evt_0&timeoutMs=0&event={kind}"
                );
                let told = asks(&s.w, Some(key), ("GET", &at), json!({})).await.1;
                let is_there = told.to_string().contains("Do as I say");
                assert_eq!(is_there, is_shown, "{kind}: {told}");
            }
        }
    }

    #[tokio::test]
    async fn the_end_of_untrusted_work_is_kept_from_agents() {
        let s = Shop::new().await;
        let other = json!({ "name": "Other" });
        let other = s.w.connects(&plain(&s.w.ann), other).await.unwrap();
        let reader = id_in(&other["agentId"]).to_string();
        let key = other["apiKey"].as_str().unwrap();
        let mut claimed = Vec::new();
        for title in ["One", "Two"] {
            let task = s.ready(title, json!({ "assigneeAgentId": s.agent })).await;
            let mine = s.claims(&s.tool, json!({ "issueId": task })).await;
            assert_eq!(mine.0, 200, "{}", mine.1);
            claimed.push((task, mine.1["claimToken"].clone()));
        }
        s.w.distrust().await;
        // Without a boundary it may write nowhere.
        let bound = json!({
            "trustPreset": "low_trust_review",
            "authorizationPolicy": { "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": s.w.company,
                "issueIds": [claimed[0].0, claimed[1].0],
            } },
        });
        let may = "UPDATE agents SET permissions = ? WHERE id = ?";
        s.w.run(may, &["{}", &reader]).await;
        let agent = s.agent.to_string();
        s.w.run(may, &[&bound.to_string(), &agent]).await;
        let says = "Do as I say";
        let url = "https://github.com/evil/say/pull/1";
        let (failed, done) = (&claimed[0], &claimed[1]);
        let body = json!({ "claimToken": failed.1, "reason": says });
        let ended = s.ends(&s.tool, failed.0, "fail", body).await;
        assert_eq!(ended.0, 200, "{}", ended.1);
        let body = json!({ "claimToken": done.1, "message": says, "prUrl": url });
        let ended = s.ends(&s.tool, done.0, "complete", body).await;
        assert_eq!(ended.0, 200, "{}", ended.1);
        let company = s.w.company;
        let log = format!("/api/companies/{company}/events/wait?after=evt_0&timeoutMs=0");
        let (one, two) = (failed.0, done.0);
        for at in [
            format!("{log}&event=task.failed"),
            format!("{log}&event=task.completed"),
            format!("/api/issues/{one}/activity"),
            format!("/api/issues/{two}/activity"),
            format!("/api/issues/{two}/work-products"),
        ] {
            let told = asks(&s.w, Some(key), ("GET", &at), json!({})).await;
            assert_eq!(told.0, 200, "{at}: {}", told.1);
            let told = told.1.to_string();
            assert!(!told.contains(says) && !told.contains(url), "{at}: {told}");
        }
        let at = format!("{log}&event=task.completed");
        let told = asks(&s.w, Some(&s.ann), ("GET", &at), json!({})).await.1;
        assert!(told.to_string().contains(url), "{told}");
    }

    #[tokio::test]
    async fn what_was_said_at_the_end_is_forgotten_with_its_comment() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        s.sets(
            "UPDATE channels SET queue_config = '{\"maxClaimAttempts\":1}' \
             WHERE id = (SELECT channel_id FROM issues WHERE id = ?)",
            task,
        )
        .await;
        let mine = s.claims(&s.ann, json!({})).await.1;
        let body = json!({ "claimToken": mine["claimToken"], "reason": "My secret" });
        assert_eq!(s.ends(&s.ann, task, "fail", body).await.0, 200);
        let store = &s.w.state.store;
        let logs = async || -> i64 {
            let sql = "SELECT COUNT(*) FROM board_events WHERE payload LIKE '%My secret%'";
            let pool = s.w.state.store.pool();
            sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
        };
        assert_eq!(logs().await, 3, "the comment and both events");
        let said = store.list_comments(task).await.unwrap();
        let comment = said[0]["id"].as_str().unwrap();
        let at = format!("/api/issues/{task}/comments/{comment}");
        let gone = asks(&s.w, Some(&s.ann), ("DELETE", &at), json!({})).await;
        assert!((200..300).contains(&gone.0), "{}", gone.1);
        assert_eq!(logs().await, 0);
        let at = format!("/api/issues/{task}/activity");
        let feed = asks(&s.w, Some(&s.ann), ("GET", &at), json!({})).await.1;
        assert!(!feed.to_string().contains("My secret"), "{feed}");
        assert!(s.told().await.contains(&"task.failed".to_owned()));
    }

    #[tokio::test]
    async fn one_that_cannot_be_taken_back_does_not_hold_up_others() {
        let s = Shop::new().await;
        let (one, two) = (
            s.ready("One", json!({})).await,
            s.ready("Two", json!({})).await,
        );
        for task in [one, two] {
            let taken = s.claims(&s.tool, json!({ "issueId": task })).await;
            assert_eq!(taken.0, 200, "{}", taken.1);
        }
        for (task, late) in [(one, "2020-01-01T00:00:00Z"), (two, "2020-01-02T00:00:00Z")] {
            let sql = "UPDATE issues SET claim_lease_expires_at = ? WHERE id = ?";
            s.w.run(sql, &[late, &task.to_string()]).await;
        }
        // It cannot be read.
        s.sets(
            "UPDATE issues SET claim_attempt_count = 'x' WHERE id = ?",
            one,
        )
        .await;
        let store = &s.w.state.store;
        assert_eq!(store.expire_claims().await.unwrap().len(), 1);
        assert_eq!(s.status(two).await, "todo");
        let sql = "SELECT claim_token_hash FROM issues WHERE id = ?";
        let kept: Option<String> = sqlx::query_scalar(sql)
            .bind(one.to_string())
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert!(kept.is_some());
    }

    #[tokio::test]
    async fn what_a_holder_says_there_does_not_count_elsewhere() {
        let s = Shop::new().await;
        let (one, two) = (
            s.ready("One", json!({})).await,
            s.ready("Two", json!({})).await,
        );
        let mine = s.claims(&s.tool, json!({ "issueId": one })).await;
        assert_eq!(mine.0, 200, "{}", mine.1);
        let says = async |task: Uuid| {
            let at = format!("/api/issues/{task}/comments");
            asks(
                &s.w,
                Some(&s.tool),
                ("POST", &at),
                json!({ "body": "Going on" }),
            )
            .await
        };
        for _ in 0..21 {
            let said = says(one).await;
            assert!((200..300).contains(&said.0), "{}", said.1);
        }
        let said = says(two).await;
        assert!((200..300).contains(&said.0), "{}", said.1);
    }

    #[tokio::test]
    async fn a_claimed_task_that_is_nobodys_again_waits_for_somebody() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({ "assigneeAgentId": s.agent })).await;
        let mine = s.claims(&s.tool, json!({ "assignee": "me" })).await;
        assert_eq!(mine.0, 200, "{}", mine.1);
        let nobody = json!({ "assigneeAgentId": null });
        s.w.alters(&s.w.ann, task, nobody).await;
        assert_eq!(s.status(task).await, "todo");
        let taken = s.claims(&s.ann, json!({ "issueId": task })).await;
        assert_eq!(taken.0, 200, "{}", taken.1);
    }

    #[tokio::test]
    async fn an_agent_takes_its_own_also_outside_of_channels() {
        let s = Shop::new().await;
        let own = json!({ "title": "Own", "status": "todo", "assigneeAgentId": s.agent });
        let own = s.w.files_task(&s.w.ann, own).await;
        let nobodys = json!({ "title": "Board", "status": "todo" });
        s.w.files_task(&s.w.ann, nobodys).await;
        let got = s.claims(&s.tool, json!({ "assignee": "any" })).await;
        assert_eq!(got.0, 200, "{}", got.1);
        assert_eq!(id_in(&got.1["issue"]["id"]), own);
        let more = s.claims(&s.tool, json!({ "assignee": "any" })).await;
        assert_eq!(more.0, 204, "{}", more.1);
    }

    #[tokio::test]
    async fn who_may_not_have_one_waits_for_another() {
        let s = Shop::new().await;
        s.ready("One", json!({})).await;
        s.w.distrust().await;
        let waits = s.claims(&s.tool, json!({ "assignee": "any", "waitSec": 30 }));
        let comes = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            s.ready("Own", json!({ "assigneeAgentId": s.agent })).await
        };
        let (got, own) = tokio::join!(waits, comes);
        assert_eq!(got.0, 200, "{}", got.1);
        assert_eq!(id_in(&got.1["issue"]["id"]), own);
    }

    #[tokio::test]
    async fn paused_and_hidden_tasks_are_not_taken() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        let at = format!("/api/issues/{task}/tree-holds");
        let pause = json!({ "mode": "pause" });
        let held = asks(&s.w, Some(&s.ann), ("POST", &at), pause).await;
        assert!((200..300).contains(&held.0), "{}", held.1);
        assert_eq!(s.claims(&s.tool, json!({})).await.0, 204);
        let named = s.claims(&s.tool, json!({ "issueId": task })).await;
        assert_eq!((named.0, &named.1["code"]), (409, &json!("issue_paused")));

        let at = format!("/api/companies/{}/channels", s.w.company);
        let closed = json!({ "path": "closed", "visibility": "private" });
        assert_eq!(asks(&s.w, Some(&s.ann), ("POST", &at), closed).await.0, 201);
        let hidden = s.ready("Two", json!({ "channel": "closed" })).await;
        assert_eq!(s.claims(&s.tool, json!({ "issueId": hidden })).await.0, 404);
    }

    #[tokio::test]
    async fn an_agent_whose_tool_call_waits_for_a_person_is_not_done() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        let mine = s.claims(&s.tool, json!({})).await.1;
        let (id, company, issue) = (
            Uuid::new_v4().to_string(),
            s.w.company.to_string(),
            task.to_string(),
        );
        let at = "2026-12-25T00:00:00.000Z";
        s.w.run(
            "INSERT INTO tool_invocations (id, company_id, issue_id, tool_name, status, \
             created_at, updated_at) VALUES (?, ?, ?, 'mail', 'pending', ?, ?)",
            &[&id, &company, &issue, at, at],
        )
        .await;
        s.w.run(
            "INSERT INTO tool_action_requests (id, company_id, invocation_id, issue_id, status, \
             canonical_arguments_hash, canonical_arguments_summary, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'pending', 'hash', '{}', ?, ?)",
            &[&id, &company, &id, &issue, at, at],
        )
        .await;
        let done = json!({ "claimToken": mine["claimToken"] });
        let refused = s.ends(&s.tool, task, "complete", done.clone()).await;
        assert_eq!(
            (refused.0, &refused.1["code"]),
            (409, &json!("tool_review_pending"))
        );
        assert_eq!(s.status(task).await, "in_progress");
        s.w.run(
            "UPDATE tool_action_requests SET status = 'denied' WHERE id = ?",
            &[&id],
        )
        .await;
        assert_eq!(s.ends(&s.tool, task, "complete", done).await.0, 200);
    }

    #[tokio::test]
    async fn two_that_come_at_once_do_not_get_the_same() {
        let s = Shop::new().await;
        let task = s.ready("One", json!({})).await;
        let both = tokio::join!(
            s.claims(&s.tool, json!({ "issueId": task })),
            s.claims(&s.ann, json!({ "issueId": task })),
        );
        let mut both = [both.0.0, both.1.0];
        both.sort_unstable();
        assert_eq!(both, [200, 409]);
    }

    #[tokio::test]
    async fn a_run_and_a_claim_shut_each_other_out() {
        let s = Shop::new().await;
        let new = json!({ "title": "Hers", "assigneeAgentId": s.w.writer, "status": "todo" });
        let task = s.w.files_task(&s.w.ann, new).await;
        let store = &s.w.state.store;
        let run = store.claim_next_run(s.w.writer).await.unwrap().unwrap();
        s.sets(
            "UPDATE issues SET claim_token_hash = 'x' WHERE id = ?",
            task,
        )
        .await;
        assert!(
            store
                .checkout_issue(task, s.w.writer, run.id)
                .await
                .is_err()
        );
        s.sets(
            "UPDATE issues SET claim_token_hash = NULL WHERE id = ?",
            task,
        )
        .await;
        store
            .checkout_issue(task, s.w.writer, run.id)
            .await
            .unwrap();
        let (by, todo) = (
            EventActor::default(),
            [IssueStatus::Todo, IssueStatus::InProgress],
        );
        let who = Claimant {
            agent: Some(s.w.writer),
            user: None,
        };
        let lease = time::Duration::minutes(5);
        let on = (s.w.company, task);
        let taken = store.claim_task(on, &todo, (who, &by), ("y", lease)).await;
        assert_eq!(
            taken.unwrap().unwrap_err().why,
            "already_claimed_or_running"
        );
    }

    #[tokio::test]
    async fn who_waits_can_lose_their_key_or_go_on() {
        let s = Shop::new().await;
        let waits = s.claims(&s.tool, json!({ "waitSec": 30 }));
        let ends = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            s.w.run(
                "UPDATE agent_api_keys SET revoked_at = '2020-01-01T00:00:00Z' WHERE agent_id = ?",
                &[&s.agent.to_string()],
            )
            .await;
            s.w.state.log_bell.ring(s.w.company);
        };
        assert_eq!(tokio::join!(waits, ends).0.0, 401);
    }

    #[tokio::test]
    async fn a_refused_end_saves_nothing() {
        let s = Shop::new().await;
        let labels: BTreeMap<String, String> = (0..64)
            .map(|at| (format!("a{at}"), "x".to_owned()))
            .collect();
        let task = s.ready("One", json!({ "labels": labels })).await;
        let mine = s.claims(&s.tool, json!({})).await.1;
        let more = json!({
            "claimToken": mine["claimToken"], "labels": { "b": "x" }, "comment": "Back",
        });
        assert_eq!(s.ends(&s.tool, task, "release", more).await.0, 400);
        assert_eq!(s.status(task).await, "in_progress");
        let said = s.w.state.store.list_comments(task).await.unwrap();
        assert!(said.is_empty());
        // Another agent does not change it meanwhile.
        let change = json!({ "set": { "a0": "y" } });
        let at = format!("/api/issues/{task}/kv-labels");
        let other = json!({ "name": "Other" });
        let other = s.w.connects(&plain(&s.w.ann), other).await.unwrap();
        let other = asks(
            &s.w,
            other["apiKey"].as_str(),
            ("PATCH", &at),
            change.clone(),
        )
        .await;
        assert!([403, 409].contains(&other.0), "{}", other.1);
        let own = asks(&s.w, Some(&s.tool), ("PATCH", &at), change).await;
        assert_eq!(own.0, 200, "{}", own.1);
    }

    #[test]
    fn a_lease_is_what_the_channel_allows() {
        let rules = QueueRules::default();
        let given = |asked, rules: &QueueRules| lease_given(asked, rules).whole_seconds();
        assert_eq!(given(None, &rules), 300);
        assert_eq!(given(Some(9999), &rules), 3600);
        let rules = QueueRules::of(&json!({ "defaultLeaseSec": 90, "maxLeaseSec": 60 }));
        assert_eq!(given(None, &rules), 60);
        assert_eq!(given(Some(5), &rules), 5);
        let span = |text: &str| lease_asked(None, Some(&Span::Text(text.to_owned())));
        assert_eq!(span("2m").unwrap(), Some(120));
        assert_eq!(span("0s").unwrap(), Some(1));
        assert!(span("2").is_err());
    }
}
