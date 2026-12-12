//! Phase 31 S2 skill-sources DB subset (contract
//! `docs/plans/2026-12-09-phase31-contract.md` section 12
//! E31-5..E31-10): GET list, GET project-repositories,
//! POST adopt-project (202 `{bindingId}`), PATCH
//! :sourceId/settings over migration 0051.
//!
//! Pins: reads use `require_company`; adopt/settings are
//! board-only (`require_company_board`). Phase 34 wires
//! the adopt `project:read` decides (pre-tx + in-tx
//! closure, E34-17/E34-18; denial masks as the verbatim
//! 404 "Project repository not found"); the upstream
//! `skills.import` authorize between them (skill_config
//! fatal-except + company policy evaluate) stays
//! deferred loud (E34-19, stands from E31-8). Adopt is
//! binding-only (no source row, no `access_source_id`
//! stamp; the stamp is deferred loud with the sync
//! worker, E31-5). Settings is DB-only: a `connectionId`
//! or `trackingRef` key at all answers the pinned loud
//! 422 (E31-7). Branches/repositories/discover stay
//! unregistered deferred (network substrates). Detail
//! answers are the bounded `detail()` port (E31-9):
//! lease/refresh columns stripped, `entries: []`,
//! `projects: []` loud (no entries substrate). Phase 35
//! wires the E31-8 fail-closed visibility bound to the
//! `decideReads` substrate (E35-6/E35-8): projects-scope
//! rows appear exactly when a bound project is readable.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use paperclip_db::{
    AdoptProjectAuth, CompanySkillSourceDetailRow, ProjectSkillSourceRow, ProjectSkillSourceSetup,
};

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::services::authorization::{DecideAction, DecideResource, decide, http_actor};

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{companyId}/skill-sources",
            get(list_skill_sources),
        )
        .route(
            "/api/companies/{companyId}/skill-sources/project-repositories",
            get(list_project_repositories),
        )
        .route(
            "/api/companies/{companyId}/skill-sources/adopt-project",
            post(adopt_project),
        )
        .route(
            "/api/companies/{companyId}/skill-sources/{sourceId}/settings",
            patch(patch_skill_source_settings),
        )
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

/// Malformed company segment answers 404 (no oracle about
/// the id shape; `routes_skill_policy` precedent).
fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

/// Board after the company gate: cross-company answers
/// 404 from `require_company`; same-company agents 403.
fn require_company_board(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    actor.require_board()
}

/// Board identity for audit rows and binding stamps: the
/// session/board-key user id, or the shared `local-board`
/// for the nil-UUID implicit board (`routes_core` pin).
fn board_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

/// Canonical RFC3339 millisecond-Z stamp (the store's
/// `fmt_time` form; lexical order equals time order).
fn fmt_time(value: OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn opt_time(value: Option<OffsetDateTime>) -> Value {
    value.map(|at| json!(fmt_time(at))).unwrap_or(Value::Null)
}

fn lease_refreshing(
    lease_token: &Option<String>,
    lease_expires_at: Option<OffsetDateTime>,
) -> bool {
    // Upstream detail(): token AND expiry strictly in
    // the future (`skill-sources.ts:80`).
    lease_token.is_some()
        && lease_expires_at
            .map(|exp| exp > paperclip_domain::now())
            .unwrap_or(false)
}

/// Verbatim port of upstream `skillSourceRepairAction`
/// (`skill-source-problems.ts:2-7`, opened): null ⇒ null;
/// the tracked-branch prefix ⇒ `branch`; a connection
/// prefix ⇒ `connection`; anything else ⇒ `retry`.
fn repair_action(last_error: Option<&str>) -> Value {
    let Some(error) = last_error else {
        return Value::Null;
    };
    if error.starts_with("The tracked GitHub branch or revision is unavailable.") {
        return json!("branch");
    }
    const CONNECTION_PREFIXES: &[&str] = &[
        "Choose a GitHub connection",
        "Reconnect",
        "GitHub denied repository access",
        "GitHub connection is unavailable",
        "Choose an active GitHub authorization",
        "Private GitHub skills require",
        "This run cannot use",
        "The person who connected",
        "The agent who connected",
        "Project access changed",
    ];
    if CONNECTION_PREFIXES
        .iter()
        .any(|prefix| error.starts_with(prefix))
    {
        return json!("connection");
    }
    json!("retry")
}

/// Bounded `detail()` port (E31-9; upstream
/// `skill-sources.ts:67-85`, opened): leaseToken,
/// leaseExpiresAt and the refresh/budget columns are
/// stripped, `entries`/`projects` are always `[]` loud.
/// `trackingActive`'s bound-projects arm stays
/// unreachable behind the loud `projects: []` (E35-6.3);
/// the company-scope formula is kept.
fn detail_json(row: &CompanySkillSourceDetailRow) -> Value {
    let tracking_active = row.access_scope == "company";
    let refreshing = lease_refreshing(&row.lease_token, row.lease_expires_at);
    let sync_state = if !row.enabled || !row.automatic_updates || !tracking_active {
        "paused"
    } else if refreshing {
        "refreshing"
    } else if row.last_error.is_some() {
        "error"
    } else if row.last_success_at.is_some() {
        "ready"
    } else {
        "pending"
    };
    let repository_package = row
        .repository_package
        .as_deref()
        .map(|text| serde_json::from_str::<Value>(text).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let excluded_folders = serde_json::from_str::<Value>(&row.excluded_folders)
        .ok()
        .filter(|value| value.is_array())
        .unwrap_or_else(|| json!([]));
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "repositoryId": row.repository_id,
        "repositoryUrl": row.repository_url,
        "fullName": row.full_name,
        "trackingRef": row.tracking_ref,
        "connectionId": row.connection_id,
        "packageMode": row.package_mode,
        "repositoryPackage": repository_package,
        "excludedFolders": excluded_folders,
        "enabled": row.enabled,
        "automaticUpdates": row.automatic_updates,
        "importNewSkills": row.import_new_skills,
        "accessScope": row.access_scope,
        "revision": row.revision,
        "lastAttemptAt": opt_time(row.last_attempt_at),
        "lastSuccessAt": opt_time(row.last_success_at),
        "lastScanCommit": row.last_scan_commit,
        "lastError": row.last_error,
        "repairAction": repair_action(row.last_error.as_deref()),
        "trackingActive": tracking_active,
        "syncState": sync_state,
        "entries": [],
        "projects": [],
    })
}

async fn list_skill_sources(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
) -> JsonResult {
    let company_id = parse_company(&company_id)?;
    actor.require_company(company_id)?;
    // Visibility-filtered list (Phase 35 E35-6.1): all
    // non-removed detail rows (both scopes), filtered by
    // `visible_source_ids` — company-scope ids always in
    // the set; projects-scope only via a readable bound
    // project. Removed rows stay absent (the nonremoved
    // op). Response shape unchanged; `projects: []` loud
    // divergence stands (entries/projects substrate
    // absent, E35-6.3).
    let rows = state
        .store
        .list_nonremoved_company_skill_sources(company_id)
        .await?;
    let visible =
        crate::services::skill_access::visible_source_ids(&state.store, Some(&actor), company_id)
            .await?;
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| visible.as_ref().is_none_or(|ids| ids.contains(&row.id)))
        .map(detail_json)
        .collect();
    ok(Value::Array(rows))
}

/// Project-repositories read (E31-9; upstream
/// `projectSkillRepositories`, `skill-source-sync.ts:29-52`,
/// opened): owner rows derive the repo via
/// `project_skill_repository` (unparseable skipped) and
/// bind-match active (or errored source-less) bindings on
/// workspace+url+ref. Phase 35 E35-8: the agent `[]`
/// shortcut is removed — per-distinct-project
/// `project:read` decides (batched via E35-2/E35-3) skip
/// unreadable projects for board and agent alike;
/// unreadable answers an absent row, never 403.
/// Removed-source reporting (`sourceId: null`,
/// `status: 'available'`) verified against upstream
/// `:47-50` — the row builder below already matches, so
/// it is unchanged.
async fn list_project_repositories(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
) -> JsonResult {
    let company_id = parse_company(&company_id)?;
    actor.require_company(company_id)?;
    let workspaces = state
        .store
        .list_project_skill_repository_workspaces(company_id)
        .await?;
    let readable = crate::services::skill_access::readable_project_ids(
        &state.store,
        &actor,
        company_id,
        &workspaces
            .iter()
            .map(|row| row.project_id)
            .collect::<Vec<_>>(),
    )
    .await?;
    let bindings = state.store.list_project_skill_sources(company_id).await?;
    let mut rows = Vec::with_capacity(workspaces.len());
    for workspace in &workspaces {
        if !readable.contains(&workspace.project_id) {
            continue;
        }
        let Some((repository_url, tracking_ref)) = paperclip_db::project_skill_repository(
            workspace.repo_url.as_deref(),
            workspace.default_ref.as_deref(),
            workspace.repo_ref.as_deref(),
        ) else {
            continue;
        };
        let binding: Option<&ProjectSkillSourceRow> = bindings.iter().find(|item| {
            (item.active || (item.source_id.is_none() && item.last_error.is_some()))
                && item.workspace_id == Some(workspace.workspace_id)
                && item.repository_url.as_deref() == Some(repository_url.as_str())
                && item.tracking_ref.as_deref() == Some(tracking_ref.as_str())
        });
        let source_removed = binding.is_some_and(|item| item.source_removed);
        let source_id = binding
            .and_then(|item| item.source_id)
            .filter(|_| !source_removed);
        let status = match binding {
            Some(_) if source_removed => "available".to_owned(),
            Some(item) => item.status.clone(),
            None => "available".to_owned(),
        };
        let mut row = json!({
            "projectId": workspace.project_id.to_string(),
            "projectName": workspace.project_name,
            "projectVisibility": workspace.project_visibility,
            "workspaceId": workspace.workspace_id.to_string(),
            "repositoryUrl": repository_url,
            "trackingRef": tracking_ref,
            "bindingId": binding.map(|item| item.id.to_string()),
            "sourceId": source_id.map(|id| id.to_string()),
            "status": status,
            "lastError": binding.and_then(|item| item.last_error.clone()),
        });
        // importState rides only on pending bindings
        // (upstream `:49`): importing under a live lease,
        // queued otherwise.
        if binding.is_some_and(|item| item.status == "pending") {
            let state_text = match binding {
                Some(item) if lease_refreshing(&item.lease_token, item.lease_expires_at) => {
                    "importing"
                }
                _ => "queued",
            };
            if let Some(obj) = row.as_object_mut() {
                obj.insert("importState".to_owned(), json!(state_text));
            }
        }
        rows.push(row);
    }
    ok(Value::Array(rows))
}

/// Adopt setup identity (E31-5): built from the board
/// actor; the agent/run-identity path stays deferred
/// loud (the gate refuses agents before this runs).
fn adopt_setup(actor: &Actor) -> ProjectSkillSourceSetup {
    let (refresh_user_id, refresh_local_trusted) = match actor {
        Actor::Board {
            user_id, source, ..
        } => (
            if user_id.is_nil() {
                "local-board".to_owned()
            } else {
                user_id.to_string()
            },
            matches!(source, BoardSource::LocalImplicit),
        ),
        // Unreachable behind `require_company_board`.
        _ => ("local-board".to_owned(), false),
    };
    ProjectSkillSourceSetup {
        refresh_user_id: Some(refresh_user_id),
        refresh_agent_id: None,
        refresh_local_trusted,
        connection_id: None,
        refresh_grant_id: None,
    }
}

/// POST adopt-project (202 `{bindingId}` only, E31-5):
/// binding-only enqueue; the activity row persists
/// in-tx inside the store op (E31-10, WS fan-out
/// deferred loud). Body mirrors upstream
/// `projectSkillSourceAdoptSchema` (`{workspaceId}` uuid).
///
/// `project:read` gate (Phase 34 E34-17/E34-18): after
/// the board gate, the workspace read, the preloaded
/// inputs, and the pre-tx `decide()` all mask any
/// miss/denial as the verbatim 404 "Project repository
/// not found" (upstream `:58`). The in-tx closure
/// re-decides on the SAME snapshot (no in-tx freshness
/// claimed, E34-14/D-A1); its denial surfaces as that
/// 404 via `StoreError::NotFound` after conflict
/// precedence. The `skills.import` policy arm stays
/// deferred loud (E34-19).
async fn adopt_project(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let company_id = parse_company(&company_id)?;
    require_company_board(&actor, company_id)?;
    let workspace_id = body
        .get("workspaceId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::validation("workspaceId must be a UUID"))?;
    // E34-17 step 1: workspace read; missing (incl.
    // cross-company) masks as the verbatim 404.
    let workspace = state
        .store
        .get_project_skill_workspace(company_id, workspace_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Project repository not found"))?;
    // E34-17 step 2: preload inputs for the board
    // principal (nil-UUID local board included; the
    // loader tolerates the miss).
    let principal_id = match &actor {
        Actor::Board { user_id, .. } => user_id.to_string(),
        // Unreachable behind `require_company_board`.
        _ => "local-board".to_owned(),
    };
    let inputs = state
        .store
        .load_authorization_inputs(
            company_id,
            "user",
            &principal_id,
            None,
            Some(workspace.project_id),
        )
        .await?;
    let decide_actor = http_actor(&actor);
    // E34-17 step 3: pre-tx decide; denial masks as
    // the same 404 (indistinguishable from missing).
    let pre_decision = decide(
        &decide_actor,
        DecideAction::ProjectRead,
        &DecideResource::Project {
            company_id,
            project_id: Some(workspace.project_id),
        },
        &inputs,
    );
    if !pre_decision.allowed {
        return Err(ApiError::not_found("Project repository not found"));
    }
    // E34-17 step 4: repo derivation; None masks as
    // the same 404 (the store op re-derives in-tx).
    if paperclip_db::project_skill_repository(
        workspace.repo_url.as_deref(),
        workspace.default_ref.as_deref(),
        workspace.repo_ref.as_deref(),
    )
    .is_none()
    {
        return Err(ApiError::not_found("Project repository not found"));
    }
    let setup = adopt_setup(&actor);
    // E34-18 in-tx closure: decides on the handler
    // snapshot; denial is the verbatim 404 message.
    let mut authorize = |auth: &AdoptProjectAuth| -> Result<(), String> {
        let decision = decide(
            &decide_actor,
            DecideAction::ProjectRead,
            &DecideResource::Project {
                company_id: auth.company_id,
                project_id: Some(auth.project_id),
            },
            &inputs,
        );
        if decision.allowed {
            Ok(())
        } else {
            Err("Project repository not found".to_owned())
        }
    };
    let binding_id = state
        .store
        .adopt_project_skill_source(company_id, workspace_id, &setup, &inputs, &mut authorize)
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "bindingId": binding_id.to_string() })),
    ))
}

fn optional_bool(body: &Value, key: &str) -> Result<Option<bool>, ApiError> {
    match body.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ApiError::validation(format!("{key} must be a boolean"))),
    }
}

/// PATCH :sourceId/settings, DB arm only (E31-7; upstream
/// `settings()`, `skill-sources.ts:362-409`, opened):
/// board gate → source pre-check 404s (E35-6.2) → any
/// `connectionId`/`trackingRef` key (null included)
/// answers the pinned deferred 422 → store CAS. The
/// validator mirror pins `revision` int ≥ 0 required and
/// bools optional (`skill-source.ts:28-34`, opened);
/// unknown keys are stripped as upstream zod does.
async fn patch_skill_source_settings(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id, source_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let company_id = parse_company(&company_id)?;
    require_company_board(&actor, company_id)?;
    let source_uuid =
        Uuid::parse_str(&source_id).map_err(|_| ApiError::not_found("Skill source not found."))?;
    // Source pre-check before any body verdict (E31-7
    // route order; Phase 35 E35-6.2 pin): absent,
    // cross-company, or removed ⇒ 404 `Skill source not
    // found.` (the DB op's period message, today's
    // surface); present, live, but invisible to this
    // board actor ⇒ 404 `Skill source not found`
    // (upstream `assertSource`, no period). Two
    // near-identical strings on one surface are
    // upstream-faithful — do not normalize. A visible
    // projects-scope source proceeds to the settings CAS
    // (no scope predicate on the CAS op).
    if state
        .store
        .get_company_skill_source_any_scope(company_id, source_uuid)
        .await?
        .is_none()
    {
        return Err(ApiError::not_found("Skill source not found."));
    }
    let live_ids: std::collections::HashSet<Uuid> = state
        .store
        .list_nonremoved_company_skill_sources(company_id)
        .await?
        .iter()
        .map(|row| row.id)
        .collect();
    if !live_ids.contains(&source_uuid) {
        return Err(ApiError::not_found("Skill source not found."));
    }
    crate::services::skill_access::assert_source_visible(
        &state.store,
        Some(&actor),
        company_id,
        source_uuid,
    )
    .await?;
    let Some(obj) = body.as_object() else {
        return Err(ApiError::validation("settings body must be an object"));
    };
    if obj.contains_key("connectionId") || obj.contains_key("trackingRef") {
        return Err(ApiError::validation(
            "connectionId and trackingRef changes are deferred in the bounded skill-sources slice",
        ));
    }
    let revision = match body.get("revision") {
        Some(Value::Number(number)) => number
            .as_i64()
            .filter(|value| *value >= 0)
            .ok_or_else(|| ApiError::validation("revision must be a non-negative integer"))?,
        _ => {
            return Err(ApiError::validation(
                "revision must be a non-negative integer",
            ));
        }
    };
    let automatic_updates = optional_bool(&body, "automaticUpdates")?;
    let import_new_skills = optional_bool(&body, "importNewSkills")?;
    let actor_id = board_user_id(&actor);
    let updated = state
        .store
        .update_company_skill_source_settings(
            company_id,
            source_uuid,
            revision,
            automatic_updates,
            import_new_skills,
            "user",
            &actor_id,
        )
        .await?;
    ok(detail_json(&updated))
}
