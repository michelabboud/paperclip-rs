//! A thumb up or down on what an agent wrote (P52; TS
//! `POST /issues/:id/feedback-votes`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use paperclip_db::feedback_votes::{NewVote, VoteTarget, Voted};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_feedback_reads::load_issue_accessible;
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;
use crate::services::agent_files::to_the_end;

const LONGEST_REASON: usize = 1_000;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TargetType {
    IssueComment,
    IssueDocumentRevision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum VoteValue {
    Up,
    Down,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VoteBody {
    target_type: TargetType,
    target_id: Uuid,
    vote: VoteValue,
    reason: Option<String>,
    /// Whether it may be sent to those who make Paperclip. Nothing is.
    allow_sharing: Option<bool>,
}

pub(crate) async fn vote(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<VoteBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    actor.require_board()?;
    let issue = load_issue_accessible(&state, &actor, &id).await?;
    actor.require_company(issue.company_id)?;
    let reason = body.reason.as_deref().map(str::trim);
    if reason.is_some_and(|reason| reason.chars().count() > LONGEST_REASON) {
        return Err(ApiError::validation(format!(
            "reason can have at most {LONGEST_REASON} characters"
        )));
    }
    let reason = reason.filter(|reason| !reason.is_empty() && body.vote == VoteValue::Down);
    let reason = reason.map(str::to_owned);
    to_the_end(async move {
        let (by, target) = (board_user_id(&actor), body.target_id.to_string());
        let new = NewVote {
            about: match body.target_type {
                TargetType::IssueComment => VoteTarget::Comment,
                TargetType::IssueDocumentRevision => VoteTarget::DocumentRevision,
            },
            id: &target,
            is_up: body.vote == VoteValue::Up,
            reason: reason.as_deref(),
            by: &by,
        };
        let Voted::Saved(saved) = state.store.save_feedback_vote(&issue, &new).await? else {
            return Err(ApiError::validation(
                "Feedback voting is only available on what agents wrote",
            ));
        };
        let details = json!({
            "identifier": issue.identifier,
            "targetType": saved["targetType"],
            "targetId": saved["targetId"],
            "vote": saved["vote"],
            "hasReason": reason.is_some(),
            "sharingEnabled": false,
        });
        let entity = ("issue", issue.id);
        let action = "issue.feedback_vote_saved";
        note_change(&state, &actor, issue.company_id, action, entity, &details).await;
        if body.allow_sharing != Some(true) {
            keep_answer(&state, &actor).await;
        }
        Ok((StatusCode::CREATED, Json(saved)))
    })
    .await
}

/// Whoever may decide it for the whole server is not asked again whether to
/// share, once they said no. The vote is saved also when this is not.
async fn keep_answer(state: &AppState, actor: &Actor) {
    let may = matches!(
        actor,
        Actor::Board {
            source,
            instance_admin,
            ..
        } if *instance_admin || *source == BoardSource::LocalImplicit
    );
    if !may {
        return;
    }
    let (store, config) = (&state.store, &state.config);
    let usual = config.general_feedback_default.as_deref();
    let kept = async {
        let now = store.get_instance_general(usual).await?;
        if now["feedbackDataSharingPreference"] != "prompt" {
            return Ok(());
        }
        let mut patch = Map::new();
        patch.insert(
            "feedbackDataSharingPreference".to_owned(),
            json!("not_allowed"),
        );
        let (by, hidden) = (board_user_id(actor), &config.general_hidden_fields);
        let managed = config.cloud_managed;
        store
            .set_instance_general(&by, &patch, managed, hidden, usual)
            .await
            .map(|_| ())
    };
    let kept: Result<(), paperclip_db::StoreError> = kept.await;
    if let Err(err) = kept {
        tracing::warn!(%err, "the answer whether to share votes was not kept");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        async fn votes(&self, by: &Actor, task: Uuid, body: Value) -> Result<Value, ApiError> {
            let body = Json(serde_json::from_value(body).unwrap());
            let (state, at) = (State(self.state.clone()), Path(task.to_string()));
            vote(state, by.clone(), at, body)
                .await
                .map(|(status, Json(saved))| {
                    assert_eq!(status, StatusCode::CREATED);
                    saved
                })
        }

        /// The id of what was said last.
        async fn last_said(&self, task: Uuid) -> Value {
            let said = self.state.store.list_comments(task).await.unwrap();
            said.last().unwrap()["id"].clone()
        }
    }

    #[tokio::test]
    async fn people_vote_on_what_agents_say() {
        let w = World::new().await;
        let given = json!({ "title": "Check", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        let said = json!({ "body": "Done, with token ghp_abcdefghijklmnopqrstuvwxyz0123456789" });
        w.speaks(&agent, task, said).await.unwrap();
        let id = w.last_said(task).await;
        let body = |vote: &str| {
            json!({ "targetType": "issue_comment", "targetId": id, "vote": vote,
                "reason": " Too long. ", "allowSharing": true })
        };
        let up = w.votes(&w.ann, task, body("up")).await.unwrap();
        assert_eq!(up["reason"], Value::Null, "only of a vote against it");
        let down = w.votes(&w.ann, task, body("down")).await.unwrap();
        assert_eq!(down["id"], up["id"]);
        assert_eq!(
            (&down["vote"], &down["reason"]),
            (&json!("down"), &json!("Too long."))
        );
        assert_eq!(down["sharedWithLabs"], false, "nothing is sent");
        let other = w.votes(&w.ben, task, body("up")).await.unwrap();
        assert_ne!(other["id"], up["id"]);

        let sql = "SELECT status || payload_snapshot || target_summary FROM feedback_exports \
                   WHERE feedback_vote_id = ?";
        let kept: String = sqlx::query_scalar(sql)
            .bind(up["id"].as_str().unwrap().to_owned())
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert!(kept.starts_with("local_only"), "{kept}");
        assert!(kept.contains("Done, with token"), "{kept}");
        assert!(!kept.contains("ghp_abc"), "{kept}");
        // Nor what is deleted.
        let comment = id.as_str().unwrap().parse().unwrap();
        let by = Some("someone");
        let deleted = w.state.store.soft_delete_comment(comment, None, by).await;
        deleted.unwrap();
        let kept: String = sqlx::query_scalar(sql)
            .bind(up["id"].as_str().unwrap().to_owned())
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert!(!kept.contains("Done, with token"), "{kept}");

        assert_eq!(status_of(w.votes(&w.viewer(), task, body("up")).await), 403);
        assert_eq!(status_of(w.votes(&agent, task, body("up")).await), 403);
        let elsewhere = w.task("Another", "todo", &w.ann, false).await;
        let wrong = w.votes(&w.ann, elsewhere, body("up")).await;
        assert_eq!(status_of(wrong), 404);
        w.speaks(&w.ann, task, json!({ "body": "Thanks" }))
            .await
            .unwrap();
        let mut by_person = body("up");
        by_person["targetId"] = w.last_said(task).await;
        assert_eq!(status_of(w.votes(&w.ann, task, by_person).await), 422);
    }

    #[tokio::test]
    async fn only_who_runs_the_server_answers_for_all() {
        let w = World::new().await;
        let given = json!({ "title": "Check", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        w.speaks(&agent, task, json!({ "body": "Done" }))
            .await
            .unwrap();
        let body = json!({ "targetType": "issue_comment", "targetId": w.last_said(task).await,
            "vote": "up" });
        let prefers = async || {
            let now = w.state.store.get_instance_general(None).await.unwrap();
            now["feedbackDataSharingPreference"].clone()
        };
        w.votes(&w.ann, task, body.clone()).await.unwrap();
        assert_eq!(prefers().await, "prompt");
        let mut admin = w.ann.clone();
        if let Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        let mut sharing = body.clone();
        sharing["allowSharing"] = json!(true);
        w.votes(&admin, task, sharing).await.unwrap();
        assert_eq!(prefers().await, "prompt");
        w.votes(&admin, task, body).await.unwrap();
        assert_eq!(prefers().await, "not_allowed");
    }
}
