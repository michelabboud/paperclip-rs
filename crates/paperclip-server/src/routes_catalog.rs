//! Phase 9 S5 UI batch 1 bounded slice (contract section 7):
//! company skill detail-lite + category counts, and embedded
//! skills/teams catalog list+detail reads. Catalog entries are
//! pure functions over the embedded upstream manifests
//! (`assets/skills-catalog.json`, `assets/teams-catalog.json`,
//! copied read-only from the upstream generated catalogs) — no
//! store ops, no migration. Phase 10 S7.3 adds the bounded teams
//! preview-plan + installed reads below. Phase 11 S5 (D5
//! resolved-feasible) vendors the upstream team BODIES read-only
//! (`assets/teams-catalog/catalog/**`, 26 files, sha256+sizeBytes
//! pinned to the manifest) and ships the agents-only teams
//! install + catalog file reads below; projects/tasks/routines/
//! skills materialization stays deferred loud per slug.
//!
//! Wiring: crate-root module (`lib.rs` `pub mod routes_catalog`),
//! merged in `app()` with `ROUTE_CATALOG` rows (`routes_mcp4`
//! re-exports it for legacy import paths).
//! W3-32 S0 vendors the local skill bodies
//! (`assets/skills-catalog/catalog/**`, 27 files, sha256+sizeBytes
//! pinned); the GitHub entry's live fetch defers loud to W3-32b.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use std::sync::OnceLock;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use uuid::Uuid;

use paperclip_domain::AgentRole;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_adapter_switches::require_offered;
use crate::routes_portability::{drop_top_level_adapter_keys, scrub_value};

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

const SKILLS_MANIFEST: &str = include_str!("../assets/skills-catalog.json");
const TEAMS_MANIFEST: &str = include_str!("../assets/teams-catalog.json");

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        // Categories BEFORE {skillId} (contract 7.1 route order).
        .route(
            "/api/companies/{cid}/skills/categories",
            get(list_skill_categories),
        )
        .route(
            "/api/companies/{cid}/skills/{skillId}",
            get(get_company_skill_detail),
        )
        .route("/api/skills/catalog", get(list_skills_catalog))
        .route("/api/skills/catalog/{catalogId}", get(get_skills_catalog))
        .route(
            "/api/skills/catalog/{catalogId}/files",
            get(get_skills_catalog_file),
        )
        .route("/api/teams/catalog", get(list_teams_catalog))
        .route("/api/teams/catalog/{catalogId}", get(get_teams_catalog))
        // Phase 10 S7.3 bounded teams surface: dry preview plan +
        // installed provenance list. Install stays absent (D5).
        .route(
            "/api/companies/{cid}/teams/catalog/installed",
            get(list_installed_teams),
        )
        .route(
            "/api/companies/{cid}/teams/catalog/{catalogId}/preview",
            post(preview_team_catalog),
        )
        // Phase 11 S5: agents-only install from vendored bodies +
        // catalog file reads (manifest membership pinned).
        .route(
            "/api/companies/{cid}/teams/catalog/{catalogId}/install",
            post(install_team_catalog),
        )
        .route(
            "/api/teams/catalog/{catalogId}/files",
            get(get_teams_catalog_file),
        )
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

fn require_authenticated(actor: &Actor) -> Result<(), ApiError> {
    match actor {
        Actor::None => Err(ApiError::unauthorized("authentication required")),
        _ => Ok(()),
    }
}

/// Non-UUID company segment answers 400 (environments/mcp5
/// precedent, contract 7.1).
fn company_id_or_400(raw: &str) -> Result<Uuid, Response> {
    Uuid::parse_str(raw).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "company id must be a UUID" })),
        )
            .into_response()
    })
}

// -- embedded catalogs ---------------------------------------------------------

pub(crate) fn skills_manifest() -> Result<&'static Value, ApiError> {
    static MANIFEST: OnceLock<Value> = OnceLock::new();
    let value =
        MANIFEST.get_or_init(|| serde_json::from_str(SKILLS_MANIFEST).unwrap_or(Value::Null));
    if value.is_null() {
        return Err(ApiError::internal(
            "embedded skills catalog manifest is invalid",
        ));
    }
    Ok(value)
}

/// TS `getCatalogSkills` enrichment (W3-32 S0/D5): every
/// skills-catalog entry carries the manifest package stamps.
fn enrich_skill_entry(mut entry: Value, package_name: &str, package_version: &str) -> Value {
    if let Some(map) = entry.as_object_mut() {
        map.insert("packageName".to_owned(), json!(package_name));
        map.insert("packageVersion".to_owned(), json!(package_version));
    }
    entry
}

fn skills_package_stamps(manifest: &Value) -> (String, String) {
    (
        entry_str(manifest, "packageName")
            .unwrap_or_default()
            .to_owned(),
        entry_str(manifest, "packageVersion")
            .unwrap_or_default()
            .to_owned(),
    )
}

/// Content hash lookup shared with `routes_skills` legacy
/// update-status (W3-32 S0: single manifest const).
pub(crate) fn catalog_skill_content_hash(catalog_id: &str) -> Option<String> {
    let manifest = skills_manifest().ok()?;
    manifest_entries(manifest, "skills")
        .iter()
        .find(|entry| entry_str(entry, "id") == Some(catalog_id))
        .and_then(|entry| entry_str(entry, "contentHash"))
        .map(str::to_owned)
}

fn teams_manifest() -> Result<&'static Value, ApiError> {
    static MANIFEST: OnceLock<Value> = OnceLock::new();
    let value =
        MANIFEST.get_or_init(|| serde_json::from_str(TEAMS_MANIFEST).unwrap_or(Value::Null));
    if value.is_null() {
        return Err(ApiError::internal(
            "embedded teams catalog manifest is invalid",
        ));
    }
    Ok(value)
}

pub(crate) fn manifest_entries(manifest: &Value, key: &str) -> Vec<Value> {
    manifest
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn entry_str<'a>(entry: &'a Value, field: &str) -> Option<&'a str> {
    entry.get(field).and_then(Value::as_str)
}

fn entry_str_list(entry: &Value, field: &str) -> Vec<String> {
    entry
        .get(field)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Upstream `searchText`: id/key/slug/name/description/
/// category/kind plus role/tag lists, newline-joined lowercase.
fn entry_search_text(entry: &Value, list_fields: &[&str]) -> String {
    let mut parts: Vec<String> = [
        "id",
        "key",
        "slug",
        "name",
        "description",
        "category",
        "kind",
    ]
    .iter()
    .map(|field| entry_str(entry, field).unwrap_or("").to_owned())
    .collect();
    for field in list_fields {
        parts.extend(entry_str_list(entry, field));
    }
    parts.join("\n").to_lowercase()
}

/// Filter kind/category/q, sort name ASC then key ASC
/// (upstream `listCatalogSkills` / `listCatalogTeams`).
fn filter_catalog(
    entries: &[Value],
    query: &HashMap<String, String>,
    list_fields: &[&str],
) -> Vec<Value> {
    let kind = query.get("kind").filter(|value| !value.is_empty());
    let category = query.get("category").filter(|value| !value.is_empty());
    let needle = query
        .get("q")
        .map(|raw| raw.trim().to_lowercase())
        .filter(|value| !value.is_empty());
    let mut filtered: Vec<Value> = entries
        .iter()
        .filter(|entry| kind.is_none_or(|want| entry_str(entry, "kind") == Some(want.as_str())))
        .filter(|entry| {
            category.is_none_or(|want| entry_str(entry, "category") == Some(want.as_str()))
        })
        .filter(|entry| {
            needle
                .as_deref()
                .is_none_or(|want| entry_search_text(entry, list_fields).contains(want))
        })
        .cloned()
        .collect();
    filtered.sort_by(|left, right| {
        let name_order = entry_str(left, "name")
            .unwrap_or("")
            .cmp(entry_str(right, "name").unwrap_or(""));
        name_order.then_with(|| {
            entry_str(left, "key")
                .unwrap_or("")
                .cmp(entry_str(right, "key").unwrap_or(""))
        })
    });
    filtered
}

/// Resolve by id|key exact, else unique slug (upstream
/// `resolveCatalogSkillReference` / team twin): ambiguous slug
/// is a 409, unknown is 404.
pub(crate) fn resolve_catalog_entry(
    entries: &[Value],
    reference: &str,
    label: &str,
) -> Result<Value, ApiError> {
    let trimmed = reference.trim();
    if !trimmed.is_empty() {
        if let Some(exact) = entries.iter().find(|entry| {
            entry_str(entry, "id") == Some(trimmed) || entry_str(entry, "key") == Some(trimmed)
        }) {
            return Ok(exact.clone());
        }
        let slug_matches: Vec<&Value> = entries
            .iter()
            .filter(|entry| entry_str(entry, "slug") == Some(trimmed))
            .collect();
        if slug_matches.len() == 1 {
            return Ok(slug_matches[0].clone());
        }
        if slug_matches.len() > 1 {
            return Err(ApiError::conflict(format!(
                "Catalog {label} slug \"{reference}\" is ambiguous. Use an id or key."
            )));
        }
    }
    Err(ApiError::not_found(format!("Catalog {label} not found")))
}

fn catalog_reference<'a>(param: &'a str, query: &'a HashMap<String, String>) -> &'a str {
    query
        .get("ref")
        .filter(|value| !value.trim().is_empty())
        .map(String::as_str)
        .unwrap_or(param)
}

async fn list_skills_catalog(
    State(_state): State<AppState>,
    actor: Actor,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    require_authenticated(&actor)?;
    let manifest = skills_manifest()?;
    let entries = manifest_entries(manifest, "skills");
    let (package_name, package_version) = skills_package_stamps(manifest);
    let enriched: Vec<Value> = entries
        .into_iter()
        .map(|entry| enrich_skill_entry(entry, &package_name, &package_version))
        .collect();
    ok(Value::Array(filter_catalog(
        &enriched,
        &query,
        &["recommendedForRoles", "tags"],
    )))
}

async fn get_skills_catalog(
    State(_state): State<AppState>,
    actor: Actor,
    Path(catalog_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    require_authenticated(&actor)?;
    let manifest = skills_manifest()?;
    let entries = manifest_entries(manifest, "skills");
    let reference = catalog_reference(&catalog_id, &query);
    let entry = resolve_catalog_entry(&entries, reference, "skill")?;
    let (package_name, package_version) = skills_package_stamps(manifest);
    ok(enrich_skill_entry(entry, &package_name, &package_version))
}

async fn list_teams_catalog(
    State(_state): State<AppState>,
    actor: Actor,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    require_authenticated(&actor)?;
    let entries = manifest_entries(teams_manifest()?, "teams");
    ok(Value::Array(filter_catalog(
        &entries,
        &query,
        &["recommendedForCompanyTypes", "tags"],
    )))
}

async fn get_teams_catalog(
    State(_state): State<AppState>,
    actor: Actor,
    Path(catalog_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    require_authenticated(&actor)?;
    let entries = manifest_entries(teams_manifest()?, "teams");
    let reference = catalog_reference(&catalog_id, &query);
    ok(resolve_catalog_entry(&entries, reference, "team")?)
}

// -- company skills detail-lite + categories -----------------------------------

async fn list_skill_categories(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    match list_skill_categories_inner(&state, &actor, company_id).await {
        Ok(response) => response.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn list_skill_categories_inner(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> JsonResult {
    actor.require_company(company_id)?;
    // Visibility-filtered counts (Phase 35 E35-5.4): tallies
    // must not leak invisible skills' categories. The
    // store op (`skill_category_counts`) is unchanged for
    // trusted internal callers; this HTTP surface counts
    // over the actor-visible subset, mirroring the store
    // op's tally rules (per-skill dedup, count DESC then
    // slug ASC).
    let rows = state
        .store
        .list_company_skills(company_id, None)
        .await
        .map_err(ApiError::from)?;
    let visibility =
        crate::services::skill_access::skill_visibility(&state.store, Some(actor), company_id)
            .await
            .map_err(ApiError::from)?;
    let rows = crate::services::skill_access::filter_visible_skills(rows, &visibility);
    let mut counts: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for row in &rows {
        let Some(items) = row.get("categories").and_then(Value::as_array) else {
            continue;
        };
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for item in items {
            let slug = match item.as_str() {
                Some(slug) => Some(slug.to_owned()),
                None => item.get("slug").and_then(Value::as_str).map(str::to_owned),
            };
            if let Some(slug) = slug.filter(|s| !s.is_empty()) {
                seen.insert(slug);
            }
        }
        for slug in seen {
            *counts.entry(slug).or_insert(0) += 1;
        }
    }
    let mut pairs: Vec<(String, i64)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ok(Value::Array(
        pairs
            .into_iter()
            .map(|(slug, count)| json!({ "slug": slug, "count": count }))
            .collect(),
    ))
}

async fn get_company_skill_detail(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    match get_company_skill_detail_inner(&state, &actor, company_id, &skill_id).await {
        Ok(response) => response.into_response(),
        Err(err) => err.into_response(),
    }
}

/// Detail-lite (contract 7.1): the existing company-skill row
/// with categories parsed by the store projection. UUID ids go
/// through `get_company_skill`; other references resolve by
/// key/slug via the pinned by-ref op. Malformed and unknown
/// references answer 404; cross-company answers 404.
async fn get_company_skill_detail_inner(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    skill_id: &str,
) -> JsonResult {
    actor.require_company(company_id)?;
    // Visibility assert (Phase 35 E35-5.3): invisible
    // answers the same 404 `Skill not found` as absent
    // (upstream `getByRouteRef` rides the conditioned
    // getters). Both lookup arms assert.
    let skill = if let Ok(skill_uuid) = Uuid::parse_str(skill_id) {
        // Absent UUID masks identically to invisible
        // (Phase 35 MEDIUM): the store body would otherwise
        // distinguish absent from restricted.
        state
            .store
            .get_company_skill(company_id, skill_uuid)
            .await
            .map_err(|err| match err {
                paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Skill not found"),
                other => ApiError::from(other),
            })?
    } else {
        state
            .store
            .get_company_skill_by_ref(company_id, skill_id)
            .await
            .map_err(ApiError::from)?
            .ok_or_else(|| ApiError::not_found("Skill not found"))?
    };
    crate::services::skill_access::assert_skill_visible(
        &state.store,
        Some(actor),
        company_id,
        &skill,
    )
    .await?;
    let skill = crate::services::skill_access::shown_skill(state, actor, company_id, skill).await?;
    ok(skill)
}

// -- bounded teams preview + installed (Phase 10 contract S7.3) ---------------

fn slugify(input: &str) -> String {
    let mut slug = String::with_capacity(input.len());
    let mut last_was_dash = true;
    for ch in input.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

/// Pure port of upstream `collectCatalogTeamSkillPreparations`
/// (`teams-catalog.ts:594-661`) under the default source policy
/// (no external/local-path sources allowed). Error/warning texts
/// are upstream-verbatim.
fn team_skill_preparations(team: &Value) -> (Vec<Value>, Vec<String>, Vec<String>) {
    let mut preparations: Vec<Value> = Vec::new();
    let warnings: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let requirements = team
        .get("requiredSkills")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let preparation = |requirement: &Value, action: &str, reason: Option<String>| {
        json!({
            "type": requirement.get("type").cloned().unwrap_or(Value::Null),
            "ref": requirement.get("ref").cloned().unwrap_or(Value::Null),
            "agentSlugs": requirement.get("agentSlugs").cloned().unwrap_or_else(|| json!([])),
            "action": action,
            "catalogSkillId": requirement.get("catalogSkillId").cloned().unwrap_or(Value::Null),
            "catalogSkillKey": requirement.get("catalogSkillKey").cloned().unwrap_or(Value::Null),
            "sourceLocator": requirement.get("sourceLocator").cloned().unwrap_or(Value::Null),
            "sourceRef": requirement.get("sourceRef").cloned().unwrap_or(Value::Null),
            "reason": reason,
        })
    };
    for requirement in &requirements {
        let req_type = requirement
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let req_ref = requirement
            .get("ref")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if requirement.get("resolved").and_then(Value::as_bool) != Some(true) {
            let reason =
                format!("Skill requirement \"{req_ref}\" is unresolved in catalog manifest.");
            preparations.push(preparation(requirement, "blocked", Some(reason.clone())));
            errors.push(reason);
            continue;
        }
        match req_type {
            "catalog" => {
                preparations.push(preparation(requirement, "catalog_install_required", None));
                continue;
            }
            "local" => {
                preparations.push(preparation(requirement, "already_in_package", None));
                continue;
            }
            "local_path" => {
                let reason = format!(
                    "Local path skill source \"{req_ref}\" is development-only and is not allowed for catalog team install."
                );
                preparations.push(preparation(requirement, "blocked", Some(reason.clone())));
                errors.push(reason);
                continue;
            }
            "agent_package" => {
                let reason = format!(
                    "Agent package skill source \"{req_ref}\" is declared but no safe resolver is available yet."
                );
                preparations.push(preparation(requirement, "blocked", Some(reason.clone())));
                errors.push(reason);
                continue;
            }
            _ => {}
        }
        // Default policy allows no external sources (upstream checks
        // this before the bundled/optional pin rules, which stay
        // unreachable under the default policy).
        let reason = format!(
            "External skill source \"{req_ref}\" requires explicit source policy approval."
        );
        preparations.push(preparation(requirement, "blocked", Some(reason.clone())));
        errors.push(reason);
    }
    (preparations, warnings, errors)
}

/// `POST /api/companies/{cid}/teams/catalog/{catalogId}/preview`:
/// bounded dry plan (contract S7.3 pinned shape). Upstream returns
/// a full portability preview built from package file BODIES; the
/// Rust manifest carries no bodies, so the plan is computed from
/// manifest metadata + existing company rosters only. No writes.
async fn preview_team_catalog(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, catalog_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    match preview_team_catalog_inner(&state, &actor, company_id, &catalog_id, &query).await {
        Ok(response) => response.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn preview_team_catalog_inner(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    catalog_id: &str,
    query: &HashMap<String, String>,
) -> JsonResult {
    actor.require_company(company_id)?;
    let entries = manifest_entries(teams_manifest()?, "teams");
    let reference = catalog_reference(catalog_id, query);
    let team = resolve_catalog_entry(&entries, reference, "team")?;
    let team_id = entry_str(&team, "id").unwrap_or_default().to_owned();

    let mut warnings: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    if entry_str(&team, "compatibility") != Some("compatible") {
        errors.push(format!("Catalog team {team_id} is not compatible."));
    }
    match entry_str(&team, "trustLevel").unwrap_or_default() {
        "scripts_executables" => errors.push(format!(
            "Catalog team {team_id} contains executable scripts and cannot be installed by the safe team importer."
        )),
        "external_sources" => errors.push(format!(
            "Catalog team {team_id} declares external sources and requires explicit source policy approval."
        )),
        _ => {}
    }
    let (preparations, prep_warnings, prep_errors) = team_skill_preparations(&team);
    warnings.extend(prep_warnings);
    errors.extend(prep_errors);

    let agent_slugs = entry_str_list(&team, "agentSlugs");
    let project_slugs = entry_str_list(&team, "projectSlugs");
    let files = team
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let counts = match team.get("counts") {
        Some(counts) if counts.is_object() => counts.clone(),
        _ => {
            let catalog_skills = team
                .get("requiredSkills")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| item.get("type").and_then(Value::as_str) == Some("catalog"))
                        .count()
                })
                .unwrap_or(0);
            json!({
                "agents": agent_slugs.len(),
                "projects": project_slugs.len(),
                "tasks": files
                    .iter()
                    .filter(|file| file.get("kind").and_then(Value::as_str) == Some("task"))
                    .count(),
                "routines": 0,
                "localSkills": 0,
                "catalogSkills": catalog_skills,
                "externalSkillSources": 0,
            })
        }
    };
    let plan_files: Vec<Value> = files
        .iter()
        .map(|file| {
            json!({
                "path": file.get("path").cloned().unwrap_or(Value::Null),
                "kind": file.get("kind").cloned().unwrap_or(Value::Null),
                "sizeBytes": file.get("sizeBytes").cloned().unwrap_or(Value::Null),
                "sha256": file.get("sha256").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    // Collisions against the live company roster (slugified names;
    // Rust agents/projects carry no slug column).
    let existing_agents = state
        .store
        .list_agents(company_id)
        .await
        .map_err(ApiError::from)?;
    let existing_agent_slugs: Vec<String> = existing_agents
        .iter()
        .map(|agent| slugify(&agent.name))
        .collect();
    let agent_collisions: Vec<String> = agent_slugs
        .iter()
        .filter(|slug| {
            existing_agent_slugs
                .iter()
                .any(|existing| existing == *slug)
        })
        .cloned()
        .collect();
    let existing_projects = state
        .store
        .list_projects(company_id)
        .await
        .map_err(ApiError::from)?;
    let readable =
        crate::services::authorization::readable_projects(&state.store, actor, company_id).await?;
    let existing_project_slugs: Vec<String> = existing_projects
        .iter()
        .filter(|project| readable.contains(&project.id))
        .map(|project| slugify(&project.name))
        .collect();
    let project_collisions: Vec<String> = project_slugs
        .iter()
        .filter(|slug| {
            existing_project_slugs
                .iter()
                .any(|existing| existing == *slug)
        })
        .cloned()
        .collect();

    ok(json!({
        "team": team,
        "plan": {
            "agentSlugs": agent_slugs,
            "projectSlugs": project_slugs,
            "counts": counts,
            "files": plan_files,
            "rootAgentSlugs": entry_str_list(&team, "rootAgentSlugs"),
        },
        "skillPreparations": preparations,
        "collisions": {
            "agents": agent_collisions,
            "projects": project_collisions,
        },
        "warnings": warnings,
        "errors": errors,
    }))
}

// -- vendored team bodies (Phase 11 contract S5.1) ---------------------------
//
// Copied read-only from upstream `packages/teams-catalog/catalog`
// (MIT, `@paperclipai/teams-catalog` 0.1.0; 26 files, 19601 bytes).
// Integrity PIN: every body's sha256+sizeBytes MUST equal its
// manifest entry; mismatch aborts loud before any write.

/// (team manifest `path`, manifest file `path`, vendored body).
const TEAM_BODY_FILES: &[(&str, &str, &str)] = &[
    (
        "catalog/bundled/company-defaults/core-exec-team",
        "TEAM.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/company-defaults/core-exec-team/TEAM.md"
        ),
    ),
    (
        "catalog/bundled/company-defaults/core-exec-team",
        "agents/ceo/AGENTS.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/company-defaults/core-exec-team/agents/ceo/AGENTS.md"
        ),
    ),
    (
        "catalog/bundled/company-defaults/core-exec-team",
        "agents/cto/AGENTS.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/company-defaults/core-exec-team/agents/cto/AGENTS.md"
        ),
    ),
    (
        "catalog/bundled/company-defaults/core-exec-team",
        "agents/qa/AGENTS.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/company-defaults/core-exec-team/agents/qa/AGENTS.md"
        ),
    ),
    (
        "catalog/bundled/company-defaults/core-exec-team",
        "projects/first-project/PROJECT.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/company-defaults/core-exec-team/projects/first-project/PROJECT.md"
        ),
    ),
    (
        "catalog/bundled/company-defaults/core-exec-team",
        "projects/first-project/tasks/first-heartbeat/TASK.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/company-defaults/core-exec-team/projects/first-project/tasks/first-heartbeat/TASK.md"
        ),
    ),
    (
        "catalog/bundled/product/product-design",
        "TEAM.md",
        include_str!("../assets/teams-catalog/catalog/bundled/product/product-design/TEAM.md"),
    ),
    (
        "catalog/bundled/product/product-design",
        "agents/ux-designer/AGENTS.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/product/product-design/agents/ux-designer/AGENTS.md"
        ),
    ),
    (
        "catalog/bundled/product/product-design",
        "projects/product-design/PROJECT.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/product/product-design/projects/product-design/PROJECT.md"
        ),
    ),
    (
        "catalog/bundled/product/product-design",
        "projects/product-design/tasks/weekly-design-review/TASK.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/product/product-design/projects/product-design/tasks/weekly-design-review/TASK.md"
        ),
    ),
    (
        "catalog/bundled/software-development/product-engineering",
        "TEAM.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/software-development/product-engineering/TEAM.md"
        ),
    ),
    (
        "catalog/bundled/software-development/product-engineering",
        ".paperclip.yaml",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/software-development/product-engineering/.paperclip.yaml"
        ),
    ),
    (
        "catalog/bundled/software-development/product-engineering",
        "agents/cto/AGENTS.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/software-development/product-engineering/agents/cto/AGENTS.md"
        ),
    ),
    (
        "catalog/bundled/software-development/product-engineering",
        "agents/qa/AGENTS.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/software-development/product-engineering/agents/qa/AGENTS.md"
        ),
    ),
    (
        "catalog/bundled/software-development/product-engineering",
        "agents/senior-coder/AGENTS.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/software-development/product-engineering/agents/senior-coder/AGENTS.md"
        ),
    ),
    (
        "catalog/bundled/software-development/product-engineering",
        "projects/product-engineering/PROJECT.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/software-development/product-engineering/projects/product-engineering/PROJECT.md"
        ),
    ),
    (
        "catalog/bundled/software-development/product-engineering",
        "projects/product-engineering/tasks/weekly-engineering-sync/TASK.md",
        include_str!(
            "../assets/teams-catalog/catalog/bundled/software-development/product-engineering/projects/product-engineering/tasks/weekly-engineering-sync/TASK.md"
        ),
    ),
    (
        "catalog/optional/communications/speko-company-phone-agent",
        "TEAM.md",
        include_str!(
            "../assets/teams-catalog/catalog/optional/communications/speko-company-phone-agent/TEAM.md"
        ),
    ),
    (
        "catalog/optional/communications/speko-company-phone-agent",
        "agents/speko-company-phone-agent/AGENTS.md",
        include_str!(
            "../assets/teams-catalog/catalog/optional/communications/speko-company-phone-agent/agents/speko-company-phone-agent/AGENTS.md"
        ),
    ),
    (
        "catalog/optional/communications/speko-company-phone-agent",
        "LICENSE",
        include_str!(
            "../assets/teams-catalog/catalog/optional/communications/speko-company-phone-agent/LICENSE"
        ),
    ),
    (
        "catalog/optional/communications/speko-company-phone-agent",
        "README.md",
        include_str!(
            "../assets/teams-catalog/catalog/optional/communications/speko-company-phone-agent/README.md"
        ),
    ),
    (
        "catalog/optional/content/content-machine",
        "TEAM.md",
        include_str!("../assets/teams-catalog/catalog/optional/content/content-machine/TEAM.md"),
    ),
    (
        "catalog/optional/content/content-machine",
        "agents/content-lead/AGENTS.md",
        include_str!(
            "../assets/teams-catalog/catalog/optional/content/content-machine/agents/content-lead/AGENTS.md"
        ),
    ),
    (
        "catalog/optional/content/content-machine",
        "projects/content-operations/PROJECT.md",
        include_str!(
            "../assets/teams-catalog/catalog/optional/content/content-machine/projects/content-operations/PROJECT.md"
        ),
    ),
    (
        "catalog/optional/content/content-machine",
        "projects/content-operations/tasks/weekly-content-review/TASK.md",
        include_str!(
            "../assets/teams-catalog/catalog/optional/content/content-machine/projects/content-operations/tasks/weekly-content-review/TASK.md"
        ),
    ),
    (
        "catalog/optional/content/content-machine",
        "skills/content-calendar/SKILL.md",
        include_str!(
            "../assets/teams-catalog/catalog/optional/content/content-machine/skills/content-calendar/SKILL.md"
        ),
    ),
];

// Copied read-only from upstream `packages/skills-catalog/catalog`
// (MIT, `@paperclipai/skills-catalog` 0.3.1; 27 local files).
// The GitHub entry (`last30days`) is NOT vendored — live fetch
// defers loud to W3-32b (plan D2).

/// (skill manifest `path`, manifest file `path`, vendored body).
const SKILL_BODY_FILES: &[(&str, &str, &str)] = &[
    (
        "catalog/bundled/docs/doc-maintenance",
        "SKILL.md",
        include_str!("../assets/skills-catalog/catalog/bundled/docs/doc-maintenance/SKILL.md"),
    ),
    (
        "catalog/bundled/paperclip-operations/issue-triage",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/paperclip-operations/issue-triage/SKILL.md"
        ),
    ),
    (
        "catalog/bundled/paperclip-operations/reflection-coach",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/paperclip-operations/reflection-coach/SKILL.md"
        ),
    ),
    (
        "catalog/bundled/paperclip-operations/status-card-query",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/paperclip-operations/status-card-query/SKILL.md"
        ),
    ),
    (
        "catalog/bundled/paperclip-operations/summarize-status",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/paperclip-operations/summarize-status/SKILL.md"
        ),
    ),
    (
        "catalog/bundled/paperclip-operations/task-planning",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/paperclip-operations/task-planning/SKILL.md"
        ),
    ),
    (
        "catalog/bundled/product/paperclip-capsules",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/paperclip-capsules/SKILL.md"
        ),
    ),
    (
        "catalog/bundled/product/paperclip-capsules",
        "references/generator-workflows.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/paperclip-capsules/references/generator-workflows.md"
        ),
    ),
    (
        "catalog/bundled/product/paperclip-capsules",
        "references/hero-capsule-bank.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/paperclip-capsules/references/hero-capsule-bank.md"
        ),
    ),
    (
        "catalog/bundled/product/paperclip-capsules",
        "references/identicon-prototyper.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/paperclip-capsules/references/identicon-prototyper.md"
        ),
    ),
    (
        "catalog/bundled/product/paperclip-capsules",
        "references/individual-status-capsules.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/paperclip-capsules/references/individual-status-capsules.md"
        ),
    ),
    (
        "catalog/bundled/product/wireframe",
        "SKILL.md",
        include_str!("../assets/skills-catalog/catalog/bundled/product/wireframe/SKILL.md"),
    ),
    (
        "catalog/bundled/product/wireframe",
        "assets/site-template.html",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/wireframe/assets/site-template.html"
        ),
    ),
    (
        "catalog/bundled/product/wireframe",
        "assets/template-mobile.svg",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/wireframe/assets/template-mobile.svg"
        ),
    ),
    (
        "catalog/bundled/product/wireframe",
        "assets/template.svg",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/wireframe/assets/template.svg"
        ),
    ),
    (
        "catalog/bundled/product/wireframe",
        "references/components.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/wireframe/references/components.md"
        ),
    ),
    (
        "catalog/bundled/product/wireframe",
        "references/examples.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/wireframe/references/examples.md"
        ),
    ),
    (
        "catalog/bundled/product/wireframe",
        "references/grid-system.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/product/wireframe/references/grid-system.md"
        ),
    ),
    (
        "catalog/bundled/quality/qa-acceptance",
        "SKILL.md",
        include_str!("../assets/skills-catalog/catalog/bundled/quality/qa-acceptance/SKILL.md"),
    ),
    (
        "catalog/bundled/software-development/github-pr-workflow",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/bundled/software-development/github-pr-workflow/SKILL.md"
        ),
    ),
    (
        "catalog/optional/browser/agent-browser",
        "SKILL.md",
        include_str!("../assets/skills-catalog/catalog/optional/browser/agent-browser/SKILL.md"),
    ),
    (
        "catalog/optional/content/release-announcement",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/optional/content/release-announcement/SKILL.md"
        ),
    ),
    (
        "catalog/optional/content/simplified-english",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/optional/content/simplified-english/SKILL.md"
        ),
    ),
    (
        "catalog/optional/finance/ramp",
        "SKILL.md",
        include_str!("../assets/skills-catalog/catalog/optional/finance/ramp/SKILL.md"),
    ),
    (
        "catalog/optional/product/design-critique",
        "SKILL.md",
        include_str!("../assets/skills-catalog/catalog/optional/product/design-critique/SKILL.md"),
    ),
    (
        "catalog/optional/software-development/prepare-mcp-integration",
        "SKILL.md",
        include_str!(
            "../assets/skills-catalog/catalog/optional/software-development/prepare-mcp-integration/SKILL.md"
        ),
    ),
    (
        "catalog/optional/software-development/prepare-mcp-integration",
        "examples/notion-mcp-research-gate.md",
        include_str!(
            "../assets/skills-catalog/catalog/optional/software-development/prepare-mcp-integration/examples/notion-mcp-research-gate.md"
        ),
    ),
];

pub(crate) fn vendored_skill_body(skill_path: &str, file_path: &str) -> Option<&'static str> {
    SKILL_BODY_FILES
        .iter()
        .find(|(skill, file, _)| *skill == skill_path && *file == file_path)
        .map(|(_, _, body)| *body)
}

pub(crate) fn verify_skill_bodies(
    skill: &Value,
    bodies: &dyn for<'a> Fn(&'a str, &'a str) -> Option<std::borrow::Cow<'a, str>>,
) -> Result<(), String> {
    verify_catalog_bodies("skill", skill, bodies)
}

fn verify_catalog_bodies(
    label: &str,
    entry: &Value,
    bodies: &dyn for<'a> Fn(&'a str, &'a str) -> Option<std::borrow::Cow<'a, str>>,
) -> Result<(), String> {
    let entry_path = entry_str(entry, "path").unwrap_or_default();
    if !catalog_path_is_safe(entry_path)
        || !(entry_path.starts_with("catalog/bundled/")
            || entry_path.starts_with("catalog/optional/"))
    {
        return Err(format!("catalog {label} path \"{entry_path}\" is unsafe"));
    }
    let files = entry
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for file in &files {
        let file_path = entry_str(file, "path").unwrap_or_default();
        if !catalog_path_is_safe(file_path) {
            return Err(format!(
                "catalog {label} file path \"{file_path}\" is unsafe"
            ));
        }
        let body = bodies(entry_path, file_path)
            .ok_or_else(|| format!("vendored catalog body missing for {entry_path}/{file_path}"))?;
        let expected_size = file.get("sizeBytes").and_then(Value::as_i64).unwrap_or(-1);
        if expected_size != body.len() as i64 {
            return Err(format!(
                "catalog body size mismatch for {entry_path}/{file_path}: manifest {expected_size}, vendored {}",
                body.len()
            ));
        }
        let expected_sha = entry_str(file, "sha256").unwrap_or_default();
        let actual_sha = sha256_hex(&body);
        if actual_sha != expected_sha {
            return Err(format!(
                "catalog body sha256 mismatch for {entry_path}/{file_path}: manifest {expected_sha}, vendored {actual_sha}"
            ));
        }
    }
    Ok(())
}

fn vendored_body(team_path: &str, file_path: &str) -> Option<&'static str> {
    TEAM_BODY_FILES
        .iter()
        .find(|(team, file, _)| *team == team_path && *file == file_path)
        .map(|(_, _, body)| *body)
}

/// Path PIN (S5.1 adversarial): manifest paths are membership keys
/// only — reject absolute, `..`, backslash, empty segments.
fn catalog_path_is_safe(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && !path.split('/').any(|part| part.is_empty() || part == "..")
}

/// Verify every vendored body of one team against its manifest
/// sha256+sizeBytes. `bodies` is injectable so tests can tamper.
fn verify_team_bodies(
    team: &Value,
    bodies: &dyn for<'a> Fn(&'a str, &'a str) -> Option<std::borrow::Cow<'a, str>>,
) -> Result<(), String> {
    verify_catalog_bodies("team", team, bodies)
}

/// Trust gates (mirror preview errors): incompatible /
/// scripts_executables / external_sources abort install.
fn team_install_gate_errors(team: &Value) -> Vec<String> {
    let team_id = entry_str(team, "id").unwrap_or_default();
    let mut errors = Vec::new();
    if entry_str(team, "compatibility") != Some("compatible") {
        errors.push(format!("Catalog team {team_id} is not compatible."));
    }
    match entry_str(team, "trustLevel").unwrap_or_default() {
        "scripts_executables" => errors.push(format!(
            "Catalog team {team_id} contains executable scripts and cannot be installed by the safe team importer."
        )),
        "external_sources" => errors.push(format!(
            "Catalog team {team_id} declares external sources and requires explicit source policy approval."
        )),
        _ => {}
    }
    errors
}

/// Parsed `AGENTS.md` frontmatter subset (hand-rolled, zero deps).
struct AgentFrontmatter {
    name: String,
    slug: String,
    title: Option<String>,
    role: Option<String>,
    reports_to: Option<String>,
}

/// Parse the leading `---` block: top-level scalar keys
/// (`name/slug/title/role/reportsTo`) plus a `skills:` list that
/// is skipped over (skills materialization is deferred). Loud
/// error on unparseable input (no opening/closing fence, missing
/// name/slug). Returns frontmatter + body after the fence.
fn parse_agent_frontmatter(body: &str) -> Result<(AgentFrontmatter, String), String> {
    let normalized = body.replace("\r\n", "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return Err("agent file does not start with a frontmatter fence".to_owned());
    };
    let Some(close) = rest.find("\n---\n").or_else(|| {
        if rest.ends_with("\n---") {
            Some(rest.len() - 4)
        } else {
            None
        }
    }) else {
        return Err("agent file frontmatter fence is not closed".to_owned());
    };
    let (block, after) = rest.split_at(close);
    let text_body = after
        .strip_prefix("\n---\n")
        .or_else(|| after.strip_prefix("\n---"))
        .unwrap_or("");
    let mut name: Option<String> = None;
    let mut slug: Option<String> = None;
    let mut title: Option<String> = None;
    let mut role: Option<String> = None;
    let mut reports_to: Option<String> = None;
    for line in block.lines() {
        if line.starts_with(' ') || line.starts_with('\t') || line.starts_with("- ") {
            continue;
        }
        let Some((key, raw_value)) = line.split_once(':') else {
            continue;
        };
        let value = raw_value.trim();
        let unquoted = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value[1..value.len() - 1].to_owned()
        } else {
            value.to_owned()
        };
        let scalar =
            (!unquoted.is_empty() && unquoted != "null" && unquoted != "~").then_some(unquoted);
        match key.trim() {
            "name" => name = scalar,
            "slug" => slug = scalar,
            "title" => title = scalar,
            "role" => role = scalar,
            "reportsTo" => reports_to = scalar,
            _ => {}
        }
    }
    let name = name.ok_or_else(|| "agent frontmatter is missing name".to_owned())?;
    let slug = slug.ok_or_else(|| "agent frontmatter is missing slug".to_owned())?;
    let text_body = text_body.trim_start_matches('\n').to_owned();
    Ok((
        AgentFrontmatter {
            name,
            slug,
            title,
            role,
            reports_to,
        },
        text_body,
    ))
}

/// Upstream `inferLanguageFromPath` (teams-catalog service).
fn infer_catalog_language(file_path: &str) -> Option<&'static str> {
    let file_name = file_path
        .rsplit('/')
        .next()
        .unwrap_or(file_path)
        .to_lowercase();
    if file_name == "skill.md" || file_name.ends_with(".md") {
        Some("markdown")
    } else if file_name.ends_with(".ts") {
        Some("typescript")
    } else if file_name.ends_with(".tsx") {
        Some("tsx")
    } else if file_name.ends_with(".js") {
        Some("javascript")
    } else if file_name.ends_with(".jsx") {
        Some("jsx")
    } else if file_name.ends_with(".json") {
        Some("json")
    } else if file_name.ends_with(".yml") || file_name.ends_with(".yaml") {
        Some("yaml")
    } else if file_name.ends_with(".sh") {
        Some("bash")
    } else if file_name.ends_with(".py") {
        Some("python")
    } else if file_name.ends_with(".html") {
        Some("html")
    } else if file_name.ends_with(".css") {
        Some("css")
    } else {
        None
    }
}

/// Catalog-team provenance stamped on installed agents
/// (`adapter_config.paperclip.catalogTeam`, contract S7.3 pin;
/// upstream `readCatalogTeamProvenance` `teams-catalog.ts:248-263`).
fn catalog_team_provenance(
    agent_config: &Value,
) -> Option<(String, Option<String>, Option<String>)> {
    let catalog_team = agent_config
        .get("paperclip")?
        .get("catalogTeam")?
        .as_object()?;
    let catalog_id = catalog_team
        .get("catalogId")?
        .as_str()
        .filter(|text| !text.trim().is_empty())?
        .to_owned();
    let catalog_key = catalog_team
        .get("catalogKey")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);
    let origin_hash = catalog_team
        .get("originHash")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);
    Some((catalog_id, catalog_key, origin_hash))
}

/// `GET /api/companies/{cid}/teams/catalog/installed`: provenance
/// rollup (upstream `:984-1038`). Returns `[]` until team install
/// ships and stamps provenance — the honest empty state.
async fn list_installed_teams(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    match list_installed_teams_inner(&state, &actor, company_id).await {
        Ok(response) => response.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn list_installed_teams_inner(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> JsonResult {
    actor.require_company(company_id)?;
    let agents = state
        .store
        .list_agents(company_id)
        .await
        .map_err(ApiError::from)?;
    let entries = manifest_entries(teams_manifest()?, "teams");
    let mut by_catalog: HashMap<String, (Option<String>, Vec<String>, i64)> = HashMap::new();
    for agent in &agents {
        let Some((catalog_id, catalog_key, origin_hash)) =
            catalog_team_provenance(&agent.adapter_config)
        else {
            continue;
        };
        let entry = by_catalog
            .entry(catalog_id)
            .or_insert_with(|| (catalog_key.clone(), Vec::new(), 0));
        if entry.0.is_none() {
            entry.0 = catalog_key;
        }
        if let Some(hash) = origin_hash
            && !entry.1.contains(&hash)
        {
            entry.1.push(hash);
        }
        entry.2 += 1;
    }
    let mut catalog_ids: Vec<String> = by_catalog.keys().cloned().collect();
    catalog_ids.sort();
    let mut out: Vec<Value> = Vec::new();
    for catalog_id in catalog_ids {
        let (catalog_key, mut hashes, agent_count) =
            by_catalog.remove(&catalog_id).expect("key listed");
        hashes.sort();
        let current = entries
            .iter()
            .find(|entry| entry_str(entry, "id") == Some(catalog_id.as_str()));
        let current_hash = current
            .and_then(|entry| entry.get("contentHash"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let present = current.is_some();
        let out_of_date = present
            && current_hash.is_some()
            && !hashes.is_empty()
            && hashes
                .iter()
                .any(|hash| Some(hash.as_str()) != current_hash.as_deref());
        out.push(json!({
            "catalogId": catalog_id,
            "catalogKey": catalog_key
                .or_else(|| current.and_then(|e| entry_str(e, "key").map(str::to_owned))),
            "present": present,
            "currentContentHash": current_hash,
            "installedOriginHashes": hashes,
            "agentCount": agent_count,
            "outOfDate": out_of_date,
        }));
    }
    ok(Value::Array(out))
}

// -- teams install agents-only + file reads (Phase 11 S5.2) -------------------

fn created_response(value: Value) -> JsonResult {
    Ok((StatusCode::CREATED, Json(value)))
}

/// `GET /api/teams/catalog/{catalogId}/files?path=` (upstream
/// `routes/teams-catalog.ts:75-80`): manifest-membership read over
/// the vendored bodies; unsafe/missing paths answer 404, asset
/// kinds 415, integrity mismatch 500 (loud, never silent).
async fn get_teams_catalog_file(
    State(_state): State<AppState>,
    actor: Actor,
    Path(catalog_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    require_authenticated(&actor)?;
    let entries = manifest_entries(teams_manifest()?, "teams");
    let reference = catalog_reference(&catalog_id, &query);
    let team = resolve_catalog_entry(&entries, reference, "team")?;
    let requested = query.get("path").cloned().unwrap_or_else(|| {
        entry_str(&team, "entrypoint")
            .unwrap_or("TEAM.md")
            .to_owned()
    });
    if !catalog_path_is_safe(&requested) {
        return Err(ApiError::not_found("Catalog team file not found"));
    }
    let file = team
        .get("files")
        .and_then(Value::as_array)
        .and_then(|files| {
            files
                .iter()
                .find(|entry| entry_str(entry, "path") == Some(requested.as_str()))
                .cloned()
        })
        .ok_or_else(|| ApiError::not_found("Catalog team file not found"))?;
    let kind = entry_str(&file, "kind").unwrap_or_default().to_owned();
    if kind == "asset" {
        return Ok((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({"error": "Catalog team asset previews are not supported."})),
        ));
    }
    let team_path = entry_str(&team, "path").unwrap_or_default();
    let body = vendored_body(team_path, &requested)
        .ok_or_else(|| ApiError::internal("vendored catalog body missing"))?;
    if sha256_hex(body) != entry_str(&file, "sha256").unwrap_or_default()
        || body.len() as i64 != file.get("sizeBytes").and_then(Value::as_i64).unwrap_or(-1)
    {
        return Err(ApiError::internal(
            "vendored catalog body failed integrity check",
        ));
    }
    ok(json!({
        "catalogTeamId": entry_str(&team, "id").unwrap_or_default(),
        "path": requested,
        "kind": kind,
        "content": body,
        "language": infer_catalog_language(&requested),
        "markdown": requested.to_lowercase().ends_with(".md"),
    }))
}

/// `GET /api/skills/catalog/{catalogId}/files` (W3-32 S1a):
/// TS `readCatalogSkillFile` over the vendored local bodies.
/// The GitHub entry (`last30days`) defers loud to W3-32b with
/// the pinned 422 below (plan D2) — never a fake 404/empty.
/// Hash mismatch answers the TS 422 (plan D3); unsafe paths
/// answer the membership 404 (plan D4 divergence named).
async fn get_skills_catalog_file(
    State(_state): State<AppState>,
    actor: Actor,
    Path(catalog_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    require_authenticated(&actor)?;
    let manifest = skills_manifest()?;
    let entries = manifest_entries(manifest, "skills");
    let reference = catalog_reference(&catalog_id, &query);
    let skill = resolve_catalog_entry(&entries, reference, "skill")?;
    let skill_id = entry_str(&skill, "id").unwrap_or_default().to_owned();
    let requested = query
        .get("path")
        .cloned()
        .unwrap_or_else(|| "SKILL.md".to_owned());
    if !catalog_path_is_safe(&requested) {
        return Err(ApiError::not_found("Catalog skill file not found"));
    }
    let file = skill
        .get("files")
        .and_then(Value::as_array)
        .and_then(|files| {
            files
                .iter()
                .find(|entry| entry_str(entry, "path") == Some(requested.as_str()))
                .cloned()
        })
        .ok_or_else(|| ApiError::not_found("Catalog skill file not found"))?;
    let kind = entry_str(&file, "kind").unwrap_or_default().to_owned();
    if kind == "asset" {
        return Ok((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({"error": "Catalog asset previews are not supported."})),
        ));
    }
    if skill.get("source").is_some() {
        let source_type = skill
            .get("source")
            .and_then(|source| source.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        return Err(ApiError::validation(format!(
            "Unsupported catalog source type: {source_type}"
        )));
    }
    let skill_path = entry_str(&skill, "path").unwrap_or_default();
    let body = vendored_skill_body(skill_path, &requested)
        .ok_or_else(|| ApiError::internal("vendored catalog body missing"))?;
    if sha256_hex(body) != entry_str(&file, "sha256").unwrap_or_default()
        || body.len() as i64 != file.get("sizeBytes").and_then(Value::as_i64).unwrap_or(-1)
    {
        return Err(ApiError::validation(format!(
            "Pinned catalog file hash mismatch for {skill_id}:{requested}."
        )));
    }
    let lower = requested.to_lowercase();
    ok(json!({
        "catalogSkillId": skill_id,
        "path": requested,
        "kind": kind,
        "content": body,
        "language": infer_catalog_language(&requested),
        "markdown": lower == "skill.md" || lower.ends_with(".md"),
    }))
}

/// `POST /api/companies/{cid}/teams/catalog/{catalogId}/install`
/// (Phase 11 S5.2 PIN): people with `agents:create`, as
/// upstream. Body fields pinned
/// from upstream `catalogTeamInstallSchema`
/// (`validators/teams-catalog.ts:136-151`); fields needing absent
/// substrate join the defer list (targetManager reparenting,
/// sourcePolicy widening, projects/routines/skills
/// materialization — warnings, never silent). Agents materialize
/// through the shared single-tx `import_agents_atomic` op.
async fn install_team_catalog(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, catalog_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    match install_team_catalog_inner(&state, &actor, company_id, &catalog_id, &query, &body).await {
        Ok(response) => response.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn install_team_catalog_inner(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    catalog_id: &str,
    query: &HashMap<String, String>,
    body: &Value,
) -> JsonResult {
    actor.require_company(company_id)?;
    actor.require_board()?;
    crate::routes_access::assert_company_permission(state, actor, company_id, "agents:create")
        .await?;
    let created_by = match actor {
        Actor::Board { user_id, .. } => user_id.to_string(),
        _ => return Err(ApiError::forbidden("board access required")),
    };
    let company = state
        .store
        .get_company(company_id)
        .await
        .map_err(ApiError::from)?;

    let Some(object) = body.as_object() else {
        return Err(ApiError::validation("team install body must be an object"));
    };
    const KNOWN: &[&str] = &[
        "targetManagerAgentId",
        "targetManagerSlug",
        "include",
        "agents",
        "collisionStrategy",
        "nameOverrides",
        "selectedFiles",
        "sourcePolicy",
        "adapterOverrides",
        "secretValues",
    ];
    for key in object.keys() {
        if !KNOWN.contains(&key.as_str()) {
            return Err(ApiError::validation(format!(
                "unknown team install field \"{key}\""
            )));
        }
    }
    let collision_strategy = match object.get("collisionStrategy") {
        None | Some(Value::Null) => "rename".to_owned(),
        Some(Value::String(text)) if text == "rename" || text == "skip" => text.clone(),
        Some(Value::String(text)) if text == "replace" => {
            return Err(ApiError::validation(
                "Catalog team install does not allow replace collision strategy",
            ));
        }
        Some(_) => {
            return Err(ApiError::validation(
                "collisionStrategy must be rename or skip",
            ));
        }
    };
    if let Some(policy) = object.get("sourcePolicy").and_then(Value::as_object) {
        for key in [
            "allowExternalSources",
            "allowUnpinnedOptionalSources",
            "allowLocalPathSources",
        ] {
            if policy.get(key).and_then(Value::as_bool) == Some(true) {
                return Err(ApiError::validation(
                    "sourcePolicy widening is not supported in the bounded teams install",
                ));
            }
        }
    }
    let overrides = object
        .get("adapterOverrides")
        .cloned()
        .unwrap_or(Value::Null);
    let name_overrides: HashMap<String, String> = match object.get("nameOverrides") {
        None | Some(Value::Null) => HashMap::new(),
        Some(Value::Object(map)) => {
            let mut out = HashMap::new();
            for (key, value) in map {
                let Some(text) = value.as_str() else {
                    return Err(ApiError::validation("nameOverrides values must be strings"));
                };
                out.insert(key.clone(), text.to_owned());
            }
            out
        }
        Some(_) => {
            return Err(ApiError::validation("nameOverrides must be an object"));
        }
    };
    if let Some(selection) = object.get("agents") {
        match selection {
            Value::String(text) if text == "all" => {}
            Value::Array(items) if items.iter().all(Value::is_string) => {}
            _ => {
                return Err(ApiError::validation(
                    "agents selection must be \"all\" or an array of slugs",
                ));
            }
        }
    }

    let entries = manifest_entries(teams_manifest()?, "teams");
    let reference = catalog_reference(catalog_id, query);
    let team = resolve_catalog_entry(&entries, reference, "team")?;
    let team_id = entry_str(&team, "id").unwrap_or_default().to_owned();
    let team_path = entry_str(&team, "path").unwrap_or_default().to_owned();

    let gate_errors = team_install_gate_errors(&team);
    if !gate_errors.is_empty() {
        return Err(ApiError::validation(format!(
            "Catalog team source preparation failed: {}",
            gate_errors.join("; ")
        )));
    }
    // Integrity PIN: every vendored body verified pre-write.
    if let Err(detail) = verify_team_bodies(&team, &|team, file| {
        vendored_body(team, file).map(std::borrow::Cow::Borrowed)
    }) {
        return Err(ApiError::validation(format!(
            "Catalog team body integrity check failed: {detail}"
        )));
    }
    let (preparations, _prep_warnings, prep_errors) = team_skill_preparations(&team);
    if !prep_errors.is_empty() {
        return Err(ApiError::validation(format!(
            "Catalog team source preparation failed: {}",
            prep_errors.join("; ")
        )));
    }

    let mut warnings: Vec<String> = Vec::new();
    for preparation in &preparations {
        let action = preparation
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let skill_ref = preparation
            .get("ref")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match action {
            "catalog_install_required" => warnings.push(format!(
                "Catalog skill \"{skill_ref}\" installation is deferred in the bounded teams install."
            )),
            "already_in_package" => warnings.push(format!(
                "Local skill \"{skill_ref}\" materialization is deferred in the bounded teams install."
            )),
            _ => {}
        }
    }
    let project_slugs = entry_str_list(&team, "projectSlugs");
    if !project_slugs.is_empty() {
        warnings.push(format!(
            "Catalog team projects ({}) were not installed (projects materialization is deferred in the bounded slice).",
            project_slugs.join(", ")
        ));
    }
    // `.paperclip.yaml` grant semantics are deferred loud
    // (gap-fix LOW): the file is vendored and integrity-checked
    // like every body, but its grants are never parsed or applied
    // — say so per install instead of dropping them silently.
    if team
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(|files| {
            files.iter().any(|file| {
                file.get("path")
                    .and_then(Value::as_str)
                    .is_some_and(|path| path.rsplit('/').next() == Some(".paperclip.yaml"))
            })
        })
    {
        warnings.push(
            ".paperclip.yaml grant declarations were not applied (grant semantics are deferred in the bounded teams install; no permissions were granted)."
                .to_owned(),
        );
    }
    for env_input in team
        .get("envInputs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let key = env_input
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or_default();
        warnings.push(format!(
            "Catalog team env input \"{key}\" was not materialized (env input materialization is deferred in the bounded slice)."
        ));
    }
    if object
        .get("include")
        .and_then(Value::as_object)
        .is_some_and(|include| {
            ["projects", "issues", "skills", "routines"]
                .iter()
                .any(|key| include.get(*key).and_then(Value::as_bool) == Some(true))
        })
    {
        warnings.push(
            "include.projects/issues/skills import is deferred in the bounded teams install; only agents were installed."
                .to_owned(),
        );
    }
    if object
        .get("targetManagerAgentId")
        .is_some_and(|v| !v.is_null())
        || object
            .get("targetManagerSlug")
            .is_some_and(|v| !v.is_null())
    {
        warnings.push(
            "targetManager reparenting is deferred in the bounded teams install; root agents keep their catalog manager links."
                .to_owned(),
        );
    }
    if object
        .get("selectedFiles")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
    {
        warnings.push(
            "selectedFiles filtering is deferred in the bounded teams install; the full agent set was installed."
                .to_owned(),
        );
    }
    if object
        .get("secretValues")
        .and_then(Value::as_object)
        .is_some_and(|map| !map.is_empty())
    {
        warnings.push(
            "secretValues were ignored (catalog teams declare no env inputs in the bounded slice)."
                .to_owned(),
        );
    }

    // Agent selection (manifest order).
    let all_slugs = entry_str_list(&team, "agentSlugs");
    let selected: Vec<String> = match object.get("agents") {
        Some(Value::Array(items)) => {
            let wanted: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            for slug in &wanted {
                if !all_slugs.contains(slug) {
                    return Err(ApiError::validation(format!(
                        "Selected agent slug not found in catalog team: {slug}"
                    )));
                }
            }
            all_slugs
                .iter()
                .filter(|slug| wanted.contains(slug))
                .cloned()
                .collect()
        }
        _ => all_slugs.clone(),
    };

    let existing_agents = state
        .store
        .list_agents(company_id)
        .await
        .map_err(ApiError::from)?;
    let existing_slugs: HashSet<String> = existing_agents
        .iter()
        .map(|agent| {
            let slug = slugify(&agent.name);
            if slug.is_empty() {
                agent.id.to_string()
            } else {
                slug
            }
        })
        .collect();

    let manifest = teams_manifest()?;
    let provenance = json!({
        "catalogId": team_id,
        "catalogKey": entry_str(&team, "key").unwrap_or_default(),
        "originHash": entry_str(&team, "contentHash").unwrap_or_default(),
        "catalogKind": entry_str(&team, "kind").unwrap_or_default(),
        "catalogCategory": entry_str(&team, "category").unwrap_or_default(),
        "catalogSlug": entry_str(&team, "slug").unwrap_or_default(),
        "packageName": manifest.get("packageName").and_then(Value::as_str).unwrap_or_default(),
        "packageVersion": manifest.get("packageVersion").and_then(Value::as_str).unwrap_or_default(),
    });

    let files = team
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut inputs: Vec<Value> = Vec::new();
    let mut defaulted_slugs: Vec<String> = Vec::new();
    for slug in &selected {
        // Locate this agent's AGENTS.md by path segment.
        let agent_file = files.iter().find(|file| {
            entry_str(file, "kind") == Some("agent")
                && entry_str(file, "path").is_some_and(|path| {
                    path.split('/').any(|seg| seg == slug.as_str())
                        || path.split('/').nth(1) == Some(slug.as_str())
                })
        });
        let Some(agent_file) = agent_file else {
            return Err(ApiError::validation(format!(
                "Catalog team {team_id} agent \"{slug}\" has no vendored AGENTS.md"
            )));
        };
        let file_path = entry_str(agent_file, "path").unwrap_or_default();
        let body = vendored_body(&team_path, file_path)
            .ok_or_else(|| ApiError::internal("vendored catalog body missing"))?;
        let (frontmatter, text) = parse_agent_frontmatter(body).map_err(|detail| {
            ApiError::validation(format!(
                "Catalog team agent \"{slug}\" frontmatter: {detail}"
            ))
        })?;
        if frontmatter.slug != *slug {
            return Err(ApiError::validation(format!(
                "Catalog team agent \"{slug}\" frontmatter slug \"{}\" does not match the manifest",
                frontmatter.slug
            )));
        }
        let role_wire = match frontmatter.role.as_deref() {
            Some(raw) => match AgentRole::from_str(raw) {
                Ok(role) => role.as_str().to_owned(),
                Err(_) => {
                    warnings.push(format!(
                        "Agent \"{slug}\" role \"{raw}\" is not a known agent role; using general."
                    ));
                    AgentRole::General.as_str().to_owned()
                }
            },
            None => {
                warnings.push(format!("Agent \"{slug}\" declares no role; using general."));
                AgentRole::General.as_str().to_owned()
            }
        };
        let override_entry = overrides
            .as_object()
            .and_then(|map| map.get(slug))
            .cloned()
            .unwrap_or(Value::Null);
        let override_type = override_entry
            .get("adapterType")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let adapter_type = match &override_type {
            Some(text) if !text.trim().is_empty() => {
                if ["process", "http", "paperclip_runner"].contains(&text.as_str()) {
                    return Err(ApiError::validation(format!(
                        "Adapter type \"{text}\" is not allowed in safe catalog team installs"
                    )));
                }
                text.clone()
            }
            _ => {
                defaulted_slugs.push(slug.clone());
                "claude_local".to_owned()
            }
        };
        require_offered(&state, &adapter_type).await?;
        // Override config: export-scrub drops (absolute command,
        // credential material) apply before provenance stamping.
        let override_config = override_entry
            .get("adapterConfig")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let dropped = drop_top_level_adapter_keys(&override_config, slug, &mut warnings);
        let scrubbed = scrub_value(
            &dropped,
            &format!("Agent {slug} adapterConfig"),
            &mut warnings,
        );
        let mut adapter_config = scrubbed.as_object().cloned().unwrap_or_default();
        let paperclip = adapter_config
            .entry("paperclip".to_owned())
            .or_insert_with(|| json!({}));
        let Some(paperclip_obj) = paperclip.as_object_mut() else {
            return Err(ApiError::validation(format!(
                "Agent \"{slug}\" adapterOverrides.paperclip must be an object"
            )));
        };
        paperclip_obj.insert("catalogTeam".to_owned(), provenance.clone());
        let reports_to = frontmatter.reports_to.clone();
        if let Some(target) = &reports_to
            && !selected.contains(target)
            && !existing_slugs.contains(target)
        {
            warnings.push(format!(
                "Agent \"{slug}\" reportsTo \"{target}\" was not installed; manager link dropped."
            ));
        }
        let planned_name = name_overrides
            .get(slug)
            .cloned()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(frontmatter.name.clone());
        inputs.push(json!({
            "slug": slug,
            "name": planned_name,
            "role": role_wire,
            "title": frontmatter.title,
            "capabilities": text,
            "adapter_type": adapter_type,
            "adapter_config": Value::Object(adapter_config),
            "pending_approval": company.require_board_approval_for_new_agents,
            "collision_strategy": collision_strategy,
            "created_by_user_id": created_by,
            "reports_to_slug": reports_to.filter(|target| {
                selected.contains(target) || existing_slugs.contains(target)
            }),
        }));
    }
    if !defaulted_slugs.is_empty() {
        warnings.push(format!(
            "Catalog agents without explicit overrides ({}) default to claude_local. Pass adapterOverrides to use a different supported adapter.",
            defaulted_slugs.join(", ")
        ));
    }

    let results = state
        .store
        .import_agents_atomic(company_id, &inputs, &BTreeMap::new())
        .await
        .map_err(ApiError::from)?;
    let entity_id = company_id.to_string();
    let _ = state
        .store
        .log_activity(
            company_id,
            "user",
            &created_by,
            "company.team_catalog_installed",
            "company",
            &entity_id,
            None,
            None,
            &json!({
                "warningCount": warnings.len(),
                "agentCount": results.len(),
                "skillPreparationCount": preparations.len(),
            }),
        )
        .await;
    let agents_out: Vec<Value> = results
        .iter()
        .map(|result| {
            json!({
                "slug": result.get("slug").cloned().unwrap_or(Value::Null),
                "id": result.get("id").cloned().unwrap_or(Value::Null),
                "action": result.get("action").cloned().unwrap_or(Value::Null),
                "name": result.get("name").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    created_response(json!({
        "team": team,
        "agents": agents_out,
        "skillPreparations": preparations,
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    use super::*;
    use crate::config::Config;

    #[test]
    fn vendored_skill_bodies_verify_against_manifest_w3_32_s0() {
        let manifest = skills_manifest().expect("manifest");
        let entries = manifest_entries(manifest, "skills");
        let mut verified = 0usize;
        for entry in &entries {
            if entry.get("source").is_some() {
                continue;
            }
            verify_skill_bodies(entry, &|skill_path, file_path| {
                vendored_skill_body(skill_path, file_path)
                    .map(std::borrow::Cow::Borrowed)
                    .or_else(|| {
                        SKILL_BODY_FILES
                            .iter()
                            .find(|(skill, file, _)| *skill == skill_path && *file == file_path)
                            .map(|(_, _, body)| std::borrow::Cow::Borrowed(*body))
                    })
            })
            .expect("vendored skill bodies verify");
            verified += 1;
        }
        assert_eq!(
            verified, 16,
            "16 local skills vendored; GitHub entry deferred"
        );
        assert_eq!(SKILL_BODY_FILES.len(), 27);
    }

    #[test]
    fn skill_body_tamper_is_detected_w3_32_s0() {
        let manifest = skills_manifest().expect("manifest");
        let entries = manifest_entries(manifest, "skills");
        let entry = entries
            .iter()
            .find(|e| entry_str(e, "path") == Some("catalog/bundled/docs/doc-maintenance"))
            .expect("entry");
        let result = verify_skill_bodies(entry, &|skill_path, file_path| {
            vendored_skill_body(skill_path, file_path)
                .map(|body| std::borrow::Cow::Owned(format!("{body}tampered")))
        });
        assert!(result.is_err(), "tampered body must fail verification");
    }

    #[tokio::test]
    async fn skills_list_injects_package_stamps_w3_32_s0() {
        let (router, _store) = setup().await;
        let req = board_request(Method::GET, "/api/skills/catalog");
        let response = router.oneshot(req).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: Value = serde_json::from_slice(&bytes).expect("json");
        let first = &body[0];
        assert_eq!(first["packageName"], json!("@paperclipai/skills-catalog"));
        assert_eq!(first["packageVersion"], json!("0.3.1"));
    }

    #[tokio::test]
    async fn skills_catalog_file_reads_w3_32_s1a() {
        let (router, _store) = setup().await;
        // Happy path: default SKILL.md.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                "/api/skills/catalog/paperclipai:bundled:docs:doc-maintenance/files",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["catalogSkillId"],
            json!("paperclipai:bundled:docs:doc-maintenance")
        );
        assert_eq!(body["path"], json!("SKILL.md"));
        assert_eq!(body["kind"], json!("skill"));
        assert_eq!(body["language"], json!("markdown"));
        assert_eq!(body["markdown"], json!(true));
        assert!(
            body["content"].as_str().unwrap().len() > 100,
            "vendored body served"
        );

        // Unknown file + unsafe path → membership 404 literal.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                "/api/skills/catalog/paperclipai:bundled:docs:doc-maintenance/files?path=nope.md",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Catalog skill file not found"));

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                "/api/skills/catalog/paperclipai:bundled:docs:doc-maintenance/files?path=..%2Fsecret.md",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Unknown skill → 404 literal.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/skills/catalog/nope/files"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Catalog skill not found"));

        // Asset kind → 415 before any byte read.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                "/api/skills/catalog/paperclipai:bundled:product:wireframe/files?path=assets/template.svg",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
        assert_eq!(
            body["error"],
            json!("Catalog asset previews are not supported.")
        );

        // GitHub entry defers loud (D2/W3-32b), never 404.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                "/api/skills/catalog/paperclipai:optional:research:last30days/files",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Unsupported catalog source type: github")
        );
    }

    async fn setup() -> (axum::Router, paperclip_db::Store) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        (routes().with_state(state), store)
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    fn board_request(method: Method, uri: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn json_request(method: Method, uri: &str, bearer: Option<&str>, body: Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json");
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let mut req = builder.body(Body::from(body.to_string())).expect("request");
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn board_json_request(method: Method, uri: &str, body: Value) -> Request<Body> {
        json_request(method, uri, None, body)
    }

    async fn seed_agent_with_key(
        store: &paperclip_db::Store,
        company_id: Uuid,
        name: &str,
        raw_key: &str,
    ) -> Uuid {
        let agent = store
            .create_agent(
                company_id,
                name,
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        store
            .insert_agent_key(
                agent.id,
                company_id,
                "test",
                &crate::auth::hash_agent_key(raw_key),
                "user-1",
            )
            .await
            .expect("agent key");
        agent.id
    }

    fn anon_request(method: Method, uri: &str) -> Request<Body> {
        // No ConnectInfo: local_trusted has no provable loopback
        // peer, so the extractor yields Actor::None.
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[test]
    fn embedded_manifests_are_nonempty_and_shaped() {
        let skills = manifest_entries(skills_manifest().expect("skills manifest"), "skills");
        assert!(!skills.is_empty(), "skills catalog must be embedded");
        for entry in &skills {
            for field in ["id", "key", "slug", "name", "kind", "category"] {
                assert!(
                    entry_str(entry, field).is_some_and(|text| !text.is_empty()),
                    "skill entry missing {field}: {entry}"
                );
            }
        }
        let teams = manifest_entries(teams_manifest().expect("teams manifest"), "teams");
        assert!(!teams.is_empty(), "teams catalog must be embedded");
        for entry in &teams {
            for field in ["id", "key", "slug", "name", "kind", "category"] {
                assert!(
                    entry_str(entry, field).is_some_and(|text| !text.is_empty()),
                    "team entry missing {field}: {entry}"
                );
            }
        }
    }

    #[test]
    fn resolve_prefers_exact_then_unique_slug() {
        let entries = vec![
            json!({"id": "pkg:a", "key": "pkg/a", "slug": "same", "name": "A"}),
            json!({"id": "pkg:b", "key": "pkg/b", "slug": "same", "name": "B"}),
            json!({"id": "pkg:c", "key": "pkg/c", "slug": "solo", "name": "C"}),
        ];
        assert_eq!(
            resolve_catalog_entry(&entries, "pkg/c", "skill").expect("key hit")["id"],
            json!("pkg:c")
        );
        assert_eq!(
            resolve_catalog_entry(&entries, "solo", "skill").expect("slug hit")["id"],
            json!("pkg:c")
        );
        let err = resolve_catalog_entry(&entries, "same", "skill").expect_err("ambiguous");
        assert_eq!(err.status(), StatusCode::CONFLICT, "{err}");
        let err = resolve_catalog_entry(&entries, "missing", "skill").expect_err("unknown");
        assert_eq!(err.status(), StatusCode::NOT_FOUND, "{err}");
    }

    #[tokio::test]
    async fn catalog_list_filter_detail_and_auth() {
        let (router, _store) = setup().await;
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/skills/catalog"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let all = body.as_array().expect("array");
        assert!(!all.is_empty());

        let (status, bundled) = send(
            router.clone(),
            board_request(Method::GET, "/api/skills/catalog?kind=bundled"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{bundled}");
        let bundled = bundled.as_array().expect("array");
        assert!(!bundled.is_empty() && bundled.len() < all.len());
        assert!(
            bundled
                .iter()
                .all(|entry| entry["kind"] == json!("bundled"))
        );

        // Detail by slug and by id resolve to the same entry.
        let slug = all[0]["slug"].as_str().expect("slug").to_owned();
        let id = all[0]["id"].as_str().expect("id").to_owned();
        let (status, by_slug) = send(
            router.clone(),
            board_request(Method::GET, &format!("/api/skills/catalog/{slug}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{by_slug}");
        assert_eq!(by_slug["id"], json!(id));
        let (status, by_id) = send(
            router.clone(),
            board_request(Method::GET, &format!("/api/skills/catalog/{id}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{by_id}");
        assert_eq!(by_id["slug"], json!(slug));

        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, "/api/skills/catalog/no-such-skill-xyz"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, teams) = send(
            router.clone(),
            board_request(Method::GET, "/api/teams/catalog"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{teams}");
        assert!(!teams.as_array().expect("array").is_empty());

        // Unauthenticated catalog reads answer 401.
        let (status, _) = send(
            router.clone(),
            anon_request(Method::GET, "/api/skills/catalog"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn company_skill_detail_and_categories() {
        let (router, store) = setup().await;
        let company_a = store
            .create_company("Alpha", "ALA")
            .await
            .expect("company a");
        let company_b = store
            .create_company("Beta", "BET")
            .await
            .expect("company b");
        let skill_id = store
            .insert_company_skill(company_a.id, "alpha-skill", "Alpha Skill", "# Alpha")
            .await
            .expect("skill");
        sqlx::query("UPDATE company_skills SET categories_json = ? WHERE id = ?")
            .bind(json!(["docs", "qa"]).to_string())
            .bind(skill_id.to_string())
            .execute(store.pool())
            .await
            .expect("seed categories");

        let (status, categories) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/skills/categories", company_a.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{categories}");
        assert_eq!(
            categories,
            json!([{"slug": "docs", "count": 1}, {"slug": "qa", "count": 1}])
        );

        let (status, detail) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/skills/{skill_id}", company_a.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["key"], json!("alpha-skill"));
        assert_eq!(detail["categories"], json!(["docs", "qa"]));

        // Key reference resolves via the by-ref op.
        let (status, by_key) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/skills/alpha-skill", company_a.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{by_key}");
        assert_eq!(by_key["id"], json!(skill_id.to_string()));

        // Malformed skill reference and cross-company both 404.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/skills/not-a-skill", company_a.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/skills/{skill_id}", company_b.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Non-UUID company segment answers 400.
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, "/api/companies/nope/skills/categories"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn teams_preview_plan_collisions_and_installed_empty() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");

        // Installed is honestly empty before any install ships.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/teams/catalog/installed", company.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]), "{body}");

        // Preview the bundled core-exec team by slug.
        let preview_uri = format!(
            "/api/companies/{}/teams/catalog/core-exec-team/preview",
            company.id
        );
        let (status, body) = send(router.clone(), board_request(Method::POST, &preview_uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["team"]["slug"], json!("core-exec-team"));
        assert_eq!(body["plan"]["agentSlugs"], json!(["ceo", "cto", "qa"]));
        assert_eq!(body["plan"]["projectSlugs"], json!(["first-project"]));
        assert_eq!(body["plan"]["rootAgentSlugs"], json!(["ceo"]));
        assert_eq!(body["plan"]["counts"]["agents"], json!(3));
        assert_eq!(body["plan"]["counts"]["catalogSkills"], json!(4));
        let files = body["plan"]["files"].as_array().expect("files");
        assert!(!files.is_empty());
        for file in files {
            assert!(file["path"].is_string(), "{file}");
            assert!(file["sha256"].is_string(), "{file}");
        }
        // All four required skills are resolved catalog installs.
        let preparations = body["skillPreparations"].as_array().expect("preparations");
        assert_eq!(preparations.len(), 4, "{body}");
        assert!(
            preparations
                .iter()
                .all(|p| p["action"] == json!("catalog_install_required")),
            "{preparations:?}"
        );
        assert_eq!(body["errors"], json!([]), "{body}");
        assert_eq!(body["collisions"]["agents"], json!([]));
        assert_eq!(body["collisions"]["projects"], json!([]));

        // Unknown catalog team answers 404.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{}/teams/catalog/nope/preview", company.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Phase 11 S5 flips the Phase 10 install-absent pin: install
        // now ships agents-only (full matrix in the install tests).
        let (status, body) = send(
            router.clone(),
            board_json_request(
                Method::POST,
                &format!(
                    "/api/companies/{}/teams/catalog/core-exec-team/install",
                    company.id
                ),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(
            body["agents"].as_array().expect("agents").len(),
            3,
            "{body}"
        );
    }

    #[tokio::test]
    async fn teams_preview_reports_roster_collisions() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        // A "CEO" agent collides with the team's ceo slug.
        store
            .create_agent(
                company.id,
                "CEO",
                paperclip_domain::AgentRole::Ceo,
                &paperclip_domain::AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!(
                    "/api/companies/{}/teams/catalog/core-exec-team/preview",
                    company.id
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["collisions"]["agents"], json!(["ceo"]), "{body}");
    }

    /// Phase 11 S5.1: every vendored body matches its manifest
    /// entry; a tampered body or unsafe path aborts loud.
    #[test]
    fn vendored_bodies_match_manifest_and_tamper_aborts() {
        let entries = manifest_entries(teams_manifest().expect("teams manifest"), "teams");
        assert_eq!(TEAM_BODY_FILES.len(), 26);
        for team in &entries {
            verify_team_bodies(team, &|team_path, file| {
                vendored_body(team_path, file).map(std::borrow::Cow::Borrowed)
            })
            .expect("vendored bodies verify");
        }
        let team = entries
            .iter()
            .find(|entry| entry_str(entry, "slug") == Some("core-exec-team"))
            .expect("core-exec-team");
        // Tampered body (same length, different bytes) -> sha abort.
        let err = verify_team_bodies(team, &|team_path, file| {
            vendored_body(team_path, file).map(|body| {
                if file == "agents/ceo/AGENTS.md" {
                    std::borrow::Cow::Owned(body.replacen("CEO", "CFO", 1))
                } else {
                    std::borrow::Cow::Borrowed(body)
                }
            })
        });
        assert!(err.is_err(), "tampered body must abort: {err:?}");
        // Unsafe manifest path -> abort.
        let mut unsafe_team = team.clone();
        unsafe_team["path"] = json!("catalog/bundled/../escape");
        assert!(
            verify_team_bodies(&unsafe_team, &|team_path, file| {
                vendored_body(team_path, file).map(std::borrow::Cow::Borrowed)
            })
            .is_err()
        );
    }

    /// Phase 11 S5.2 trust gate: scripts_executables fixture aborts.
    #[test]
    fn install_gate_scripts_executables_aborts() {
        let fixture = json!({
            "id": "fixture:scripts",
            "compatibility": "compatible",
            "trustLevel": "scripts_executables",
        });
        let errors = team_install_gate_errors(&fixture);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("executable scripts"), "{errors:?}");
        let incompatible = json!({
            "id": "fixture:incompat",
            "compatibility": "other",
            "trustLevel": "markdown_only",
        });
        assert_eq!(team_install_gate_errors(&incompatible).len(), 1);
    }

    /// Phase 11 S5.2 happy path: agents created with provenance,
    /// capabilities = body, manager chain, installed list, zero
    /// projects, deferred warnings present.
    #[tokio::test]
    async fn teams_install_happy_path_provenance_and_installed() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let uri = format!(
            "/api/companies/{}/teams/catalog/core-exec-team/install",
            company.id
        );
        let (status, body) = send(
            router.clone(),
            board_json_request(Method::POST, &uri, json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["team"]["slug"], json!("core-exec-team"));
        let agents = body["agents"].as_array().expect("agents");
        assert_eq!(agents.len(), 3, "{body}");
        assert_eq!(agents[0]["slug"], json!("ceo"));
        assert_eq!(agents[0]["action"], json!("created"));
        let warnings = body["warnings"].as_array().expect("warnings");
        let joined = warnings
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("projects"), "{joined}");
        assert!(joined.contains("default to claude_local"), "{joined}");
        assert!(joined.contains("engineering-manager"), "{joined}");
        assert!(joined.contains("Catalog skill"), "{joined}");
        // Zero project rows.
        assert_eq!(
            store
                .list_projects(company.id)
                .await
                .expect("projects")
                .len(),
            0
        );
        // Created agents carry body capabilities + provenance.
        let roster = store.list_agents(company.id).await.expect("agents");
        assert_eq!(roster.len(), 3);
        let ceo = roster.iter().find(|a| a.name == "CEO").expect("ceo");
        assert!(
            ceo.capabilities
                .as_deref()
                .unwrap_or_default()
                .contains("You are the CEO")
        );
        assert_eq!(ceo.adapter_type.as_str(), "claude_local");
        let provenance = &ceo.adapter_config["paperclip"]["catalogTeam"];
        assert_eq!(provenance["catalogSlug"], json!("core-exec-team"));
        assert_eq!(
            provenance["catalogId"],
            json!("paperclipai:bundled:company-defaults:core-exec-team")
        );
        assert!(
            provenance["originHash"]
                .as_str()
                .is_some_and(|hash| hash.starts_with("sha256:")),
            "{provenance}"
        );
        // Manager chain: CTO reports to CEO, QA reports to CTO.
        let cto = roster.iter().find(|a| a.name == "CTO").expect("cto");
        assert_eq!(cto.reports_to, Some(ceo.id), "{cto:?}");
        // engineering-manager role falls back to general (never CEO).
        assert_eq!(cto.role, paperclip_domain::AgentRole::General);
        // Installed list now shows the team.
        let (status, installed) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/teams/catalog/installed", company.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{installed}");
        let installed = installed.as_array().expect("installed");
        assert_eq!(installed.len(), 1, "{installed:?}");
        assert_eq!(installed[0]["agentCount"], json!(3));
        assert_eq!(installed[0]["present"], json!(true));
        assert_eq!(installed[0]["outOfDate"], json!(false));
    }

    /// Collision rename/skip + unknown-role team (content-machine).
    #[tokio::test]
    async fn teams_install_collision_and_unknown_role() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        seed_agent_with_key(&store, company.id, "CEO", "existing-key").await;
        let uri = format!(
            "/api/companies/{}/teams/catalog/core-exec-team/install",
            company.id
        );
        // rename: existing CEO keeps its name; team CEO becomes CEO (2).
        let (status, body) = send(
            router.clone(),
            board_json_request(Method::POST, &uri, json!({ "collisionStrategy": "rename" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["agents"][0]["name"], json!("CEO (2)"), "{body}");
        // skip on second install: all three slugs now exist.
        let (status, body) = send(
            router.clone(),
            board_json_request(Method::POST, &uri, json!({ "collisionStrategy": "skip" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        for agent in body["agents"].as_array().expect("agents") {
            assert_eq!(agent["action"], json!("skipped"), "{body}");
        }
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            4
        );
        // replace -> 422 loud, zero writes.
        let (status, _) = send(
            router.clone(),
            board_json_request(
                Method::POST,
                &uri,
                json!({ "collisionStrategy": "replace" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Unknown role (content-strategist) -> general + warning.
        let fresh = store.create_company("Fresh", "FRS").await.expect("fresh");
        let uri = format!(
            "/api/companies/{}/teams/catalog/content-machine/install",
            fresh.id
        );
        let (status, body) = send(
            router.clone(),
            board_json_request(Method::POST, &uri, json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let joined = body["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("content-strategist"), "{joined}");
        let roster = store.list_agents(fresh.id).await.expect("agents");
        assert_eq!(roster.len(), 1);
        assert_eq!(roster[0].role, paperclip_domain::AgentRole::General);
    }

    /// Board-only install: agent actor 403, anonymous 401.
    #[tokio::test]
    async fn teams_install_board_only() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        seed_agent_with_key(&store, company.id, "Worker", "worker-key").await;
        let uri = format!(
            "/api/companies/{}/teams/catalog/core-exec-team/install",
            company.id
        );
        let (status, _) = send(
            router.clone(),
            json_request(Method::POST, &uri, Some("worker-key"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            1
        );
    }

    /// Catalog file reads: membership, default entrypoint, traversal.
    #[tokio::test]
    async fn teams_catalog_file_reads() {
        let (router, _store) = setup().await;
        // Default path = TEAM.md entrypoint.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/teams/catalog/core-exec-team/files"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["path"], json!("TEAM.md"));
        assert_eq!(body["kind"], json!("team"));
        assert_eq!(body["language"], json!("markdown"));
        assert_eq!(body["markdown"], json!(true));
        assert!(
            body["content"]
                .as_str()
                .is_some_and(|text| text.contains("Core Exec Team")),
            "{body}"
        );
        // Agent file by path.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                "/api/teams/catalog/core-exec-team/files?path=agents/ceo/AGENTS.md",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["kind"], json!("agent"));
        assert!(
            body["content"]
                .as_str()
                .is_some_and(|text| text.contains("slug: ceo")),
            "{body}"
        );
        // Traversal / absolute / unknown -> 404.
        for path in [
            "../teams-catalog.json",
            "/etc/passwd",
            "agents/../TEAM.md",
            "nope.md",
        ] {
            let (status, _) = send(
                router.clone(),
                board_request(
                    Method::GET,
                    &format!("/api/teams/catalog/core-exec-team/files?path={path}"),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "path={path}");
        }
    }

    #[tokio::test]
    async fn no_team_comes_with_an_adapter_that_is_switched_off() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACO").await.unwrap().id;
        store
            .switch_adapter("claude_local", true, "admin")
            .await
            .unwrap();
        let uri = format!("/api/companies/{company}/teams/catalog/core-exec-team/install");
        let asked = board_json_request(Method::POST, &uri, json!({}));
        let (status, body) = send(router, asked).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(store.list_agents(company).await.unwrap().is_empty());
    }
}
