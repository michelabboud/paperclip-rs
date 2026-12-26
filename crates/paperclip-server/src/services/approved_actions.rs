//! Does what agents wanted to do with a tool once a person approved it, and
//! tells them what came of it (P124, plan
//! `docs/plans/parity/p124-approved-actions.md`; TS `tool-gateway.ts`
//! `executeApprovedAgentInvocation` and `tool-action-delivery.ts`).
//!
//! Each is done once at most. When the server stops while one is being done,
//! nobody knows how far it got, so it is not done again.

use std::collections::BTreeMap;
use std::time::Duration;

use paperclip_db::approved_actions::{CameOf, Outcome};
use paperclip_db::chat_slack_reading::RunOnTask;
use paperclip_db::{StoreError, ToolActionRequestRow, ToolInvocationRow};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::agent_files::to_the_end;
use super::heartbeat;
use super::slack_api::Slack;
use super::slack_reading;
use super::tool_servers::{cut, is_uncertain};
use crate::AppState;
use crate::auth::sha256_hex;
use crate::error::ApiError;
use crate::routes_tool_connection_views::is_test_origin_invocation;
use crate::routes_tool_gateway_execution::{
    approved_session, code_of, use_approved, verify_signed_arguments, write_session_call_event_for,
};
use crate::routes_tool_profiles::summarize_and_redact;

const EVERY: Duration = Duration::from_secs(15);
const UNCERTAIN: &str = "This broke off while it was being done. It is not certain how far it got. \
     Look there before anything like it is asked for again.";

/// Two at once would tell the same twice.
static TELLING: Mutex<()> = Mutex::const_new(());

/// Does something that was approved, unless somebody else does or did.
pub(crate) async fn carry_out(
    state: &AppState,
    request: &ToolActionRequestRow,
    slack: &Slack,
) -> Result<(), ApiError> {
    let (state, request, slack) = (state.clone(), request.clone(), slack.clone());
    // Also when whoever approved it does not wait for it.
    to_the_end(async move {
        let store = &state.store;
        let (company, id) = (request.company_id, request.id);
        let call = store.get_invocation_in_company(company, request.invocation_id);
        let Some(call) = call.await? else {
            return Ok(());
        };
        if !store.claim_action_request_executing(company, id).await? {
            return Ok(());
        }
        let came = match does(&state, &request, &call, &slack).await {
            Ok(came) => came,
            // It may be done by then, and only not be filed.
            Err(err) if err.status().is_server_error() => {
                tracing::error!(?err, request = %id, "what was approved broke off");
                CameOf {
                    is_uncertain: true,
                    ..failed("action_uncertain", UNCERTAIN)
                }
            }
            Err(err) => failed(err.code().unwrap_or("tool_execution_failed"), &err.told()),
        };
        end(&state, &request, &came).await
    })
    .await
}

fn failed(code: &str, message: &str) -> CameOf {
    CameOf {
        status: "failed",
        code: Some(code.to_owned()),
        message: Some(message.to_owned()),
        summary: None,
        is_uncertain: false,
    }
}

async fn does(
    state: &AppState,
    request: &ToolActionRequestRow,
    call: &ToolInvocationRow,
    slack: &Slack,
) -> Result<CameOf, ApiError> {
    let is_test = is_test_origin_invocation(call);
    if call.agent_id.is_none() || (call.issue_id.is_none() && !is_test) {
        let why = "Tool action request is not an agent-origin action";
        return Ok(failed("action_origin_invalid", why));
    }
    let task = match call.issue_id {
        Some(task) => match state.store.get_issue(task).await {
            Ok(task) => Some(task),
            Err(StoreError::NotFound(_)) => None,
            Err(err) => return Err(err.into()),
        },
        None => None,
    };
    let is_open = |task: &paperclip_domain::Issue| {
        task.company_id == request.company_id && !task.status.is_terminal()
    };
    if call.issue_id.is_some() && !task.as_ref().is_some_and(is_open) {
        let why = "The issue for this tool action is closed; the approval has expired";
        return Ok(CameOf {
            status: "expired",
            ..failed("action_issue_closed", why)
        });
    }
    let signed = request.signed_arguments.as_deref();
    let signed = signed.and_then(|it| verify_signed_arguments(it, call.id, &call.tool_name));
    let Some(wanted) = signed.and_then(|it| serde_json::from_str::<Value>(&it).ok()) else {
        let why = "Approved tool action arguments signature is invalid";
        return Ok(failed("signed_arguments_invalid", why));
    };
    match call.provider_type.as_deref() {
        Some("slack") => {
            let tool = call.upstream_tool_name.as_deref();
            let (Some(run), Some(tool), Some(agent), Some(task)) =
                (call.run_id, tool, call.agent_id, call.issue_id)
            else {
                let why = "The run that asked for this is gone";
                return Ok(failed("action_origin_invalid", why));
            };
            let of = RunOnTask {
                company: request.company_id,
                run,
                agent,
                task,
            };
            let told = slack_reading::use_approved(state, of, (tool, &wanted), slack).await?;
            Ok(came_of_slack(&told))
        }
        Some("paperclip_plugin") => Ok(failed(
            "approved_execution_unsupported",
            "Plugin actions cannot execute outside their originating run",
        )),
        _ => {
            let project = task.and_then(|task| task.project_id);
            Ok(match use_approved(state, call, project, &wanted).await {
                Ok(answer) => CameOf {
                    status: "executed",
                    summary: Some(answer.summary),
                    ..CameOf::default()
                },
                Err(err) => CameOf {
                    is_uncertain: is_uncertain(&err),
                    ..failed(&code_of(&err), &cut(&err.message))
                },
            })
        }
    }
}

/// What came of something in Slack, by what an agent is told of it.
fn came_of_slack(told: &Value) -> CameOf {
    let summary = Some(summarize_and_redact(told).summary);
    let came = match told["state"].as_str() {
        Some("delivered") => CameOf {
            status: "executed",
            ..CameOf::default()
        },
        Some("failed") => {
            let code = told["code"].as_str().unwrap_or("unknown_error");
            let why = format!(
                "Slack did not do it: {code}. Nothing was changed. If it is still wanted, ask \
                 again with a new key."
            );
            failed(code, &why)
        }
        _ => failed(
            "slack_delivery_uncertain",
            "It is not certain whether Slack did it. Look in Slack, and with slack_delivery by \
             the actionId, before anything like it is asked for again.",
        ),
    };
    CameOf { summary, ..came }
}

/// Files what came of something, and tells the agent.
async fn end(
    state: &AppState,
    request: &ToolActionRequestRow,
    came: &CameOf,
) -> Result<(), ApiError> {
    let store = &state.store;
    if !store.end_tool_action(request, came).await? {
        return Ok(());
    }
    if let Err(err) = file(state, request, came).await {
        tracing::error!(?err, request = %request.id, "what came of an approval is not in the log");
    }
    state.log_bell.ring(request.company_id);
    tell_agents(state, request.issue_id).await;
    Ok(())
}

async fn file(
    state: &AppState,
    request: &ToolActionRequestRow,
    came: &CameOf,
) -> Result<(), ApiError> {
    let (store, company) = (&state.store, request.company_id);
    let call = store.get_invocation_in_company(company, request.invocation_id);
    if let Some(call) = call.await? {
        let (event, outcome) = match came.status {
            "executed" => ("call_completed", "success"),
            _ => ("call_failed", "failure"),
        };
        let code = came.code.as_deref();
        let session = approved_session(&call);
        let written = write_session_call_event_for(
            state,
            &session,
            &call,
            Some(request.id),
            event,
            outcome,
            Some("allow"),
            code.or(Some("approved_action_executed")),
            code,
            came.message.as_deref(),
            None,
        );
        if let Err(err) = written.await {
            return Err(ApiError::internal(err.message));
        }
    }
    let Some(task) = request.issue_id else {
        return Ok(());
    };
    let details = json!({
        "interactionId": request.interaction_id,
        "actionRequestId": request.id,
        "executionStatus": came.status,
    });
    store
        .log_activity(
            company,
            "system",
            "tool-gateway",
            "issue.thread_interaction_updated",
            "issue",
            &task.to_string(),
            None,
            None,
            &details,
        )
        .await?;
    Ok(())
}

/// Wakes the agents that wait for what came of their approvals: of one task, or
/// of all. One that cannot be woken now is tried again later.
pub(crate) async fn tell_agents(state: &AppState, task: Option<Uuid>) {
    if let Err(err) = try_to_tell(state, task).await {
        tracing::error!(%err, "agents could not be told what came of their approvals");
    }
}

async fn try_to_tell(state: &AppState, task: Option<Uuid>) -> Result<(), StoreError> {
    let store = &state.store;
    let _one_by_one = TELLING.lock().await;
    // A run speaks for one person, so what others decided comes in another.
    let mut together: BTreeMap<_, Vec<Outcome>> = BTreeMap::new();
    for outcome in store.outcomes_to_tell(task).await? {
        let by = (outcome.task, outcome.run, outcome.decided_by.clone());
        together.entry(by).or_default().push(outcome);
    }
    for ((task, ..), all) in &together {
        // While work on a task is paused, its agent hears nothing. It does after.
        let company = all.first().map(|first| first.company);
        if let Some(company) = company
            && store
                .active_issue_tree_pause(company, *task)
                .await?
                .is_some()
        {
            continue;
        }
        let requests: Vec<_> = all.iter().map(|one| one.request).collect();
        let is_heard = match all.first().and_then(|first| Some((first, first.agent?))) {
            Some((first, agent)) => is_woken(state, first, agent, all).await,
            None => true,
        };
        if is_heard {
            store.outcomes_told(&requests).await?;
        }
    }
    Ok(())
}

/// Whether the agent hears of these, or never will.
async fn is_woken(state: &AppState, first: &Outcome, agent: Uuid, all: &[Outcome]) -> bool {
    let requests: Vec<_> = all.iter().map(|one| one.request).collect();
    let cards: Vec<_> = all.iter().map(|one| one.card).collect();
    let why = json!({
        "issueId": first.task,
        "interactionId": first.card,
        "interactionIds": cards,
        "interactionKind": first.card_kind,
        "interactionStatus": first.card_status,
        "sourceRunId": first.run,
        "toolActionRequestIds": requests,
        "mutation": "interaction",
    });
    let key = sha256_hex(&json!(requests).to_string());
    let key = format!("tool-action-response:{key}");
    let person = first.decided_by.as_deref();
    let woken = heartbeat::wake(
        &state.store,
        first.company,
        agent,
        Some(first.task),
        "issue.interaction.tool_action",
        &why,
        Some(&key),
        Some(if person.is_some() { "user" } else { "system" }),
        person,
    );
    match woken.await {
        Ok(_) | Err(StoreError::NotStartedByOthers) => true,
        Err(err) => {
            tracing::debug!(%err, issue = %first.task, "an agent hears of its approval later");
            false
        }
    }
}

/// Does what was approved right before the server stopped, and files what was
/// being done then.
pub(super) async fn go_on(state: &AppState, slack: &Slack) -> Result<(), ApiError> {
    for request in state.store.begun_and_left().await? {
        let why = "The server stopped while this was being done. It is not certain how far it \
                   got, so it is not done again.";
        let came = CameOf {
            is_uncertain: true,
            ..failed("action_uncertain", why)
        };
        end(state, &request, &came).await?;
    }
    let why = "The server stopped while this was being done. It is not certain how far it got: \
               look there before it is tried again.";
    state.store.end_calls_left("action_uncertain", why).await?;
    for request in state.store.approved_and_left().await? {
        carry_out(state, &request, slack).await?;
    }
    Ok(())
}

/// Looks after what was approved until the server stops.
pub async fn watch(state: AppState, shutdown: CancellationToken) {
    let slack = Slack::default();
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let Some(_under_way) = state.drain.wake() else {
            continue;
        };
        if let Err(err) = go_on(&state, &slack).await {
            tracing::error!(?err, "what was approved could not be looked through");
        }
        tell_agents(&state, None).await;
    }
}
