//! What comes with a new task: its plan, that it is made only once, and its
//! title (P111; TS `issueService.create`, `services/task-title-secrets.ts`).
//! Plan: `docs/plans/parity/p111-new-tasks.md`.

use paperclip_db::new_tasks::NewPlan;
use paperclip_domain::redaction::redact_text;
use uuid::Uuid;

use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::attention_rules::plain_text;
use crate::services::run_secrets;

/// How much of what was asked is the title at first.
const PROVISIONAL: usize = 120;
const LONGEST_PLAN: usize = 200_000;
const LONGEST_KEY: usize = 255;

/// A title as others may see it: without the secrets of the run that gives it,
/// and what looks like one.
pub(crate) fn safe_title(actor: &Actor, title: &str) -> String {
    let title = title.trim();
    let hidden = actor.run_id().and_then(|run| run_secrets::hide(run, title));
    hidden.unwrap_or_else(|| redact_text(title))
}

/// What the pictures in a text are said to show, and whether there are any.
fn pictures(text: &str) -> (String, bool) {
    let mut shown = Vec::new();
    let mut is_any = false;
    for part in text.split("![").skip(1) {
        if let Some((name, _)) = part.split_once("](") {
            is_any = true;
            shown.push(name.trim());
        }
    }
    shown.retain(|name| !name.is_empty());
    (shown.join(" "), is_any)
}

/// The beginning of what was asked, as a title until there is a better one.
fn provisional(description: &str) -> String {
    let mut title = plain_text(description);
    if title.is_empty() {
        title = match pictures(description) {
            (names, true) if names.is_empty() => "Image".to_owned(),
            (names, true) => names,
            _ => description.split_whitespace().collect::<Vec<_>>().join(" "),
        };
    }
    let title: String = title.chars().take(PROVISIONAL).collect();
    title.trim_end().to_owned()
}

/// The title of a new task, and whether it still needs one of its own.
pub(crate) fn title_of(
    actor: &Actor,
    title: Option<&str>,
    description: Option<&str>,
) -> Result<(String, bool), ApiError> {
    let given = title.map(str::trim).filter(|title| !title.is_empty());
    let (title, needs_title) = match given {
        Some(title) => (title.to_owned(), false),
        None => (provisional(description.unwrap_or_default()), true),
    };
    if title.is_empty() {
        return Err(ApiError::validation("Provide a title or task description"));
    }
    Ok((safe_title(actor, &title), needs_title))
}

/// The plan that a task is to begin with.
pub(crate) fn plan_of(said: Option<String>) -> Result<Option<NewPlan>, ApiError> {
    let Some(text) = said else {
        return Ok(None);
    };
    if !(1..=LONGEST_PLAN).contains(&text.chars().count()) {
        return Err(ApiError::validation(format!(
            "initialPlan must have 1 to {LONGEST_PLAN} characters"
        )));
    }
    let is_blank = text.trim().is_empty();
    let document = Uuid::now_v7();
    Ok((!is_blank).then_some(NewPlan { document, text }))
}

/// A key with which something is asked for only once.
pub(crate) fn key_of(said: Option<&str>, longest: usize) -> Result<Option<String>, ApiError> {
    let Some(key) = said.map(str::trim) else {
        return Ok(None);
    };
    if !(1..=longest).contains(&key.chars().count()) {
        return Err(ApiError::validation(format!(
            "idempotencyKey must have 1 to {longest} characters"
        )));
    }
    Ok(Some(key.to_owned()))
}

/// The same for a new task.
pub(crate) fn creation_key(said: Option<&str>) -> Result<Option<String>, ApiError> {
    key_of(said, LONGEST_KEY)
}

#[cfg(test)]
mod tests {
    use axum::Json;
    use axum::extract::{Path, State};
    use serde_json::{Value, json};

    use super::*;
    use crate::routes_issues::{create_child_issue, create_issue, put_issue_title};
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    impl World {
        async fn asks_for(&self, by: &Actor, body: Value) -> Result<(u16, Value), ApiError> {
            let company = Path(self.company.to_string());
            let body = Json(serde_json::from_value(body).unwrap());
            let told = create_issue(State(self.state.clone()), by.clone(), company, body).await?;
            let status = told.status().as_u16();
            let told = axum::body::to_bytes(told.into_body(), usize::MAX).await;
            Ok((status, serde_json::from_slice(&told.unwrap()).unwrap()))
        }

        async fn titles_it(&self, by: &Actor, task: Uuid, body: Value) -> Result<Value, ApiError> {
            let body = Json(serde_json::from_value(body).unwrap());
            let task = Path(task.to_string());
            let told = put_issue_title(State(self.state.clone()), by.clone(), task, body).await?;
            let told = axum::body::to_bytes(told.into_body(), usize::MAX).await;
            Ok(serde_json::from_slice(&told.unwrap()).unwrap())
        }
    }

    #[test]
    fn a_title_begins_as_what_was_asked() {
        for (asked, title) in [
            ("# Paint\n\nthe **house** [red](x)", "Paint the house red"),
            ("![A cat](a.png)", "A cat"),
            ("![](a.png)", "Image"),
            ("```\nmake\n```", "``` make ```"),
        ] {
            assert_eq!(provisional(asked), title);
        }
        assert_eq!(provisional(&"é ".repeat(100)).chars().count(), 119);
        assert!(title_of(&Actor::None, Some(" "), Some("\n")).is_err());
        let told = title_of(&Actor::None, Some("Use ghp_abcdefghijkl1234"), None);
        assert!(!told.unwrap().0.contains("ghp_"));
    }

    #[tokio::test]
    async fn a_task_begins_with_its_plan() {
        let w = World::new().await;
        let new = json!({ "title": "One", "initialPlan": "First this, then that." });
        let task = w.files_task(&w.ann, new).await;
        let plan = w.state.store.get_issue_document_by_key(task, "plan").await;
        let plan = plan.unwrap().unwrap();
        assert_eq!(plan["body"], "First this, then that.");
        for (said, is_right) in [(json!(""), false), (json!(" "), true), (json!(null), true)] {
            let new = json!({ "title": "Two", "initialPlan": said, "allowDuplicate": true });
            assert_eq!(w.asks_for(&w.ann, new).await.is_ok(), is_right);
        }
    }

    #[tokio::test]
    async fn a_task_that_is_asked_for_again_is_made_once() {
        let w = World::new().await;
        let new = json!({ "title": "One", "idempotencyKey": "k", "initialPlan": "Go" });
        let (status, first) = w.asks_for(&w.ann, new.clone()).await.unwrap();
        assert_eq!((status, &first["deduplicated"]), (201, &Value::Null));
        // Whatever else is said with it.
        let other = json!({ "title": "Two", "idempotencyKey": "k", "allowDuplicate": true });
        let (status, again) = w.asks_for(&w.ann, other).await.unwrap();
        assert_eq!((status, &again["id"]), (200, &first["id"]));
        assert_eq!(again["deduplicationReason"], "idempotency_key");

        let same = |title: &str| json!({ "title": title });
        let (_, again) = w.asks_for(&w.ann, same("  oNE ")).await.unwrap();
        assert_eq!(again["id"], first["id"]);
        assert_eq!(again["deduplicationReason"], "recent_open_title");
        let below = json!({ "title": "One", "parentId": first["id"] });
        let (status, _) = w.asks_for(&w.ann, below).await.unwrap();
        assert_eq!(status, 201, "it is not beside the other");
        let task = id_in(&first["id"]);
        w.alters(&w.ann, task, json!({ "status": "done" })).await;
        let (status, _) = w.asks_for(&w.ann, same("One")).await.unwrap();
        assert_eq!(status, 201);
    }

    #[tokio::test]
    async fn a_key_is_forgotten_after_a_week() {
        let w = World::new().await;
        let new = json!({ "title": "One", "idempotencyKey": "k", "allowDuplicate": true });
        let (_, first) = w.asks_for(&w.ann, new.clone()).await.unwrap();
        let old = paperclip_db::fmt_time(paperclip_domain::now() - time::Duration::days(8));
        w.run("UPDATE task_creation_keys SET created_at = ?", &[&old])
            .await;
        let (status, second) = w.asks_for(&w.ann, new.clone()).await.unwrap();
        assert_eq!(status, 201);
        assert_ne!(second["id"], first["id"]);
        let (_, again) = w.asks_for(&w.ann, new).await.unwrap();
        assert_eq!(again["id"], second["id"]);
    }

    #[tokio::test]
    async fn a_task_waits_also_for_a_part_that_was_there() {
        let w = World::new().await;
        let whole = w.files_task(&w.ann, json!({ "title": "Whole" })).await;
        let part = json!({ "title": "Part", "parentId": whole });
        let part = w.files_task(&w.ann, part).await;
        let asked = json!({ "title": "part", "blockParentUntilDone": true });
        for _ in 0..2 {
            let body = Json(serde_json::from_value(asked.clone()).unwrap());
            let at = Path(whole.to_string());
            let told = create_child_issue(State(w.state.clone()), w.ann.clone(), at, body).await;
            assert_eq!(told.unwrap().status(), 200);
            let waits = w.state.store.blockers_of(w.company, whole).await.unwrap();
            assert_eq!(waits, [part]);
        }
    }

    #[tokio::test]
    async fn nobody_hears_of_a_private_task_by_its_key_or_title() {
        let w = World::new().await;
        let new = json!({ "title": "One", "idempotencyKey": "k", "visibility": "private" });
        let (_, first) = w.asks_for(&w.ann, new.clone()).await.unwrap();
        assert_eq!(status_of(w.asks_for(&w.ben, new).await), 409);
        let (status, other) = w.asks_for(&w.ben, json!({ "title": "One" })).await.unwrap();
        assert_eq!(status, 201);
        assert_ne!(other["id"], first["id"]);
    }

    #[tokio::test]
    async fn a_provisional_title_is_replaced_once() {
        let w = World::new().await;
        let new = json!({ "description": "Paint the **house**", "assigneeAgentId": w.writer });
        let (_, made) = w.asks_for(&w.ann, new).await.unwrap();
        assert_eq!(made["title"], "Paint the house");
        assert_eq!(made["titleNeedsGeneration"], true);
        let task = id_in(&made["id"]);
        let give = |title: &str, key: &str| json!({ "title": title, "onlyIfProvisional": true, "idempotencyKey": key });
        // Only from its work.
        let idle = w.agent_in(None);
        let told = w.titles_it(&idle, task, json!({ "title": "X" })).await;
        assert_eq!(status_of(told), 403);
        let by = w.works_for_ann(task).await;
        let told = w
            .titles_it(&by, task, give("Red house", "a"))
            .await
            .unwrap();
        let done = json!({
            "id": task, "title": "Red house", "titleNeedsGeneration": false, "changed": true,
        });
        assert_eq!(told, done);
        w.titles_it(&w.ann, task, json!({ "title": "Blue house" }))
            .await
            .unwrap();
        // It hears what it heard before, and does not change it back.
        let told = w.titles_it(&by, task, give("Red house", "a")).await;
        assert_eq!(told.unwrap(), done);
        let told = w.titles_it(&by, task, give("Green house", "a")).await;
        assert_eq!(status_of(told), 409);
        let told = w.titles_it(&by, task, give("Green house", "b")).await;
        let told = told.unwrap();
        assert_eq!(told["title"], "Blue house");
        assert_eq!(told["changed"], false);
        let long = json!({ "title": "x".repeat(241) });
        assert_eq!(status_of(w.titles_it(&w.ann, task, long).await), 422);
        let keyed = give("Y", "c");
        assert_eq!(status_of(w.titles_it(&w.ann, task, keyed).await), 400);
    }

    #[tokio::test]
    async fn a_title_that_somebody_sets_with_other_things_is_theirs() {
        let w = World::new().await;
        let new = json!({ "description": "Paint" });
        let (_, made) = w.asks_for(&w.ann, new).await.unwrap();
        let task = id_in(&made["id"]);
        let needs = async || {
            let data = w.state.store.data_of_tasks(&[task]).await.unwrap();
            data[&task]["titleNeedsGeneration"].clone()
        };
        w.alters(&w.ann, task, json!({ "priority": "high" })).await;
        assert_eq!(needs().await, true);
        w.alters(&w.ann, task, json!({ "title": "Paint" })).await;
        assert_eq!(needs().await, false);
    }
}
