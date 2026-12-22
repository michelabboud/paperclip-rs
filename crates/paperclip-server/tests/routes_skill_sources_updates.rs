//! W3-31 S3 tests: tracked-source update-status /
//! update-diff / install-update (managed arms over the
//! fake rig) + legacy status literals and install gates.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_server::AppState;
use paperclip_server::config::Config;
use paperclip_server::routes_skill_sources::routes as skill_source_routes;
use paperclip_server::routes_skills::routes as skills_routes;
use paperclip_server::services::skill_scan::SkillScanReaders;
use paperclip_server::services::skill_scan::test_fakes::{
    FakeAudit, Rig, blob_entry, make_rig, sha40, skill_md,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

fn rig() -> Rig {
    let mut blobs = std::collections::HashMap::new();
    let entries = vec![
        skill_md("alpha/SKILL.md", "# Alpha", &mut blobs),
        blob_entry("README.md", b"# Repo\n", &mut blobs),
    ];
    let mut rig = make_rig(entries, blobs);
    rig.read.api.insert(
        "/repos/owner/repo".to_string(),
        json!({"id": 7, "full_name": "Owner/Repo", "default_branch": "main"}),
    );
    rig.read.api.insert(
        "/repos/owner/repo/commits/main".to_string(),
        json!({"sha": sha40('b')}),
    );
    rig
}

async fn setup() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let mut state = AppState::new(store.clone(), config);
    state.skill_scan = Arc::new(SkillScanReaders {
        github: Arc::new(rig().read),
        audit: Arc::new(FakeAudit::empty()),
    });
    (
        skill_source_routes()
            .merge(skills_routes())
            .with_state(state),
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

async fn create_managed_skill(router: &Router, company_id: Uuid) -> String {
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skill-sources"),
            json!({
                "repositoryUrl": "https://github.com/Owner/Repo",
                "commitSha": sha40('b'),
                "selectedPaths": ["alpha/SKILL.md"],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create body: {body}");
    body["imported"][0].as_str().expect("skill id").to_owned()
}

#[tokio::test]
async fn managed_status_and_diff_latest_equals_current() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W31UA").await;
    let skill_id = create_managed_skill(&router, company_id).await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skills/{skill_id}/update-status"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["supported"], json!(true), "body: {body}");
    assert_eq!(body["hasUpdate"], json!(false), "body: {body}");
    assert_eq!(body["latestRef"], json!(sha40('b')), "body: {body}");
    assert_eq!(body["currentRef"], json!(sha40('b')), "body: {body}");

    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skills/{skill_id}/update-diff"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["supported"], json!(true), "body: {body}");
    assert_eq!(body["hasUpdate"], json!(false), "body: {body}");
    assert_eq!(body["files"], json!([]), "body: {body}");
}

#[tokio::test]
async fn managed_install_update_returns_skill() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W31UB").await;
    let skill_id = create_managed_skill(&router, company_id).await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skills/{skill_id}/install-update"),
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["id"], json!(skill_id), "body: {body}");
}

#[tokio::test]
async fn legacy_github_status_and_install_gates() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W31UC").await;
    let skill_id = store
        .insert_company_skill(company_id, "legacy/gh", "Legacy GH", "# Legacy")
        .await
        .expect("seed skill");
    sqlx::query(
        "UPDATE company_skills SET source_type = 'github', source_metadata_json = ? WHERE id = ?",
    )
    .bind(
        json!({
            "owner": "Owner", "repo": "Repo", "trackingRef": "main",
            "sourceRef": sha40('a'),
        })
        .to_string(),
    )
    .bind(skill_id.to_string())
    .execute(store.pool())
    .await
    .expect("stamp legacy metadata");
    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skills/{skill_id}/update-status"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["supported"], json!(true), "body: {body}");
    assert_eq!(body["latestRef"], json!(sha40('b')), "body: {body}");
    assert_eq!(body["hasUpdate"], json!(true), "body: {body}");

    // expectedVersionId mismatch → 409 verbatim (before import).
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skills/{skill_id}/install-update"),
            json!({"expectedVersionId": Uuid::new_v4().to_string()}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
    assert_eq!(
        body["error"],
        json!("Skill version changed. Read the current version before retrying.")
    );
}

#[tokio::test]
async fn plain_skill_status_unsupported_and_diff_unsupported() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W31UD").await;
    let skill_id = store
        .insert_company_skill(company_id, "plain/one", "Plain", "# Plain")
        .await
        .expect("seed skill");
    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skills/{skill_id}/update-status"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["supported"], json!(false), "body: {body}");
    assert_eq!(
        body["reason"],
        json!("Only GitHub-managed skills support update checks.")
    );

    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skills/{skill_id}/update-diff"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(
        body["reason"],
        json!("Only skills installed from a tracked GitHub source have an update diff.")
    );

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skills/{skill_id}/install-update"),
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert_eq!(
        body["error"],
        json!("Only GitHub-managed skills support update checks.")
    );
}

#[tokio::test]
async fn catalog_skill_status_uses_manifest_hash() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "W31UE").await;
    let skill_id = store
        .insert_company_skill(company_id, "cat/one", "Catalog One", "# Cat")
        .await
        .expect("seed skill");
    sqlx::query(
        "UPDATE company_skills SET source_type = 'catalog', source_metadata_json = ? WHERE id = ?",
    )
    .bind(json!({"catalogId": "paperclipai:bundled:docs:doc-maintenance"}).to_string())
    .bind(skill_id.to_string())
    .execute(store.pool())
    .await
    .expect("stamp catalog metadata");
    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skills/{skill_id}/update-status"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["supported"], json!(true), "body: {body}");
    assert_eq!(body["hasUpdate"], json!(true), "body: {body}");
    assert!(
        body["latestRef"].as_str().unwrap().starts_with("sha256:"),
        "body: {body}"
    );
}
