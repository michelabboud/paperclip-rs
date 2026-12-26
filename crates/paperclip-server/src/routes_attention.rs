//! What waits for a person: the feed, its numbers and its tasks (W4-17,
//! W4-13; TS `routes/attention.ts`). Plan: `docs/plans/parity/w4-17-attention.md`.

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use paperclip_db::decision_history::{SettledQuery, Whose};
use paperclip_db::decision_queues::{Source, SourceKind};
use paperclip_domain::now;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_decision_queues::seeds;
use crate::routes_issues::board_user_id;
use crate::services::attention::Viewer;
use crate::services::attention_feed::{Feed, View, Wanted};
use crate::services::attention_receipts;
use crate::services::attention_rules::at;
use crate::services::authorization::require_read_scope;
use crate::services::decision_history;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/attention", get(read_feed))
        .route("/api/companies/{cid}/attention/summary", get(read_summary))
        .route("/api/companies/{cid}/attention/tasks", get(read_tasks))
        .route("/api/companies/{cid}/attention/history", get(read_history))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeedQuery {
    include_dismissed: Option<String>,
    archived: Option<String>,
    all: Option<String>,
    view: Option<String>,
    activity_since: Option<String>,
    activity_until: Option<String>,
    queue: Option<String>,
    cursor: Option<String>,
    sort: Option<String>,
    limit: Option<String>,
}

/// A value that has to say something when it is there.
fn said(value: Option<String>, name: &str) -> Result<Option<String>, ApiError> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value.trim() {
        "" => Err(ApiError::bad_request(format!(
            "{name} must be a non-empty string"
        ))),
        some => Ok(Some(some.to_owned())),
    }
}

fn time_in(value: Option<String>, name: &str) -> Result<Option<OffsetDateTime>, ApiError> {
    let wrong = || ApiError::bad_request(format!("{name} must be an ISO timestamp"));
    said(value, name)?
        .map(|text| at(&text).ok_or_else(wrong))
        .transpose()
}

fn wanted_by(query: FeedQuery) -> Result<Wanted, ApiError> {
    let is_on = |value: &Option<String>| value.as_deref() == Some("true");
    let view = said(query.view, "view")?
        .map(|view| {
            let all = "mine, unassigned, company, archived, all, waiting";
            let wrong = || ApiError::bad_request(format!("view must be one of {all}"));
            View::parse(&view).ok_or_else(wrong)
        })
        .transpose()?;
    let by_decision = match said(query.sort, "sort")?.as_deref() {
        None | Some("activity") => false,
        Some("decide") => true,
        Some(_) => {
            return Err(ApiError::bad_request("sort must be 'activity' or 'decide'"));
        }
    };
    let limit = said(query.limit, "limit")?
        .map(|limit| {
            let wrong = || ApiError::bad_request("limit must be an integer between 1 and 100");
            limit.parse().map_err(|_| wrong())
        })
        .transpose()?;
    let since = time_in(query.activity_since, "activitySince")?;
    let until = time_in(query.activity_until, "activityUntil")?;
    if since.is_some() && until.is_some() && since > until {
        return Err(ApiError::bad_request(
            "activitySince must be before or equal to activityUntil",
        ));
    }
    Ok(Wanted {
        view: view.unwrap_or_default(),
        with_hidden: is_on(&query.include_dismissed),
        is_shelf: is_on(&query.archived),
        is_whole: is_on(&query.all),
        since,
        until,
        queue: said(query.queue, "queue")?,
        by_decision,
        cursor: said(query.cursor, "cursor")?,
        limit,
    })
}

/// A person of the company, and what they may see.
pub(crate) async fn viewer(
    state: &AppState,
    actor: &Actor,
    cid: &str,
) -> Result<(Uuid, Viewer), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company = Uuid::parse_str(cid).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    if !matches!(actor, Actor::Board { .. }) {
        return Err(ApiError::forbidden("Board access required"));
    }
    Ok((
        company,
        Viewer {
            user: board_user_id(actor),
            scope: require_read_scope(actor)?,
            sees_joins: sees_joins(state, actor, company).await?,
        },
    ))
}

/// Who may let others join sees who wants to.
pub(crate) async fn sees_joins(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<bool, ApiError> {
    match assert_company_permission(state, actor, company, "joins:approve").await {
        Ok(()) => Ok(true),
        Err(err) if err.status() == StatusCode::FORBIDDEN => Ok(false),
        Err(err) => Err(err),
    }
}

/// Put what belongs there into the queues that fill themselves. Says whether
/// there was something to put.
async fn fill_queues(state: &AppState, company: Uuid, feed: &Feed<'_>) -> Result<bool, ApiError> {
    let store = &state.store;
    let cards = feed.cards();
    if cards.is_empty() {
        return Ok(false);
    }
    let with_changes = store.tasks_with_pull_requests(company).await?;
    let mut is_new = false;
    for seed in seeds().as_array().into_iter().flatten() {
        let key = seed["key"].as_str().unwrap_or_default();
        let missing: Vec<Source> = cards
            .iter()
            .filter(|card| {
                let metadata = &card.body["subject"]["metadata"];
                let is_question = card.source.kind == SourceKind::Interaction;
                match key {
                    "prs" => {
                        let work = card.work().or_else(|| metadata["originIssueId"].as_str());
                        work.is_some_and(|work| with_changes.iter().any(|id| id == work))
                    }
                    "plans" => is_question && metadata["isPlanTarget"] == true,
                    "questions" => is_question && metadata["kind"] == "ask_user_questions",
                    _ => false,
                }
            })
            .filter(|card| card.marks.queues.iter().all(|queue| queue["key"] != key))
            .map(|card| card.source.clone())
            .collect();
        if !missing.is_empty() {
            is_new |= store.seed_decision_queue(company, seed, &missing).await?;
        }
    }
    Ok(is_new)
}

async fn read_feed(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    query: Result<Query<FeedQuery>, QueryRejection>,
) -> Answer {
    let (company, viewer) = viewer(&state, &actor, &cid).await?;
    let Query(query) = query.map_err(|err| ApiError::bad_request(err.body_text()))?;
    let wanted = wanted_by(query)?;
    let mut feed = Feed::read(&state.store, company, &viewer, now()).await?;
    if fill_queues(&state, company, &feed).await? {
        feed = Feed::read(&state.store, company, &viewer, now()).await?;
    }
    let mut page = feed.page(&wanted).await?;
    if wanted.view == View::Mine {
        let receipts = attention_receipts::list(&state.store, company, &viewer, now()).await?;
        page["receipts"] = Value::Array(receipts);
    }
    Ok(Json(page))
}

async fn read_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Answer {
    let (company, viewer) = viewer(&state, &actor, &cid).await?;
    let feed = Feed::read(&state.store, company, &viewer, now()).await?;
    Ok(Json(feed.summary()))
}

async fn read_tasks(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Answer {
    let (company, viewer) = viewer(&state, &actor, &cid).await?;
    let feed = Feed::read(&state.store, company, &viewer, now()).await?;
    Ok(Json(feed.tasks()))
}

const HISTORY_PAGE: usize = 40;
const LONGEST_HISTORY_PAGE: usize = 100;
const LONGEST_CURSOR: usize = 1000;
const LONGEST_SEARCH: usize = 200;
const LONGEST_OUTCOME: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum HistorySort {
    Newest,
    Oldest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum HistoryScope {
    Mine,
    All,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HistoryQuery {
    cursor: Option<String>,
    limit: Option<usize>,
    search: Option<String>,
    outcome: Option<String>,
    agent_id: Option<Uuid>,
    project_id: Option<Uuid>,
    sort: Option<HistorySort>,
    since: Option<String>,
    handled_for_me: Option<bool>,
    scope: Option<HistoryScope>,
}

fn settled_by(query: HistoryQuery, person: String) -> Result<SettledQuery, ApiError> {
    let wrong = || ApiError::bad_request("Invalid decision history filters");
    let is_long = |text: &Option<String>, most: usize| {
        text.as_ref()
            .is_some_and(|text| text.chars().count() > most)
    };
    let search = query.search.map(|text| text.trim().to_owned());
    let limit = query.limit.unwrap_or(HISTORY_PAGE);
    if is_long(&query.cursor, LONGEST_CURSOR)
        || is_long(&search, LONGEST_SEARCH)
        || is_long(&query.outcome, LONGEST_OUTCOME)
        || !(1..=LONGEST_HISTORY_PAGE).contains(&limit)
    {
        return Err(wrong());
    }
    let oldest_first = query.sort == Some(HistorySort::Oldest);
    let cursor = query.cursor.filter(|cursor| !cursor.is_empty());
    let after = cursor
        .map(|cursor| {
            decision_history::read_cursor(&cursor, oldest_first)
                .ok_or_else(|| ApiError::bad_request("Invalid decision history cursor"))
        })
        .transpose()?;
    let since = query
        .since
        .map(|since| {
            let since = at(&since)?;
            since.checked_to_offset(time::UtcOffset::UTC)
        })
        .map(|since| since.ok_or_else(wrong))
        .transpose()?;
    let whose = match (query.handled_for_me, query.scope) {
        (Some(true), _) => Whose::HandledForMe,
        (_, Some(HistoryScope::Mine)) => Whose::Mine,
        _ => Whose::Everybodys,
    };
    Ok(SettledQuery {
        person,
        whose,
        oldest_first,
        after,
        limit,
        since,
        search: search.filter(|text| !text.is_empty()),
        outcome: query.outcome.filter(|text| !text.is_empty()),
        agent: query.agent_id,
        project: query.project_id,
    })
}

/// What was asked before, and how it ended.
async fn read_history(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    query: Result<Query<HistoryQuery>, QueryRejection>,
) -> Answer {
    let (company, viewer) = viewer(&state, &actor, &cid).await?;
    let Query(query) =
        query.map_err(|_| ApiError::bad_request("Invalid decision history filters"))?;
    let wanted = settled_by(query, viewer.user.clone())?;
    let page = decision_history::page(&state.store, company, &viewer.scope, &wanted).await?;
    Ok(Json(page))
}

#[cfg(test)]
pub(crate) mod tests {
    use paperclip_db::decision_queues::{Shelf, SourceWriter, TriagePatch};
    use serde_json::json;
    use time::Duration;

    use super::*;
    use crate::routes_mcp4::fmt_time;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        async fn feed(&self, by: &Actor, query: &[(&str, &str)]) -> Answer {
            let value = |key: &str| {
                let found = query.iter().find(|(name, _)| *name == key);
                found.map(|(_, value)| (*value).to_owned())
            };
            let query = FeedQuery {
                include_dismissed: value("includeDismissed"),
                archived: value("archived"),
                all: value("all"),
                view: value("view"),
                activity_since: value("activitySince"),
                activity_until: value("activityUntil"),
                queue: value("queue"),
                cursor: value("cursor"),
                sort: value("sort"),
                limit: value("limit"),
            };
            let cid = Path(self.company.to_string());
            read_feed(State(self.state.clone()), by.clone(), cid, Ok(Query(query))).await
        }

        pub(crate) async fn view(&self, by: &Actor, view: &str) -> Value {
            self.feed(by, &[("view", view)]).await.unwrap().0
        }

        /// The titles that `by` sees in this view.
        pub(crate) async fn titles(&self, by: &Actor, view: &str) -> Vec<String> {
            titles_in(&self.view(by, view).await)
        }

        /// An open question. Returns its id.
        pub(crate) async fn question(&self, task: Uuid, kind: &str, more: Value) -> String {
            let id = Uuid::now_v7().to_string();
            let when = |key: &str| {
                more[key]
                    .as_str()
                    .map_or_else(|| fmt_time(now()), str::to_owned)
            };
            let at = when("at");
            self.run(
                "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
                 continuation_policy, requested_resolver_policy, effective_resolver_policy, \
                 effective_resolver_policy_source, title, payload, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, 'pending', 'none', 'anyone', 'anyone', 'requested', ?, ?, ?, ?)",
                &[
                    &id,
                    &self.company.to_string(),
                    &task.to_string(),
                    kind,
                    more["title"].as_str().unwrap_or("A question"),
                    &more["payload"].to_string(),
                    &at,
                    &at,
                ],
            )
            .await;
            if let Some(user) = more["for"].as_str() {
                self.run(
                    "UPDATE issue_thread_interactions SET addressee_user_id = ? WHERE id = ?",
                    &[user, &id],
                )
                .await;
            }
            id
        }

        pub(crate) async fn block(&self, blocker: Uuid, blocked: Uuid) {
            let at = fmt_time(now());
            self.run(
                "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, 'blocks', ?, ?)",
                &[
                    &Uuid::now_v7().to_string(),
                    &self.company.to_string(),
                    &blocker.to_string(),
                    &blocked.to_string(),
                    &at,
                    &at,
                ],
            )
            .await;
        }

        pub(crate) async fn approval(&self, task: Option<Uuid>) -> String {
            let (id, at) = (Uuid::now_v7().to_string(), fmt_time(now()));
            let company = self.company.to_string();
            self.run(
                "INSERT INTO approvals (id, company_id, type, status, payload, created_at, \
                 updated_at) VALUES (?, ?, 'request_board_approval', 'pending', \
                 '{\"title\":\"Pay\"}', ?, ?)",
                &[&id, &company, &at, &at],
            )
            .await;
            if let Some(task) = task {
                self.run(
                    "INSERT INTO issue_approvals (issue_id, approval_id, company_id, created_at) \
                     VALUES (?, ?, ?, ?)",
                    &[&task.to_string(), &id, &company, &at],
                )
                .await;
            }
            id
        }
    }

    fn titles_in(feed: &Value) -> Vec<String> {
        let items = feed["items"].as_array().unwrap().iter();
        items
            .map(|card| card["subject"]["title"].as_str().unwrap().to_owned())
            .collect()
    }

    fn ago(days: i64) -> String {
        fmt_time(now() - Duration::days(days))
    }

    #[tokio::test]
    async fn everybody_gets_what_is_for_them() {
        let w = World::new().await;
        let (ann, ben) = (board_user_id(&w.ann), board_user_id(&w.ben));
        let task = w.task("Open", "todo", &w.ann, false).await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        let ask = |title: &str, person: Option<&str>, days: i64| json!({ "title": title, "for": person, "at": ago(days), "payload": {} });
        w.question(task, "suggest_tasks", ask("For ann, who began", None, 3))
            .await;
        w.question(task, "suggest_tasks", ask("For ben", Some(&ben), 2))
            .await;
        w.question(own, "suggest_tasks", ask("Private", None, 1))
            .await;

        assert_eq!(
            w.titles(&w.ann, "mine").await,
            ["Private", "For ann, who began"]
        );
        assert_eq!(w.titles(&w.ben, "mine").await, ["For ben"]);
        // What one person was asked is not shown to others, but what is for
        // somebody without a name is.
        assert_eq!(
            w.titles(&w.ben, "all").await,
            ["For ben", "For ann, who began"]
        );
        assert_eq!(
            w.titles(&w.ann, "all").await,
            ["Private", "For ann, who began"]
        );

        let feed = w.view(&w.ann, "mine").await;
        assert_eq!(feed["deskBadgeCount"], 2);
        assert_eq!(feed["countsBySourceKind"]["issue_thread_interaction"], 2);
        let card = &feed["items"][1];
        assert_eq!(
            card["audience"],
            json!({ "kind": "user", "userId": ann, "reason": "instigator" })
        );
        assert_eq!(card["relatedIssue"]["title"], "Open");
        assert_eq!(card["project"]["id"], json!(w.project));
        assert_eq!(card["closeModes"], json!(["withdraw", "archive", "snooze"]));
        assert_eq!(
            (&card["rank"], &card["required"]),
            (&json!(2), &json!(false))
        );

        let (state, cid) = (State(w.state.clone()), w.company.to_string());
        let tasks = read_tasks(state, w.ben.clone(), Path(cid)).await.unwrap();
        assert_eq!(tasks["taskIds"], json!([task]));
        let (state, cid) = (State(w.state.clone()), w.company.to_string());
        let summary = read_summary(state, w.ben.clone(), Path(cid)).await.unwrap();
        assert_eq!(summary["viewCounts"]["mine"], 1);
        assert_eq!(summary["totalCount"], 2);
    }

    #[tokio::test]
    async fn a_question_is_shown_while_it_matters() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let ask = |title: &str, days: i64, payload: Value| json!({ "title": title, "at": ago(days), "payload": payload });
        // A newer confirmation takes the place of an older one, but not of one
        // that is about a right.
        w.question(task, "request_confirmation", ask("Older", 3, json!({})))
            .await;
        let newer = w
            .question(task, "request_confirmation", ask("Newer", 2, json!({})))
            .await;
        let tool = json!({ "toolAction": { "tool": "x" } });
        w.question(task, "request_confirmation", ask("Right", 4, tool))
            .await;
        let asked = w
            .question(task, "ask_user_questions", ask("Which", 1, json!({})))
            .await;
        assert_eq!(w.titles(&w.ann, "mine").await, ["Which", "Newer", "Right"]);
        assert_eq!(w.view(&w.ann, "mine").await["items"][2]["required"], true);

        // Answering the newer one does not bring the older one back.
        w.run(
            "UPDATE issue_thread_interactions SET status = 'accepted' WHERE id = ?",
            &[&newer],
        )
        .await;
        assert_eq!(w.titles(&w.ann, "mine").await, ["Which", "Right"]);
        // A person wrote something else since.
        w.run(
            "INSERT INTO issue_comments (id, company_id, issue_id, author_user_id, body, \
             created_at, updated_at) VALUES (?, ?, ?, 'ann', 'Later', ?, ?)",
            &[
                &Uuid::now_v7().to_string(),
                &w.company.to_string(),
                &task.to_string(),
                &ago(0),
                &ago(0),
            ],
        )
        .await;
        assert_eq!(w.titles(&w.ann, "mine").await, ["Right"]);
        w.run(
            "UPDATE issue_thread_interactions SET addressee_agent_id = ? WHERE id <> ?",
            &[&w.writer.to_string(), &asked],
        )
        .await;
        // The agent that was asked can still answer, and then it cannot.
        assert!(w.titles(&w.ann, "all").await.is_empty());
        w.run("UPDATE agents SET status = 'paused'", &[]).await;
        assert_eq!(w.titles(&w.ann, "all").await, ["Right"]);
    }

    #[tokio::test]
    async fn what_was_hidden_comes_back_when_it_changes() {
        let w = World::new().await;
        let ann = board_user_id(&w.ann);
        let task = w.task("Open", "todo", &w.ann, false).await;
        let body = json!({ "title": "Ask", "payload": { "tasks": [] } });
        let id = w.question(task, "suggest_tasks", body).await;
        let card = w.view(&w.ann, "mine").await["items"][0].clone();
        let mark = card["changeFingerprint"].as_str().unwrap();
        let key = card["dismissalKey"].as_str().unwrap();
        let store = &w.state.store;
        store
            .set_inbox_dismissal(w.company, &ann, key, None, Some(mark))
            .await
            .unwrap();
        let feed = w.view(&w.ann, "mine").await;
        assert_eq!(
            (&feed["totalCount"], &feed["deskBadgeCount"]),
            (&json!(0), &json!(0))
        );
        assert_eq!(feed["viewCounts"]["archived"], 1);
        assert_eq!(w.titles(&w.ann, "archived").await, ["Ask"]);
        assert_eq!(w.titles(&w.ben, "all").await, ["Ask"]);
        let with = [("view", "mine"), ("includeDismissed", "true")];
        assert_eq!(titles_in(&w.feed(&w.ann, &with).await.unwrap()), ["Ask"]);
        assert!(w.titles(&w.ann, "waiting").await.is_empty());

        w.run(
            "UPDATE issue_thread_interactions SET payload = '{\"tasks\":[{\"title\":\"New\"}]}' \
             WHERE id = ?",
            &[&id],
        )
        .await;
        assert_eq!(w.titles(&w.ann, "mine").await, ["Ask"]);
        assert!(w.titles(&w.ann, "archived").await.is_empty());

        let until = now() + Duration::days(1);
        store
            .set_inbox_dismissal(w.company, &ann, key, Some(until), None)
            .await
            .unwrap();
        let feed = w.view(&w.ann, "waiting").await;
        assert_eq!(
            (&feed["totalCount"], &feed["waitingCount"]),
            (&json!(1), &json!(1))
        );
        assert_eq!(feed["nextSnoozeAt"], json!(fmt_time(until)));
    }

    #[tokio::test]
    async fn cards_for_the_same_thing_count_as_one() {
        let w = World::new().await;
        let task = w.task("Open", "in_review", &w.ann, false).await;
        let approval = w.approval(Some(task)).await;
        let feed = w.view(&w.ann, "mine").await;
        assert_eq!(titles_in(&feed), ["Pay", "Open"]);
        assert_eq!(
            (&feed["totalCount"], &feed["deskBadgeCount"]),
            (&json!(2), &json!(1))
        );
        for card in feed["items"].as_array().unwrap() {
            assert_eq!(
                card["obligationLeadId"],
                format!("approval:approval:{approval}")
            );
            assert_eq!(card["obligationKey"], format!("approval:{approval}"));
        }
        // Without it nobody looks at the review.
        w.run("UPDATE approvals SET status = 'approved'", &[]).await;
        let feed = w.view(&w.ann, "mine").await;
        assert_eq!(titles_in(&feed), ["Open"]);
        let card = &feed["items"][0];
        assert_eq!(
            card["subject"]["metadata"]["reviewAttentionState"],
            "stalled"
        );
        assert_eq!(card["obligationKey"], json!(null));
        w.question(task, "suggest_tasks", json!({ "payload": {} }))
            .await;
        assert_eq!(w.titles(&w.ann, "mine").await, ["A question"]);
    }

    #[tokio::test]
    async fn work_that_hangs_is_shown_where_it_hangs() {
        let w = World::new().await;
        let end = w.task("End", "todo", &w.ann, false).await;
        let (one, two) = (
            w.task("One", "blocked", &w.ann, false).await,
            w.task("Two", "blocked", &w.ann, false).await,
        );
        let hidden = w.task("Hidden", "todo", &w.ann, true).await;
        w.block(end, one).await;
        w.block(end, two).await;
        w.block(end, hidden).await;
        let alone = w.task("Alone", "blocked", &w.ann, false).await;
        let feed = w.view(&w.ben, "all").await;
        // The one that holds up more comes first.
        assert_eq!(titles_in(&feed), ["End", "Alone"]);
        let card = &feed["items"][0];
        assert_eq!(card["detail"]["blockedTaskCount"], 2);
        assert_eq!(card["whyNow"], "Blocks 2 tasks and needs human attention.");
        assert_eq!(card["audience"]["userId"], json!(board_user_id(&w.ann)));
        assert_eq!(
            w.view(&w.ann, "all").await["items"][0]["detail"]["blockedTaskCount"],
            3
        );

        // Somebody takes care of one of them, and the other is private now.
        w.run(
            "UPDATE issues SET assignee_user_id = 'ben' WHERE id = ?",
            &[&end.to_string()],
        )
        .await;
        w.run(
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            &[&alone.to_string()],
        )
        .await;
        assert!(w.titles(&w.ben, "all").await.is_empty());
        assert_eq!(w.titles(&w.ann, "all").await, ["Alone"]);
    }

    #[tokio::test]
    async fn whoever_is_named_is_asked_to_unblock_a_task() {
        let w = World::new().await;
        let task = w.task("One", "todo", &w.ann, false).await;
        let waits = |owner: Value| {
            json!({
                "status": "blocked",
                "unblockDescriptor": { "owner": owner, "action": "Pay the bill" },
            })
        };
        let ben = json!({ "userId": board_user_id(&w.ben) });
        w.alters(&w.ann, task, waits(ben)).await;
        let feed = w.view(&w.ben, "mine").await;
        assert_eq!(titles_in(&feed), ["One"]);
        let card = &feed["items"][0];
        assert_eq!(card["whyNow"], "Pay the bill");
        assert_eq!(card["audience"]["userId"], json!(board_user_id(&w.ben)));
        // The board is whoever answers for it.
        w.alters(&w.ann, task, waits(json!("board"))).await;
        let feed = w.view(&w.ann, "mine").await;
        assert_eq!(feed["items"][0]["whyNow"], "Pay the bill");
        w.alters(&w.ann, task, json!({ "status": "in_progress" }))
            .await;
        assert!(w.titles(&w.ann, "all").await.is_empty());
    }

    #[tokio::test]
    async fn work_that_hangs_together_is_counted_once() {
        let w = World::new().await;
        let end = w.task("End", "todo", &w.ann, false).await;
        // Each blocks both of the next step, so that the ways double.
        let mut before = vec![end];
        for step in 0..5 {
            let mut next = Vec::new();
            for side in ["a", "b"] {
                let title = format!("{step}{side}");
                next.push(w.task(&title, "blocked", &w.ann, false).await);
            }
            for blocker in &before {
                for blocked in &next {
                    w.block(*blocker, *blocked).await;
                }
            }
            before = next;
        }
        // And round it goes.
        w.block(before[0], end).await;
        let ids = [end.to_string()];
        let held = w.state.store.work_held_up(w.company, &ids).await.unwrap();
        assert_eq!(held.len(), 10);
        assert!(
            held.iter()
                .all(|(root, id)| *root == ids[0] && *id != ids[0])
        );
    }

    #[tokio::test]
    async fn a_card_does_not_name_a_private_project() {
        let w = World::new().await;
        let (company, project) = (w.company.to_string(), w.project.to_string());
        let task = w.task("Open", "todo", &w.ann, false).await;
        w.question(task, "suggest_tasks", json!({})).await;
        let at = ago(0);
        w.run(
            "INSERT INTO budget_policies (id, company_id, scope_type, scope_id, window_kind, \
             amount_cents, created_at, updated_at) VALUES ('p', ?, 'project', ?, 'lifetime', 1, ?, ?)",
            &[&company, &project, &at, &at],
        )
        .await;
        w.run(
            "INSERT INTO budget_incidents (id, company_id, policy_id, scope_type, scope_id, metric, \
             window_kind, window_start, window_end, threshold_type, amount_limit, \
             amount_observed_sub_cents, created_at, updated_at) \
             VALUES ('b', ?, 'p', 'project', ?, 'billed_cents', 'lifetime', '', '', 'hard', 1, 0, ?, ?)",
            &[&company, &project, &at, &at],
        )
        .await;
        let names = |feed: &Value| feed.to_string().contains("Rocket");
        let feed = w.view(&w.ann, "all").await;
        assert!(names(&feed));
        assert_eq!(titles_in(&feed).len(), 2);

        // The task is still theirs, the project is not.
        w.run(
            "UPDATE projects SET visibility = 'private' WHERE id = ?",
            &[&project],
        )
        .await;
        let feed = w.view(&w.ann, "all").await;
        assert_eq!(titles_in(&feed), ["A question"]);
        assert!(!names(&feed));
    }

    #[tokio::test]
    async fn the_company_sees_what_went_wrong() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        w.run(
            "UPDATE agents SET status = 'error', error_reason = 'No key' WHERE id = ?",
            &[&w.writer.to_string()],
        )
        .await;
        let failed = w.failed_run(w.writer, Some(task)).await;
        let alone = w.failed_run(w.writer, None).await;
        let ids = |feed: Value| -> Vec<Value> {
            let items = feed["items"].as_array().unwrap().iter();
            items.map(|card| card["subject"]["id"].clone()).collect()
        };
        let seen = ids(w.view(&w.ben, "company").await);
        assert_eq!(seen[0], json!(w.writer));
        assert_eq!(seen.len(), 3);
        assert!(w.titles(&w.ben, "mine").await.is_empty());

        // It started again on the task.
        let next = w.failed_run(w.writer, Some(task)).await;
        w.run(
            "UPDATE heartbeat_runs SET status = 'running', created_at = ? WHERE id = ?",
            &[&ago(0), &next],
        )
        .await;
        let seen = ids(w.view(&w.ben, "company").await);
        assert_eq!(seen, [json!(w.writer), json!(alone)]);
        w.run(
            "UPDATE heartbeat_runs SET status = 'failed' WHERE id = ?",
            &[&next],
        )
        .await;
        w.run(
            "UPDATE issues SET status = 'blocked' WHERE id = ?",
            &[&task.to_string()],
        )
        .await;
        // It goes with the work that it stopped, to whoever began that.
        let feed = w.view(&w.ann, "mine").await;
        assert_eq!(ids(feed.clone()), [json!(next), json!(task)]);
        assert_eq!(feed["deskBadgeCount"], 1);
        assert!(!ids(w.view(&w.ann, "company").await).contains(&json!(failed)));
    }

    #[tokio::test]
    async fn only_who_may_admit_people_sees_who_wants_to_join() {
        let w = World::new().await;
        let (company, at) = (w.company.to_string(), ago(0));
        let invite = Uuid::now_v7().to_string();
        w.run(
            "INSERT INTO invites (id, company_id, invite_type, token_hash, allowed_join_types, \
             expires_at, created_at, updated_at) VALUES (?, ?, 'company_join', 'h', 'both', ?, ?, ?)",
            &[&invite, &company, &at, &at, &at],
        )
        .await;
        w.run(
            "INSERT INTO join_requests (id, invite_id, company_id, request_type, status, \
             request_ip, request_email_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'human', 'pending_approval', '', 'new@example.com', ?, ?)",
            &[&Uuid::now_v7().to_string(), &invite, &company, &at, &at],
        )
        .await;
        assert!(w.titles(&w.ann, "all").await.is_empty());
        w.run(
            "UPDATE company_memberships SET membership_role = 'owner' WHERE principal_id = ?",
            &[&board_user_id(&w.ann)],
        )
        .await;
        assert_eq!(w.titles(&w.ann, "company").await, ["new@example.com"]);
        assert!(w.titles(&w.ben, "all").await.is_empty());
    }

    #[tokio::test]
    async fn the_feed_comes_in_pages() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let mut ids = Vec::new();
        for day in 1..=5 {
            let body = json!({ "title": day.to_string(), "at": ago(day), "payload": {} });
            ids.push(w.question(task, "suggest_tasks", body).await);
        }
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let mut query = vec![("limit", "2")];
            query.extend(cursor.as_deref().map(|cursor| ("cursor", cursor)));
            let feed = w.feed(&w.ann, &query).await.unwrap().0;
            assert_eq!(feed["totalCount"], 5);
            seen.extend(titles_in(&feed));
            cursor = feed["nextCursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, ["1", "2", "3", "4", "5"]);

        // By when to decide, and until when it is put off.
        let store = &w.state.store;
        let source = |id: &str| Source {
            kind: SourceKind::Interaction,
            id: id.to_owned(),
        };
        let by = SourceWriter {
            user: Some(board_user_id(&w.ann)),
            ..SourceWriter::default()
        };
        for (id, when) in [(&ids[4], "today"), (&ids[2], "whenever")] {
            let patch = TriagePatch {
                decide_by: Some(Some(when.to_owned())),
                snoozed_until: None,
            };
            let source = source(id);
            let done = store.change_decision_triage(w.company, &source, &patch, &by);
            done.await.unwrap();
        }
        let patch = TriagePatch {
            decide_by: None,
            snoozed_until: Some(Some(fmt_time(now() + Duration::days(1)))),
        };
        let (first, second) = (source(&ids[0]), source(&ids[1]));
        let done = store.change_decision_triage(w.company, &first, &patch, &by);
        done.await.unwrap();
        let done = store.shelve_source(w.company, &second, Shelf::Archive, &by);
        done.await.unwrap();
        let sorted = w.feed(&w.ann, &[("sort", "decide")]).await.unwrap();
        assert_eq!(titles_in(&sorted), ["5", "3", "4"]);
        assert_eq!(sorted["items"][0]["decideByAttribution"]["type"], "user");
        let shelf = w.feed(&w.ann, &[("archived", "true")]).await.unwrap();
        assert_eq!(titles_in(&shelf), ["2"]);
        let (since, until) = (ago(6), fmt_time(now() - Duration::hours(84)));
        let some = [
            ("activitySince", since.as_str()),
            ("activityUntil", until.as_str()),
        ];
        assert_eq!(titles_in(&w.feed(&w.ann, &some).await.unwrap()), ["4", "5"]);

        for bad in [
            &[("limit", "0")][..],
            &[("limit", "101")],
            &[("limit", "many")],
            &[("cursor", "x")],
            &[("view", "other")],
            &[("sort", "title")],
            &[("queue", " ")],
            &[("activitySince", "today")],
            &[
                ("activitySince", until.as_str()),
                ("activityUntil", since.as_str()),
            ],
            &[("all", "true"), ("limit", "1")],
        ] {
            assert_eq!(status_of(w.feed(&w.ann, bad).await), 400, "{bad:?}");
        }
    }

    #[tokio::test]
    async fn queues_fill_themselves() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let plan = json!({ "target": { "type": "issue_document", "key": "plan" } });
        let ask = |title: &str, payload: Value| json!({ "title": title, "payload": payload });
        w.question(task, "request_confirmation", ask("Plan", plan))
            .await;
        w.question(task, "ask_user_questions", ask("Which", json!({})))
            .await;
        let asked = w.feed(&w.ann, &[("queue", "questions")]).await.unwrap();
        assert_eq!(titles_in(&asked), ["Which"]);
        assert_eq!(
            asked["items"][0]["queues"],
            json!([{ "key": "questions", "title": "Questions" }])
        );
        let plans = w.feed(&w.ann, &[("queue", "plans")]).await.unwrap();
        assert_eq!(titles_in(&plans), ["Plan approval - Open"]);
        assert_eq!(plans["items"][0]["detail"]["kind"], "plan_approval");
        assert!(titles_in(&w.feed(&w.ann, &[("queue", "prs")]).await.unwrap()).is_empty());

        // Somebody turned one off.
        w.run("UPDATE decision_queues SET seed_rules_enabled = 0", &[])
            .await;
        w.run("DELETE FROM decision_queue_items", &[]).await;
        let asked = w.feed(&w.ann, &[("queue", "questions")]).await.unwrap();
        assert!(titles_in(&asked).is_empty());
    }

    #[tokio::test]
    async fn the_feed_is_for_people_of_the_company() {
        let w = World::new().await;
        let other = w.state.store.create_company("Other", "OTH").await.unwrap();
        let agent = |company_id| Actor::Agent {
            agent_id: w.writer,
            company_id,
            responsible_user_id: board_user_id(&w.ann),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(status_of(w.feed(&agent(w.company), &[]).await), 403);
        assert_eq!(status_of(w.feed(&agent(other.id), &[]).await), 404);
        assert_eq!(status_of(w.feed(&Actor::None, &[]).await), 401);
    }

    impl World {
        async fn told(&self, by: &Actor, query: Value) -> Answer {
            let query = serde_json::from_value(query).unwrap();
            let cid = Path(self.company.to_string());
            read_history(State(self.state.clone()), by.clone(), cid, Ok(Query(query))).await
        }

        async fn past(&self, by: &Actor, query: Value) -> Vec<String> {
            let page = self.told(by, query).await.unwrap();
            let items = page["items"].as_array().unwrap().iter();
            items
                .map(|item| item["title"].as_str().unwrap().to_owned())
                .collect()
        }

        /// End a question at a time.
        async fn settle(&self, id: &str, (status, outcome): (&str, &str), by: &Actor, at: &str) {
            let result = json!({ "outcome": outcome, "reason": "So" }).to_string();
            self.run(
                "UPDATE issue_thread_interactions SET status = ?, result = ?, \
                 resolved_by_user_id = ?, resolved_at = ? WHERE id = ?",
                &[status, &result, &board_user_id(by), at, id],
            )
            .await;
        }
    }

    #[tokio::test]
    async fn what_was_settled_is_found_again() {
        let w = World::new().await;
        let ben = board_user_id(&w.ben);
        let task = w.task("Open", "todo", &w.ann, false).await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        let ask = |title: &str, person: Option<&str>| json!({ "title": title, "for": person, "payload": {} });
        let kind = "suggest_tasks";
        let first = w.question(task, kind, ask("First", None)).await;
        let second = w.question(task, kind, ask("Second", Some(&ben))).await;
        let private = w.question(own, kind, ask("Private", None)).await;
        w.question(task, kind, ask("Not yet", None)).await;
        w.settle(&first, ("accepted", "accepted"), &w.ann, &ago(3))
            .await;
        w.settle(&second, ("cancelled", "withdrawn"), &w.ben, &ago(2))
            .await;
        w.settle(&private, ("rejected", "rejected"), &w.ann, &ago(1))
            .await;
        let approval = w.approval(None).await;
        w.run(
            "UPDATE approvals SET status = 'approved', decided_by_user_id = ?, decided_at = ? \
             WHERE id = ?",
            &[&ben, &ago(4), &approval],
        )
        .await;

        let none = json!({});
        assert_eq!(
            w.past(&w.ann, none.clone()).await,
            ["Private", "Second", "First", "Pay"]
        );
        assert_eq!(w.past(&w.ben, none).await, ["Second", "First", "Pay"]);
        let mine = json!({ "scope": "mine" });
        assert_eq!(w.past(&w.ann, mine.clone()).await, ["Private", "First"]);
        assert_eq!(w.past(&w.ben, mine).await, ["Second", "Pay"]);
        for (query, found) in [
            (json!({ "outcome": "accepted" }), vec!["First", "Pay"]),
            (json!({ "outcome": "withdrawn" }), vec!["Second"]),
            (json!({ "outcome": "answered" }), vec![]),
            (json!({ "search": "SEC" }), vec!["Second"]),
            (json!({ "search": "%" }), vec![]),
            (json!({ "search": "pay" }), vec!["Pay"]),
            (
                json!({ "sort": "oldest" }),
                vec!["Pay", "First", "Second", "Private"],
            ),
            (
                json!({ "projectId": w.project }),
                vec!["Private", "Second", "First"],
            ),
            (json!({ "agentId": w.writer }), vec![]),
        ] {
            assert_eq!(w.past(&w.ann, query.clone()).await, found, "{query}");
        }

        let since = fmt_time(now() - Duration::hours(36));
        assert_eq!(w.past(&w.ann, json!({ "since": since })).await, ["Private"]);

        // Page by page, over the kinds.
        for sort in ["newest", "oldest"] {
            let mut seen = Vec::new();
            let mut query = json!({ "limit": 1, "sort": sort });
            loop {
                let page = w.told(&w.ann, query.clone()).await.unwrap().0;
                seen.push(page["items"][0]["title"].as_str().unwrap().to_owned());
                if page["nextCursor"].is_null() {
                    break;
                }
                query["cursor"] = page["nextCursor"].clone();
            }
            assert_eq!(seen, w.past(&w.ann, json!({ "sort": sort })).await);
        }
        let page = w.told(&w.ann, json!({ "outcome": "withdrawn" })).await;
        let item = page.unwrap()["items"][0].clone();
        assert_eq!(item["label"], "Withdrawn by user");
        assert_eq!(item["reason"], "So");
        assert_eq!(item["issueTitle"], "Open");
    }

    #[tokio::test]
    async fn putting_off_an_answered_question_is_no_answer() {
        let w = World::new().await;
        let ann = board_user_id(&w.ann);
        let task = w.task("Open", "todo", &w.ann, false).await;
        let ask = json!({ "title": "For ann", "for": ann, "payload": {} });
        let id = w.question(task, "ask_user_questions", ask).await;
        w.settle(&id, ("answered", "answered"), &w.ann, &ago(1))
            .await;
        let (state, path) = (State(w.state.clone()), Path((task.to_string(), id)));
        let _ = crate::routes_mcp4::dismiss_interaction(state, w.ben.clone(), path)
            .await
            .unwrap();
        let feed = w.view(&w.ann, "mine").await;
        assert_eq!(feed["receipts"], json!([]));
        let for_me = json!({ "handledForMe": true });
        assert!(w.past(&w.ann, for_me).await.is_empty());
    }

    #[tokio::test]
    async fn an_answer_that_comes_after_the_question_was_given_away() {
        let w = World::new().await;
        let (ann, ben) = (board_user_id(&w.ann), board_user_id(&w.ben));
        let task = w.task("Open", "todo", &w.ann, false).await;
        let ask = json!({ "title": "For ben", "for": ben, "payload": {} });
        let id: Uuid = w
            .question(task, "suggest_tasks", ask)
            .await
            .parse()
            .unwrap();
        let store = &w.state.store;
        for (person, status, is_saved) in [(&ann, "accepted", false), (&ann, "cancelled", true)] {
            let person = Some(person.clone());
            let saved = store
                .claim_interaction_resolution(
                    w.company,
                    task,
                    id,
                    status,
                    "{}",
                    None,
                    None,
                    person,
                    &ago(0),
                )
                .await
                .unwrap();
            assert_eq!(saved.is_some(), is_saved, "{status}");
        }
    }

    #[tokio::test]
    async fn history_says_whom_something_was_for() {
        let w = World::new().await;
        let ann = board_user_id(&w.ann);
        let task = w.task("Open", "todo", &w.ann, false).await;
        let ask = json!({ "title": "For ann", "payload": {} });
        let id = w.question(task, "suggest_tasks", ask).await;
        let path = Path((task.to_string(), id));
        let body = Json(json!({}));
        let _ = crate::routes_mcp4::withdraw_interaction(
            State(w.state.clone()),
            w.ben.clone(),
            path,
            body,
        )
        .await
        .unwrap();
        let for_me = json!({ "handledForMe": true });
        let page = w.told(&w.ann, for_me.clone()).await.unwrap();
        assert_eq!(page["items"][0]["handledForUserId"], json!(ann));
        assert_eq!(page["items"][0]["action"]["outcome"], "withdrawn");
        assert!(w.past(&w.ben, for_me).await.is_empty());
        for wrong in [
            json!({ "limit": 0 }),
            json!({ "limit": 101 }),
            json!({ "cursor": "x" }),
            json!({ "since": "yesterday" }),
            json!({ "since": "9999-12-31T23:59:59-01:00" }),
            json!({ "outcome": "x".repeat(41) }),
        ] {
            assert_eq!(
                status_of(w.told(&w.ann, wrong.clone()).await),
                400,
                "{wrong}"
            );
        }
    }
}
