//! Who may open private work: the access grants of a task and the
//! members of a private project (W2-17 S5; TS `routes/issues.ts:14930-15073`
//! and `routes/projects.ts:594-682`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use paperclip_domain::{Issue, Project};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::services::authorization::{
    issue_creator, require_read_scope, require_readable_issue, require_readable_project,
};

type HandlerResult = Result<Response, ApiError>;

const PROJECT_DENIED: &str =
    "Only the project privacy owner or an administrator can change project access";
const ISSUE_DENIED: &str =
    "Only a responsible user, issue owner, or administrator can manage issue privacy";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/issues/{id}/privacy-constraints",
            get(privacy_constraints),
        )
        .route(
            "/api/issues/{id}/access-grants",
            get(list_grants).post(create_grant),
        )
        .route(
            "/api/issues/{id}/access-grants/{grantId}/revoke",
            post(revoke_grant),
        )
        .route(
            "/api/projects/{id}/access-members",
            get(list_members).post(add_member),
        )
        .route(
            "/api/projects/{id}/access-members/{memberId}",
            delete(remove_member),
        )
}

/// A person or agent to give access to.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubjectBody {
    subject_type: String,
    subject_id: String,
}

fn parse_subject(body: Value) -> Result<SubjectBody, ApiError> {
    let mut body: SubjectBody = serde_json::from_value(body)
        .map_err(|_| ApiError::validation("subjectType and subjectId are required"))?;
    if !["user", "agent"].contains(&body.subject_type.as_str()) {
        return Err(ApiError::validation("subjectType must be user or agent"));
    }
    body.subject_id = body.subject_id.trim().to_owned();
    // Stored as the rule compares it.
    if let Ok(id) = Uuid::parse_str(&body.subject_id) {
        body.subject_id = id.to_string();
    }
    if body.subject_id.is_empty() {
        return Err(ApiError::validation("subjectId must not be empty"));
    }
    Ok(body)
}

/// Owners and administrators of the company, and the instance's.
pub(crate) async fn administers(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<bool, ApiError> {
    let role = crate::routes_access::resolve_actor_role(state, actor, company_id).await?;
    Ok(role.is_some_and(|role| role == "owner" || role == "admin"))
}

/// People only, on this exact task (D69).
pub(crate) async fn manages_issue_privacy(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<bool, ApiError> {
    if !matches!(actor, Actor::Board { .. }) {
        return Ok(false);
    }
    let user = Some(board_user_id(actor));
    let privacy = state
        .store
        .issue_privacy(issue.company_id, issue.id)
        .await?;
    let own = [
        privacy.responsible_user_id,
        privacy.created_by_user_id,
        privacy.assignee_user_id,
    ]
    .contains(&user);
    Ok(own || administers(state, actor, issue.company_id).await?)
}

pub(crate) async fn require_issue_privacy_manager(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<(), ApiError> {
    if manages_issue_privacy(state, actor, issue).await? {
        return Ok(());
    }
    Err(ApiError::forbidden(ISSUE_DENIED))
}

pub(crate) async fn require_project_privacy_manager(
    state: &AppState,
    actor: &Actor,
    project: &Project,
) -> Result<(), ApiError> {
    let denied = || ApiError::forbidden(PROJECT_DENIED);
    if !matches!(actor, Actor::Board { .. }) {
        return Err(denied());
    }
    let user = Some(board_user_id(actor));
    let company_id = project.company_id;
    let privacy = state.store.project_privacy(company_id, project.id).await?;
    let own = [
        privacy.privacy_owner_user_id,
        privacy.personal_owner_user_id,
    ]
    .contains(&user);
    if own || administers(state, actor, company_id).await? {
        return Ok(());
    }
    Err(denied())
}

/// File a change in the feed. Changes of privacy go under the task or
/// project itself, so only its readers see them. TS files
/// grants under a type of their own, which every member can read.
pub(crate) async fn log_change(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    (kind, id): (&str, Uuid),
    details: &Value,
) -> Result<(), ApiError> {
    let (actor_type, actor_id, agent_id, run_id) = match actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => ("agent", agent_id.to_string(), Some(*agent_id), *run_id),
        _ => ("user", board_user_id(actor), None, None),
    };
    state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            kind,
            &id.to_string(),
            agent_id,
            run_id,
            details,
        )
        .await?;
    Ok(())
}

/// File an ordinary change that is already saved. A failure to file it is
/// logged and does not undo the answer. Titles and text stay out of the
/// feed; whoever may read the entry can open what it is about.
pub(crate) async fn note_change(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    entity: (&str, Uuid),
    details: &Value,
) {
    if let Err(err) = log_change(state, actor, company_id, action, entity, details).await {
        tracing::error!(?err, action, id = %entity.1, "change not filed in the activity feed");
    }
}

pub(crate) async fn change_project_privacy(
    state: &AppState,
    actor: &Actor,
    project: &Project,
    private: bool,
) -> Result<(), ApiError> {
    let (company_id, id) = (project.company_id, project.id);
    let by = issue_creator(actor);
    let members = state.store.project_access(company_id, id).await?;
    let owner = state.store.project_privacy(company_id, id).await?;
    state
        .store
        .set_project_privacy(company_id, id, private, &by)
        .await?;
    let updated = state.store.get_project(id).await?;
    if updated.visibility != project.visibility {
        // Closing leaves out people who are no longer in the company.
        let left = state.store.project_access(company_id, id).await?;
        for member in &members {
            if !left.iter().any(|row| row.id == member.id) {
                let details = json!({
                    "subjectType": member.subject_type, "subjectId": member.subject_id,
                });
                let (action, on) = ("project.access_member_removed", ("project", id));
                log_change(state, actor, company_id, action, on, &details).await?;
            }
        }
        let mut details = json!({ "from": project.visibility, "to": updated.visibility });
        let now = state.store.project_privacy(company_id, id).await?;
        if now.privacy_owner_user_id != owner.privacy_owner_user_id {
            details["previousPrivacyOwnerUserId"] = json!(owner.privacy_owner_user_id);
            details["privacyOwnerUserId"] = json!(now.privacy_owner_user_id);
        }
        let action = "project.visibility_changed";
        log_change(state, actor, company_id, action, ("project", id), &details).await?;
    }
    Ok(())
}

async fn managed_issue(state: &AppState, actor: &Actor, raw: &str) -> Result<Issue, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let id = Uuid::parse_str(raw).map_err(|_| ApiError::resource_not_found())?;
    let issue = state.store.get_issue(id).await?;
    let issue = require_readable_issue(&state.store, actor, issue).await?;
    require_issue_privacy_manager(state, actor, &issue).await?;
    Ok(issue)
}

pub(crate) async fn readable_project(
    state: &AppState,
    actor: &Actor,
    raw: &str,
) -> Result<Project, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let id = Uuid::parse_str(raw).map_err(|_| ApiError::resource_not_found())?;
    let project = state.store.get_project(id).await?;
    require_readable_project(&state.store, actor, project).await
}

async fn privacy_constraints(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let issue = managed_issue(&state, &actor, &id).await?;
    let constraints = state
        .store
        .issue_privacy_constraints(issue.company_id, issue.id)
        .await?;
    Ok(Json(constraints).into_response())
}

async fn list_grants(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let issue = managed_issue(&state, &actor, &id).await?;
    let scope = require_read_scope(&actor)?;
    let access = state
        .store
        .issue_access(issue.company_id, issue.id, &scope)
        .await?;
    Ok(Json(access).into_response())
}

async fn create_grant(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let issue = managed_issue(&state, &actor, &id).await?;
    let subject = parse_subject(body)?;
    let company_id = issue.company_id;
    let privacy = state.store.issue_privacy(company_id, issue.id).await?;
    if privacy.privacy_root_issue_id.is_none() {
        return Err(ApiError::conflict(
            "Open issues do not require access grants",
        ));
    }
    let (kind, subject) = (subject.subject_type.as_str(), subject.subject_id.as_str());
    if !state
        .store
        .is_access_subject(company_id, kind, subject)
        .await?
    {
        return Err(ApiError::validation(if kind == "agent" {
            "Grant subject must be an agent in the issue company"
        } else {
            "Grant subject must be an active user in the issue company"
        }));
    }
    let by = issue_creator(&actor);
    let (grant, created) = state
        .store
        .grant_issue_access(company_id, issue.id, (kind, subject), &by)
        .await?;
    if created {
        let details = json!({
            "grantId": grant.id, "subjectType": kind, "subjectId": subject, "source": grant.source,
        });
        let (action, on) = ("issue_access_grant.created", ("issue", issue.id));
        log_change(&state, &actor, company_id, action, on, &details).await?;
    }
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(grant)).into_response())
}

async fn revoke_grant(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, grant)): Path<(String, String)>,
) -> HandlerResult {
    let issue = managed_issue(&state, &actor, &id).await?;
    let missing = || ApiError::not_found("Issue access grant not found");
    let grant = Uuid::parse_str(&grant).map_err(|_| missing())?;
    let grant = state
        .store
        .revoke_issue_access(issue.company_id, issue.id, grant)
        .await?
        .ok_or_else(missing)?;
    let details = json!({
        "grantId": grant.id, "subjectType": grant.subject_type, "subjectId": grant.subject_id,
    });
    let (action, on) = ("issue_access_grant.revoked", ("issue", issue.id));
    log_change(&state, &actor, issue.company_id, action, on, &details).await?;
    Ok(Json(grant).into_response())
}

async fn list_members(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let project = readable_project(&state, &actor, &id).await?;
    let members = state
        .store
        .project_access(project.company_id, project.id)
        .await?;
    Ok(Json(members).into_response())
}

async fn add_member(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let project = readable_project(&state, &actor, &id).await?;
    require_project_privacy_manager(&state, &actor, &project).await?;
    let subject = parse_subject(body)?;
    let company_id = project.company_id;
    let (kind, subject) = (subject.subject_type.as_str(), subject.subject_id.as_str());
    if !state
        .store
        .is_access_subject(company_id, kind, subject)
        .await?
    {
        return Err(ApiError::validation(
            "Project access member must belong to this company",
        ));
    }
    state
        .store
        .insert_project_access_member(company_id, project.id, kind, subject)
        .await?;
    let members = state.store.project_access(company_id, project.id).await?;
    let member = members
        .into_iter()
        .find(|member| member.subject_type == kind && member.subject_id == subject)
        .ok_or_else(|| ApiError::conflict("The member was removed meanwhile"))?;
    let details = json!({ "subjectType": kind, "subjectId": subject });
    let (action, on) = ("project.access_member_added", ("project", project.id));
    log_change(&state, &actor, company_id, action, on, &details).await?;
    Ok((StatusCode::CREATED, Json(member)).into_response())
}

async fn remove_member(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, member)): Path<(String, String)>,
) -> HandlerResult {
    let project = readable_project(&state, &actor, &id).await?;
    require_project_privacy_manager(&state, &actor, &project).await?;
    let company_id = project.company_id;
    let missing = || ApiError::not_found("Project access member not found");
    let member_id = Uuid::parse_str(&member).map_err(|_| missing())?;
    let members = state.store.project_access(company_id, project.id).await?;
    let member = members
        .into_iter()
        .find(|member| member.id == member_id.to_string())
        .ok_or_else(missing)?;
    let privacy = state.store.project_privacy(company_id, project.id).await?;
    let owners = [
        privacy.personal_owner_user_id,
        privacy.privacy_owner_user_id,
    ];
    if member.subject_type == "user" && owners.contains(&Some(member.subject_id.clone())) {
        return Err(ApiError::validation(
            "The project privacy owner cannot be removed",
        ));
    }
    if !state
        .store
        .remove_project_access_member(company_id, project.id, member_id)
        .await?
    {
        return Err(missing());
    }
    let details = json!({
        "subjectType": member.subject_type, "subjectId": member.subject_id,
    });
    let (action, on) = ("project.access_member_removed", ("project", project.id));
    log_change(&state, &actor, company_id, action, on, &details).await?;
    Ok(Json(member).into_response())
}
