//! What happened in a chat connection, having its agent hear a message again,
//! and whether a new one works both ways (P117 and P118, plans
//! `docs/plans/parity/p117-chat-activity.md` and `p118-chat-setup-test.md`; TS
//! `services/chat-channels/activity.ts` and `routes/chat-channels.ts`).

use std::collections::{BTreeSet, HashMap};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use paperclip_db::StoreError;
use paperclip_db::chat_activity::Happened;
use paperclip_db::chat_setup::SetupTest;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_chat::{
    admission_open, fmt_stamp, load_endpoint, path_uuid, require_board_or_assigned, task_readable,
};
use crate::routes_privacy::note_change;
use crate::routes_secrets::manages_sign_ins;
use crate::services::authorization::require_read_scope;
use crate::services::chat_sending::message_waits;
use crate::services::slack_app::shown;

/// How many there are when nobody asked for pages.
const WITHOUT_PAGES: i64 = 100;
const ON_A_PAGE: i64 = 25;
const MOST_ON_A_PAGE: i64 = 100;
const LONGEST_CURSOR: usize = 256;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/chat-endpoints/{id}/activity", get(list_activity))
        .route(
            "/api/chat-endpoints/{id}/deliveries/{deliveryId}/replay",
            post(replay_delivery),
        )
        .route("/api/chat-endpoints/{id}/test", post(finish_setup_test))
}

/// What is sent or worked on again is for those who manage connections (TS
/// `assertConnectionManager`).
pub(crate) async fn require_connection_manager(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<(), ApiError> {
    actor.require_board()?;
    if manages_sign_ins(state, actor, company).await? {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "Only people who manage connections can do this",
    ))
}

/// Without `limit` and `cursor` it is a list, with one of them a page.
async fn list_activity(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let endpoint = load_endpoint(&state, &actor, path_uuid(&id)?).await?;
    require_board_or_assigned(&actor, &endpoint)?;
    let (limit, cursor) = (query.get("limit"), query.get("cursor"));
    let is_paged = limit.is_some() || cursor.is_some();
    let most = match limit {
        Some(limit) => limit_of(limit)?,
        None if is_paged => ON_A_PAGE,
        None => WITHOUT_PAGES,
    };
    let before = cursor.map(|cursor| read_cursor(cursor)).transpose()?;
    let before = before.as_ref().map(|(at, id)| (at.as_str(), *id));
    // One more, to know whether there is another page.
    let mut all = state
        .store
        .chat_activity(endpoint.id, before, most + 1)
        .await?;
    let on_page = usize::try_from(most).unwrap_or(usize::MAX);
    let has_more = all.len() > on_page;
    all.truncate(on_page);
    // From the last that was looked at, also when it is not for the reader.
    let next = all.last().filter(|_| has_more).map(write_cursor);

    let tasks: BTreeSet<Uuid> = all.iter().filter_map(|one| one.task).collect();
    let scope = require_read_scope(&actor)?;
    let store = &state.store;
    let readable = store.readable_issue_ids(endpoint.company_id, &scope, &tasks);
    let readable = readable.await?;
    all.retain(|one| one.task.is_none_or(|task| readable.contains(&task)));
    let items: Vec<Value> = all.iter().map(activity_json).collect();
    Ok(Json(if is_paged {
        json!({ "items": items, "nextCursor": next })
    } else {
        Value::Array(items)
    }))
}

fn limit_of(text: &str) -> Result<i64, ApiError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ApiError::bad_request(
            "Invalid activity pagination parameters",
        ));
    }
    let limit = text.parse::<i64>().ok();
    limit
        .filter(|limit| (1..=MOST_ON_A_PAGE).contains(limit))
        .ok_or_else(|| ApiError::bad_request("Activity limit must be between 1 and 100"))
}

fn write_cursor(last: &Happened) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(json!([last.at, last.id]).to_string())
}

/// The time and the id in a cursor.
fn read_cursor(text: &str) -> Result<(String, Uuid), ApiError> {
    let read = || {
        if text.len() > LONGEST_CURSOR {
            return None;
        }
        let bytes = BASE64_URL_SAFE_NO_PAD.decode(text).ok()?;
        let (at, id): (String, Uuid) = serde_json::from_slice(&bytes).ok()?;
        // Times are compared as they are written, so there is one way to.
        let is_canonical = at.ends_with('Z')
            && OffsetDateTime::parse(&at, &Rfc3339).is_ok_and(|time| fmt_stamp(time) == at);
        is_canonical.then_some((at, id))
    };
    read().ok_or_else(|| ApiError::bad_request("Invalid activity cursor"))
}

fn activity_json(one: &Happened) -> Value {
    let is_unsure = one.is_ours && one.state == "delivery_unknown";
    let answers: &[&str] = if is_unsure {
        &["mark_delivered", "retry_anyway", "cancel"]
    } else {
        &[]
    };
    let (kind, summary) = if one.is_ours {
        (
            "publication",
            "Response to external conversation".to_owned(),
        )
    } else {
        let outcome = match one.state.as_str() {
            "filtered" => "ignored",
            state => state,
        };
        let what = one.kind.replace('_', " ");
        ("delivery", format!("{what} {outcome}"))
    };
    json!({
        "id": one.id,
        "kind": kind,
        "status": one.state,
        "summary": summary,
        "detail": one.why,
        "createdAt": one.at,
        "replayable": one.can_be_heard_again() || (one.is_ours && one.state == "failed"),
        "resolutionActions": answers,
    })
}

/// Has the agent hear a message for which it could not be woken.
async fn replay_delivery(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, delivery)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let endpoint = load_endpoint(&state, &actor, path_uuid(&id)?).await?;
    require_connection_manager(&state, &actor, endpoint.company_id).await?;
    let store = &state.store;
    let found = store
        .chat_delivery(endpoint.id, path_uuid(&delivery)?)
        .await?;
    let unknown = || ApiError::not_found("Delivery not found");
    let found = found.ok_or_else(unknown)?;
    let Some(task) = found.task else {
        return Err(ApiError::validation(
            "Only a delivery already bound to a task can be replayed safely",
        ));
    };
    if !task_readable(&state, &actor, &endpoint, task).await? {
        return Err(unknown());
    }
    if found.state != "failed" {
        return Err(ApiError::detailed(
            StatusCode::CONFLICT,
            "Only a failed delivery can be replayed",
            "chat_delivery_not_failed",
            Value::Null,
        ));
    }
    if !found.can_be_heard_again() {
        return Err(ApiError::validation(
            "Nobody who is linked wrote this, so no work follows from it",
        ));
    }
    // It would count as dealt with, and nothing would have come of it.
    if !admission_open(&endpoint.status) {
        return Err(ApiError::conflict(
            "The connection is not active, so its agent hears nothing now",
        ));
    }
    store.hear_again(endpoint.id, found.id).await?;
    message_waits();
    Ok(StatusCode::NO_CONTENT)
}

/// Has a connection work from now on, once somebody wrote to it and got an
/// answer.
async fn finish_setup_test(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let endpoint = load_endpoint(&state, &actor, path_uuid(&id)?).await?;
    require_connection_manager(&state, &actor, endpoint.company_id).await?;
    let not_yet = |why: &str, code: &str| {
        let status = StatusCode::CONFLICT;
        Err(ApiError::detailed(status, why, code, json!({})))
    };
    if endpoint.status != "verifying" {
        return not_yet(
            "This connection is not waiting for a setup test",
            "chat_endpoint_not_testing",
        );
    }
    let nothing_came = || {
        not_yet(
            "Send the test message in the provider before completing setup",
            "chat_test_message_missing",
        )
    };
    let Some(began) = endpoint.test_started_at.as_deref() else {
        return nothing_came();
    };
    match state.store.chat_setup_test(&endpoint, began).await? {
        SetupTest::NothingCame => return nothing_came(),
        SetupTest::NoFollowUp => {
            return not_yet(
                "Reply once without mentioning the agent before completing setup",
                "chat_test_follow_up_missing",
            );
        }
        SetupTest::NoAnswer => {
            return not_yet(
                "Wait for the Paperclip agent to reply to the setup turn before completing setup",
                "chat_test_round_trip_incomplete",
            );
        }
        SetupTest::Works => {}
    }
    let store = &state.store;
    let updated = match store.finish_chat_setup_test(endpoint.id, began).await {
        Err(StoreError::Conflict(why)) => return not_yet(&why, "chat_endpoint_test_superseded"),
        updated => updated?,
    };
    let (company, entity) = (endpoint.company_id, ("chat_endpoint", endpoint.id));
    let details = json!({ "conversationTestOptional": false });
    let action = "chat.setup_completed";
    note_change(&state, &actor, company, action, entity, &details).await;
    Ok(Json(shown(&state, &updated).await?))
}

#[cfg(test)]
mod tests {
    use paperclip_db::chat_listening::Taken;

    use super::*;
    use crate::routes_chat::{
        create_chat_endpoint, create_link_intent, delete_identity_link, finish_chat_endpoint,
        patch_chat_endpoint, replay_chat_publication, resolve_chat_publication,
        setup_chat_endpoint,
    };
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::services::chat_listening::tests::{in_thread, line};
    use crate::services::chat_listening::wake_agents;

    impl World {
        async fn chat_page(
            &self,
            by: &Actor,
            endpoint: Uuid,
            query: &[(&str, &str)],
        ) -> Result<Value, ApiError> {
            let own = |(name, value): &(&str, &str)| ((*name).to_owned(), (*value).to_owned());
            let query = Query(query.iter().map(own).collect());
            let path = Path(endpoint.to_string());
            let page = list_activity(State(self.state.clone()), by.clone(), path, query);
            page.await.map(|Json(page)| page)
        }

        async fn replays(&self, by: &Actor, endpoint: Uuid, id: Uuid) -> Result<(), ApiError> {
            let path = Path((endpoint.to_string(), id.to_string()));
            let done = replay_delivery(State(self.state.clone()), by.clone(), path);
            done.await.map(|_| ())
        }
    }

    /// Managing connections is for owners and admins, unless it is granted.
    async fn both_manage(w: &World) {
        w.run(
            "UPDATE company_memberships SET membership_role = 'admin'",
            &[],
        )
        .await;
    }

    fn ids(items: &Value) -> Vec<String> {
        let items = items.as_array().unwrap().iter();
        items
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn pages_show_each_message_once() {
        let w = World::new().await;
        let (chat, _, _) = w.listens().await;
        w.run("UPDATE chat_endpoints SET allow_unlinked_people = 1", &[])
            .await;
        w.takes_in(&chat, &line("D1", "1.1", "U1"), "Go").await;
        // One of a guest, who is told something back.
        w.takes_in(&chat, &line("D2", "2.1", "U9"), "Hello").await;
        let aside = w.hears(&chat, &line("C5", "5.1", "U1"), "Lunch?").await;
        assert!(matches!(aside, Taken::LeftOut(_)));

        let all = w.chat_page(&w.ann, chat.endpoint, &[]).await.unwrap();
        let of = |summary: &str| {
            let mut found = all.as_array().unwrap().iter();
            found.find(|one| one["summary"] == summary).unwrap().clone()
        };
        assert_eq!(ids(&all).len(), 4, "{all}");
        assert_eq!(of("message processing")["replayable"], false);
        let ignored = of("message ignored");
        assert_eq!(ignored["kind"], "delivery");
        assert_eq!(ignored["detail"], "Destination is not enabled in Paperclip");
        assert!(!all.to_string().contains("Lunch?"), "{all}");
        let told = of("Response to external conversation");
        assert_eq!(told["kind"], "publication");

        // All at the same time, so that only their ids tell them apart.
        for sql in [
            "UPDATE chat_deliveries SET created_at = '2026-12-26T10:00:00.000Z'",
            "UPDATE chat_publications SET created_at = '2026-12-26T10:00:00.000Z', \
             state = 'delivery_unknown'",
        ] {
            w.run(sql, &[]).await;
        }
        let whole = w.chat_page(&w.ann, chat.endpoint, &[]).await.unwrap();
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..4 {
            let mut query = vec![("limit", "1")];
            if let Some(cursor) = &cursor {
                query.push(("cursor", cursor.as_str()));
            }
            let page = w.chat_page(&w.ann, chat.endpoint, &query).await.unwrap();
            seen.extend(ids(&page["items"]));
            cursor = page["nextCursor"].as_str().map(str::to_owned);
        }
        assert_eq!(seen, ids(&whole));
        assert_eq!(cursor, None);
        let mut unsure = whole.as_array().unwrap().iter();
        let unsure = unsure.find(|one| one["kind"] == "publication").unwrap();
        assert_eq!(unsure["resolutionActions"][1], "retry_anyway");
        assert_eq!(unsure["replayable"], false);
    }

    #[tokio::test]
    async fn a_page_tells_nothing_of_hidden_tasks_and_goes_on() {
        let w = World::new().await;
        let (chat, _, _) = w.listens().await;
        let first = w.takes_in(&chat, &line("D1", "1.1", "U1"), "Go").await;
        let second = w.takes_in(&chat, &line("D1", "1.2", "U1"), "On").await;
        for (delivery, at) in [
            (first.delivery, "2026-12-26T10:00:00.000Z"),
            (second.delivery, "2026-12-26T11:00:00.000Z"),
        ] {
            w.run(
                "UPDATE chat_deliveries SET created_at = ? WHERE id = ?",
                &[at, &delivery.to_string()],
            )
            .await;
        }
        w.run(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
            &[&second.task.to_string()],
        )
        .await;
        let query = [("limit", "1")];
        let page = w.chat_page(&w.ben, chat.endpoint, &query).await.unwrap();
        assert_eq!(page["items"], json!([]));
        let cursor = page["nextCursor"].as_str().unwrap();
        let query = [("limit", "1"), ("cursor", cursor)];
        let page = w.chat_page(&w.ben, chat.endpoint, &query).await.unwrap();
        assert_eq!(ids(&page["items"]), [first.delivery.to_string()]);
        assert_eq!(page["nextCursor"], Value::Null);
        // Nor can they have it worked on.
        both_manage(&w).await;
        let told = w.replays(&w.ben, chat.endpoint, second.delivery).await;
        assert_eq!(status_of(told), 404);
    }

    #[tokio::test]
    async fn an_agent_hears_again_what_it_was_not_woken_for() {
        let w = World::new().await;
        let (chat, _, _) = w.listens().await;
        let taken = w.takes_in(&chat, &line("D1", "1.1", "U1"), "Go").await;
        let id = taken.delivery;
        both_manage(&w).await;
        let early = w.replays(&w.ann, chat.endpoint, id).await;
        assert_eq!(status_of(early), 409);
        w.run(
            "UPDATE chat_deliveries SET state = 'failed', attempts = 8, redacted_error = 'No'",
            &[],
        )
        .await;
        let all = w.chat_page(&w.ann, chat.endpoint, &[]).await.unwrap();
        assert_eq!(all[0]["replayable"], true);
        assert_eq!(all[0]["detail"], "No");

        // Not by who only looks, nor while the connection rests.
        let ben = board_user_id(&w.ben);
        w.run(
            "UPDATE company_memberships SET membership_role = 'viewer' WHERE principal_id = ?",
            &[&ben],
        )
        .await;
        let told = w.replays(&w.ben, chat.endpoint, id).await;
        assert_eq!(status_of(told), 403);
        w.run("UPDATE chat_endpoints SET status = 'paused'", &[])
            .await;
        let told = w.replays(&w.ann, chat.endpoint, id).await;
        assert_eq!(status_of(told), 409);
        w.run("UPDATE chat_endpoints SET status = 'active'", &[])
            .await;

        w.replays(&w.ann, chat.endpoint, id).await.unwrap();
        wake_agents(&w.state).await.unwrap();
        assert_eq!(w.awaits(taken.task).await, ["external_chat_message"]);
        let again = w.replays(&w.ann, chat.endpoint, id).await;
        assert_eq!(status_of(again), 409);
        let other = w.replays(&w.ann, chat.endpoint, Uuid::now_v7()).await;
        assert_eq!(status_of(other), 404);
    }

    #[tokio::test]
    async fn only_who_manages_connections_sends_or_settles_again() {
        let w = World::new().await;
        let chat = w.slack_chat().await;
        let answers = async |by: &Actor| {
            let at = || {
                let ids = (chat.endpoint.to_string(), Uuid::now_v7().to_string());
                (State(w.state.clone()), by.clone(), Path(ids))
            };
            let (state, actor, path) = at();
            let sent = replay_chat_publication(state, actor, path).await;
            let (state, actor, path) = at();
            let body = Json(json!({ "action": "retry_anyway" }));
            let settled = resolve_chat_publication(state, actor, path, body).await;
            (status_of(sent), status_of(settled))
        };
        // As an operator, who may do much else.
        assert_eq!(answers(&w.ben).await, (403, 403));
        let at = || {
            let id = Path(chat.endpoint.to_string());
            (State(w.state.clone()), w.ben.clone(), id)
        };
        for action in ["verify", "pause", "remove"] {
            let (state, actor, id) = at();
            let body = Json(json!({ "action": action }));
            let told = setup_chat_endpoint(state, actor, id, body).await;
            assert_eq!(status_of(told), 403, "{action}");
        }
        let (state, actor) = (State(w.state.clone()), w.ben.clone());
        let new = Json(json!({ "provider": "slack", "assignedAgentId": w.writer }));
        let made = create_chat_endpoint(state, actor, Path(w.company.to_string()), new).await;
        assert_eq!(status_of(made), 403);
        let whose = || {
            let ids = (chat.endpoint.to_string(), Uuid::now_v7().to_string());
            (State(w.state.clone()), w.ben.clone(), Path(ids))
        };
        let (state, actor, ids) = whose();
        let told = create_link_intent(state, actor, ids, Json(json!({}))).await;
        assert_eq!(status_of(told), 403);
        let (state, actor, ids) = whose();
        let told = delete_identity_link(state, actor, ids).await;
        assert_eq!(status_of(told), 403);
        let (state, actor, id) = at();
        assert_eq!(status_of(finish_chat_endpoint(state, actor, id).await), 403);
        let (state, actor, id) = at();
        let body = Json(json!({ "allowGroupChats": true }));
        assert_eq!(
            status_of(patch_chat_endpoint(state, actor, id, body).await),
            403
        );
        both_manage(&w).await;
        assert_eq!(answers(&w.ben).await, (404, 404));
    }

    #[tokio::test]
    async fn what_a_guest_wrote_starts_nothing_by_hand_either() {
        let w = World::new().await;
        let (chat, _, _) = w.listens().await;
        w.run("UPDATE chat_endpoints SET allow_unlinked_people = 1", &[])
            .await;
        both_manage(&w).await;
        let taken = w.takes_in(&chat, &line("D2", "2.1", "U9"), "Hello").await;
        w.run("UPDATE chat_deliveries SET state = 'failed'", &[])
            .await;
        let told = w.replays(&w.ann, chat.endpoint, taken.delivery).await;
        assert_eq!(status_of(told), 422);
    }

    #[tokio::test]
    async fn a_connection_works_once_somebody_got_an_answer() {
        let w = World::new().await;
        let (chat, fake, slack) = w.listens().await;
        both_manage(&w).await;
        let test = async |by: &Actor| {
            let path = Path(chat.endpoint.to_string());
            let done = finish_setup_test(State(w.state.clone()), by.clone(), path);
            done.await.map(|Json(endpoint)| endpoint)
        };
        let code = |told: Result<Value, ApiError>| told.unwrap_err().code().unwrap().to_owned();
        w.run(
            "UPDATE chat_endpoints SET status = 'verifying', \
               test_started_at = '2026-12-26T00:00:00.000Z'",
            &[],
        )
        .await;
        assert_eq!(code(test(&w.ann).await), "chat_test_message_missing");
        let taken = w.takes_in(&chat, &line("D1", "1.1", "U1"), "Hello").await;
        w.looks_at_chats(&slack).await;
        assert_eq!(code(test(&w.ann).await), "chat_test_follow_up_missing");
        w.takes_in(&chat, &in_thread("1.1", "1.2"), "Are you there?")
            .await;
        w.looks_at_chats(&slack).await;
        assert_eq!(code(test(&w.ann).await), "chat_test_round_trip_incomplete");

        let agent = w.works_for_ann(taken.task).await;
        let word = json!({ "body": "I am." });
        w.speaks(&agent, taken.task, word).await.unwrap();
        w.end_runs().await;
        w.looks_at_chats(&slack).await;
        assert_eq!(fake.texts(), ["I am."]);

        let ben = board_user_id(&w.ben);
        w.run(
            "UPDATE company_memberships SET membership_role = 'viewer' WHERE principal_id = ?",
            &[&ben],
        )
        .await;
        assert_eq!(status_of(test(&w.ben).await), 403);
        let works = test(&w.ann).await.unwrap();
        assert_eq!(works["status"], "active");
        assert_eq!(code(test(&w.ann).await), "chat_endpoint_not_testing");
        // One that began again since is not over with that.
        w.run(
            "UPDATE chat_endpoints SET status = 'verifying', \
               test_started_at = '2026-12-26T01:00:00.000Z'",
            &[],
        )
        .await;
        let store = &w.state.store;
        let late = store.finish_chat_setup_test(chat.endpoint, "2026-12-26T00:00:00.000Z");
        assert!(late.await.is_err());
    }

    #[test]
    fn only_our_own_cursors_and_limits_count() {
        let id = Uuid::now_v7();
        let made = |at: &str| BASE64_URL_SAFE_NO_PAD.encode(json!([at, id]).to_string());
        let good = "2026-12-26T10:00:00.000Z";
        assert_eq!(read_cursor(&made(good)).unwrap(), (good.to_owned(), id));
        for at in [
            "2026-12-26",
            "2026-12-26T10:00:00Z",
            "9999-12-31T23:59:59.999-23:00",
        ] {
            assert_eq!(status_of(read_cursor(&made(at))), 400, "{at}");
        }
        for text in ["", "?", "W10", &"A".repeat(300)] {
            assert_eq!(status_of(read_cursor(text)), 400, "{text}");
        }
        assert_eq!(limit_of("100").unwrap(), 100);
        for text in ["", "0", "101", "+5", "-1", "99999999999999999999"] {
            assert_eq!(status_of(limit_of(text)), 400, "{text}");
        }
    }
}
