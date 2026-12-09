//! Phase 9 S5 UI batch 1 bounded slice (contract section 7):
//! company skill detail-lite + category counts, and embedded
//! skills/teams catalog list+detail reads. Catalog entries are
//! pure functions over the embedded upstream manifests
//! (`assets/skills-catalog.json`, `assets/teams-catalog.json`,
//! copied read-only from the upstream generated catalogs) — no
//! store ops, no migration. Everything else in the batch-1
//! line stays deferred loud (contract 7.2/10): no write surface,
//! no catalog `files` routes, no teams install/preview.
//!
//! Wiring: declared from `routes_mcp4` via `#[path]` until INT
//! registers the crate-root module + `app()` merge +
//! `ROUTE_CATALOG` rows (contract 2.1).

use std::collections::HashMap;
use std::sync::OnceLock;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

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
        .route("/api/teams/catalog", get(list_teams_catalog))
        .route("/api/teams/catalog/{catalogId}", get(get_teams_catalog))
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

fn skills_manifest() -> Result<&'static Value, ApiError> {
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

fn manifest_entries(manifest: &Value, key: &str) -> Vec<Value> {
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
fn resolve_catalog_entry(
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
    let entries = manifest_entries(skills_manifest()?, "skills");
    ok(Value::Array(filter_catalog(
        &entries,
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
    let entries = manifest_entries(skills_manifest()?, "skills");
    let reference = catalog_reference(&catalog_id, &query);
    ok(resolve_catalog_entry(&entries, reference, "skill")?)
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
    let counts = state
        .store
        .skill_category_counts(company_id)
        .await
        .map_err(ApiError::from)?;
    ok(Value::Array(counts))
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
    if let Ok(skill_uuid) = Uuid::parse_str(skill_id) {
        let skill = state
            .store
            .get_company_skill(company_id, skill_uuid)
            .await
            .map_err(ApiError::from)?;
        return ok(skill);
    }
    let skill = state
        .store
        .get_company_skill_by_ref(company_id, skill_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Skill not found"))?;
    ok(skill)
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
}
