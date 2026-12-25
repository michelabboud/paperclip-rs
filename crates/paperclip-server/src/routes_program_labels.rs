//! Labels with values of a task, which programs change (P57; TS
//! `PATCH /issues/:id/kv-labels`, `mutateIssueKvLabels`). What programs say on
//! tasks is tested here too.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::patch;
use axum::{Json, Router};
use paperclip_db::board_events::{LabelChange, LabelsDone, event_cursor};
use paperclip_domain::redaction::redact_value;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_issues::{IssueWriteGate, issue_write_gate, program_task};
use crate::routes_privacy::note_change;
use crate::routes_program_posts::{event_actor, wrong};
use crate::services::agent_files::to_the_end;
use crate::services::authorization::DecideAction;
use crate::services::program_labels::{self, MOST_LABELS};
use crate::services::programs::Caller;
use crate::services::task_giving;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/issues/{id}/kv-labels", patch(change))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChangeBody {
    #[serde(default)]
    set: BTreeMap<String, String>,
    #[serde(default)]
    unset: Vec<String>,
    /// How labels have to be now, where null is that there is none.
    #[serde(default, rename = "if")]
    only_if: BTreeMap<String, Option<String>>,
}

async fn change(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (issue, program) = program_task(&state, &caller, &id, "label").await?;
    let ChangeBody {
        set,
        unset,
        only_if,
    } = parsed(body)?;
    program_labels::checked(&set)?;
    let names = unset.iter().map(|name| (name.clone(), "-".to_owned()));
    program_labels::checked(&names.collect())?;
    let actor = &caller.actor;
    match issue_write_gate(&state, actor, &issue, DecideAction::IssueMutate).await? {
        IssueWriteGate::Allowed => {}
        IssueWriteGate::ReadDenied => return Err(ApiError::resource_not_found()),
        IssueWriteGate::WriteDenied(why) => return Err(ApiError::forbidden(why)),
    }
    task_giving::may_change(&state, actor, &issue).await?;
    let change = LabelChange {
        set,
        unset,
        only_if,
        most: MOST_LABELS,
    };
    let by = event_actor(&caller, &program);
    to_the_end(async move {
        let (company, store) = (issue.company_id, &state.store);
        let done = store.change_labels(company, issue.id, &by, &change).await?;
        let (labels, seq) = match done {
            LabelsDone::Changed { before, now, seq } => {
                state.log_bell.ring(company);
                let details = json!({ "previous": before, "current": now });
                let details = redact_value(&details);
                let on = ("issue", issue.id);
                let action = "issue.kv_labels_updated";
                note_change(&state, &caller.actor, company, action, on, &details).await;
                (now, seq)
            }
            LabelsDone::Same(now) => (now, store.last_event(company).await?),
            LabelsDone::Conflict { names, now } => {
                return Err(ApiError::detailed(
                    StatusCode::CONFLICT,
                    "Labels are not as they were expected to be",
                    "label_conflict",
                    json!({ "conflictingKeys": names, "currentLabels": now }),
                ));
            }
            LabelsDone::TooMany => {
                return Err(wrong(&format!(
                    "A task can have at most {MOST_LABELS} labels with values"
                )));
            }
        };
        Ok(Json(json!({
            "id": issue.id,
            "kvLabels": labels,
            "cursor": event_cursor(seq),
        })))
    })
    .await
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::{World, id_in};

    /// A company with a key of Ann, and a post of hers in a channel.
    struct Place {
        w: World,
        ann: String,
        post: Value,
    }

    impl Place {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let at = format!("/api/companies/{}/channels/posts", w.company);
            let post = json!({
                "channel": "team/a", "title": "One", "labels": { "env": "prod", "x": "1" },
                "tagLabels": ["big"],
            });
            let filed = asks(&w, Some(&ann), ("POST", &at), post).await;
            assert_eq!(filed.0, 201, "{}", filed.1);
            let post = filed.1;
            Self { w, ann, post }
        }

        async fn labels(&self, key: &str, body: Value) -> (u16, Value) {
            let at = format!(
                "/api/issues/{}/kv-labels",
                self.post["identifier"].as_str().unwrap()
            );
            asks(&self.w, Some(key), ("PATCH", &at), body).await
        }

        async fn says(&self, key: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/issues/{}/comments", id_in(&self.post["id"]));
            asks(&self.w, Some(key), ("POST", &at), body).await
        }

        /// The first entry of the log after this one.
        async fn after(&self, seq: i64) -> Value {
            let at = format!(
                "/api/companies/{}/events/wait?timeoutMs=0&after=evt_{seq}",
                self.w.company
            );
            asks(&self.w, Some(&self.ann), ("GET", &at), json!({}))
                .await
                .1
        }
    }

    #[tokio::test]
    async fn labels_are_changed_only_from_what_was_expected() {
        let p = Place::new().await;
        let ann = p.ann.as_str();
        let change = json!({
            "set": { "env": "test", "new": "1" }, "unset": ["x", "none"],
            "if": { "env": "prod", "new": null },
        });
        let (status, told) = p.labels(ann, change.clone()).await;
        assert_eq!(status, 200, "{told}");
        assert_eq!(told["kvLabels"], json!({ "env": "test", "new": "1" }));
        assert_eq!(told["cursor"], "evt_2");
        let entry = p.after(1).await;
        assert_eq!(entry["type"], "labels.changed");
        assert_eq!(entry["channel"], "team/a");
        assert_eq!(
            entry["payload"],
            json!({
                "previous": { "env": "prod", "x": "1" },
                "current": { "env": "test", "new": "1" },
                "tagLabels": ["big"],
            })
        );
        // Now they are not so any more.
        let (status, told) = p.labels(ann, change).await;
        assert_eq!((status, &told["code"]), (409, &json!("label_conflict")));
        assert_eq!(told["details"]["conflictingKeys"], json!(["env", "new"]));
        let same = p.labels(ann, json!({ "set": { "env": "test" } })).await;
        assert_eq!((same.0, &same.1["cursor"]), (200, &json!("evt_2")));

        for (wrong, status) in [
            (json!({ "set": { "paperclip.x": "1" } }), 400),
            (json!({ "unset": ["paperclip.x"] }), 400),
            (json!({ "set": { "A": "1" } }), 400),
            (json!({ "sets": {} }), 422),
        ] {
            assert_eq!(p.labels(ann, wrong.clone()).await.0, status, "{wrong}");
        }
        let many: BTreeMap<String, String> = (0..63)
            .map(|at| (format!("l{at}"), "1".to_owned()))
            .collect();
        assert_eq!(p.labels(ann, json!({ "set": many })).await.0, 400);

        let scopes = json!({ "actions": ["label"], "channels": ["team/*"] });
        let limited = p.w.limited_key(Some(scopes), None).await;
        let set = json!({ "set": { "by": "key" } });
        assert_eq!(p.labels(&limited, set.clone()).await.0, 200);
        for scopes in [
            json!({ "actions": ["post"] }),
            json!({ "actions": ["label"], "channels": ["ops"] }),
        ] {
            let other = p.w.limited_key(Some(scopes), None).await;
            assert_eq!(p.labels(&other, set.clone()).await.0, 403);
        }
        p.w.run(
            "UPDATE company_memberships SET membership_role = 'viewer'",
            &[],
        )
        .await;
        assert_eq!(p.labels(ann, set).await.0, 403);
    }

    #[tokio::test]
    async fn a_program_answers_where_nothing_came_since() {
        let p = Place::new().await;
        let sql = "UPDATE companies SET agent_identity_policy = 'delegated_profiles'";
        p.w.run(sql, &[]).await;
        let scopes = json!({ "actions": ["post"], "channels": ["team/*"] });
        let key = p.w.limited_key(Some(scopes), Some("bot")).await;
        let first = json!({
            "text": "On it", "labels": { "state": "busy" }, "after": "none",
            "idempotencyKey": "k", "internal": true,
        });
        let (status, told) = p.says(&key, first.clone()).await;
        assert_eq!(status, 201, "{told}");
        assert_eq!(
            (&told["body"], &told["cursor"]),
            (&json!("On it"), &json!("evt_2"))
        );
        assert_eq!(told["actorProfile"], "bot");
        assert_eq!(told["kvLabels"], json!({ "state": "busy" }));
        assert_eq!(told["internal"], true);
        let entry = p.after(1).await;
        assert_eq!(entry["type"], "comment.posted");
        assert_eq!(entry["actor"]["profile"], "bot");
        let payload = &entry["payload"];
        assert_eq!(
            (&payload["body"], &payload["commentId"]),
            (&json!("On it"), &told["id"])
        );
        assert_eq!(payload["labels"], json!({ "state": "busy" }));
        assert_eq!(payload["kvLabels"], json!({ "env": "prod", "x": "1" }));
        assert_eq!(payload["tagLabels"], json!(["big"]));

        // Twice is once.
        let again = p.says(&key, first).await;
        assert_eq!((again.0, &again.1["id"]), (200, &told["id"]));
        // Ann did not see that.
        let late = json!({ "body": "Mine", "after": "none" });
        let (status, refused) = p.says(&p.ann, late).await;
        assert_eq!(
            (status, &refused["code"]),
            (409, &json!("stale_reply_cursor"))
        );
        assert_eq!(refused["details"]["latestCommentId"], told["id"]);
        let seen = json!({ "body": "Mine", "after": told["id"] });
        assert_eq!(p.says(&p.ann, seen).await.0, 201);
        // What people say there as always is told as well.
        assert_eq!(p.says(&p.ann, json!({ "body": "By hand" })).await.0, 201);
        assert_eq!(p.after(3).await["payload"]["body"], "By hand");

        for (wrong, status) in [
            (json!({ "text": " " }), 422),
            (json!({ "text": "x", "after": "x" }), 400),
            (json!({ "text": "x", "labels": { "A": "1" } }), 400),
            (json!({ "text": "x", "blocks": [{}] }), 422),
            (json!({ "text": "x", "reopen": true }), 403),
        ] {
            assert_eq!(p.says(&key, wrong.clone()).await.0, status, "{wrong}");
        }
        let plain = p.w.task("Not in a channel", "todo", &p.w.ann, false).await;
        let at = format!("/api/issues/{plain}/comments");
        let said = json!({ "body": "x" });
        assert_eq!(
            asks(&p.w, Some(&key), ("POST", &at), said.clone()).await.0,
            403
        );
        // Elsewhere only programs are told of.
        assert_eq!(asks(&p.w, Some(&p.ann), ("POST", &at), said).await.0, 201);
        assert_eq!(p.after(4).await, Value::Null);
        let said = json!({ "text": "By a program" });
        assert_eq!(asks(&p.w, Some(&p.ann), ("POST", &at), said).await.0, 201);
        let entry = p.after(4).await;
        assert_eq!(
            (&entry["seq"], &entry["channel"]),
            (&json!(5), &Value::Null)
        );
    }

    #[tokio::test]
    async fn what_is_taken_back_is_not_in_the_log() {
        let p = Place::new().await;
        let said = p.says(&p.ann, json!({ "body": "Oh no" })).await.1;
        assert_eq!(p.after(1).await["payload"]["body"], "Oh no");
        let store = &p.w.state.store;
        let ann = crate::routes_issues::board_user_id(&p.w.ann);
        let comment: Uuid = id_in(&said["id"]);
        store
            .soft_delete_comment(comment, None, Some(&ann))
            .await
            .unwrap();
        assert_eq!(p.after(1).await["payload"]["body"], "");
    }
}
