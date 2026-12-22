//! W3-32 S1b tests: catalog install (create / unchanged /
//! conflicts / loud GitHub deferral) over the merged
//! catalog + skills routers. In-memory store only.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_server::AppState;
use paperclip_server::config::Config;
use paperclip_server::routes_catalog::routes as catalog_routes;
use paperclip_server::routes_skills::routes as skills_routes;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

async fn setup() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    (
        catalog_routes().merge(skills_routes()).with_state(state),
        store,
    )
}

fn request(method: Method, uri: &str, body: Value) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json");
    let mut req = builder.body(Body::from(body.to_string())).expect("request");
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    req
}

async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(req).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn make_company(store: &paperclip_db::Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

const DOC_ID: &str = "paperclipai:bundled:docs:doc-maintenance";
const DOC_KEY: &str = "paperclipai/bundled/docs/doc-maintenance";

fn install_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/skills/install-catalog")
}

#[tokio::test]
async fn install_catalog_creates_then_unchanged() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32IA").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &install_uri(company_id),
            json!({"catalogSkillId": DOC_ID}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(body["action"], json!("created"), "body: {body}");
    assert_eq!(body["skill"]["key"], json!(DOC_KEY), "body: {body}");
    assert_eq!(
        body["skill"]["sourceType"],
        json!("catalog"),
        "body: {body}"
    );
    let metadata = &body["skill"]["metadata"];
    assert_eq!(metadata["catalogId"], json!(DOC_ID), "body: {body}");
    assert_eq!(metadata["sourceKind"], json!("catalog"), "body: {body}");
    assert_eq!(
        metadata["originHash"], body["catalogSkill"]["contentHash"],
        "body: {body}"
    );
    assert!(!body["skill"]["folderId"].is_null(), "body: {body}");
    // Categories = [category, ...tags] normalized.
    assert_eq!(
        body["skill"]["categories"][0],
        json!("docs"),
        "body: {body}"
    );

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &install_uri(company_id),
            json!({"catalogSkillId": DOC_ID}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["action"], json!("unchanged"), "body: {body}");
}

#[tokio::test]
async fn install_catalog_unknown_and_validation() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32IB").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &install_uri(company_id),
            json!({"catalogSkillId": "nope"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body["error"], json!("Catalog skill not found"));

    let (status, _) = send(
        router.clone(),
        request(Method::POST, &install_uri(company_id), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn install_catalog_github_entry_defers_loud() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32IC").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &install_uri(company_id),
            json!({"catalogSkillId": "paperclipai:optional:research:last30days"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert_eq!(
        body["error"],
        json!("Unsupported catalog source type: github")
    );
}

#[tokio::test]
async fn install_catalog_slug_conflict_verbatim() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32ID").await;
    let seeded = store
        .insert_company_skill(company_id, "other/key", "Other", "# Other")
        .await
        .expect("seed");
    sqlx::query("UPDATE company_skills SET slug = 'doc-maintenance' WHERE id = ?")
        .bind(seeded.to_string())
        .execute(store.pool())
        .await
        .expect("stamp slug");
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &install_uri(company_id),
            json!({"catalogSkillId": DOC_ID}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
    assert_eq!(
        body["error"],
        json!("Skill slug \"doc-maintenance\" is already used by other/key.")
    );
}

#[tokio::test]
async fn install_catalog_key_conflict_non_catalog_verbatim() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32IE").await;
    let seeded = store
        .insert_company_skill(company_id, DOC_KEY, "Squatter", "# Squat")
        .await
        .expect("seed");
    sqlx::query(
        "UPDATE company_skills SET source_type = 'local_path', source_locator = '/somewhere' WHERE id = ?",
    )
    .bind(seeded.to_string())
    .execute(store.pool())
    .await
    .expect("stamp provenance");
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &install_uri(company_id),
            json!({"catalogSkillId": DOC_ID}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
    assert_eq!(
        body["error"],
        json!(format!(
            "Skill key \"{DOC_KEY}\" is already used by /somewhere."
        ))
    );
}

async fn seed_workspace(
    store: &paperclip_db::Store,
    company_id: Uuid,
    cwd: &str,
    source_type: &str,
) -> (Uuid, Uuid) {
    let project = store
        .create_project(company_id, None, "Proj", None)
        .await
        .expect("project");
    let workspace_id = Uuid::new_v4();
    let stamp = "2026-01-01T00:00:00.000Z";
    sqlx::query(
        "INSERT INTO project_workspaces (id, company_id, project_id, name, \
         source_type, cwd, repo_url, is_primary, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(workspace_id.to_string())
    .bind(company_id.to_string())
    .bind(project.id.to_string())
    .bind("Primary")
    .bind(source_type)
    .bind(cwd)
    .bind("https://github.com/Owner/Repo")
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await
    .expect("workspace");
    (project.id, workspace_id)
}

fn browse_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/skills/browse-project")
}

#[tokio::test]
async fn browse_project_lists_entries() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32JA").await;
    let root = std::env::temp_dir().join(format!("w32-browse-{}", Uuid::new_v4()));
    let alpha = root.join("alpha");
    std::fs::create_dir_all(&alpha).expect("mkdir alpha");
    std::fs::create_dir_all(root.join(".git")).expect("mkdir git");
    std::fs::write(alpha.join("SKILL.md"), "# Alpha\n").expect("skill file");
    std::fs::write(root.join("README.md"), "# Repo\n").expect("readme");
    std::fs::write(root.join("SKILL.md"), "# Root\n").expect("root skill");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&alpha, root.join("linkdir")).expect("symlink");
    let (project_id, workspace_id) =
        seed_workspace(&store, company_id, root.to_str().unwrap(), "local_path").await;

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &browse_uri(company_id),
            json!({"projectId": project_id.to_string(), "workspaceId": workspace_id.to_string()}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["parentPath"], Value::Null, "body: {body}");
    assert_eq!(body["truncated"], json!(false), "body: {body}");
    let entries = body["entries"].as_array().expect("entries");
    let names: Vec<&str> = entries
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"alpha"), "entries: {names:?}");
    assert!(!names.contains(&".git"), "entries: {names:?}");
    #[cfg(unix)]
    assert!(!names.contains(&"linkdir"), "symlink filtered: {names:?}");
    let alpha_entry = entries.iter().find(|e| e["name"] == "alpha").unwrap();
    assert_eq!(alpha_entry["kind"], json!("directory"));
    assert_eq!(alpha_entry["isSkill"], json!(true));
    let root_skill = entries.iter().find(|e| e["name"] == "SKILL.md").unwrap();
    assert_eq!(root_skill["isSkill"], json!(true));

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &browse_uri(company_id),
            json!({
                "projectId": project_id.to_string(),
                "workspaceId": workspace_id.to_string(),
                "path": "alpha",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["path"], json!("alpha"));
    assert_eq!(body["parentPath"], json!("."));
}

#[tokio::test]
async fn browse_project_rejects_traversal_and_remote() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32JB").await;
    let root = std::env::temp_dir().join(format!("w32-browse2-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("mkdir");
    let (project_id, workspace_id) =
        seed_workspace(&store, company_id, root.to_str().unwrap(), "local_path").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &browse_uri(company_id),
            json!({
                "projectId": project_id.to_string(),
                "workspaceId": workspace_id.to_string(),
                "path": "../escape",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert_eq!(body["error"], json!("Project workspace path is invalid."));

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &browse_uri(company_id),
            json!({
                "projectId": Uuid::new_v4().to_string(),
                "workspaceId": workspace_id.to_string(),
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body["error"], json!("Project not found"));

    let (remote_project, remote_ws) =
        seed_workspace(&store, company_id, root.to_str().unwrap(), "remote_managed").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &browse_uri(company_id),
            json!({
                "projectId": remote_project.to_string(),
                "workspaceId": remote_ws.to_string(),
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert_eq!(
        body["error"],
        json!("Project workspace is not available for local browsing.")
    );
}

fn scan_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/skills/scan-projects")
}

fn seed_scan_workspace(root: &std::path::Path) {
    std::fs::create_dir_all(root.join("skills/alpha")).expect("alpha dir");
    std::fs::write(
        root.join("skills/alpha/SKILL.md"),
        "---\nname: Alpha Skill\ndescription: Alpha desc\n---\n# Alpha\n",
    )
    .expect("alpha skill");
    std::fs::write(
        root.join("SKILL.md"),
        "---\nname: Root Skill\n---\n# Root\n",
    )
    .expect("root skill");
}

#[tokio::test]
async fn scan_preview_discovers_without_writes() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32KA").await;
    let root = std::env::temp_dir().join(format!("w32-scan-{}", Uuid::new_v4()));
    seed_scan_workspace(&root);
    let (project_id, workspace_id) =
        seed_workspace(&store, company_id, root.to_str().unwrap(), "local_path").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &scan_uri(company_id),
            json!({"mode": "preview", "workspaceIds": [workspace_id.to_string()]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["discovered"], json!(2), "body: {body}");
    assert_eq!(body["imported"], json!([]), "body: {body}");
    assert_eq!(
        body["candidates"].as_array().unwrap().len(),
        2,
        "body: {body}"
    );
    let skills = store
        .list_company_skills(company_id, None)
        .await
        .expect("skills");
    assert!(skills.is_empty(), "preview wrote rows: {skills:?}");
    let _ = project_id;
}

#[tokio::test]
async fn scan_import_then_already_imported() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32KB").await;
    let root = std::env::temp_dir().join(format!("w32-scan2-{}", Uuid::new_v4()));
    seed_scan_workspace(&root);
    let (project_id, workspace_id) =
        seed_workspace(&store, company_id, root.to_str().unwrap(), "local_path").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &scan_uri(company_id),
            json!({"workspaceIds": [workspace_id.to_string()]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(
        body["imported"].as_array().unwrap().len(),
        2,
        "body: {body}"
    );
    let first = &body["imported"][0];
    assert_eq!(first["sourceType"], json!("local_path"), "body: {body}");
    assert_eq!(
        first["metadata"]["sourceKind"],
        json!("project_scan"),
        "body: {body}"
    );

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &scan_uri(company_id),
            json!({"workspaceIds": [workspace_id.to_string()]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let statuses: Vec<&str> = body["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["status"].as_str().unwrap())
        .collect();
    assert!(
        statuses.iter().all(|s| *s == "already_imported"),
        "statuses: {statuses:?} body: {body}"
    );
    let _ = project_id;
}

#[tokio::test]
async fn scan_selective_import_and_unmatched_selection() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32KC").await;
    let root = std::env::temp_dir().join(format!("w32-scan3-{}", Uuid::new_v4()));
    seed_scan_workspace(&root);
    let (project_id, workspace_id) =
        seed_workspace(&store, company_id, root.to_str().unwrap(), "local_path").await;
    let _ = project_id;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &scan_uri(company_id),
            json!({
                "selection": [
                    {"workspaceId": workspace_id.to_string(), "path": "skills/alpha"},
                    {"workspaceId": workspace_id.to_string(), "path": "skills/missing"},
                ],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(
        body["imported"].as_array().unwrap().len(),
        1,
        "body: {body}"
    );
    assert_eq!(
        body["imported"][0]["slug"],
        json!("alpha-skill"),
        "body: {body}"
    );
    let skipped = body["skipped"].as_array().unwrap();
    assert!(
        skipped.iter().any(|s| s["path"] == json!("skills/missing")),
        "skipped: {skipped:?} body: {body}"
    );
}

#[tokio::test]
async fn audit_catalog_skill_stamps_metadata() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32LA").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &install_uri(company_id),
            json!({"catalogSkillId": DOC_ID}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let skill_id = body["skill"]["id"].as_str().expect("skill id").to_owned();
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skills/{skill_id}/audit"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["skillId"], json!(skill_id), "body: {body}");
    assert_eq!(
        body["scanVersion"],
        json!("skills-audit-v1"),
        "body: {body}"
    );
    assert!(
        matches!(body["verdict"].as_str(), Some("pass" | "warning")),
        "body: {body}"
    );
    let skill_uuid = Uuid::parse_str(&skill_id).unwrap();
    let stored = store
        .get_company_skill(company_id, skill_uuid)
        .await
        .expect("stored skill");
    assert_eq!(
        stored["metadata"]["auditVerdict"], body["verdict"],
        "stored: {stored}"
    );
}

#[tokio::test]
async fn audit_missing_and_unsupported() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32LB").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!(
                "/api/companies/{company_id}/skills/{}/audit",
                Uuid::new_v4()
            ),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body["error"], json!("Skill not found"));

    let plain_id = store
        .insert_company_skill(company_id, "plain/audit", "Plain", "# Plain")
        .await
        .expect("seed plain");
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skills/{plain_id}/audit"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert_eq!(
        body["error"],
        json!("Only local-path and catalog-managed company skills support audit.")
    );
}

#[tokio::test]
async fn reset_restores_pinned_origin_with_force_gate() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32MA").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &install_uri(company_id),
            json!({"catalogSkillId": DOC_ID}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let skill_id = body["skill"]["id"].as_str().expect("skill id").to_owned();
    let origin_markdown = body["skill"]["markdown"]
        .as_str()
        .expect("markdown")
        .to_owned();
    let metadata = body["skill"]["metadata"].clone();

    // Tamper: publish a modified SKILL.md as a new version.
    let skill_uuid = Uuid::parse_str(&skill_id).unwrap();
    store
        .install_catalog_company_skill(
            company_id,
            &json!({
                "key": DOC_KEY,
                "slug": "doc-maintenance",
                "name": "Doc Maintenance",
                "description": body["skill"]["description"],
                "markdown": "# Tampered\n",
                "categories": ["docs"],
                "sharingScope": "company",
                "folderId": body["skill"]["folderId"],
                "sourceLocator": body["skill"]["sourceLocator"],
                "metadata": metadata,
                "fileInventory": [{"path": "SKILL.md", "kind": "skill", "content": "# Tampered\n"}],
                "label": "Tamper",
            }),
        )
        .await
        .expect("tamper publish");

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skills/{skill_id}/reset"),
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert_eq!(
        body["updateHoldReason"],
        json!("local_modifications"),
        "body: {body}"
    );

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skills/{skill_id}/reset"),
            json!({"force": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["markdown"], json!(origin_markdown), "body: {body}");
    assert_eq!(
        body["metadata"]["userModifiedAt"],
        Value::Null,
        "body: {body}"
    );
    let _ = skill_uuid;
}

#[tokio::test]
async fn reset_rejects_non_catalog_and_missing() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W32MB").await;
    let plain_id = store
        .insert_company_skill(company_id, "plain/reset", "Plain", "# Plain")
        .await
        .expect("seed plain");
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skills/{plain_id}/reset"),
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert_eq!(
        body["error"],
        json!("Only catalog-managed company skills support reset.")
    );

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!(
                "/api/companies/{company_id}/skills/{}/reset",
                Uuid::new_v4()
            ),
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body["error"], json!("Skill not found"));
}
