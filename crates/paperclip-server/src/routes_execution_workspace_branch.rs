//! Putting right which branch a worktree is recorded on, or which one it is
//! on (W2-40 E5; TS `reconcileExecutionWorkspaceBranch` in
//! `services/execution-workspaces.ts`).

use std::path::{Path as FilePath, PathBuf};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use paperclip_adapters::git_close::{
    ClosePlan, back_to_branch, branch_against, look_at, save_work,
};
use paperclip_db::execution_workspace_close::WorkspaceToClose;
use paperclip_db::workspace_operations::{SiteJob, WorkspaceJobEnd};
use paperclip_db::workspace_services::ServiceSite;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_execution_workspace_close::{may_change, rescue_branch};
use crate::routes_execution_workspaces::shown;
use crate::routes_mcp5::readable_workspace;
use crate::routes_privacy::note_change;
use crate::services::workspace_commands::{beating, file_end};

const LONGEST_REASON: usize = 2000;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/execution-workspaces/{id}/reconcile-branch",
        post(reconcile),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    /// Record the branch that is checked out, when it has all of the one that
    /// was recorded.
    Forward,
    /// Record it whatever it has.
    Override,
    /// Save what is not committed, and check out the one that is recorded.
    QuarantineRestore,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Override => "override",
            Self::QuarantineRestore => "quarantine_restore",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReconcileBody {
    mode: Mode,
    reason: Option<String>,
}

/// What was found, and what was done about it.
#[derive(Debug, Default)]
struct Outcome {
    inspection: Value,
    rescued: Value,
}

/// Why nothing was done, with what was found until then.
type Refused = (String, Value);

/// The same for the same state, as the original makes it: recovery actions
/// are known by it.
fn fingerprint(id: Uuid, found: &WorkspaceToClose, of: &Value) -> String {
    let all = json!({
        "actualBranch": of["toBranch"],
        "actualHeadSha": of["toSha"],
        "cleanliness": of["cleanliness"],
        "executionWorkspaceId": id,
        "expectedBranch": of["fromBranch"],
        "expectedHeadSha": of["fromSha"],
        "reason": "git_worktree_branch_incoherence",
        "sourceIssueId": found.source,
        "version": 1,
        "worktreePath": of["worktreePath"],
    });
    let hash = sha256_hex(&all.to_string());
    format!("workspace_incoherence:v1:sha256:{hash}")
}

fn explained(from: &str, to: &str, of: &Value) -> String {
    if of["fromSha"].is_null() {
        return format!(
            "Paperclip could not determine branch ancestry because \"{from}\" or \"{to}\" is \
             missing a resolvable HEAD commit."
        );
    }
    if of["fromSha"] == of["toSha"] {
        return format!(
            "The recorded branch \"{from}\" and checked-out branch \"{to}\" resolve to the same \
             commit."
        );
    }
    let is = if of["ancestryVerdict"] == "ancestor" {
        "is"
    } else {
        "is not"
    };
    format!("The recorded branch \"{from}\" {is} an ancestor of the checked-out branch \"{to}\".")
}

/// Look, and do it. The workspace is held for this meanwhile.
async fn correct(
    state: &AppState,
    id: Uuid,
    found: &WorkspaceToClose,
    from: &str,
    mode: Mode,
) -> Result<Outcome, Refused> {
    let refuse = |why: &str| (why.to_owned(), Value::Null);
    let (Some(folder), Some(repository)) = (&found.folder, &found.repository) else {
        return Err(refuse("It is not known where this workspace is."));
    };
    let looked = look_at(FilePath::new(repository), FilePath::new(folder), None).await;
    let git = looked
        .map_err(|err| {
            refuse(&format!(
                "Git could not say what this workspace holds: {err}"
            ))
        })?
        .ok_or_else(|| refuse("The folder of this workspace is not there."))?;
    let to = git.branch.as_deref().ok_or_else(|| {
        refuse("The workspace is on no branch, so there is none that could be recorded.")
    })?;
    let (from_hash, holds) = branch_against(&git.repository, from, &git.head)
        .await
        .map_err(|err| refuse(&format!("Git could not compare the branches: {err}")))?;
    let count = git.changed + git.unknown;
    let mut inspection = json!({
        "worktreePath": folder,
        "repoRoot": git.repository,
        "fromBranch": from,
        "toBranch": to,
        "fromSha": from_hash,
        "toSha": git.head,
        "fromBranchRefStatus": if from_hash.is_some() { "resolved" } else { "missing" },
        "toBranchRefStatus": "resolved",
        "ancestryVerdict": match holds {
            Some(true) => "ancestor",
            Some(false) => "diverged",
            None => "unknown",
        },
        "cleanliness": if count == 0 { "clean" } else { "dirty" },
        "statusEntryCount": count,
    });
    inspection["fingerprint"] = json!(fingerprint(id, found, &inspection));
    inspection["plainLanguageReason"] = json!(explained(from, to, &inspection));
    let refuse = |why: String| Err((why, inspection.clone()));

    let failed = |err: paperclip_db::StoreError| {
        tracing::error!(?err, %id, "the branch of a workspace is not saved");
        "Which branch it is on could not be saved".to_owned()
    };
    if mode != Mode::QuarantineRestore {
        // One that is gone has nothing left to lose.
        if mode == Mode::Forward && holds == Some(false) {
            return refuse(
                "Forward branch reconciliation requires the recorded branch to be an ancestor of \
                 the checked-out branch"
                    .to_owned(),
            );
        }
        if count > 0 {
            return refuse(
                "Execution workspace branch reconciliation requires a clean worktree".to_owned(),
            );
        }
        let saved = state.store.end_branch_correction(id, Some(to)).await;
        return match saved.map_err(failed) {
            Ok(()) => Ok(Outcome {
                inspection,
                rescued: Value::Null,
            }),
            Err(why) => refuse(why),
        };
    }
    if count == 0 || from == to {
        return refuse(
            "Quarantine restore requires a dirty foreign-branch worktree to repair".to_owned(),
        );
    }
    if from_hash.is_none() {
        return refuse(format!(
            "The recorded branch \"{from}\" is not there any more"
        ));
    }
    let plan = ClosePlan {
        project: PathBuf::from(repository),
        folder: PathBuf::from(folder),
        rescue: rescue_branch(found.task.as_deref(), id),
        ..ClosePlan::default()
    };
    let saved = match save_work(&plan).await {
        Ok(saved) => saved,
        Err(err) => return refuse(format!("The work there could not be saved: {err}")),
    };
    let rescued = saved.rescued.as_deref();
    let kept = rescued.map_or_else(String::new, |rescued| {
        format!(" What was not committed is saved on the branch \"{rescued}\".")
    });
    // Should the server stop meanwhile, people still find it.
    if let Some(rescued) = rescued
        && let Err(why) = state
            .store
            .note_rescue_branch(id, rescued)
            .await
            .map_err(failed)
    {
        return refuse(format!("{why}.{kept}"));
    }
    let back = back_to_branch(&plan, &saved, from).await;
    let branch = back.is_ok().then_some(from);
    let noted = state.store.end_branch_correction(id, branch).await;
    if let Err(err) = back {
        return refuse(format!(
            "The recorded branch could not be checked out: {err}.{kept}"
        ));
    }
    if let Err(why) = noted.map_err(failed) {
        return refuse(format!("{why}.{kept}"));
    }
    let rescued = json!({
        "branchName": rescued,
        "commitSha": saved.commit,
        "fileCount": count,
        "sourceAuditCommentId": null,
        "claimantAuditCommentId": null,
    });
    Ok(Outcome {
        inspection,
        rescued,
    })
}

/// What the task is told of it.
fn comment(id: Uuid, mode: Mode, reason: Option<&str>, done: &Outcome) -> String {
    let of = |value: &Value| value.as_str().unwrap_or("unknown").to_owned();
    let found = &done.inspection;
    let mut lines = vec![
        "Execution workspace branch reconciled.".to_owned(),
        String::new(),
        format!("- Workspace: `{id}`"),
        format!("- Mode: `{}`", mode.name()),
    ];
    for (name, key) in [
        ("From branch", "fromBranch"),
        ("To branch", "toBranch"),
        ("From SHA", "fromSha"),
        ("To SHA", "toSha"),
        ("Verdict", "ancestryVerdict"),
        ("Fingerprint", "fingerprint"),
    ] {
        lines.push(format!("- {name}: `{}`", of(&found[key])));
    }
    lines.push("- Recovery action: none matched".to_owned());
    if !done.rescued.is_null() {
        lines.push(format!(
            "- Rescue ref: `{}`",
            of(&done.rescued["branchName"])
        ));
        lines.push(format!(
            "- Rescue commit: `{}`",
            of(&done.rescued["commitSha"])
        ));
        lines.push(format!(
            "- Rescued file count: `{}`",
            done.rescued["fileCount"]
        ));
    }
    lines.extend(reason.map(|reason| format!("- Operator reason: {reason}")));
    lines.join("\n")
}

async fn reconcile(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (id, company_id, _) = readable_workspace(&state, &actor, &raw).await?;
    actor.require_board()?;
    may_change(&state, &actor, company_id).await?;
    let body: ReconcileBody =
        serde_json::from_value(body).map_err(|err| ApiError::validation(err.to_string()))?;
    let reason = body.reason.as_deref().map(str::trim);
    if reason.is_some_and(|said| said.is_empty() || said.chars().count() > LONGEST_REASON) {
        return Err(ApiError::validation("reason is empty or too long"));
    }
    let mode = body.mode;
    if mode == Mode::Override && reason.is_none() {
        return Err(ApiError::validation("reason is required for an override"));
    }
    let found = state.store.workspace_to_close(id).await?;
    if found.provider != "git_worktree" {
        return Err(ApiError::validation(
            "Only a workspace that is a git worktree has a branch of its own",
        ));
    }
    let (Some(task), Some(from)) = (found.source, found.branch.clone()) else {
        return Err(ApiError::validation(
            "The workspace needs a task and a recorded branch for this",
        ));
    };
    let site = ServiceSite::Task {
        company_id,
        workspace_id: id,
    };
    let new = SiteJob {
        phase: "worktree_prepare",
        command: format!("workspace branch {}", mode.name()),
        cwd: found.folder.clone().unwrap_or_default(),
        metadata: json!({ "action": "reconcile_branch", "mode": mode.name(), "reason": reason }),
        control: None,
    };
    // It goes on when whoever asked for it does not wait.
    let work = {
        let (state, jobs) = (state.clone(), state.workspace_jobs.clone());
        jobs.spawn(async move {
            let store = &state.store;
            let Some(claim) = store.start_site_job(site, &new).await? else {
                return Ok(None);
            };
            let done = match store.begin_branch_correction(id, &from, claim.id()).await {
                Ok(()) => {
                    let done =
                        beating(store, &claim, correct(&state, id, &found, &from, mode)).await;
                    if done.is_err()
                        && let Err(err) = store.end_branch_correction(id, None).await
                    {
                        // Without the command it counts no more.
                        tracing::warn!(?err, %id, "a workspace is still marked");
                    }
                    Ok(done)
                }
                Err(err) => Err(err),
            };
            let end = match &done {
                Ok(Ok(done)) => WorkspaceJobEnd {
                    succeeded: true,
                    exit_code: Some(0),
                    metadata: json!({
                        "inspection": done.inspection, "rescueRef": done.rescued,
                    }),
                    ..WorkspaceJobEnd::default()
                },
                Ok(Err((why, inspection))) => WorkspaceJobEnd {
                    stderr: why.clone(),
                    metadata: json!({ "inspection": inspection }),
                    ..WorkspaceJobEnd::default()
                },
                Err(err) => WorkspaceJobEnd {
                    stderr: err.to_string(),
                    ..WorkspaceJobEnd::default()
                },
            };
            file_end(store, &claim, &end).await?;
            Ok::<_, ApiError>(Some(done?))
        })
    };
    let done = work
        .await
        .map_err(|err| ApiError::internal(format!("correcting a branch: {err}")))??;
    let done = done.ok_or_else(|| {
        ApiError::conflict("Another job or action is still running in this workspace.")
    })?;
    let done = done.map_err(|(why, inspection)| {
        ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            why,
            "workspace_branch_not_reconciled",
            json!({ "inspection": inspection }),
        )
    })?;

    let author = match &actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    };
    let text = comment(id, mode, reason, &done);
    let told = state
        .store
        .create_comment(
            company_id,
            task,
            None,
            Some(&author),
            None,
            &text,
            None,
            None,
        )
        .await;
    // It is done by now, so that is not the caller's failure.
    let told = told
        .inspect_err(|err| tracing::error!(?err, %id, "a task is not told of its new branch"))
        .ok();
    let mut details = json!({
        "mode": mode.name(), "reason": reason, "sourceIssueId": task, "auditCommentId": told,
        "recoveryActionId": null, "rescueRef": done.rescued,
    });
    for key in [
        "fromBranch",
        "toBranch",
        "fromSha",
        "toSha",
        "ancestryVerdict",
        "fingerprint",
    ] {
        details[key] = done.inspection[key].clone();
    }
    let entity = ("execution_workspace", id);
    let action = "execution_workspace.branch_reconciled";
    note_change(&state, &actor, company_id, action, entity, &details).await;
    let issue = state.store.get_issue(task).await?;
    let restored = (mode == Mode::QuarantineRestore).then(|| {
        json!({
            "id": issue.id, "companyId": issue.company_id, "status": issue.status,
            "assigneeAgentId": issue.assignee_agent_id,
        })
    });
    let (_, _, workspace) = readable_workspace(&state, &actor, &raw).await?;
    Ok(Json(json!({
        "workspace": shown(workspace),
        "inspection": done.inspection,
        "recoveryAction": null,
        "auditCommentId": told,
        "rescueRef": done.rescued,
        "restoredSourceIssue": restored,
        "sourceIssueStatusChanged": false,
    })))
}
