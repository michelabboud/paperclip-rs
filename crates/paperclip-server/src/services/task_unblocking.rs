//! Who has to do what so that a blocked task can go on (P110; TS
//! `unblockDescriptor` in `routes/issues.ts`). Plan:
//! `docs/plans/parity/p110-who-unblocks.md`.

use paperclip_domain::{Issue, IssueStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

const MOST_ACTION: usize = 2_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Unblock {
    owner: Owner,
    action: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Owner {
    Agent(AgentOwner),
    Person(PersonOwner),
    Board(Board),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentOwner {
    agent_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersonOwner {
    user_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Board {
    Board,
}

/// What somebody said about it, for a task that has this status and this agent
/// from then on.
pub(crate) async fn checked(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    (status, agent): (IssueStatus, Option<Uuid>),
    said: &Unblock,
) -> Result<Value, ApiError> {
    if status != IssueStatus::Blocked {
        return Err(ApiError::validation(
            "unblockDescriptor requires blocked status",
        ));
    }
    let action = said.action.trim();
    if !(1..=MOST_ACTION).contains(&action.chars().count()) {
        return Err(ApiError::validation(format!(
            "unblockDescriptor.action must have 1 to {MOST_ACTION} characters"
        )));
    }
    let me = match actor {
        Actor::Agent { agent_id, .. } => Some(*agent_id),
        _ => None,
    };
    let owner = match &said.owner {
        Owner::Agent(owner) if me.is_none_or(|me| me == owner.agent_id) => {
            // Nobody else could work on the task, so nobody would hear of it.
            if agent != Some(owner.agent_id) {
                return Err(ApiError::validation(
                    "Only the agent that has the task can be named to unblock it. Give the task \
                     to the one you mean.",
                ));
            }
            json!({ "agentId": owner.agent_id })
        }
        _ if me.is_some() => {
            return Err(ApiError::forbidden(
                "Agents may only name themselves as an unblock owner",
            ));
        }
        Owner::Person(owner) => {
            let person = owner.user_id.trim();
            let member = state.store.find_membership(company, "user", person).await?;
            if member.is_none_or(|member| member["status"] != "active") {
                return Err(ApiError::validation(
                    "Unblock owner user must be an active company member",
                ));
            }
            json!({ "userId": person })
        }
        Owner::Board(Board::Board) | Owner::Agent(_) => json!("board"),
    };
    Ok(json!({ "owner": owner, "action": action }))
}

/// Refuse to have a task blocked by nothing that anybody could see, as nobody
/// would ever take it up again.
pub(crate) async fn may_block(
    state: &AppState,
    task: &Issue,
    (is_waiting, is_named): (bool, bool),
) -> Result<(), ApiError> {
    if is_waiting || is_named {
        return Ok(());
    }
    let store = &state.store;
    if store.waits_for_an_answer(task.company_id, task.id).await? {
        return Ok(());
    }
    Err(ApiError::validation(
        "Entering blocked requires unresolved blockers, a pending interaction/approval, or \
         unblockDescriptor",
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::{World, status_of};

    /// A change that has a task wait for the board.
    pub(crate) fn blocked() -> Value {
        json!({
            "status": "blocked",
            "unblockDescriptor": { "owner": "board", "action": "Look at it" },
        })
    }

    fn waits_for(owner: Value) -> Value {
        json!({ "status": "blocked", "unblockDescriptor": { "owner": owner, "action": " Pay. " } })
    }

    async fn shown(w: &World, task: Uuid) -> Value {
        let data = w.state.store.data_of_tasks(&[task]).await.unwrap();
        data[&task].clone()
    }

    #[tokio::test]
    async fn a_task_is_blocked_only_by_something_that_can_be_seen() {
        let w = World::new().await;
        let task = w.files_task(&w.ann, json!({ "title": "One" })).await;
        let plain = json!({ "status": "blocked" });
        assert_eq!(status_of(w.tries(&w.ann, task, plain.clone()).await), 422);
        w.alters(&w.ann, task, waits_for(json!("board"))).await;
        let told = shown(&w, task).await;
        assert_eq!(
            told["unblockDescriptor"],
            json!({ "owner": "board", "action": "Pay." })
        );
        assert!(told["blockedTransitionAt"].is_string());
        // It is so already.
        w.alters(&w.ann, task, plain.clone()).await;
        assert_eq!(shown(&w, task).await["unblockDescriptor"]["owner"], "board");
        w.alters(&w.ann, task, json!({ "unblockDescriptor": null }))
            .await;
        assert_eq!(shown(&w, task).await["unblockDescriptor"], json!(null));
        w.alters(&w.ann, task, waits_for(json!("board"))).await;
        w.alters(&w.ann, task, json!({ "status": "todo" })).await;
        let told = shown(&w, task).await;
        assert_eq!(
            (&told["unblockDescriptor"], &told["blockedTransitionAt"]),
            (&json!(null), &json!(null))
        );
        // Not while it is not blocked.
        let mut later = waits_for(json!("board"));
        later["status"] = json!("todo");
        assert_eq!(status_of(w.tries(&w.ann, task, later).await), 422);

        // Another task is enough, as long as it is open.
        let first = w.files_task(&w.ann, json!({ "title": "First" })).await;
        let waits = json!({ "status": "blocked", "blockedByIssueIds": [first] });
        w.alters(&w.ann, task, waits.clone()).await;
        w.alters(&w.ann, task, json!({ "status": "todo" })).await;
        w.alters(&w.ann, first, json!({ "status": "cancelled" }))
            .await;
        assert_eq!(status_of(w.tries(&w.ann, task, waits).await), 422);

        // A card is, unless it only proposes something.
        w.alters(&w.ann, task, json!({ "blockedByIssueIds": [] }))
            .await;
        w.question(task, "suggest_routine", json!({})).await;
        assert_eq!(status_of(w.tries(&w.ann, task, plain.clone()).await), 422);
        w.question(task, "request_confirmation", json!({})).await;
        w.alters(&w.ann, task, plain).await;
    }

    #[tokio::test]
    async fn who_is_named_can_do_it() {
        let w = World::new().await;
        let given = json!({ "title": "One", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let ben = json!({ "userId": board_user_id(&w.ben) });
        let agent = json!({ "agentId": w.writer });
        for (owner, status) in [
            (json!({ "userId": "nobody" }), 422),
            (json!({ "agentId": Uuid::new_v4() }), 422),
        ] {
            let told = w.tries(&w.ann, task, waits_for(owner.clone())).await;
            assert_eq!(status_of(told), status, "{owner}");
        }
        let by = w.works_for_ann(task).await;
        for owner in [json!("board"), ben.clone()] {
            let told = w.tries(&by, task, waits_for(owner)).await;
            assert_eq!(status_of(told), 403);
        }
        w.alters(&by, task, waits_for(agent)).await;
        w.alters(&w.ann, task, json!({ "assigneeAgentId": null }))
            .await;
        // It has nothing to do with the task any more.
        assert_eq!(shown(&w, task).await["unblockDescriptor"], json!(null));
        w.alters(&w.ann, task, waits_for(ben.clone())).await;
        assert_eq!(shown(&w, task).await["unblockDescriptor"]["owner"], ben);

        // A new one can begin so.
        let mut new = waits_for(json!("board"));
        new["title"] = json!("Two");
        let new = w.files_task(&w.ann, new).await;
        let told = shown(&w, new).await;
        assert_eq!(told["unblockDescriptor"]["action"], "Pay.");
        assert!(told["blockedTransitionAt"].is_string());
    }

    #[tokio::test]
    async fn the_agent_of_a_task_is_woken_to_unblock_it() {
        let w = World::new().await;
        let given = json!({ "title": "One", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        w.end_runs().await;
        let owner = json!({ "agentId": w.writer });
        w.alters(&w.ann, task, waits_for(owner)).await;
        assert_eq!(w.awaits(task).await, ["issue_unblock_requested"]);
    }
}
