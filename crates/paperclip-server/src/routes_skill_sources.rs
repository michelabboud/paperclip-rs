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
//! lease/refresh columns stripped, `projects: []` loud
//! (E35-6.3). Phase 39 widens `entries` to the real rows
//! (E39-21/E39-22). Phase 35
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
    AdoptProjectAuth, CompanySkillSourceDetailRow, NewSkillSourceForPublish, ProjectSkillSourceRow,
    ProjectSkillSourceSetup, PublishSourceTarget, Store,
};

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::services::authorization::{
    DecideAction, DecideResource, assert_skill_import_authorized, decide,
};
use crate::services::secrets::{SecretProvider, global_provider};
use crate::services::skill_github_auth::{
    CandidateDescriptor, SkillScanFallback, resolve_candidate_descriptors, scan_caller,
    scan_with_fallback,
};
use crate::services::skill_publish::{
    new_skill_key, publish_actor, publish_skill_source_scan, scan_api_error,
};
use crate::services::skill_scan::{
    GitHubRead, PackageMode, ScanInput, ScanOptions, ScannedSkillSource, scan_github_skills,
};

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{companyId}/skill-sources",
            get(list_skill_sources).post(create_skill_source),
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
        .route(
            "/api/companies/{companyId}/skill-sources/{sourceId}",
            get(get_skill_source_detail),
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

/// Phase 41 E41-11 slot decision: resolver-first while
/// the production-installed slot bundle is untouched.
/// Tests assigning fakes/deferred readers by field
/// mutation (the DL-C pattern) keep today's slot path
/// exactly, unmodified.
pub(crate) fn skill_scan_resolved(state: &AppState) -> bool {
    std::sync::Arc::ptr_eq(&state.skill_scan, &state.production_skill_scan)
}

/// Phase 41 resolved candidates plus the decrypt provider
/// the E41-8 fallback loop needs for force-refresh
/// re-resolution. GAP-FIX lazy: candidates are descriptors
/// carrying no secret material; decryption happens per
/// attempted candidate inside the scan/probe loop.
pub(crate) type ResolvedCandidates = (std::sync::Arc<dyn SecretProvider>, Vec<CandidateDescriptor>);

/// Phase 41 E41-11 candidate resolution for board routes:
/// provider via `global_provider` (init failure maps to
/// 500, `routes_secrets` precedent); resolver `ScanError`s
/// ride the shared scan mapping.
pub(crate) async fn resolve_candidates(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    pinned_connection_id: Option<Uuid>,
) -> Result<ResolvedCandidates, ApiError> {
    let caller = scan_caller(actor, company_id);
    let candidates =
        resolve_candidate_descriptors(&state.store, &caller, actor, pinned_connection_id, None)
            .await
            .map_err(scan_api_error)?;
    // GAP-FIX error disclosure: the OS detail behind a
    // provider-init failure stays in the server log; the
    // client gets a static 500 message (the `ApiError`
    // envelope already masks `Internal` bodies, this keeps
    // the detail out of the error value itself too).
    let provider = global_provider(&state.config).map_err(|err| {
        tracing::error!(error = %err, "secret provider unavailable");
        ApiError::internal("secret provider unavailable")
    })?;
    Ok((provider, candidates))
}

/// E41-6 GitHub gate, mirrored for the E41-12 pre-scan
/// route fence (the SVC resolver keeps its private copy):
/// enabled + active + config `sourceTemplateKey` is
/// `github` (lenient; malformed fails, never panics).
fn passes_github_gate(row: &paperclip_db::ToolConnectionRow) -> bool {
    if !row.enabled || row.status != "active" {
        return false;
    }
    serde_json::from_str::<Value>(&row.config)
        .ok()
        .and_then(|value| {
            value
                .get("sourceTemplateKey")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        == Some("github".to_string())
}

/// Phase 41 E41-12 step 2 fence: a wire `connectionId`
/// must resolve inside the route company AND pass the
/// GitHub gate before any scan — absent/cross-company/
/// gated-out answers 422 naming `connectionId` with zero
/// requests and zero rows (the Phase 39 LOW fix). The
/// resolver alone would only yield empty candidates
/// (reconnect exhaustion), so this 422 mapping is the
/// route's own pin.
pub(crate) async fn fence_pinned_connection(
    state: &AppState,
    company_id: Uuid,
    pinned: Uuid,
) -> Result<(), ApiError> {
    let row = state
        .store
        .get_tool_connection_in_company(company_id, pinned)
        .await?;
    match row {
        Some(row) if passes_github_gate(&row) => Ok(()),
        _ => Err(ApiError::validation(
            "connectionId does not reference an active GitHub connection in this company",
        )),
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
/// stripped, `projects` stays always `[]` loud
/// (E35-6.3). `entries` widens to the real rows
/// (E39-21): `list_skill_source_entries` (`ORDER BY
/// path`) verbatim, source-level visibility only
/// (E39-23). `trackingActive`'s bound-projects arm stays
/// unreachable behind the loud `projects: []` (E35-6.3);
/// the company-scope formula is kept.
async fn detail_json(
    store: &Store,
    company_id: Uuid,
    row: &CompanySkillSourceDetailRow,
) -> Result<Value, ApiError> {
    let entries = store
        .list_skill_source_entries(company_id, row.id)
        .await
        .map_err(ApiError::from)?;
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
    Ok(json!({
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
        "entries": entries,
        "projects": [],
    }))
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
    // op). `projects: []` loud divergence stands
    // (E35-6.3); entries widen per E39-21.
    let rows = state
        .store
        .list_nonremoved_company_skill_sources(company_id)
        .await?;
    let visible =
        crate::services::skill_access::visible_source_ids(&state.store, Some(&actor), company_id)
            .await?;
    let visible_rows: Vec<_> = rows
        .iter()
        .filter(|row| visible.as_ref().is_none_or(|ids| ids.contains(&row.id)))
        .collect();
    // Per-row entries fetch (E39-21; N+1 accepted,
    // upstream per-row parity).
    let mut out = Vec::with_capacity(visible_rows.len());
    for row in visible_rows {
        out.push(detail_json(&state.store, company_id, row).await?);
    }
    ok(Value::Array(out))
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
    if actor.browser_user_id().is_none()
        && !matches!(
            actor,
            Actor::Board {
                source: BoardSource::LocalImplicit,
                ..
            }
        )
    {
        return Err(ApiError::forbidden(
            "Project skill adoption requires a browser session",
        ));
    }
    let setup = adopt_setup(&actor);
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
    if inputs
        .membership
        .as_ref()
        .is_some_and(|row| row.role.as_deref() == Some("viewer"))
    {
        return Err(ApiError::forbidden("Viewer access is read-only"));
    }
    let decide_actor = crate::services::authorization::project_adoption_actor(
        setup.refresh_user_id.as_deref(),
        setup.refresh_local_trusted,
    );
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
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                ApiError::not_found("Project repository not found")
            }
            other => ApiError::from(other),
        })?;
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
    ok(detail_json(&state.store, company_id, &updated).await?)
}

/// GET :sourceId detail (E39-22; upstream
/// `GET /companies/:companyId/skill-sources/:sourceId`
/// -> `detail()`, opened): `require_company` only (no
/// board gate). Order is pinned upstream-faithful and
/// deliberately differs from the settings handler:
/// visibility assert FIRST (absent/invisible/malformed
/// ⇒ 404 `Skill source not found`, no period), then the
/// row + removed cross-check (⇒ period 404). `DetailRow`
/// carries no `removed_at`, so the nonremoved list is
/// the server-only removed check (no new DB op).
async fn get_skill_source_detail(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id, source_id)): Path<(String, String)>,
) -> JsonResult {
    let company_id = parse_company(&company_id)?;
    actor.require_company(company_id)?;
    let source_uuid =
        Uuid::parse_str(&source_id).map_err(|_| ApiError::not_found("Skill source not found"))?;
    crate::services::skill_access::assert_source_visible(
        &state.store,
        Some(&actor),
        company_id,
        source_uuid,
    )
    .await?;
    let row = state
        .store
        .get_company_skill_source_any_scope(company_id, source_uuid)
        .await?
        .ok_or_else(|| ApiError::not_found("Skill source not found."))?;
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
    ok(detail_json(&state.store, company_id, &row).await?)
}

// -- POST create (E39-10..E39-14, manual create) ----------------

/// Body allowlist (E39-8/E39-10): any other key — explicitly
/// including a wire-supplied `snapshotHash`/`hash`/`commitHash`
/// — answers 422 `unknown field: {key}`. The snapshot hash is
/// always service-computed, never accepted from the wire.
const CREATE_ALLOWED_FIELDS: &[&str] = &[
    "repositoryUrl",
    "packageMode",
    "trackingRef",
    "connectionId",
    "commitSha",
    "selectedPaths",
    "excludedFolders",
];
const MAX_CREATE_PATHS: usize = 10_000;
const MAX_REPO_PATH_CHARS: usize = 4096;

/// RepoPath rule (upstream validator `:4`): at most 4096
/// chars, no leading `/`, no `\`, no NUL, no `.`/`..` segment.
fn valid_repo_path(path: &str) -> bool {
    path.chars().count() <= MAX_REPO_PATH_CHARS
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && !path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
}

fn parse_repo_path_array(
    body: &Value,
    field: &str,
    required: bool,
) -> Result<Vec<String>, ApiError> {
    let Some(raw) = body.get(field) else {
        return if required {
            Err(ApiError::validation(format!("{field} is required")))
        } else {
            Ok(Vec::new())
        };
    };
    let Some(items) = raw.as_array() else {
        return Err(ApiError::validation(format!("{field} must be an array")));
    };
    if items.len() > MAX_CREATE_PATHS {
        return Err(ApiError::validation(format!(
            "{field} must contain at most {MAX_CREATE_PATHS} entries"
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(text) = item.as_str() else {
            return Err(ApiError::validation(format!(
                "{field}[{index}] must be a string"
            )));
        };
        if !valid_repo_path(text) {
            return Err(ApiError::validation(format!(
                "{field}[{index}] must be a valid repository path"
            )));
        }
        out.push(text.to_string());
    }
    Ok(out)
}

/// POST /companies/:companyId/skill-sources (E39-10..E39-14;
/// upstream `create` → `sourceOperation(create)`): board
/// gate → actor derivation → strict body → pre-scan
/// authorize → plain scan → per-skill authorize over
/// service-minted keys → one-tx publish →
/// 201 `{source, imported, updated, unchanged, warnings}`.
/// Scan/authorize failures write zero rows (the publish tx
/// never begins); a duplicate answers the db unique-conflict
/// 409 via E39-3. Phase 41 (E41-12): the production path
/// fences a wire `connectionId` in-company pre-scan and
/// scans via per-connection resolved readers; assigned
/// fake slots keep the E39-1 slot scan exactly.
async fn create_skill_source(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let company_id = parse_company(&company_id)?;
    require_company_board(&actor, company_id)?;
    let (publish_actor_value, audit_actor_type, audit_actor_id) =
        publish_actor(&actor, company_id)?;
    // Strict allowlist body (E39-8): unknown keys 422 before
    // anything else reads the wire.
    let Some(object) = body.as_object() else {
        return Err(ApiError::validation("request body must be an object"));
    };
    for key in object.keys() {
        if !CREATE_ALLOWED_FIELDS.contains(&key.as_str()) {
            return Err(ApiError::validation(format!("unknown field: {key}")));
        }
    }
    // repositoryUrl: trimmed, 1..=2048 chars, https github
    // prefix (owner/repo/branch resolution is scan-owned).
    let repository_url_raw = body
        .get("repositoryUrl")
        .ok_or_else(|| ApiError::validation("repositoryUrl is required"))?
        .as_str()
        .ok_or_else(|| ApiError::validation("repositoryUrl must be a string"))?;
    let repository_url = repository_url_raw.trim().to_string();
    let url_chars = repository_url.chars().count();
    if url_chars == 0 || url_chars > 2048 {
        return Err(ApiError::validation(
            "repositoryUrl must be between 1 and 2048 characters",
        ));
    }
    if !repository_url
        .to_lowercase()
        .starts_with("https://github.com/")
    {
        return Err(ApiError::validation(
            "repositoryUrl must be an https://github.com/ URL",
        ));
    }
    // packageMode: skills | repository.
    let package_mode = match body.get("packageMode") {
        None => None,
        Some(Value::String(text)) if text == "skills" => Some(PackageMode::Skills),
        Some(Value::String(text)) if text == "repository" => Some(PackageMode::Repository),
        Some(_) => {
            return Err(ApiError::validation(
                "packageMode must be one of: skills, repository",
            ));
        }
    };
    // trackingRef: trimmed, 1..=255 chars.
    let tracking_ref = match body.get("trackingRef") {
        None => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim().to_string();
            let chars = trimmed.chars().count();
            if chars == 0 || chars > paperclip_db::MAX_GITHUB_SKILL_REF_CHARS {
                return Err(ApiError::validation(
                    "trackingRef must be between 1 and 255 characters",
                ));
            }
            if !paperclip_db::is_valid_github_skill_tracking_ref(&trimmed) {
                return Err(ApiError::validation(
                    "trackingRef must be a valid GitHub branch, tag, or commit",
                ));
            }
            Some(trimmed)
        }
        Some(_) => return Err(ApiError::validation("trackingRef must be a string")),
    };
    // The production resolver treats a wire connectionId as a pinned
    // candidate. Only that path can stamp a company-validated wire ID.
    let body_connection_id = match body.get("connectionId").filter(|v| !v.is_null()) {
        None => None,
        Some(Value::String(text)) => Some(
            Uuid::parse_str(text)
                .map_err(|_| ApiError::validation("connectionId must be a UUID"))?,
        ),
        Some(_) => return Err(ApiError::validation("connectionId must be a UUID")),
    };
    // commitSha: required ^[a-f0-9]{40}$/i, passed verbatim.
    let commit_sha = body
        .get("commitSha")
        .ok_or_else(|| ApiError::validation("commitSha is required"))?
        .as_str()
        .filter(|text| text.len() == 40 && text.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| ApiError::validation("commitSha must be a 40-character hex string"))?
        .to_string();
    let selected_paths = parse_repo_path_array(&body, "selectedPaths", true)?;
    let excluded_folders = parse_repo_path_array(&body, "excludedFolders", false)?;
    // Pre-scan authorize (E39-11 step 1).
    assert_skill_import_authorized(
        &state.store,
        &actor,
        company_id,
        "skills.import",
        &json!({"sourceType": "git", "sourceLocator": repository_url}),
    )
    .await?;
    // Plain scan (no package fallback on create). Phase
    // 41 E41-12/E41-11: production slot untouched →
    // authorize candidates, fence the wire pin, scan via
    // the E41-8 loop; fake-assigned slot → today's slot
    // path exactly. Stamp ids are the CHOSEN reader's
    // (E41-14), never the slot's.
    let (scan, chosen_connection_id, chosen_grant_id): (
        ScannedSkillSource,
        Option<String>,
        Option<String>,
    ) = if skill_scan_resolved(&state) {
        let (provider, candidates) =
            resolve_candidates(&state, &actor, company_id, body_connection_id).await?;
        if let Some(pinned) = body_connection_id {
            fence_pinned_connection(&state, company_id, pinned).await?;
        }
        let caller = scan_caller(&actor, company_id);
        let ctx = SkillScanFallback {
            store: &state.store,
            provider: &provider,
            shared: &state.skill_scan_shared,
            base_url: &state.config.github_api_base_url,
            caller: &caller,
            actor: &actor,
        };
        let audit = std::sync::Arc::clone(&state.skill_scan.audit);
        let options = ScanOptions::default();
        scan_with_fallback(
            &ctx,
            candidates,
            |reader: std::sync::Arc<dyn GitHubRead>| {
                let input = ScanInput {
                    package_mode,
                    repository_url: repository_url.clone(),
                    tracking_ref: tracking_ref.clone(),
                    commit_sha: Some(commit_sha.clone()),
                    only_skill_path: None,
                };
                let audit = std::sync::Arc::clone(&audit);
                let options = options.clone();
                async move { scan_github_skills(&input, &*reader, &*audit, &options).await }
            },
        )
        .await
        .map_err(scan_api_error)?
    } else {
        let scan = scan_github_skills(
            &ScanInput {
                package_mode,
                repository_url: repository_url.clone(),
                tracking_ref,
                commit_sha: Some(commit_sha),
                only_skill_path: None,
            },
            &*state.skill_scan.github,
            &*state.skill_scan.audit,
            &ScanOptions::default(),
        )
        .await
        .map_err(scan_api_error)?;
        let connection_id = scan.connection_id.clone();
        let grant_id = state.skill_scan.github.grant_id().map(str::to_owned);
        (scan, connection_id, grant_id)
    };
    // Mint the source id up front so per-skill keys are
    // computable pre-publish (E39-11 step 3).
    let source_id = Uuid::new_v4();
    let selected_set: std::collections::HashSet<&str> =
        selected_paths.iter().map(String::as_str).collect();
    for skill in &scan.skills {
        if selected_set.contains(skill.path.as_str()) && skill.error.is_none() {
            let skill_key =
                new_skill_key(&scan.repository_id, source_id, 0, &skill.path, &skill.name);
            assert_skill_import_authorized(
                &state.store,
                &actor,
                company_id,
                "skills.import",
                &json!({
                    "sourceType": "git",
                    "sourceLocator": scan.repository_url,
                    "skillKey": skill_key,
                }),
            )
            .await?;
        }
    }
    let package_mode_str = match scan.package_mode {
        Some(PackageMode::Repository) => "repository",
        _ => "skills",
    };
    let refresh_local_trusted = matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    );
    let target = PublishSourceTarget::Insert(NewSkillSourceForPublish {
        id: source_id,
        repository_id: Some(scan.repository_id.clone()),
        repository_url: scan.repository_url.clone(),
        full_name: scan.full_name.clone(),
        package_mode: package_mode_str.to_string(),
        tracking_ref: scan.tracking_ref.clone(),
        // Stamp both IDs from the winning reader. The wire pin is only a
        // candidate filter and cannot supply half of the persisted pair.
        connection_id: chosen_connection_id,
        access_scope: "company".to_string(),
        import_new_skills: true,
        refresh_user_id: Some(audit_actor_id.clone()),
        refresh_agent_id: None,
        refresh_local_trusted,
        refresh_grant_id: chosen_grant_id.clone(),
    });
    let outcome = publish_skill_source_scan(
        &state.store,
        crate::services::skill_publish::PublishServiceInput {
            authorized_skill_ids: Some(Default::default()),
            company_id,
            target,
            scan,
            selected_paths,
            excluded_folders,
            selection_reviewed: true,
            actor: publish_actor_value,
            audit_actor_type,
            audit_actor_id,
            chosen_grant_id,
        },
    )
    .await
    .map_err(ApiError::from)?;
    // 201 source = widened detail re-read post-publish
    // (E39-13/E39-21 shared projection).
    let row = state
        .store
        .get_company_skill_source_any_scope(company_id, source_id)
        .await?
        .ok_or_else(|| ApiError::internal("created skill source missing on re-read"))?;
    let source = detail_json(&state.store, company_id, &row).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "source": source,
            "imported": outcome.imported.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
            "updated": outcome.updated.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
            "unchanged": outcome.unchanged,
            "warnings": outcome.warnings,
        })),
    ))
}
