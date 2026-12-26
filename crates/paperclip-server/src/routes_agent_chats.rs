//! The chat of a person with an agent (P107; TS `routes/issues.ts`
//! `/companies/:id/chats/:agentRef`, `services/agent-chat-messages.ts`): a
//! person opens it, and an agent at work on a task writes there to the person
//! it works for. Plan: `docs/plans/parity/p107-chats.md`.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::agent_chats::{ChatMessage, Sent, Teller};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_domain::{AgentStatus, Issue};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, EVERYBODY, sha256_hex};
use crate::error::ApiError;
use crate::routes_chat_reads::{chat_view, json_no_store, resolve_company_chats};
use crate::routes_issues::{IssueWriteGate, issue_write_gate, load_issue};
use crate::routes_onboarding_chat::resolve_agent;
use crate::services::authorization::{DecideAction, agent_person};
use crate::services::programs::Caller;
use crate::services::skill_publish::normalize_agent_url_key;
use crate::services::task_giving::may_reach;
use crate::services::task_watchdogs::is_watchdog;
use crate::services::trust_preset::{IssueTrustContext, resolve_document_write_source_trust};

const MOST_TEXT: usize = 20_000;
const MOST_KEY: usize = 240;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/chats/{agent_ref}",
            get(read_chat).post(open_chat),
        )
        .route("/api/agents/me/chat/messages", post(write_to_person))
}

type Answer = Result<Response, ApiError>;

/// An agent by its id, or by its name as it is in addresses.
async fn agent_named(
    state: &AppState,
    company: Uuid,
    named: &str,
) -> Result<(Uuid, String), ApiError> {
    if Uuid::parse_str(named.trim()).is_ok() {
        return resolve_agent(state, company, named).await;
    }
    let missing = || ApiError::not_found("Agent not found");
    let wanted = normalize_agent_url_key(named).ok_or_else(missing)?;
    let mut agents = state.store.list_agents(company).await?;
    agents.retain(|agent| {
        agent.status != AgentStatus::Terminated
            && normalize_agent_url_key(&agent.name).as_ref() == Some(&wanted)
    });
    if agents.len() > 1 {
        return Err(ApiError::conflict("Agent reference is ambiguous"));
    }
    let agent = agents.pop().ok_or_else(missing)?;
    Ok((agent.id, agent.name))
}

/// The chat of whoever asks with this agent, or null.
async fn read_chat(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, agent_ref)): Path<(String, String)>,
) -> Answer {
    let (company, person) = resolve_company_chats(&state, &actor, &cid).await?;
    let (agent, _) = agent_named(&state, company, &agent_ref).await?;
    let chat = state
        .store
        .get_onboarding_conversation(company, agent, &person)
        .await?;
    Ok(json_no_store(match chat {
        Some(chat) => {
            let chat = load_issue(&state, &actor, chat.id).await?;
            chat_view(&state, &chat, &person).await?
        }
        None => Value::Null,
    }))
}

/// The same, and begin one when there is none.
async fn open_chat(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, agent_ref)): Path<(String, String)>,
) -> Answer {
    let (company, person) = resolve_company_chats(&state, &actor, &cid).await?;
    actor.require_company(company)?;
    let (agent, name) = agent_named(&state, company, &agent_ref).await?;
    let store = &state.store;
    let there = store.get_onboarding_conversation(company, agent, &person);
    if there.await?.is_none() {
        match store.get_agent(agent).await?.status {
            AgentStatus::PendingApproval => {
                return Err(ApiError::conflict(
                    "Cannot assign work to pending approval agents",
                ));
            }
            AgentStatus::Terminated => {
                return Err(ApiError::conflict(
                    "Cannot assign work to terminated agents",
                ));
            }
            _ => {}
        }
    }
    let chat = store
        .open_chat(company, (agent, &name), &person, None)
        .await?;
    let chat = load_issue(&state, &actor, chat.id).await?;
    state.log_bell.ring(company);
    Ok(json_no_store(chat_view(&state, &chat, &person).await?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MessageBody {
    body: String,
    idempotency_key: String,
}

impl MessageBody {
    fn read(sent: Value) -> Result<Self, ApiError> {
        let refused =
            || ApiError::bad_request("Chat messages require body and idempotencyKey only");
        let mut said: Self = serde_json::from_value(sent).map_err(|_| refused())?;
        said.body = said.body.trim().to_owned();
        said.idempotency_key = said.idempotency_key.trim().to_owned();
        let fits = |text: &str, most: usize| (1..=most).contains(&text.chars().count());
        if fits(&said.body, MOST_TEXT) && fits(&said.idempotency_key, MOST_KEY) {
            return Ok(said);
        }
        Err(refused())
    }
}

/// The run of an agent that writes, and for whom it works.
struct Writer {
    company: Uuid,
    agent: Uuid,
    run: Uuid,
    person: String,
    teller: Teller,
}

fn not_its_task() -> ApiError {
    ApiError::forbidden("This run no longer owns the source task")
}

/// Who writes from which task, if it is one from which that can be done.
async fn writer_of(state: &AppState, caller: &Caller) -> Result<Writer, ApiError> {
    let Actor::Agent {
        agent_id: agent,
        company_id: company,
        responsible_user_id,
        run_id: Some(run),
        ..
    } = &caller.actor
    else {
        return Err(ApiError::forbidden("An authenticated task run is required"));
    };
    let (company, agent, run) = (*company, *agent, *run);
    if caller.limits.scopes.is_some() || caller.limits.has_plain_scopes {
        return Err(ApiError::forbidden(
            "Scoped credentials cannot publish agent chat messages",
        ));
    }
    let store = &state.store;
    let teller = store.chat_teller(company, agent, run).await?;
    let teller =
        teller.ok_or_else(|| ApiError::forbidden("Chat delivery requires a task-bound run"))?;
    let named = |person: &str| !["", "unknown", EVERYBODY].contains(&person.trim());
    let person = teller.person.clone().filter(|person| named(person));
    let person = person.ok_or_else(|| {
        ApiError::forbidden("This task has no responsible human to receive the message")
    })?;
    if responsible_user_id.trim() != person {
        return Err(ApiError::forbidden(
            "The authenticated responsible human no longer matches this run",
        ));
    }
    if teller.is_chat {
        return Err(ApiError::forbidden(
            "Reply normally in this conversation; send_chat_message is for execution tasks",
        ));
    }
    if !teller.is_ordinary || is_watchdog(state, &caller.actor).await? {
        return Err(ApiError::forbidden(
            "Chat delivery requires an ordinary task in standard execution mode",
        ));
    }
    let rests = matches!(
        store.get_agent(agent).await?.status,
        AgentStatus::Paused
            | AgentStatus::Terminated
            | AgentStatus::PendingApproval
            | AgentStatus::Error
    );
    if !teller.holds || rests {
        return Err(not_its_task());
    }
    // The local operator is no member of anything.
    if agent_person(&person).is_some() {
        let member = store.find_membership(company, "user", &person).await?;
        if member.is_none_or(|member| member["status"] != "active") {
            return Err(ApiError::forbidden(
                "The responsible human is no longer an active company member",
            ));
        }
    }
    Ok(Writer {
        company,
        agent,
        run,
        person,
        teller,
    })
}

/// See that nothing goes from a task into a chat that not everybody may read,
/// and that nobody stopped the work on it.
async fn check_source(state: &AppState, source: &Issue) -> Result<(), ApiError> {
    let everybody = ReadScope::User(String::new());
    let one = BTreeSet::from([source.id]);
    let company = source.company_id;
    let open = state.store.readable_issue_ids(company, &everybody, &one);
    if open.await?.is_empty() {
        return Err(ApiError::forbidden(
            "Restricted task content cannot be sent to a chat",
        ));
    }
    let pause = state.store.active_issue_tree_pause(company, source.id);
    if pause.await?.is_some() {
        return Err(ApiError::forbidden("This task is paused"));
    }
    Ok(())
}

/// An agent tells the person it works for something while it is at work.
async fn write_to_person(
    State(state): State<AppState>,
    caller: Caller,
    Json(sent): Json<Value>,
) -> Answer {
    let actor = &caller.actor;
    let writer = writer_of(&state, &caller).await?;
    let said = MessageBody::read(sent)?;
    let (company, agent, run) = (writer.company, writer.agent, writer.run);
    let store = &state.store;
    let source = load_issue(&state, actor, writer.teller.task).await?;
    check_source(&state, &source).await?;
    let context = IssueTrustContext {
        issue_id: source.id,
        company_id: company,
        project_id: source.project_id,
    };
    let trust = resolve_document_write_source_trust(store, &context, actor).await;
    let trust = trust.map_err(|deny| ApiError::forbidden(deny.detail))?;

    let name = store.get_agent(agent).await?.name;
    let chat = store
        .open_chat(company, (agent, &name), &writer.person, Some(run))
        .await?;
    match issue_write_gate(&state, actor, &chat, DecideAction::IssueComment).await? {
        IssueWriteGate::Allowed => {}
        IssueWriteGate::ReadDenied => return Err(ApiError::not_found("issue not found")),
        IssueWriteGate::WriteDenied(why) => return Err(ApiError::forbidden(why)),
    }
    let key = format!("chat:{}:{}", source.id, sha256_hex(&said.idempotency_key));
    let before = store.said_before(chat.id, (Some(agent), None), &key);
    if before.await?.is_none() {
        may_reach(&state, actor, company, Some(&chat)).await?;
    }
    let link = json!({
        "type": "issue_link", "issueId": source.id, "identifier": source.identifier,
        "label": "Source task",
    });
    let metadata = json!({
        "version": 1,
        "chatMessage": {
            "sourceTaskId": source.id,
            "sourceTaskIdentifier": source.identifier,
            "sourceRunId": run,
            "contentHash": sha256_hex(&said.body),
        },
        "sections": [{ "rows": [link] }],
    });
    let message = ChatMessage {
        company,
        agent,
        run,
        teller: &writer.teller,
        chat: chat.id,
        text: &said.body,
        key: &key,
        trust: trust.source_trust.as_ref(),
        metadata: &metadata,
    };
    let (comment, replayed) = match store.send_to_person(&message).await? {
        Sent::Now(id) => (id, false),
        Sent::Before(id) => (id, true),
        Sent::NotItsTask => return Err(not_its_task()),
    };
    state.log_bell.ring(company);
    let prefix = store.get_company(company).await?.issue_prefix;
    let receipt = json!({
        "commentId": comment,
        "conversationId": chat.id,
        "chatUrl": format!("/{prefix}/chats/{agent}"),
        "sourceTaskId": source.id,
        "replayed": replayed,
    });
    let status = match replayed {
        true => StatusCode::OK,
        false => StatusCode::CREATED,
    };
    Ok((status, Json(receipt)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    async fn body_of(answer: Answer) -> Value {
        let body = answer.unwrap().into_body();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// The writer works on a task of Ann.
    struct AtWork {
        w: World,
        task: Uuid,
        agent: Actor,
    }

    impl AtWork {
        async fn new() -> Self {
            let w = World::new().await;
            let task = w.task("Report", "in_progress", &w.ann, false).await;
            let run: Uuid = w.failed_run(w.writer, Some(task)).await.parse().unwrap();
            w.run(
                "UPDATE heartbeat_runs SET status = 'running', responsible_user_id = ? WHERE id = ?",
                &[&board_user_id(&w.ann), &run.to_string()],
            )
            .await;
            w.run(
                "UPDATE issues SET assignee_agent_id = ?, execution_run_id = ? WHERE id = ?",
                &[&w.writer.to_string(), &run.to_string(), &task.to_string()],
            )
            .await;
            let agent = w.agent_in(Some(run));
            Self { w, task, agent }
        }

        async fn writes_as(&self, by: &Actor, body: &str, key: &str) -> Answer {
            let caller = Caller {
                actor: by.clone(),
                limits: Default::default(),
                profile: None,
                asks: None,
                base: String::new(),
            };
            let sent = json!({ "body": body, "idempotencyKey": key });
            write_to_person(State(self.w.state.clone()), caller, Json(sent)).await
        }

        async fn writes(&self, body: &str, key: &str) -> Answer {
            self.writes_as(&self.agent, body, key).await
        }
    }

    /// The chat with the writer, read or opened by somebody.
    async fn chat_of(w: &World, by: &Actor, opens: bool, agent: &str) -> Answer {
        let at = Path((w.company.to_string(), agent.to_owned()));
        let state = State(w.state.clone());
        match opens {
            true => open_chat(state, by.clone(), at).await,
            false => read_chat(state, by.clone(), at).await,
        }
    }

    #[tokio::test]
    async fn a_person_has_one_chat_with_an_agent() {
        let w = World::new().await;
        let agent = w.writer.to_string();
        assert_eq!(
            body_of(chat_of(&w, &w.ann, false, &agent).await).await,
            json!(null)
        );
        let made = body_of(chat_of(&w, &w.ann, true, &agent).await).await;
        assert_eq!(made["conversationAgentId"], json!(w.writer));
        assert_eq!(made["conversationUserId"], json!(board_user_id(&w.ann)));
        assert_eq!(made["unreadMessageCount"], 0);
        let name = w.state.store.get_agent(w.writer).await.unwrap().name;
        for opens in [true, false] {
            let again = body_of(chat_of(&w, &w.ann, opens, &name).await).await;
            assert_eq!(again["id"], made["id"]);
        }
        // Everybody has their own.
        assert_eq!(
            body_of(chat_of(&w, &w.ben, false, &agent).await).await,
            json!(null)
        );
        let chat = id_in(&made["id"]);
        assert_eq!(status_of(load_issue(&w.state, &w.ben, chat).await), 404);
        assert_eq!(
            status_of(chat_of(&w, &w.agent_in(None), true, &agent).await),
            403
        );
        assert_eq!(status_of(chat_of(&w, &w.ann, true, "nobody").await), 404);
    }

    #[tokio::test]
    async fn no_chat_begins_with_an_agent_that_is_gone() {
        let w = World::new().await;
        w.run("UPDATE agents SET status = 'terminated'", &[]).await;
        let agent = w.writer.to_string();
        assert_eq!(status_of(chat_of(&w, &w.ann, true, &agent).await), 409);
    }

    #[tokio::test]
    async fn an_agent_writes_to_the_person_it_works_for() {
        let s = AtWork::new().await;
        let first = s.writes(" Half is done. ", "one").await;
        assert_eq!(first.as_ref().unwrap().status(), StatusCode::CREATED);
        let first = body_of(first).await;
        assert_eq!(first["sourceTaskId"], json!(s.task));
        assert_eq!(first["replayed"], false);
        // Sent twice it is there once.
        let again = body_of(s.writes("Half is done.", "one").await).await;
        assert_eq!(again["commentId"], first["commentId"]);
        assert_eq!(again["replayed"], true);
        assert_eq!(status_of(s.writes("Something else.", "one").await), 409);
        let second = body_of(s.writes("All is done.", "two").await).await;
        assert_eq!(second["conversationId"], first["conversationId"]);

        let agent = s.w.writer.to_string();
        let chat = body_of(chat_of(&s.w, &s.w.ann, false, &agent).await).await;
        assert_eq!(chat["id"], first["conversationId"]);
        assert_eq!(chat["unreadMessageCount"], 2);
        let said = s.w.state.store.list_comments(id_in(&chat["id"])).await;
        let said = said.unwrap();
        assert_eq!(said[0]["body"], "Half is done.");
        let from = &said[0]["metadata"]["chatMessage"]["sourceTaskId"];
        assert_eq!(*from, json!(s.task));
    }

    #[tokio::test]
    async fn only_the_run_that_holds_an_open_task_writes() {
        let refused: [&'static str; 8] = [
            "UPDATE heartbeat_runs SET status = 'cancelled'",
            "UPDATE heartbeat_runs SET responsible_user_id = NULL",
            "UPDATE issues SET assignee_agent_id = NULL",
            "UPDATE issues SET status = 'done'",
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id",
            "UPDATE issues SET work_mode = 'planning'",
            "UPDATE agents SET status = 'paused'",
            "UPDATE company_memberships SET status = 'suspended' WHERE principal_type = 'user'",
        ];
        for change in refused {
            let s = AtWork::new().await;
            s.w.run(change, &[]).await;
            let status = status_of(s.writes("Hello.", "one").await);
            assert!([403, 404].contains(&status), "{change}: {status}");
            let chats: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issues WHERE scope = 'chat'")
                .fetch_one(s.w.state.store.pool())
                .await
                .unwrap();
            assert_eq!(chats, 0, "{change}");
        }
    }

    #[tokio::test]
    async fn people_and_agents_without_a_task_do_not_write_so() {
        let s = AtWork::new().await;
        for by in [&s.w.ann, &s.w.agent_in(None)] {
            assert_eq!(status_of(s.writes_as(by, "Hello.", "one").await), 403);
        }
        let long = "k".repeat(MOST_KEY + 1);
        for (body, key) in [("  ", "one"), ("Hello.", ""), ("Hello.", long.as_str())] {
            assert_eq!(status_of(s.writes(body, key).await), 400);
        }
    }
}
