//! Tasks as programs list and read them (P64; TS `GET /companies/:id/issues`
//! and `GET /issues/:id` in `routes/headless-channels-schemas.ts`). These are
//! the addresses of the board, which answers programs in their own way.

use std::collections::BTreeSet;

use paperclip_db::board_events::event_cursor;
use paperclip_db::channel_posts::{Reply, ThreadQuery};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::error::ApiError;
use crate::routes_issues::{program_task, shows_quarantined};
use crate::routes_mcp4::read_issue_interactions;
use crate::routes_program_channels::{channel_path, project_meant};
use crate::routes_program_posts::{
    MOST_THREADS, USUAL_THREADS, after_what, asked, channels_meant, labels_in, listed, reply_view,
    statuses_in, views,
};
use crate::routes_task_questions::shown;
use crate::services::authorization::require_read_scope;
use crate::services::programs::{Caller, agent_named};
use crate::services::trust_preset::LOW_TRUST_QUARANTINED_BODY;

type Pairs = [(String, String)];

fn is_yes(text: &str) -> bool {
    matches!(text, "1" | "true")
}

/// Whether this list is asked for as programs do.
pub(crate) fn is_for_a_program(caller: &Caller, query: &Pairs) -> bool {
    caller.is_limited()
        || query.iter().any(|(name, value)| match name.as_str() {
            "headless" => is_yes(value),
            "ready" | "after" | "assignee" | "project" => true,
            "label" => value.contains('='),
            _ => false,
        })
}

/// The tasks of a company that a program may read, the newest first.
pub(crate) async fn list(
    state: &AppState,
    caller: &Caller,
    company: Uuid,
    query: Vec<(String, String)>,
) -> Result<Value, ApiError> {
    let program = caller.known(state, company, Some("read")).await?;
    let query = asked(query);
    let one = |name: &str| {
        let said = query.get(name).and_then(|all| all.first());
        said.map(|text| text.trim()).filter(|text| !text.is_empty())
    };
    let scope = require_read_scope(&caller.actor)?;
    let store = &state.store;
    let channels = match one("channel") {
        Some(said) => {
            let at = channel_path(said)?;
            Some(channels_meant(state, caller, &program, company, &at).await?)
        }
        // Not those that are in no channel.
        None if !program.is_everywhere() => {
            let mut all = store.channels(company, &scope, None).await?;
            all.retain(|channel| program.may_use(&channel.path));
            Some(all)
        }
        None => None,
    };
    let project = match one("project") {
        Some(name) => Some(project_meant(state, &caller.actor, company, name).await?),
        None => None,
    };
    let (mut agent, mut profile) = (None, None);
    if let Some(name) = one("assignee") {
        let name = name.trim_start_matches('@');
        match agent_named(state, company, name).await? {
            Some(found) => agent = Some(found.id),
            // What a program without an agent made.
            None => profile = Some(name.to_lowercase()),
        }
    }
    let after = match one("after") {
        Some(after) => Some(after_what(state, caller, company, after).await?),
        None => None,
    };
    let statuses = statuses_in(&listed(&query, "status"))?;
    let is_ready = one("ready").is_some_and(is_yes);
    let is_plain = caller.is_limited() || one("headless").is_some_and(is_yes);
    let limit = one("limit").and_then(|limit| limit.parse().ok());
    // Before the list, so that nothing that comes meanwhile is missed.
    let last = store.last_event(company).await?;
    let wanted = ThreadQuery {
        channels: channels.map(|all| all.iter().map(|channel| channel.id).collect()),
        only_tasks: is_plain && statuses.is_empty() && !is_ready,
        statuses,
        labels: labels_in(&listed(&query, "label"))?,
        after,
        project,
        agent,
        profile,
        is_ready,
        limit: limit.unwrap_or(USUAL_THREADS).clamp(1, MOST_THREADS),
    };
    let tasks = store.tasks_for_programs(company, &scope, &wanted).await?;
    let items = views(state, caller, company, &tasks, last).await?;
    Ok(json!({ "items": items, "cursor": event_cursor(last) }))
}

/// A question as somebody may see it who does not see what agents without
/// trust said. `open` are the comments that they see.
fn without_words(mut question: Value, open: &BTreeSet<String>) -> Value {
    let comment = question["sourceCommentId"].as_str();
    if comment.is_none_or(|id| open.contains(id)) {
        return question;
    }
    let hidden = LOW_TRUST_QUARANTINED_BODY;
    question["payload"] = json!({ "prompt": hidden, "questions": [{ "prompt": hidden }] });
    question["title"] = Value::Null;
    question["result"] = Value::Null;
    question
}

/// A task with all that was said and asked on it.
pub(crate) async fn thread(
    state: &AppState,
    caller: &Caller,
    named: &str,
) -> Result<Value, ApiError> {
    let (issue, _) = program_task(state, caller, named, "read").await?;
    let (store, company) = (&state.store, issue.company_id);
    let last = store.last_event(company).await?;
    let task = store.program_task(company, issue.id).await?;
    let replies = store.task_replies(issue.id).await?;
    let questions = read_issue_interactions(state, &issue).await?;
    let sees_all = shows_quarantined(state, &caller.actor, issue.id).await;
    let is_shown = |reply: &Reply| sees_all || !reply.is_quarantined;
    let comments: Vec<Value> = replies
        .iter()
        .map(|reply| reply_view(&task, reply, (last, is_shown(reply))))
        .collect();
    let open: BTreeSet<String> = replies
        .iter()
        .filter(|reply| is_shown(reply))
        .map(|reply| reply.id.to_string())
        .collect();
    let seq = task.seq.unwrap_or(last);
    let interactions: Vec<Value> = questions
        .into_iter()
        .map(|question| {
            let question = if sees_all {
                question
            } else {
                without_words(question, &open)
            };
            shown(&issue, &question, seq)
        })
        .collect();
    let told = views(state, caller, company, std::slice::from_ref(&task), last).await?;
    Ok(json!({
        "kind": "thread",
        "issue": told.into_iter().next(),
        "comments": comments,
        "interactions": interactions,
        "cursor": event_cursor(last),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};

    /// A company with a key of Ann and an agent from outside.
    struct Desk {
        w: World,
        ann: String,
        tool: String,
        agent: Uuid,
    }

    impl Desk {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let told = w.connects(&plain(&w.ann), json!({ "name": "Tool" })).await;
            let told = told.unwrap();
            Self {
                ann,
                tool: told["apiKey"].as_str().unwrap().to_owned(),
                agent: id_in(&told["agentId"]),
                w,
            }
        }

        async fn posts(&self, body: Value) -> Uuid {
            let at = format!("/api/companies/{}/channels/posts", self.w.company);
            let made = asks(&self.w, Some(&self.ann), ("POST", &at), body).await;
            assert_eq!(made.0, 201, "{}", made.1);
            id_in(&made.1["id"])
        }

        async fn lists(&self, key: &str, query: &str) -> (u16, Value) {
            let at = format!("/api/companies/{}/issues?{query}", self.w.company);
            asks(&self.w, Some(key), ("GET", &at), json!({})).await
        }

        async fn titles(&self, key: &str, query: &str) -> Vec<String> {
            let (status, told) = self.lists(key, query).await;
            assert_eq!(status, 200, "{query}: {told}");
            let all = told["items"].as_array().unwrap();
            let title = |one: &Value| one["title"].as_str().unwrap().to_owned();
            all.iter().map(title).collect()
        }

        async fn reads(&self, key: &str, task: Uuid, how: &str) -> (u16, Value) {
            let at = format!("/api/issues/{task}{how}");
            asks(&self.w, Some(key), ("GET", &at), json!({})).await
        }
    }

    #[tokio::test]
    async fn a_program_lists_tasks_by_what_it_asks() {
        let d = Desk::new().await;
        let task = |channel: &str, title: &str, more: Value| {
            let mut new = json!({ "channel": channel, "title": title, "status": "todo" });
            new.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            new
        };
        let first = d.posts(task("team/a", "First", json!({}))).await;
        let labels = json!({ "labels": { "env": "prod" } });
        d.posts(task("team/b", "Second", labels)).await;
        d.posts(task("other", "Given", json!({ "for": "Tool" })))
            .await;
        d.posts(json!({ "channel": "team/a", "title": "News" }))
            .await;
        let board = json!({ "title": "Board", "status": "todo", "blockedByIssueIds": [first] });
        d.w.files_task(&d.w.ann, board).await;

        let agent = format!("assignee={}", d.agent);
        for (query, titles) in [
            ("headless=1", vec!["Board", "Given", "Second", "First"]),
            ("headless=1&status=backlog", vec!["News"]),
            ("headless=1&channel=team/", vec!["Second", "First"]),
            ("headless=1&channel=team/a", vec!["First"]),
            ("headless=1&channel=none", vec![]),
            ("ready=true", vec!["Second", "First"]),
            ("label=env%3Dprod", vec!["Second"]),
            ("assignee=@tool", vec!["Given"]),
            (agent.as_str(), vec!["Given"]),
            ("assignee=nobody", vec![]),
            ("headless=1&limit=1", vec!["Board"]),
            ("after=evt_0&status=todo&channel=other", vec!["Given"]),
        ] {
            assert_eq!(d.titles(&d.ann, query).await, titles, "{query}");
        }
        for (query, status) in [
            ("project=none", 404),
            ("after=x", 400),
            ("headless=1&status=x", 400),
        ] {
            assert_eq!(d.lists(&d.ann, query).await.0, status, "{query}");
        }
        // The board gets its own list as before.
        assert!(d.lists(&d.ann, "status=todo").await.1.is_array());

        d.w.run(
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            &[&first.to_string()],
        )
        .await;
        let ben = d.w.key_of_ben().await;
        assert_eq!(d.titles(&ben, "ready=true").await, ["Second"]);
    }

    #[tokio::test]
    async fn a_limited_key_reads_only_its_channels() {
        let d = Desk::new().await;
        let task = |channel: &str| json!({ "channel": channel, "title": channel });
        let mine = d.posts(task("team/a")).await;
        let other = d.posts(task("other")).await;
        let board = d.w.files_task(&d.w.ann, json!({ "title": "Board" })).await;
        let scopes = json!({ "actions": ["read"], "channels": ["team/*"] });
        let key = d.w.limited_key(Some(scopes), None).await;
        assert_eq!(d.titles(&key, "status=backlog").await, ["team/a"]);
        assert_eq!(d.lists(&key, "channel=other").await.0, 403);
        let read = d.reads(&key, mine, "").await;
        assert_eq!((read.0, &read.1["kind"]), (200, &json!("thread")));
        for task in [other, board] {
            assert_eq!(d.reads(&key, task, "").await.0, 403);
        }
        let scopes = json!({ "actions": ["post"] });
        let key = d.w.limited_key(Some(scopes), None).await;
        assert_eq!(d.lists(&key, "").await.0, 403);
        assert_eq!(d.reads(&key, mine, "").await.0, 403);
    }

    #[tokio::test]
    async fn a_task_is_read_with_all_that_was_said_on_it() {
        let d = Desk::new().await;
        let task = json!({ "channel": "team", "title": "One", "status": "todo" });
        let task = d.posts(task).await;
        for (what, body) in [
            ("comments", json!({ "text": "Hello" })),
            (
                "ask",
                json!({ "question": "Which?", "choices": ["A", "B"] }),
            ),
        ] {
            let at = format!("/api/issues/{task}/{what}");
            let done = asks(&d.w, Some(&d.ann), ("POST", &at), body).await;
            assert!((200..300).contains(&done.0), "{}", done.1);
        }
        let told = d.reads(&d.tool, task, "?view=thread").await;
        assert_eq!(told.0, 200, "{}", told.1);
        assert_eq!(told.1["issue"]["title"], "One");
        let said = told.1["comments"].as_array().unwrap();
        let said: Vec<&str> = said.iter().map(|c| c["body"].as_str().unwrap()).collect();
        assert_eq!(said, ["Hello", "Which?"]);
        assert_eq!(told.1["interactions"][0]["prompt"], "Which?");
        assert_eq!(told.1["interactions"][0]["choices"], json!(["A", "B"]));
        // The board gets the task as before.
        let plain = d.reads(&d.ann, task, "").await.1;
        assert!(plain.get("kind").is_none() && plain["id"].is_string());

        // What an agent without trust said and asked is not for other agents.
        let mark = r#"{"preset":"low_trust_review","disposition":"quarantined"}"#;
        d.w.run(
            "UPDATE issue_comments SET source_trust = ? WHERE body = 'Which?'",
            &[mark],
        )
        .await;
        let told = d.reads(&d.tool, task, "?view=thread").await.1;
        assert!(!told.to_string().contains("Which?"), "{told}");
        assert_eq!(told["interactions"][0].get("choices"), None);
        let told = d.reads(&d.ann, task, "?view=thread").await.1;
        assert_eq!(told["interactions"][0]["prompt"], "Which?");
    }
}
