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
//! W3-31 S1a adds coded `assertCanMutateCompanySkills`
//! guards, discover (JSON + NDJSON), preview and branches
//! (repositories split to S1b; selection/refresh/disconnect
//! and update routes follow in S2/S3). Legacy GitHub reads
//! route through the reader seam with sanitized 422s (plan
//! D11: TS leaks URLs/statuses; we consciously do not
//! replicate the leak).
//! W3-31 S2 adds selection save / manual refresh /
//! disconnect: disconnect copy-mode conversion to managed
//! editable copies is deferred loud to W3-31b (skills are
//! retained untouched; tracking removal matches upstream).
//! W3-31 S4 makes scan fallback status-keyed
//! (`ScanError::Http` carries provider status; 401-only
//! forced refresh; Detailed 422 bodies).

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::header;
use axum::response::{IntoResponse as _, Response};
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
    CandidateDescriptor, SkillScanFallback, resolve_candidate_descriptors, resolve_github_readers,
    scan_caller, scan_with_fallback,
};
use crate::services::skill_publish::{
    new_skill_key, publish_actor, publish_skill_source_scan, scan_api_error,
};
use crate::services::skill_scan::{
    GitHubRead, PackageMode, ScanInput, ScanOptions, ScanUpdate, ScannedSkillSource,
    scan_github_skills, scan_github_skills_with_package_fallback,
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
            "/api/companies/{companyId}/skill-sources/repositories",
            get(list_skill_source_repositories),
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
            "/api/companies/{companyId}/skill-sources/discover",
            post(discover_skill_source),
        )
        .route(
            "/api/companies/{companyId}/skill-sources/preview",
            post(preview_skill_source_file),
        )
        .route(
            "/api/companies/{companyId}/skill-sources/{sourceId}/branches",
            get(list_skill_source_branches),
        )
        .route(
            "/api/companies/{companyId}/skill-sources/{sourceId}/refresh",
            post(refresh_skill_source_manual),
        )
        .route(
            "/api/companies/{companyId}/skill-sources/{sourceId}",
            get(get_skill_source_detail)
                .patch(patch_skill_source_selection)
                .delete(delete_skill_source_disconnect),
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
/// RFC3339 now stamp shared with the catalog audit route.
pub(crate) fn fmt_rfc3339_now() -> String {
    fmt_time(OffsetDateTime::now_utc())
}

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

// ── W3-31 S1a: coded mutate guard + discovery edge ──

const PREVIEW_FILE_CAP_BYTES: usize = 64 * 1024;

/// TS `assertCanMutateCompanySkills` (skill-sources.ts:106):
/// board actors pass (company-admin owns policy keys); agent
/// actors go through company skill policy `evaluate` with
/// action `skills.import`, denial answering the raw
/// `skill_policy_denied` envelope. The raw bodies ride as
/// `Response` (not `ApiError`) since the coded envelope is
/// not the house error shape.
pub(crate) async fn assert_can_mutate_company_skills(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    resource: &Value,
) -> Result<(), Response> {
    use crate::services::skill_policy::{SkillPolicyPrincipal, evaluate};
    // TS platform decide fast-fail (skill_config:update):
    // legacy missing-grant denials fall through to policy;
    // invariants answer coded 403s.
    let (principal_type, principal_id, responsible_user_id) = match actor {
        Actor::Board { user_id, .. } => {
            let id = if user_id.is_nil() {
                "local-board".to_owned()
            } else {
                user_id.to_string()
            };
            ("user", id, None)
        }
        Actor::Agent {
            agent_id,
            responsible_user_id,
            ..
        } => (
            "agent",
            agent_id.to_string(),
            // D1 filter aligned with `http_actor` (blank /
            // `local-board` / `unknown` = no person).
            Some(responsible_user_id.trim())
                .filter(|id| !id.is_empty() && *id != "local-board" && *id != "unknown")
                .map(ToOwned::to_owned),
        ),
        Actor::None => {
            return Err(ApiError::unauthorized("Authentication required").into_response());
        }
    };
    let inputs = state
        .store
        .load_authorization_inputs(
            company_id,
            principal_type,
            &principal_id,
            responsible_user_id.as_deref(),
            None,
        )
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    let decision = decide(
        &crate::services::authorization::http_actor(actor),
        DecideAction::SkillConfigUpdate,
        &DecideResource::Company { company_id },
        &inputs,
    );
    if !decision.allowed
        && !matches!(
            decision.reason,
            "deny_no_grant" | "deny_missing_consent" | "deny_missing_grant"
        )
    {
        let code = if decision.reason == "deny_company_boundary" {
            "skill_company_boundary_denied"
        } else {
            "skill_actor_restricted"
        };
        return Err(json_response(
            StatusCode::FORBIDDEN,
            json!({
                "error": decision.explanation,
                "code": code,
                "reason": "platform_invariant",
            }),
        ));
    }
    let policy = state
        .store
        .get_skill_policy(company_id)
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    let principal = if principal_type == "agent" {
        let agent_id = Uuid::parse_str(&principal_id).unwrap_or_else(|_| Uuid::nil());
        let role = state
            .store
            .get_agent(agent_id)
            .await
            .ok()
            .map(|row| row.role.as_str().to_owned());
        SkillPolicyPrincipal::agent(principal_id, role)
    } else {
        SkillPolicyPrincipal::board(principal_id)
    };
    let verdict = evaluate(&policy, &principal, action, resource);
    if verdict.get("allowed").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    let mut body = json!({
        "error": "Skill action denied by company policy",
        "code": "skill_policy_denied",
        "reason": verdict.get("reason").cloned().unwrap_or(Value::Null),
    });
    if let Some(remediation) = verdict
        .get("remediation")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        body["remediation"] = json!(remediation);
    }
    Err(json_response(StatusCode::FORBIDDEN, body))
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// Param guard shared by the :sourceId routes: source must
/// exist company-wide AND be visible (TS param guard before
/// ApiError; absent/invisible → 404 without period).
async fn assert_source_param_visible(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    source_id: Uuid,
) -> Result<CompanySkillSourceDetailRow, ApiError> {
    crate::services::skill_access::assert_source_visible(
        &state.store,
        Some(actor),
        company_id,
        source_id,
    )
    .await?;
    state
        .store
        .get_company_skill_source_any_scope(company_id, source_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Skill source not found"))
}

// ── schema validators (validateWithSchema bodies) ──

struct DiscoveryBody {
    repository_url: String,
    package_mode: Option<PackageMode>,
    tracking_ref: Option<String>,
    connection_id: Option<Uuid>,
}

fn parse_discovery_body(body: &Value) -> Result<DiscoveryBody, ApiError> {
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
    let tracking_ref = match body.get("trackingRef") {
        None => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim().to_string();
            let chars = trimmed.chars().count();
            if chars == 0 || chars > 255 {
                return Err(ApiError::validation(
                    "trackingRef must be between 1 and 255 characters",
                ));
            }
            Some(trimmed)
        }
        Some(_) => return Err(ApiError::validation("trackingRef must be a string")),
    };
    let connection_id = match body.get("connectionId").filter(|v| !v.is_null()) {
        None => None,
        Some(Value::String(text)) => Some(
            Uuid::parse_str(text)
                .map_err(|_| ApiError::validation("connectionId must be a UUID"))?,
        ),
        Some(_) => return Err(ApiError::validation("connectionId must be a UUID")),
    };
    Ok(DiscoveryBody {
        repository_url,
        package_mode,
        tracking_ref,
        connection_id,
    })
}

fn file_json(f: &crate::services::skill_scan::InspectionFile) -> Value {
    json!({
        "path": f.path,
        "kind": f.kind,
        "sizeBytes": f.size_bytes,
        "encoding": if f.encoding == "base64" { "base64" } else { "utf8" },
        "executable": f.executable,
    })
}

fn candidates_json(scanned: &ScannedSkillSource) -> Value {
    let package_mode = scanned.package_mode.map(|mode| match mode {
        PackageMode::Skills => "skills",
        PackageMode::Repository => "repository",
    });
    let mut out = json!({
        "connectionId": scanned.connection_id,
        "repositoryId": scanned.repository_id,
        "repositoryUrl": scanned.repository_url,
        "fullName": scanned.full_name,
        "trackingRef": scanned.tracking_ref,
        "commitSha": scanned.commit_sha,
        "candidates": scanned.candidates.iter().map(|c| json!({
            "inspection": json!({
                "commitSha": c.inspection.commit_sha,
                "files": c.inspection.files.iter().map(file_json).collect::<Vec<_>>(),
                "requirements": c.inspection.requirements,
                "references": c.inspection.references.iter().map(|r| json!({
                    "fromPath": r.from_path,
                    "target": r.target,
                    "resolvedPath": r.resolved_path,
                    "kind": r.kind,
                })).collect::<Vec<_>>(),
                "warnings": c.inspection.warnings,
            }),
            "path": c.path,
            "name": c.name,
            "description": c.description,
            "fileCount": c.file_count,
            "error": c.error,
            "warnings": c.warnings,
        })).collect::<Vec<_>>(),
        "warnings": scanned.warnings,
    });
    if let Some(mode) = package_mode {
        out["packageMode"] = json!(mode);
    }
    let repository_package = scanned.repository_package.as_ref().map(|pkg| {
        json!({
            "files": pkg.files.iter().map(file_json).collect::<Vec<_>>(),
            "requirements": pkg.requirements,
            "skillPaths": pkg.skill_paths,
            "error": pkg.error,
            "warnings": pkg.warnings,
        })
    });
    out["repositoryPackage"] = json!(repository_package);
    out
}

fn update_line(update: &ScanUpdate) -> String {
    let value = match update {
        ScanUpdate::Progress(progress) => {
            let mut line = json!({
                "type": "progress",
                "phase": progress.phase,
                "totalSkills": progress.total_skills,
                "checkedSkills": progress.checked_skills,
                "currentPath": progress.current_path,
                "checkedFiles": progress.checked_files,
                "totalFiles": progress.total_files,
            });
            if let Some(download) = &progress.download {
                let mut dl = json!({
                    "stage": download.stage,
                    "percent": download.percent,
                });
                if let Some(received) = download.received_bytes {
                    dl["receivedBytes"] = json!(received);
                }
                line["download"] = dl;
            }
            line
        }
        ScanUpdate::Candidate(candidate) => json!({
            "type": "candidate",
            "candidate": {
                "path": candidate.path,
                "name": candidate.name,
                "description": candidate.description,
                "fileCount": candidate.file_count,
                "error": candidate.error,
            },
        }),
    };
    format!("{value}\n")
}

fn ndjson_stream(receiver: tokio::sync::mpsc::UnboundedReceiver<String>) -> Response {
    let stream = futures::stream::unfold(receiver, |mut rx| async move {
        rx.recv().await.map(|line| {
            let item: Result<Vec<u8>, std::convert::Infallible> = Ok(line.into_bytes());
            (item, rx)
        })
    });
    let mut response = Body::from_stream(stream).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        "application/x-ndjson".parse().unwrap(),
    );
    headers.insert(
        header::CACHE_CONTROL,
        "no-cache, no-transform".parse().unwrap(),
    );
    headers.insert(
        header::HeaderName::from_static("x-accel-buffering"),
        "no".parse().unwrap(),
    );
    response
}

pub(crate) enum SourceEdgeError {
    Api(ApiError),
    Raw(Response),
}

impl From<ApiError> for SourceEdgeError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl axum::response::IntoResponse for SourceEdgeError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(error) => error.into_response(),
            Self::Raw(response) => response,
        }
    }
}

fn error_message(error: &ApiError) -> String {
    match error {
        ApiError::NotFound(m)
        | ApiError::Conflict(m)
        | ApiError::Unauthorized(m)
        | ApiError::Forbidden(m)
        | ApiError::Validation(m)
        | ApiError::BadRequest(m)
        | ApiError::TooManyRequests(m)
        | ApiError::PayloadTooLarge(m)
        | ApiError::UnsupportedMediaType(m) => m.clone(),
        ApiError::Detailed { message, .. } => message.clone(),
        ApiError::Internal(_) | ApiError::IssuePaused { .. } => {
            "Repository scan interrupted. Try again.".to_owned()
        }
    }
}

/// Reader resolution for single-read source routes
/// (W3-31 S3): resolved candidates when the production
/// slot is installed, else the assigned slot reader.
pub(crate) async fn source_readers(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    pinned_connection_id: Option<Uuid>,
) -> Result<Vec<std::sync::Arc<dyn GitHubRead>>, ApiError> {
    if skill_scan_resolved(state) {
        let caller = scan_caller(actor, company_id);
        let provider = global_provider(&state.config).map_err(|err| {
            tracing::error!(error = %err, "secret provider unavailable");
            ApiError::internal("secret provider unavailable")
        })?;
        let readers = resolve_github_readers(
            &state.store,
            &provider,
            &state.skill_scan_shared,
            &state.config.github_api_base_url,
            &caller,
            actor,
            pinned_connection_id,
            None,
        )
        .await
        .map_err(scan_api_error)?;
        Ok(readers
            .into_iter()
            .map(|resolved| resolved.reader)
            .collect())
    } else {
        Ok(vec![std::sync::Arc::clone(&state.skill_scan.github)])
    }
}

/// Shared scan runner for discover/preview (create-seam
/// copy, but the package-fallback scan TS uses here).
pub(crate) async fn run_source_scan(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    input: ScanInput,
    connection_id: Option<Uuid>,
    options: ScanOptions,
) -> Result<(ScannedSkillSource, Option<String>, Option<String>), ApiError> {
    if skill_scan_resolved(state) {
        let (provider, candidates) =
            resolve_candidates(state, actor, company_id, connection_id).await?;
        if let Some(pinned) = connection_id {
            fence_pinned_connection(state, company_id, pinned).await?;
        }
        let caller = scan_caller(actor, company_id);
        let ctx = SkillScanFallback {
            store: &state.store,
            provider: &provider,
            shared: &state.skill_scan_shared,
            base_url: &state.config.github_api_base_url,
            caller: &caller,
            actor,
        };
        let audit = std::sync::Arc::clone(&state.skill_scan.audit);
        let (scan, conn, grant) = scan_with_fallback(&ctx, candidates, |reader| {
            let input = input.clone();
            let audit = std::sync::Arc::clone(&audit);
            let options = options.clone();
            async move {
                scan_github_skills_with_package_fallback(&input, &*reader, &*audit, &options).await
            }
        })
        .await
        .map_err(scan_api_error)?;
        Ok((scan, conn, grant))
    } else {
        let scan = scan_github_skills_with_package_fallback(
            &input,
            &*state.skill_scan.github,
            &*state.skill_scan.audit,
            &options,
        )
        .await
        .map_err(scan_api_error)?;
        let conn = scan.connection_id.clone();
        let grant = state.skill_scan.github.grant_id().map(str::to_owned);
        Ok((scan, conn, grant))
    }
}

fn discovery_scan_input(
    body: &DiscoveryBody,
    commit_sha: Option<String>,
    only_skill_path: Option<String>,
) -> ScanInput {
    ScanInput {
        package_mode: body.package_mode,
        repository_url: body.repository_url.clone(),
        tracking_ref: body.tracking_ref.clone(),
        commit_sha,
        only_skill_path,
    }
}

async fn discover_skill_source(
    State(state): State<AppState>,
    actor: Actor,
    headers: axum::http::HeaderMap,
    Path(company_id_raw): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, SourceEdgeError> {
    let parsed = parse_discovery_body(&body)?;
    let company_id = parse_company(&company_id_raw)?;
    actor.require_company(company_id)?;
    assert_can_mutate_company_skills(
        &state,
        &actor,
        company_id,
        "skills.import",
        &json!({"sourceType": "git", "sourceLocator": parsed.repository_url}),
    )
    .await
    .map_err(SourceEdgeError::Raw)?;
    let wants_ndjson = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/x-ndjson"));
    let input = discovery_scan_input(&parsed, None, None);
    if !wants_ndjson {
        let options = ScanOptions {
            retain_files: false,
            ..ScanOptions::default()
        };
        let (scan, _, _) = run_source_scan(
            &state,
            &actor,
            company_id,
            input,
            parsed.connection_id,
            options,
        )
        .await?;
        return Ok(Json(candidates_json(&scan)).into_response());
    }
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
    let progress_sender = sender.clone();
    let options = ScanOptions {
        retain_files: false,
        on_progress: Some(std::sync::Arc::new(move |update: ScanUpdate| {
            let _ = progress_sender.send(update_line(&update));
        })),
        ..ScanOptions::default()
    };
    let task_state = state.clone();
    tokio::spawn(async move {
        match run_source_scan(
            &task_state,
            &actor,
            company_id,
            input,
            parsed.connection_id,
            options,
        )
        .await
        {
            Ok((scan, _, _)) => {
                let complete = json!({"type": "complete", "discovery": candidates_json(&scan)});
                let _ = sender.send(format!("{complete}\n"));
            }
            Err(error) => {
                let status = error.status().as_u16();
                let message = error_message(&error);
                let event = json!({"type": "error", "status": status, "error": message});
                let _ = sender.send(format!("{event}\n"));
            }
        }
    });
    Ok(ndjson_stream(receiver))
}

fn parse_repo_path_value(body: &Value, key: &str) -> Result<String, ApiError> {
    let text = body
        .get(key)
        .ok_or_else(|| ApiError::validation(format!("{key} is required")))?
        .as_str()
        .ok_or_else(|| ApiError::validation(format!("{key} must be a string")))?;
    if text.len() > 4096
        || text.starts_with('/')
        || text.contains('\\')
        || text.contains('\0')
        || text.split('/').any(|part| part == ".." || part == ".")
    {
        return Err(ApiError::validation(format!(
            "{key} is an invalid repository path"
        )));
    }
    Ok(text.to_owned())
}

async fn preview_skill_source_file(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id_raw): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, SourceEdgeError> {
    let parsed = parse_discovery_body(&body)?;
    let commit_sha = body
        .get("commitSha")
        .ok_or_else(|| ApiError::validation("commitSha is required"))?
        .as_str()
        .filter(|text| text.len() == 40 && text.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| ApiError::validation("commitSha must be a 40-character hex string"))?
        .to_owned();
    let skill_path = parse_repo_path_value(&body, "skillPath")?;
    let lower = skill_path.to_lowercase();
    if !(lower == "skill.md" || lower.ends_with("/skill.md")) {
        return Err(SourceEdgeError::Api(ApiError::validation(
            "skillPath must name a skill.md entrypoint",
        )));
    }
    let file_path = parse_repo_path_value(&body, "filePath")?;
    if file_path.is_empty() {
        return Err(SourceEdgeError::Api(ApiError::validation(
            "filePath is required",
        )));
    }
    let company_id = parse_company(&company_id_raw)?;
    actor.require_company(company_id)?;
    assert_can_mutate_company_skills(
        &state,
        &actor,
        company_id,
        "skills.import",
        &json!({"sourceType": "git", "sourceLocator": parsed.repository_url}),
    )
    .await
    .map_err(SourceEdgeError::Raw)?;
    let input = discovery_scan_input(&parsed, None, Some(skill_path.clone()));
    let options = ScanOptions {
        retain_files: true,
        ..ScanOptions::default()
    };
    let (scan, _, _) = run_source_scan(
        &state,
        &actor,
        company_id,
        input,
        parsed.connection_id,
        options,
    )
    .await?;
    if !scan.commit_sha.eq_ignore_ascii_case(&commit_sha) {
        return Err(SourceEdgeError::Api(ApiError::validation(
            "The preview commit did not match the requested snapshot.",
        )));
    }
    let skill = scan
        .skills
        .iter()
        .find(|candidate| candidate.path == skill_path)
        .ok_or_else(|| ApiError::not_found("Skill package not found at this commit."))?;
    let repository_mode = parsed.package_mode == Some(PackageMode::Repository);
    let file = if repository_mode {
        scan.repository_files
            .as_ref()
            .and_then(|files| files.iter().find(|f| f.path == file_path))
    } else {
        skill.files.iter().find(|f| f.path == file_path)
    };
    let manifest = if repository_mode {
        scan.repository_package
            .as_ref()
            .and_then(|pkg| pkg.files.iter().find(|f| f.path == file_path))
    } else {
        skill.inspection.files.iter().find(|f| f.path == file_path)
    };
    let (Some(file), Some(manifest)) = (file, manifest) else {
        return Err(SourceEdgeError::Api(ApiError::not_found(
            "File is not included in this skill package.",
        )));
    };
    let is_base64 = manifest.encoding == "base64";
    let (content, truncated) = if is_base64 {
        (Value::Null, false)
    } else {
        let text = &file.content;
        let truncated = text.len() > PREVIEW_FILE_CAP_BYTES;
        let mut end = 0usize;
        for (index, _) in text.char_indices() {
            if index > PREVIEW_FILE_CAP_BYTES {
                break;
            }
            end = index;
        }
        if text.len() <= PREVIEW_FILE_CAP_BYTES {
            end = text.len();
        }
        (json!(&text[..end]), truncated)
    };
    Ok(Json(json!({
        "file": file_json(manifest),
        "content": content,
        "truncated": truncated,
        "commitSha": scan.commit_sha,
    }))
    .into_response())
}

fn branch_name_valid(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= 255
        && !value
            .chars()
            .any(|c| (c as u32) < 0x20 || (c as u32) == 0x7f)
}

async fn list_skill_source_branches(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id_raw, source_id_raw)): Path<(String, String)>,
    query: axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Response, SourceEdgeError> {
    let connection_id = match query.get("connectionId") {
        None => None,
        Some(text) => Some(
            Uuid::parse_str(text)
                .map_err(|_| ApiError::validation("connectionId must be a UUID"))?,
        ),
    };
    let company_id = parse_company(&company_id_raw)?;
    actor.require_company(company_id)?;
    let source_uuid = Uuid::parse_str(&source_id_raw)
        .map_err(|_| ApiError::not_found("Skill source not found"))?;
    let row = assert_source_param_visible(&state, &actor, company_id, source_uuid).await?;
    assert_can_mutate_company_skills(
        &state,
        &actor,
        company_id,
        "skills.edit",
        &json!({"sourceType": "git", "sourceLocator": row.repository_url}),
    )
    .await
    .map_err(SourceEdgeError::Raw)?;
    let full_name = row
        .full_name
        .clone()
        .ok_or_else(|| ApiError::validation("Skill source is missing its GitHub repository"))?;
    let pinned = connection_id.or_else(|| {
        row.connection_id
            .as_deref()
            .and_then(|text| Uuid::parse_str(text).ok())
    });
    let readers: Vec<std::sync::Arc<dyn GitHubRead>> = if skill_scan_resolved(&state) {
        let caller = scan_caller(&actor, company_id);
        let provider = global_provider(&state.config).map_err(|err| {
            tracing::error!(error = %err, "secret provider unavailable");
            ApiError::internal("secret provider unavailable")
        })?;
        resolve_github_readers(
            &state.store,
            &provider,
            &state.skill_scan_shared,
            &state.config.github_api_base_url,
            &caller,
            &actor,
            pinned,
            None,
        )
        .await
        .map_err(scan_api_error)?
        .into_iter()
        .map(|resolved| resolved.reader)
        .collect()
    } else {
        vec![std::sync::Arc::clone(&state.skill_scan.github)]
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut last_error: Option<crate::services::skill_scan::ScanError> = None;
    for reader in &readers {
        let repository = match reader
            .api_path(&format!("/repos/{full_name}"), &cancel)
            .await
        {
            Ok(value) => value,
            Err(err) => {
                last_error = Some(err);
                continue;
            }
        };
        if let Some(expected) = row.repository_id.as_deref()
            && repository
                .get("id")
                .and_then(Value::as_i64)
                .map(|id| id.to_string())
                != Some(expected.to_owned())
        {
            return Err(SourceEdgeError::Api(ApiError::conflict(
                "The repository at this URL has changed identity. Add it as a new source.",
            )));
        }
        let default_branch = repository
            .get("default_branch")
            .and_then(Value::as_str)
            .filter(|name| branch_name_valid(name))
            .ok_or_else(|| {
                ApiError::validation("GitHub returned an invalid default branch. Try again.")
            })?
            .to_owned();
        let listing = match reader
            .api_path(
                &format!("/repos/{full_name}/branches?per_page=100&page=1"),
                &cancel,
            )
            .await
        {
            Ok(value) => value,
            Err(err) => {
                last_error = Some(err);
                continue;
            }
        };
        let items = listing.as_array().ok_or_else(|| {
            ApiError::validation("GitHub returned an invalid branch list. Try again.")
        })?;
        let mut names: Vec<String> = vec![default_branch.clone()];
        for item in items.iter().take(100) {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| branch_name_valid(name))
                .ok_or_else(|| {
                    ApiError::validation("GitHub returned an invalid branch list. Try again.")
                })?;
            if !names.iter().any(|existing| existing == name) {
                names.push(name.to_owned());
            }
        }
        let branches: Vec<Value> = names
            .iter()
            .map(|name| json!({"name": name, "isDefault": name == &default_branch}))
            .collect();
        return Ok(Json(json!({
            "defaultBranch": default_branch,
            "branches": branches,
            "truncated": items.len() >= 100,
        }))
        .into_response());
    }
    Err(SourceEdgeError::Api(scan_api_error(last_error.unwrap_or(
        crate::services::skill_scan::ScanError::Unprocessable(
            "GitHub returned an invalid branch list. Try again.".to_owned(),
        ),
    ))))
}

// ── W3-31 S1b: GitHub repository catalog ──

fn github_repo_id(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) if n.as_i64().is_some_and(|v| v > 0) => Some(n.to_string()),
        Value::String(text)
            if !text.is_empty()
                && text.len() <= 31
                && text.starts_with(|c: char| ('1'..='9').contains(&c))
                && text.chars().all(|c| c.is_ascii_digit()) =>
        {
            Some(text.clone())
        }
        _ => None,
    }
}

fn valid_full_name(value: &str) -> bool {
    let Some((owner, repo)) = value.split_once('/') else {
        return false;
    };
    let owner_ok = !owner.is_empty()
        && owner
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let repo_ok = !repo.is_empty()
        && repo != "."
        && repo != ".."
        && repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    owner_ok && repo_ok
}

fn can_browse_grant(
    grant: &paperclip_db::ConnectionGrantRow,
    user_id: Option<&str>,
    active_member: bool,
    audience: &[String],
) -> bool {
    if grant.status != "active" {
        return false;
    }
    match grant.kind.as_str() {
        "user" => user_id.is_some() && active_member && grant.subject_user_id.as_deref() == user_id,
        "organization" => {
            active_member
                && (audience.is_empty()
                    || user_id.is_some_and(|user| audience.iter().any(|a| a == user)))
        }
        _ => false,
    }
}

fn merge_catalog_row(
    repositories: &mut std::collections::BTreeMap<String, Value>,
    row: Value,
    connection_name: &str,
    connection_id: Uuid,
) {
    let id = row["id"].as_str().unwrap_or_default().to_owned();
    let previous = repositories.remove(&id);
    let mut merged = row;
    merged["url"] = json!(format!(
        "https://github.com/{}",
        merged["fullName"].as_str().unwrap_or("")
    ));
    let mut connections: Vec<Value> = previous
        .as_ref()
        .and_then(|p| p.get("connections"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !connections
        .iter()
        .any(|c| c.as_str() == Some(connection_name))
    {
        connections.push(json!(connection_name));
    }
    merged["connections"] = json!(connections);
    let mut connection_ids: Vec<Value> = previous
        .as_ref()
        .and_then(|p| p.get("connectionIds"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let id_value = json!(connection_id.to_string());
    if !connection_ids.contains(&id_value) {
        connection_ids.push(id_value);
    }
    merged["connectionIds"] = json!(connection_ids);
    repositories.insert(id, merged);
}

async fn load_token_repositories(
    reader: &dyn GitHubRead,
) -> Result<Vec<Value>, crate::services::skill_scan::ScanError> {
    use crate::services::skill_scan::ScanError;
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut repositories = Vec::new();
    let mut page = 1u32;
    loop {
        let value = reader
            .api_path(&format!("/user/repos?per_page=100&page={page}"), &cancel)
            .await?;
        let Some(rows) = value.as_array() else {
            return Err(ScanError::Unprocessable(
                "GitHub returned invalid repositories".to_owned(),
            ));
        };
        for row in rows {
            let Some(id) = row.get("id").and_then(github_repo_id) else {
                return Err(ScanError::Unprocessable(
                    "GitHub returned invalid repository metadata".to_owned(),
                ));
            };
            let Some(full_name) = row.get("full_name").and_then(Value::as_str) else {
                return Err(ScanError::Unprocessable(
                    "GitHub returned invalid repository metadata".to_owned(),
                ));
            };
            if !valid_full_name(full_name) {
                return Err(ScanError::Unprocessable(
                    "GitHub returned invalid repository metadata".to_owned(),
                ));
            }
            let mut entry = json!({"id": id, "fullName": full_name});
            let owner_type = row
                .get("owner")
                .and_then(Value::as_object)
                .and_then(|owner| owner.get("type"))
                .and_then(Value::as_str);
            match owner_type {
                Some("Organization") => entry["ownerType"] = json!("organization"),
                Some("User") => entry["ownerType"] = json!("personal"),
                _ => {}
            }
            if let Some(private) = row.get("private").and_then(Value::as_bool) {
                entry["private"] = json!(private);
            }
            repositories.push(entry);
        }
        if rows.len() < 100 {
            return Ok(repositories);
        }
        page += 1;
    }
}

async fn list_skill_source_repositories(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id_raw): Path<String>,
) -> Result<Response, SourceEdgeError> {
    let company_id = parse_company(&company_id_raw)?;
    actor.require_company(company_id)?;
    // Viewer (TS route): board user/local-trusted, or the
    // agent's responsible user via the tool-context fold.
    let (user_id, local_trusted): (Option<String>, bool) = match &actor {
        Actor::Board {
            user_id, source, ..
        } => (
            (!user_id.is_nil()).then(|| user_id.to_string()),
            matches!(source, BoardSource::LocalImplicit),
        ),
        Actor::Agent {
            responsible_user_id,
            ..
        } => {
            let trimmed = responsible_user_id.trim();
            ((!trimmed.is_empty()).then(|| trimmed.to_owned()), false)
        }
        Actor::None => (None, false),
    };
    let member_active = match &user_id {
        Some(user) => state
            .store
            .find_membership(company_id, "user", user)
            .await
            .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?
            .is_some_and(|row| row.get("status").and_then(Value::as_str) == Some("active")),
        None => false,
    };
    let active_member = local_trusted || member_active;
    let connections = state
        .store
        .list_tool_connections(company_id)
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
    let mut repositories: std::collections::BTreeMap<String, Value> =
        std::collections::BTreeMap::new();
    let mut usable: Vec<Value> = Vec::new();
    let mut connection_count = 0usize;
    let mut failed_connection_count = 0usize;
    for connection in &connections {
        if !connection.enabled || connection.status != "active" {
            continue;
        }
        let config: Value = serde_json::from_str(&connection.config).unwrap_or(Value::Null);
        if config.get("sourceTemplateKey").and_then(Value::as_str) != Some("github") {
            continue;
        }
        let grants = state
            .store
            .list_tool_connection_grants(company_id, connection.id)
            .await
            .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
        let grant_ids: Vec<String> = grants.iter().map(|g| g.id.clone()).collect();
        let members = state
            .store
            .list_connection_grant_members(company_id, &grant_ids)
            .await
            .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
        let available: Vec<&paperclip_db::ConnectionGrantRow> = grants
            .iter()
            .filter(|grant| {
                !(grant.kind == "organization"
                    && matches!(
                        connection.credential_policy.as_str(),
                        "per_user" | "per_agent"
                    ))
            })
            .filter(|grant| {
                let audience: Vec<String> = members
                    .iter()
                    .filter(|m| m.grant_id == grant.id)
                    .map(|m| m.subject_id.clone())
                    .collect();
                can_browse_grant(grant, user_id.as_deref(), active_member, &audience)
            })
            .collect();
        let legacy_shared = grants.is_empty()
            && connection.credential_policy == "shared"
            && (local_trusted || (user_id.is_some() && active_member));
        if available.is_empty() && !legacy_shared {
            continue;
        }
        connection_count += 1;
        usable.push(json!({"id": connection.id.to_string(), "name": connection.name}));
        let readers: Vec<std::sync::Arc<dyn GitHubRead>> = if skill_scan_resolved(&state) {
            let caller = scan_caller(&actor, company_id);
            let provider = global_provider(&state.config).map_err(|err| {
                tracing::error!(error = %err, "secret provider unavailable");
                SourceEdgeError::Api(ApiError::internal("secret provider unavailable"))
            })?;
            resolve_github_readers(
                &state.store,
                &provider,
                &state.skill_scan_shared,
                &state.config.github_api_base_url,
                &caller,
                &actor,
                Some(connection.id),
                None,
            )
            .await
            .map_err(|e| SourceEdgeError::Api(scan_api_error(e)))?
            .into_iter()
            .map(|resolved| resolved.reader)
            .collect()
        } else {
            vec![std::sync::Arc::clone(&state.skill_scan.github)]
        };
        let mut failed = false;
        for reader in &readers {
            match load_token_repositories(reader.as_ref()).await {
                Ok(rows) => {
                    for row in rows {
                        merge_catalog_row(&mut repositories, row, &connection.name, connection.id);
                    }
                }
                Err(_) => failed = true,
            }
        }
        if failed {
            failed_connection_count += 1;
        }
    }
    let mut all: Vec<Value> = repositories.into_values().collect();
    all.sort_by(|a, b| {
        a.get("fullName")
            .and_then(Value::as_str)
            .cmp(&b.get("fullName").and_then(Value::as_str))
    });
    Ok(Json(json!({
        "repositories": all,
        "connections": usable,
        "connectionCount": connection_count,
        "failedConnectionCount": failed_connection_count,
    }))
    .into_response())
}

// ── W3-31 S2: selection save / manual refresh / disconnect ──

pub(crate) struct SelectionBody {
    package_mode: Option<PackageMode>,
    revision: i64,
    selected_paths: Vec<String>,
    excluded_folders: Vec<String>,
    connection_id: Option<Option<Uuid>>,
}

fn parse_selection_body(body: &Value) -> Result<SelectionBody, ApiError> {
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
    let revision = body
        .get("revision")
        .ok_or_else(|| ApiError::validation("revision is required"))?
        .as_i64()
        .filter(|v| *v >= 0)
        .ok_or_else(|| ApiError::validation("revision must be a nonnegative integer"))?;
    let selected_paths = parse_repo_path_array(body, "selectedPaths", true)?;
    let excluded_folders = parse_repo_path_array(body, "excludedFolders", true)?;
    if selected_paths.len() > 10_000 || excluded_folders.len() > 10_000 {
        return Err(ApiError::validation("too many paths"));
    }
    let connection_id = match body.get("connectionId") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) => {
            Some(Some(Uuid::parse_str(text).map_err(|_| {
                ApiError::validation("connectionId must be a UUID")
            })?))
        }
        Some(_) => return Err(ApiError::validation("connectionId must be a UUID")),
    };
    Ok(SelectionBody {
        package_mode,
        revision,
        selected_paths,
        excluded_folders,
        connection_id,
    })
}

fn row_package_mode(row: &CompanySkillSourceDetailRow) -> Option<PackageMode> {
    match row.package_mode.as_str() {
        "repository" => Some(PackageMode::Repository),
        "skills" => Some(PackageMode::Skills),
        _ => None,
    }
}

fn row_excluded_folders(row: &CompanySkillSourceDetailRow) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(&row.excluded_folders).unwrap_or_default()
}

fn setup_identity(actor: &Actor) -> (Option<String>, Option<String>, bool) {
    match actor {
        Actor::Board {
            user_id, source, ..
        } => {
            let user = if user_id.is_nil() {
                "local-board".to_owned()
            } else {
                user_id.to_string()
            };
            (
                Some(user),
                None,
                matches!(source, BoardSource::LocalImplicit),
            )
        }
        Actor::Agent {
            agent_id,
            responsible_user_id,
            ..
        } => {
            // Run-identity D17 interim stamp: person-or-null
            // (D1 filter) + agent id; full capture is step 2.
            (
                crate::routes_issues::d1_person(responsible_user_id),
                Some(agent_id.to_string()),
                false,
            )
        }
        Actor::None => (None, None, false),
    }
}

fn stored_setup_actor(state: &paperclip_db::SkillSourceRefreshState) -> Option<Actor> {
    if state.refresh_local_trusted {
        return Some(Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: false,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        });
    }
    if let Some(agent_id) = state
        .refresh_agent_id
        .as_deref()
        .filter(|id| !id.is_empty())
    {
        let parsed = Uuid::parse_str(agent_id).ok()?;
        return Some(Actor::Agent {
            agent_id: parsed,
            company_id: Uuid::nil(),
            responsible_user_id: state.refresh_user_id.clone().unwrap_or_default(),
            run_id: None,
            relayed_human_user_id: None,
        });
    }
    let user = state
        .refresh_user_id
        .as_deref()
        .filter(|id| !id.is_empty())?;
    let parsed = Uuid::parse_str(user).ok()?;
    Some(Actor::Board {
        user_id: parsed,
        source: BoardSource::Session,
        company_scope: None,
        instance_admin: false,
        memberships: Vec::new(),
        read_only_companies: Vec::new(),
        read_only: false,
        restricted_key: false,
    })
}

async fn authorize_selection_entries(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    row: &CompanySkillSourceDetailRow,
    selected_paths: &[String],
) -> Result<(), Response> {
    let entries = state
        .store
        .list_skill_source_entries(company_id, row.id)
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    for entry in &entries {
        let Some(skill_id_text) = entry.get("skillId").and_then(Value::as_str) else {
            continue;
        };
        let path = entry.get("path").and_then(Value::as_str).unwrap_or("");
        let was_selected = entry.get("selection").and_then(Value::as_str) == Some("selected");
        if was_selected == selected_paths.iter().any(|p| p == path) {
            continue;
        }
        let Ok(skill_uuid) = Uuid::parse_str(skill_id_text) else {
            continue;
        };
        let skill = state
            .store
            .get_company_skill(company_id, skill_uuid)
            .await
            .map_err(|e| ApiError::from(e).into_response())?;
        let key = skill.get("key").and_then(Value::as_str).unwrap_or("");
        assert_can_mutate_company_skills(
            state,
            actor,
            company_id,
            "skills.edit",
            &json!({
                "sourceType": "git",
                "sourceLocator": row.repository_url,
                "skillId": skill_id_text,
                "skillKey": key,
            }),
        )
        .await?;
    }
    Ok(())
}

pub(crate) struct RefreshCoreOutcome {
    pub(crate) imported: Vec<String>,
    pub(crate) updated: Vec<String>,
    pub(crate) unchanged: i64,
    pub(crate) warnings: Vec<Value>,
}

pub(crate) async fn refresh_source_core(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    row: &CompanySkillSourceDetailRow,
    selection: Option<&SelectionBody>,
) -> Result<RefreshCoreOutcome, SourceEdgeError> {
    let action = if selection.is_some() {
        "skills.edit"
    } else {
        "skills.update"
    };
    assert_can_mutate_company_skills(
        state,
        actor,
        company_id,
        action,
        &json!({"sourceType": "git", "sourceLocator": row.repository_url}),
    )
    .await
    .map_err(SourceEdgeError::Raw)?;
    if let Some(selection) = selection {
        authorize_selection_entries(state, actor, company_id, row, &selection.selected_paths)
            .await
            .map_err(SourceEdgeError::Raw)?;
        if selection.revision != row.revision {
            return Err(SourceEdgeError::Api(ApiError::conflict(
                "This source changed. Reload before saving your selection.",
            )));
        }
    }
    let token = Uuid::new_v4().to_string();
    let now = OffsetDateTime::now_utc();
    let claimed = state
        .store
        .claim_skill_source_manual_lease(
            company_id,
            row.id,
            row.revision,
            &token,
            &fmt_time(now),
            &fmt_time(now + time::Duration::minutes(10)),
        )
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
    if !claimed {
        return Err(SourceEdgeError::Api(ApiError::conflict(
            "This source is refreshing or changed. Try again after it finishes.",
        )));
    }
    let outcome =
        refresh_source_scan_publish(state, actor, company_id, row, &token, selection).await;
    match outcome {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            let refresh_state = state
                .store
                .get_skill_source_refresh_state(company_id, row.id)
                .await
                .ok()
                .flatten();
            let failure_count = refresh_state.as_ref().map_or(0, |s| s.failure_count);
            let message = error_message_public(&error);
            let next_sync_at = crate::services::skill_source_worker::skill_source_retry_at(
                None,
                failure_count,
                OffsetDateTime::now_utc(),
            );
            let _ = state
                .store
                .write_skill_source_worker_error(
                    company_id,
                    row.id,
                    &token,
                    row.revision,
                    &message,
                    &next_sync_at,
                )
                .await;
            Err(error)
        }
    }
}

fn error_message_public(error: &SourceEdgeError) -> String {
    match error {
        SourceEdgeError::Api(api) => error_message(api),
        SourceEdgeError::Raw(_) => {
            "Refresh failed. The installed skills were kept. Try again.".to_owned()
        }
    }
}

async fn refresh_source_scan_publish(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    row: &CompanySkillSourceDetailRow,
    token: &str,
    selection: Option<&SelectionBody>,
) -> Result<RefreshCoreOutcome, SourceEdgeError> {
    let package_mode = selection.and_then(|s| s.package_mode).or_else(|| {
        if row.access_scope == "projects" {
            Some(PackageMode::Repository)
        } else {
            row_package_mode(row)
        }
    });
    let requested_connection: Option<Uuid> = match selection.and_then(|s| s.connection_id) {
        Some(Some(uuid)) => Some(uuid),
        Some(None) => None,
        None => row
            .connection_id
            .as_deref()
            .and_then(|text| Uuid::parse_str(text).ok()),
    };
    let input = ScanInput {
        package_mode,
        repository_url: row.repository_url.clone().unwrap_or_default(),
        tracking_ref: row.tracking_ref.clone(),
        commit_sha: None,
        only_skill_path: None,
    };
    let options = ScanOptions {
        retain_files: true,
        ..ScanOptions::default()
    };
    let (scan, chosen_connection, chosen_grant) = run_source_scan(
        state,
        actor,
        company_id,
        input,
        requested_connection,
        options,
    )
    .await
    .map_err(SourceEdgeError::Api)?;
    if let Some(expected) = row.repository_id.as_deref()
        && !expected.is_empty()
        && scan.repository_id != expected
    {
        return Err(SourceEdgeError::Api(ApiError::conflict(
            "The repository at this URL has changed identity. Add it as a new source.",
        )));
    }
    let entries = state
        .store
        .list_skill_source_entries(company_id, row.id)
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
    let mut selected_paths: Vec<String> = match selection {
        Some(selection) => selection.selected_paths.clone(),
        None => entries
            .iter()
            .filter(|e| e.get("selection").and_then(Value::as_str) == Some("selected"))
            .filter_map(|e| e.get("path").and_then(Value::as_str).map(str::to_owned))
            .collect(),
    };
    if selection.is_none() && row.import_new_skills {
        let excluded = row_excluded_folders(row);
        for candidate in &scan.skills {
            if entries
                .iter()
                .any(|e| e.get("path").and_then(Value::as_str) == Some(candidate.path.as_str()))
            {
                continue;
            }
            if excluded.iter().any(|folder| {
                folder.is_empty() || candidate.path.starts_with(&format!("{folder}/"))
            }) {
                continue;
            }
            selected_paths.push(candidate.path.clone());
        }
    }
    // authorizeScan (per selected skill, coded).
    let prev_by_path: std::collections::HashMap<String, Option<String>> = entries
        .iter()
        .filter_map(|e| {
            e.get("path").and_then(Value::as_str).map(|path| {
                (
                    path.to_owned(),
                    e.get("skillId").and_then(Value::as_str).map(str::to_owned),
                )
            })
        })
        .collect();
    for skill in &scan.skills {
        if !selected_paths.contains(&skill.path) || skill.error.is_some() {
            continue;
        }
        let existing = prev_by_path
            .get(&skill.path)
            .and_then(|value| value.as_deref())
            .and_then(|text| Uuid::parse_str(text).ok());
        let (action, resource) = match existing {
            Some(skill_uuid) => {
                let existing_row = state
                    .store
                    .get_company_skill(company_id, skill_uuid)
                    .await
                    .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
                let key = existing_row
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                (
                    "skills.update",
                    json!({
                        "sourceType": "git",
                        "sourceLocator": row.repository_url,
                        "skillId": skill_uuid.to_string(),
                        "skillKey": key,
                    }),
                )
            }
            None => {
                let skill_key = new_skill_key(
                    &scan.repository_id,
                    row.id,
                    row.revision,
                    &skill.path,
                    &skill.name,
                );
                (
                    "skills.import",
                    json!({
                        "sourceType": "git",
                        "sourceLocator": row.repository_url,
                        "skillKey": skill_key,
                    }),
                )
            }
        };
        assert_can_mutate_company_skills(state, actor, company_id, action, &resource)
            .await
            .map_err(SourceEdgeError::Raw)?;
    }
    let (publish_actor_value, audit_actor_type, audit_actor_id) =
        publish_actor(actor, company_id).map_err(SourceEdgeError::Api)?;
    let excluded_folders = selection
        .map(|s| s.excluded_folders.clone())
        .unwrap_or_else(|| row_excluded_folders(row));
    let outcome = publish_skill_source_scan(
        &state.store,
        crate::services::skill_publish::PublishServiceInput {
            company_id,
            target: PublishSourceTarget::Existing {
                source_id: row.id,
                expected_revision: row.revision,
                expected_lease_token: Some(token.to_owned()),
            },
            scan: scan.clone(),
            selected_paths,
            excluded_folders,
            selection_reviewed: selection.is_some(),
            actor: publish_actor_value,
            audit_actor_type,
            audit_actor_id,
            chosen_grant_id: chosen_grant.clone(),
        },
    )
    .await
    .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
    // Post-publish stamps (TS publish arm).
    let (setup_user, setup_agent, setup_local) = setup_identity(actor);
    let stored = state
        .store
        .get_skill_source_refresh_state(company_id, row.id)
        .await
        .ok()
        .flatten();
    let stamp_identity = selection.is_some()
        || stored
            .as_ref()
            .is_some_and(|s| s.refresh_user_id.is_none() && !s.refresh_local_trusted);
    let connection_stamp = chosen_connection
        .clone()
        .or_else(|| requested_connection.map(|uuid| uuid.to_string()));
    let _ = state
        .store
        .stamp_skill_source_selection_setup(
            company_id,
            row.id,
            token,
            selection.is_some(),
            connection_stamp.as_deref(),
            if stamp_identity {
                setup_user.as_deref()
            } else {
                stored.as_ref().and_then(|s| s.refresh_user_id.as_deref())
            },
            if stamp_identity {
                setup_agent.as_deref()
            } else {
                stored.as_ref().and_then(|s| s.refresh_agent_id.as_deref())
            },
            if stamp_identity {
                setup_local
            } else {
                stored.as_ref().is_some_and(|s| s.refresh_local_trusted)
            },
            if stamp_identity {
                chosen_grant.as_deref()
            } else {
                None
            },
        )
        .await;
    Ok(RefreshCoreOutcome {
        imported: outcome.imported.iter().map(|id| id.to_string()).collect(),
        updated: outcome.updated.iter().map(|id| id.to_string()).collect(),
        unchanged: i64::try_from(outcome.unchanged).unwrap_or(i64::MAX),
        warnings: outcome
            .warnings
            .iter()
            .map(|w| json!(w))
            .collect::<Vec<Value>>(),
    })
}

async fn source_row_for_refresh(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    source_uuid: Uuid,
) -> Result<CompanySkillSourceDetailRow, SourceEdgeError> {
    assert_source_param_visible(state, actor, company_id, source_uuid)
        .await
        .map_err(SourceEdgeError::Api)
}

async fn patch_skill_source_selection(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id_raw, source_id_raw)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, SourceEdgeError> {
    let selection = parse_selection_body(&body)?;
    let company_id = parse_company(&company_id_raw)?;
    actor.require_company(company_id)?;
    let source_uuid = Uuid::parse_str(&source_id_raw)
        .map_err(|_| SourceEdgeError::Api(ApiError::not_found("Skill source not found")))?;
    let row = source_row_for_refresh(&state, &actor, company_id, source_uuid).await?;
    let outcome = refresh_source_core(&state, &actor, company_id, &row, Some(&selection)).await?;
    let fresh = state
        .store
        .get_company_skill_source_any_scope(company_id, source_uuid)
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?
        .ok_or_else(|| {
            SourceEdgeError::Api(ApiError::internal(
                "refreshed skill source missing on re-read",
            ))
        })?;
    let source = detail_json(&state.store, company_id, &fresh)
        .await
        .map_err(SourceEdgeError::Api)?;
    Ok(Json(json!({
        "source": source,
        "imported": outcome.imported,
        "updated": outcome.updated,
        "unchanged": outcome.unchanged,
        "warnings": outcome.warnings,
    }))
    .into_response())
}

async fn refresh_skill_source_manual(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id_raw, source_id_raw)): Path<(String, String)>,
) -> Result<Response, SourceEdgeError> {
    let company_id = parse_company(&company_id_raw)?;
    actor.require_company(company_id)?;
    let source_uuid = Uuid::parse_str(&source_id_raw)
        .map_err(|_| SourceEdgeError::Api(ApiError::not_found("Skill source not found")))?;
    let row = source_row_for_refresh(&state, &actor, company_id, source_uuid).await?;
    if !row.enabled {
        return Err(SourceEdgeError::Api(ApiError::conflict(
            "This source is disconnected. Save its selection to reconnect.",
        )));
    }
    // Initiator authorize first (coded), then the stored
    // setup identity dual-authorize when present.
    assert_can_mutate_company_skills(
        &state,
        &actor,
        company_id,
        "skills.update",
        &json!({"sourceType": "git", "sourceLocator": row.repository_url}),
    )
    .await
    .map_err(SourceEdgeError::Raw)?;
    let stored = state
        .store
        .get_skill_source_refresh_state(company_id, row.id)
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
    if let Some(stored) = stored
        && (stored.refresh_user_id.is_some() || stored.refresh_local_trusted)
        && let Some(setup_actor) = stored_setup_actor(&stored)
    {
        crate::services::skill_access::assert_source_visible(
            &state.store,
            Some(&setup_actor),
            company_id,
            row.id,
        )
        .await
        .map_err(|e| {
            if e.status() == StatusCode::NOT_FOUND {
                SourceEdgeError::Api(ApiError::forbidden(
                    "The person who connected this source no longer has project access. Choose another GitHub connection.",
                ))
            } else {
                SourceEdgeError::Api(e)
            }
        })?;
        assert_can_mutate_company_skills(
            &state,
            &setup_actor,
            company_id,
            "skills.update",
            &json!({"sourceType": "git", "sourceLocator": row.repository_url}),
        )
        .await
        .map_err(SourceEdgeError::Raw)?;
    }
    let outcome = refresh_source_core(&state, &actor, company_id, &row, None).await?;
    let fresh = state
        .store
        .get_company_skill_source_any_scope(company_id, source_uuid)
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?
        .ok_or_else(|| {
            SourceEdgeError::Api(ApiError::internal(
                "refreshed skill source missing on re-read",
            ))
        })?;
    let source = detail_json(&state.store, company_id, &fresh)
        .await
        .map_err(SourceEdgeError::Api)?;
    Ok(Json(json!({
        "source": source,
        "imported": outcome.imported,
        "updated": outcome.updated,
        "unchanged": outcome.unchanged,
        "warnings": outcome.warnings,
    }))
    .into_response())
}

async fn delete_skill_source_disconnect(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id_raw, source_id_raw)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, SourceEdgeError> {
    let company_id = parse_company(&company_id_raw)?;
    actor.require_company(company_id)?;
    let revision = body
        .get("revision")
        .ok_or_else(|| SourceEdgeError::Api(ApiError::validation("revision is required")))?
        .as_i64()
        .filter(|v| *v >= 0)
        .ok_or_else(|| {
            SourceEdgeError::Api(ApiError::validation(
                "revision must be a nonnegative integer",
            ))
        })?;
    let mode = body
        .get("skills")
        .and_then(Value::as_str)
        .filter(|value| matches!(*value, "copy" | "delete"))
        .ok_or_else(|| SourceEdgeError::Api(ApiError::validation("skills must be copy or delete")))?
        .to_owned();
    let source_uuid = Uuid::parse_str(&source_id_raw)
        .map_err(|_| SourceEdgeError::Api(ApiError::not_found("Skill source not found.")))?;
    let row = state
        .store
        .get_company_skill_source_any_scope(company_id, source_uuid)
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?
        .ok_or_else(|| SourceEdgeError::Api(ApiError::not_found("Skill source not found.")))?;
    if row.revision != revision {
        return Err(SourceEdgeError::Api(ApiError::conflict(
            "This source changed. Reload before disconnecting.",
        )));
    }
    assert_can_mutate_company_skills(
        &state,
        &actor,
        company_id,
        "skills.edit",
        &json!({"sourceType": "git", "sourceLocator": row.repository_url}),
    )
    .await
    .map_err(SourceEdgeError::Raw)?;
    let entries = state
        .store
        .list_skill_source_entries(company_id, row.id)
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
    let mut skill_ids: Vec<String> = Vec::new();
    for entry in &entries {
        if let Some(skill_id) = entry.get("skillId").and_then(Value::as_str)
            && !skill_ids.iter().any(|existing| existing == skill_id)
        {
            skill_ids.push(skill_id.to_owned());
        }
    }
    for skill_id in &skill_ids {
        let Ok(skill_uuid) = Uuid::parse_str(skill_id) else {
            continue;
        };
        let skill = match state.store.get_company_skill(company_id, skill_uuid).await {
            Ok(skill) => skill,
            Err(_) => continue,
        };
        let key = skill
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let resource = json!({
            "sourceType": "git",
            "sourceLocator": row.repository_url,
            "skillId": skill_id,
            "skillKey": key,
        });
        if mode == "delete" {
            assert_can_mutate_company_skills(
                &state,
                &actor,
                company_id,
                "skills.remove",
                &resource,
            )
            .await
            .map_err(SourceEdgeError::Raw)?;
        } else {
            assert_can_mutate_company_skills(&state, &actor, company_id, "skills.edit", &resource)
                .await
                .map_err(SourceEdgeError::Raw)?;
            assert_can_mutate_company_skills(
                &state,
                &actor,
                company_id,
                "skills.create",
                &resource,
            )
            .await
            .map_err(SourceEdgeError::Raw)?;
        }
    }
    let mut deleted_count = 0i64;
    if mode == "delete" {
        for skill_id in &skill_ids {
            let Ok(skill_uuid) = Uuid::parse_str(skill_id) else {
                continue;
            };
            match state
                .store
                .delete_company_skill_guarded(company_id, skill_uuid)
                .await
            {
                Ok(_) => deleted_count += 1,
                Err(paperclip_db::StoreError::NotFound(_)) => {}
                Err(err) => return Err(SourceEdgeError::Api(ApiError::from(err))),
            }
        }
    }
    // Copy mode conversion (managed editable copies) is
    // deferred loud to the package-storage lane (W3-31b):
    // skills are retained untouched; tracking removal below
    // matches upstream. See module header.
    let removed = state
        .store
        .disconnect_company_skill_source(
            company_id,
            row.id,
            revision,
            row.access_scope == "projects",
            &fmt_time(OffsetDateTime::now_utc()),
        )
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
    if !removed {
        return Err(SourceEdgeError::Api(ApiError::conflict(
            "This source changed. Reload before disconnecting.",
        )));
    }
    let (audit_actor_type, audit_actor_id) = match &actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => {
            ("user".to_owned(), user_id.to_string())
        }
        Actor::Board { .. } => ("user".to_owned(), "local-board".to_owned()),
        Actor::Agent { agent_id, .. } => ("agent".to_owned(), agent_id.to_string()),
        Actor::None => ("user".to_owned(), "local-board".to_owned()),
    };
    let _ = state
        .store
        .log_activity(
            company_id,
            &audit_actor_type,
            &audit_actor_id,
            "company.skill_source_disconnected",
            "company_skill_source",
            &row.id.to_string(),
            None,
            actor.run_id(),
            &json!({
                "skills": mode,
                "skillIds": skill_ids,
                "copiedCount": if mode == "copy" { skill_ids.len() } else { 0 },
                "deletedCount": deleted_count,
            }),
        )
        .await;
    Ok(Json(json!({
        "id": row.id.to_string(),
        "copiedCount": if mode == "copy" { skill_ids.len() } else { 0 },
        "deletedCount": deleted_count,
    }))
    .into_response())
}

#[cfg(test)]
mod setup_identity_tests {
    use super::*;

    fn agent_actor(responsible: &str) -> (Actor, Uuid) {
        let agent_id = Uuid::new_v4();
        (
            Actor::Agent {
                agent_id,
                company_id: Uuid::new_v4(),
                responsible_user_id: responsible.to_string(),
                run_id: None,
                relayed_human_user_id: None,
            },
            agent_id,
        )
    }

    #[test]
    fn setup_identity_d17_person_or_null() {
        // Run-identity D17 interim: D1-filtered person + agent id.
        for sentinel in ["unknown", "local-board", "  ", ""] {
            let (actor, agent_id) = agent_actor(sentinel);
            assert_eq!(
                setup_identity(&actor),
                (None, Some(agent_id.to_string()), false),
                "{sentinel:?}"
            );
        }
        let person = Uuid::new_v4().to_string();
        let (actor, agent_id) = agent_actor(&person);
        assert_eq!(
            setup_identity(&actor),
            (Some(person), Some(agent_id.to_string()), false)
        );
    }

    #[test]
    fn setup_identity_board_pin_frozen() {
        let actor = Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: false,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        assert_eq!(
            setup_identity(&actor),
            (Some("local-board".to_string()), None, true)
        );
    }
}
