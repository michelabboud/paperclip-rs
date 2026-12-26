//! What a person can say or ask about a run whose workspace or process was
//! left behind (P106; TS `routes/issues.ts`, `…/recovery-actions/*`).
//!
//! All of it is about native runs: those keep a coordinator, a saved export and
//! an owner that may be gone. This server starts every run as a program of its
//! own, cleans up after it itself, and so never asks for any of this. The right
//! to it and what was sent are looked at as in TS, and the answer is the one TS
//! gives when nothing waits for it. Plan:
//! `docs/plans/parity/p106-steps-for-workspaces.md`.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use paperclip_db::StoreError;
use paperclip_domain::Issue;
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::resolve_actor_role;
use crate::routes_task_moves::moved_by;

const LEAST_TEXT: usize = 20;
const MOST_TEXT: usize = 12_000;
const MOST_ATTACHMENTS: usize = 20;

pub fn routes() -> axum::Router<AppState> {
    let at = |step: &str| format!("/api/issues/{{id}}/recovery-actions/{step}");
    axum::Router::new()
        .route(&at("recover-workspace"), post(recover_workspace))
        .route(&at("resume-workspace-finalization"), post(resume))
        .route(&at("confirm-run-stopped"), post(confirm_run_stopped))
        .route(&at("confirm-controller-stopped"), post(confirm_controller))
        .route(&at("confirm-owner-gone"), post(confirm_owner_gone))
        .route(&at("retry-workspace-export"), post(retry_export))
        .route(&at("reconstruct-workspace"), post(reconstruct))
}

type Answer = Result<Response, ApiError>;

/// What somebody wrote about it, neither too short to say anything nor endless.
fn check_text(name: &str, text: &str) -> Result<(), ApiError> {
    if (LEAST_TEXT..=MOST_TEXT).contains(&text.trim().chars().count()) {
        return Ok(());
    }
    Err(ApiError::validation(format!(
        "{name} must have {LEAST_TEXT} to {MOST_TEXT} characters"
    )))
}

fn check_said(name: &str, said: bool) -> Result<(), ApiError> {
    if said {
        return Ok(());
    }
    Err(ApiError::validation(format!("{name} must be true")))
}

/// What was asked for does not wait, or not any more.
fn stale(code: &str, why: &str) -> ApiError {
    ApiError::detailed(StatusCode::CONFLICT, why, code, json!({ "code": code }))
}

/// Saying that something has stopped is for who answers for the machine.
async fn may_confirm(state: &AppState, actor: &Actor, id: &str) -> Result<Issue, ApiError> {
    let task = moved_by(state, actor, id).await?;
    let role = resolve_actor_role(state, actor, task.company_id).await?;
    if matches!(role.as_deref(), Some("owner" | "admin")) {
        return Ok(task);
    }
    Err(ApiError::forbidden(
        "Only a company owner, company administrator, or instance administrator can confirm a \
         workspace controller has stopped.",
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(
    dead_code,
    reason = "only their form counts, as nothing waits for them"
)]
struct RecoverBody {
    action_id: Uuid,
    run_id: Uuid,
    idempotency_key: Uuid,
}

async fn recover_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(_): Json<RecoverBody>,
) -> Answer {
    moved_by(&state, &actor, &id).await?;
    Err(ApiError::conflict(
        "The workspace recovery changed. Refresh the task before retrying.",
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(dead_code, reason = "only the form of the ids counts")]
struct ResumeBody {
    action_id: Uuid,
    run_id: Uuid,
    owner_token: Uuid,
    controller_and_copyback_stopped: bool,
    stop_evidence: String,
}

async fn resume(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<ResumeBody>,
) -> Answer {
    may_confirm(&state, &actor, &id).await?;
    let stopped = body.controller_and_copyback_stopped;
    check_said("controllerAndCopybackStopped", stopped)?;
    check_text("stopEvidence", &body.stop_evidence)?;
    Err(stale(
        "workspace_owner_recovery_stale",
        "The recorded workspace owner is no longer current. Refresh the task and inspect its run.",
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunStoppedBody {
    run_id: Uuid,
    stop_evidence: String,
}

async fn confirm_run_stopped(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<RunStoppedBody>,
) -> Answer {
    let task = may_confirm(&state, &actor, &id).await?;
    check_text("stopEvidence", &body.stop_evidence)?;
    let run = match state.store.get_run(body.run_id).await {
        Ok(run) => Some(run),
        Err(StoreError::NotFound(_)) => None,
        Err(err) => return Err(err.into()),
    };
    let is_of_task =
        run.is_some_and(|run| run.company_id == task.company_id && run.issue_id == Some(task.id));
    if !is_of_task {
        return Err(stale(
            "run_not_found",
            "This run does not belong to the task.",
        ));
    }
    Err(stale(
        "run_not_finished",
        "Only a finished run's stop can be confirmed.",
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(dead_code, reason = "only the form of the ids counts")]
struct ControllerBody {
    action_id: Uuid,
    run_id: Uuid,
    stop_evidence: String,
}

async fn confirm_controller(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<ControllerBody>,
) -> Answer {
    may_confirm(&state, &actor, &id).await?;
    check_text("stopEvidence", &body.stop_evidence)?;
    Err(stale(
        "native_controller_host_recovery_stale",
        "The recorded controller is no longer current. Refresh the task and inspect its run.",
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(dead_code, reason = "only the form of the ids counts")]
struct OwnerGoneBody {
    action_id: Uuid,
    record_id: Uuid,
    stop_evidence: String,
    record_version: Option<String>,
}

async fn confirm_owner_gone(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<OwnerGoneBody>,
) -> Answer {
    may_confirm(&state, &actor, &id).await?;
    check_text("stopEvidence", &body.stop_evidence)?;
    let version = body.record_version.as_deref();
    if version.is_some_and(|version| OffsetDateTime::parse(version, &Rfc3339).is_err()) {
        return Err(ApiError::validation("recordVersion must be a timestamp"));
    }
    Err(stale(
        "ownership_owner_attestation_stale",
        "This record changed since recovery asked. Refresh the task and inspect its run.",
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(dead_code, reason = "only the form of the ids counts")]
struct ExportBody {
    action_id: Uuid,
    run_id: Uuid,
    repair_note: String,
}

async fn retry_export(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<ExportBody>,
) -> Answer {
    moved_by(&state, &actor, &id).await?;
    check_text("repairNote", &body.repair_note)?;
    Err(stale(
        "workspace_export_retry_stale",
        "The recorded export repair is no longer current. Refresh the task and inspect its run.",
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ActionOutcome {
    Completed,
    NotPerformed,
    Mixed,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(dead_code, reason = "only the form of the others counts")]
struct ReconstructBody {
    action_id: Uuid,
    run_id: Uuid,
    expected_status_version: u64,
    attachment_ids: Vec<Uuid>,
    missing_work: String,
    action_outcome: ActionOutcome,
    outcome_evidence: String,
    acknowledge_lost_work: bool,
}

async fn reconstruct(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<ReconstructBody>,
) -> Answer {
    moved_by(&state, &actor, &id).await?;
    let files = &body.attachment_ids;
    let distinct = files.iter().collect::<BTreeSet<_>>().len();
    if !(1..=MOST_ATTACHMENTS).contains(&files.len()) || distinct != files.len() {
        return Err(ApiError::validation(format!(
            "attachmentIds must be 1 to {MOST_ATTACHMENTS} different attachments"
        )));
    }
    check_text("missingWork", &body.missing_work)?;
    check_text("outcomeEvidence", &body.outcome_evidence)?;
    check_said("acknowledgeLostWork", body.acknowledge_lost_work)?;
    Err(stale(
        "workspace_reconstruction_stale",
        "The lost workspace recovery changed. Refresh the task before continuing.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::World;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;

    const TEXT: &str = "I looked at the machine and nothing runs there.";

    /// What each step is sent, and what it says when nothing waits for it.
    fn steps(run: &str) -> Vec<(&'static str, Value, Option<&'static str>)> {
        let id = Uuid::new_v4();
        vec![
            (
                "recover-workspace",
                json!({ "actionId": id, "runId": run, "idempotencyKey": id }),
                None,
            ),
            (
                "resume-workspace-finalization",
                json!({
                    "actionId": id, "runId": run, "ownerToken": id,
                    "controllerAndCopybackStopped": true, "stopEvidence": TEXT,
                }),
                Some("workspace_owner_recovery_stale"),
            ),
            (
                "confirm-run-stopped",
                json!({ "runId": run, "stopEvidence": TEXT }),
                Some("run_not_finished"),
            ),
            (
                "confirm-controller-stopped",
                json!({ "actionId": id, "runId": run, "stopEvidence": TEXT }),
                Some("native_controller_host_recovery_stale"),
            ),
            (
                "confirm-owner-gone",
                json!({
                    "actionId": id, "recordId": id, "stopEvidence": TEXT,
                    "recordVersion": "2026-01-02T00:00:00.000Z",
                }),
                Some("ownership_owner_attestation_stale"),
            ),
            (
                "retry-workspace-export",
                json!({ "actionId": id, "runId": run, "repairNote": TEXT }),
                Some("workspace_export_retry_stale"),
            ),
            (
                "reconstruct-workspace",
                json!({
                    "actionId": id, "runId": run, "expectedStatusVersion": 0,
                    "attachmentIds": [id], "missingWork": TEXT, "actionOutcome": "mixed",
                    "outcomeEvidence": TEXT, "acknowledgeLostWork": true,
                }),
                Some("workspace_reconstruction_stale"),
            ),
        ]
    }

    struct Left {
        w: World,
        task: Uuid,
        run: String,
    }

    impl Left {
        async fn new() -> Self {
            let w = World::new().await;
            w.run(
                "UPDATE company_memberships SET membership_role = 'owner' WHERE principal_id = ?",
                &[&board_user_id(&w.ann)],
            )
            .await;
            let task = w.task("Build", "blocked", &w.ann, false).await;
            let run = w.failed_run(w.writer, Some(task)).await;
            Self { w, task, run }
        }

        /// The status, and what the refusal is called.
        async fn takes(&self, by: &Actor, step: &str, body: &Value) -> (u16, Value) {
            let (state, id) = (State(self.w.state.clone()), Path(self.task.to_string()));
            let by = by.clone();
            macro_rules! take {
                ($handler:ident) => {
                    match serde_json::from_value(body.clone()) {
                        Ok(body) => $handler(state, by, id, Json(body)).await,
                        Err(err) => Err(ApiError::validation(err.to_string())),
                    }
                };
            }
            let answer = match step {
                "recover-workspace" => take!(recover_workspace),
                "resume-workspace-finalization" => take!(resume),
                "confirm-run-stopped" => take!(confirm_run_stopped),
                "confirm-controller-stopped" => take!(confirm_controller),
                "confirm-owner-gone" => take!(confirm_owner_gone),
                "retry-workspace-export" => take!(retry_export),
                "reconstruct-workspace" => take!(reconstruct),
                other => panic!("no step {other}"),
            };
            let err = answer.expect_err("nothing waits for it");
            (err.status().as_u16(), json!(err.code()))
        }
    }

    #[tokio::test]
    async fn nothing_waits_for_these_steps() {
        let s = Left::new().await;
        for (step, body, code) in steps(&s.run) {
            let told = s.takes(&s.w.ann, step, &body).await;
            assert_eq!(told.0, 409, "{step}");
            if let Some(code) = code {
                assert_eq!(told.1, code, "{step}");
            }
        }
        let other = json!({ "runId": Uuid::new_v4(), "stopEvidence": TEXT });
        let told = s.takes(&s.w.ann, "confirm-run-stopped", &other).await;
        assert_eq!(told, (409, json!("run_not_found")));
    }

    #[tokio::test]
    async fn only_who_answers_for_the_machine_says_that_it_stopped() {
        let s = Left::new().await;
        for (step, body, _) in steps(&s.run) {
            let is_said = step.starts_with("confirm") || step.starts_with("resume");
            let status = if is_said { 403 } else { 409 };
            assert_eq!(s.takes(&s.w.ben, step, &body).await.0, status, "{step}");
            let agent = s.w.agent_in(None);
            assert_eq!(s.takes(&agent, step, &body).await.0, 403, "{step}");
        }
    }

    #[tokio::test]
    async fn what_is_sent_has_to_be_whole() {
        let s = Left::new().await;
        for (step, body, _) in steps(&s.run) {
            for (name, value) in body.as_object().unwrap() {
                let mut wrong = body.clone();
                wrong[name] = match value {
                    Value::Bool(_) => json!(false),
                    Value::Array(ids) => json!([ids[0], ids[0]]),
                    Value::Number(_) => json!(-1),
                    _ => json!("short"),
                };
                let told = s.takes(&s.w.ann, step, &wrong).await;
                assert_eq!(told.0, 422, "{step} {name}");
            }
            let mut more = body.clone();
            more["more"] = json!(1);
            assert_eq!(s.takes(&s.w.ann, step, &more).await.0, 422, "{step}");
        }
    }

    #[tokio::test]
    async fn the_steps_have_an_address() {
        let s = Left::new().await;
        let app = routes().with_state(s.w.state.clone());
        for (step, ..) in steps(&s.run) {
            let at = format!("/api/issues/{}/recovery-actions/{step}", s.task);
            let asked = Request::get(at).body(Body::empty()).unwrap();
            let told = app.clone().oneshot(asked).await.unwrap();
            assert_eq!(told.status(), StatusCode::METHOD_NOT_ALLOWED, "{step}");
        }
    }
}
