//! W3-31 S1a tests: discover (JSON + NDJSON), preview and
//! branches over the fake scan rig (zero network). Pins the
//! TS validation order, coded policy gate reachability,
//! preview sha/file 422+404 texts, and the branches identity
//! + default-branch shape.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_server::AppState;
use paperclip_server::config::Config;
use paperclip_server::routes_skill_sources::routes as skill_source_routes;
use paperclip_server::services::skill_scan::SkillScanReaders;
use paperclip_server::services::skill_scan::test_fakes::{
    FakeAudit, Rig, blob_entry, make_rig, sha40, skill_md,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

fn two_skill_rig() -> Rig {
    let mut blobs = std::collections::HashMap::new();
    let entries = vec![
        skill_md("alpha/SKILL.md", "# Alpha", &mut blobs),
        skill_md("beta/SKILL.md", "# Beta", &mut blobs),
        blob_entry("README.md", b"# Repo\n", &mut blobs),
    ];
    let mut rig = make_rig(entries, blobs);
    // Publish stamps the lowercased canonical URL; the
    // refresh scan re-requests /repos/owner/repo against
    // the case-sensitive fake map.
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

async fn setup_with_rig(rig: Rig) -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let mut state = AppState::new(store.clone(), config);
    state.skill_scan = Arc::new(SkillScanReaders {
        github: Arc::new(rig.read),
        audit: Arc::new(FakeAudit::empty()),
    });
    (skill_source_routes().with_state(state), store)
}

fn request(method: Method, uri: &str, body: Value) -> Request<Body> {
    request_with_headers(method, uri, body, &[])
}

fn request_with_headers(
    method: Method,
    uri: &str,
    body: Value,
    headers: &[(&str, &str)],
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json");
    for (key, value) in headers {
        builder = builder.header(*key, *value);
    }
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

fn discover_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/skill-sources/discover")
}

fn preview_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/skill-sources/preview")
}

fn discover_body() -> Value {
    json!({"repositoryUrl": "https://github.com/Owner/Repo"})
}

#[tokio::test]
async fn discover_json_happy_path_lists_candidates() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DA").await;
    let (status, body) = send(
        router.clone(),
        request(Method::POST, &discover_uri(company_id), discover_body()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let candidates = body["candidates"].as_array().expect("candidates");
    assert_eq!(candidates.len(), 2, "body: {body}");
    assert_eq!(body["commitSha"], json!(sha40('b')));
    assert_eq!(body["fullName"], json!("Owner/Repo"));
    assert_eq!(body["repositoryId"], json!("7"));
}

#[tokio::test]
async fn discover_ndjson_streams_complete_event() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DB").await;
    let req = request_with_headers(
        Method::POST,
        &discover_uri(company_id),
        discover_body(),
        &[("accept", "application/x-ndjson")],
    );
    let response = router.oneshot(req).await.expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    assert!(
        content_type.contains("application/x-ndjson"),
        "content-type: {content_type}"
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    let text = String::from_utf8(bytes.to_vec()).expect("utf8 lines");
    let events: Vec<Value> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("event json"))
        .collect();
    let last = events.last().expect("complete event");
    assert_eq!(last["type"], json!("complete"), "events: {events:?}");
    assert_eq!(last["discovery"]["candidates"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn discover_validation_rejects_bad_bodies() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DC").await;
    let (status, _) = send(
        router.clone(),
        request(Method::POST, &discover_uri(company_id), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        router.clone(),
        request(
            Method::POST,
            &discover_uri(company_id),
            json!({
                "repositoryUrl": "https://github.com/Owner/Repo",
                "packageMode": "bogus",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn preview_happy_and_pinned_failures() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DD").await;
    let base = json!({
        "repositoryUrl": "https://github.com/Owner/Repo",
        "commitSha": sha40('b'),
        "skillPath": "alpha/SKILL.md",
        "filePath": "SKILL.md",
    });
    let (status, body) = send(
        router.clone(),
        request(Method::POST, &preview_uri(company_id), base.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["truncated"], json!(false));
    assert!(
        body["content"].as_str().unwrap().contains("# Alpha"),
        "body: {body}"
    );

    let mut wrong_sha = base.clone();
    wrong_sha["commitSha"] = json!(sha40('c'));
    let (status, body) = send(
        router.clone(),
        request(Method::POST, &preview_uri(company_id), wrong_sha),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert_eq!(
        body["error"],
        json!("The preview commit did not match the requested snapshot.")
    );

    let mut missing = base.clone();
    missing["filePath"] = json!("nope.txt");
    let (status, body) = send(
        router.clone(),
        request(Method::POST, &preview_uri(company_id), missing),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(
        body["error"],
        json!("File is not included in this skill package.")
    );
}

#[tokio::test]
async fn branches_lists_default_first_after_create() {
    let mut rig = two_skill_rig();
    rig.read.api.insert(
        "/repos/Owner/Repo/branches?per_page=100&page=1".to_string(),
        json!([{"name": "feature"}, {"name": "main"}]),
    );
    let (router, store) = setup_with_rig(rig).await;
    let company_id = make_company(&store, "W31DE").await;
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
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let source_id = body["source"]["id"].as_str().expect("source id").to_owned();
    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skill-sources/{source_id}/branches"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["defaultBranch"], json!("main"));
    let branches = body["branches"].as_array().expect("branches");
    assert_eq!(branches.len(), 2, "body: {body}");
    assert_eq!(branches[0]["name"], json!("main"));
    assert_eq!(branches[0]["isDefault"], json!(true));
    assert_eq!(body["truncated"], json!(false));
}

#[tokio::test]
async fn branches_unknown_source_answers_param_404() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DF").await;
    let (status, body) = send(
        router,
        request(
            Method::GET,
            &format!(
                "/api/companies/{company_id}/skill-sources/{}/branches",
                Uuid::new_v4()
            ),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body["error"], json!("Skill source not found"));
}

#[tokio::test]
async fn repositories_empty_catalog_without_connections() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DG").await;
    let (status, body) = send(
        router,
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skill-sources/repositories"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["repositories"], json!([]));
    assert_eq!(body["connectionCount"], json!(0));
    assert_eq!(body["failedConnectionCount"], json!(0));
}

#[tokio::test]
async fn repositories_legacy_shared_connection_lists_repos() {
    let mut rig = two_skill_rig();
    rig.read.api.insert(
        "/user/repos?per_page=100&page=1".to_string(),
        json!([
            {"id": 99, "full_name": "Owner/Repo", "private": false, "owner": {"type": "User"}},
            {"id": 100, "full_name": "acme/widgets", "private": true, "owner": {"type": "Organization"}}
        ]),
    );
    let (router, store) = setup_with_rig(rig).await;
    let company_id = make_company(&store, "W31DH").await;
    let app_id = Uuid::new_v4();
    let conn_id = Uuid::new_v4();
    store
        .create_tool_connection(
            company_id,
            &paperclip_db::NewToolConnection {
                id: conn_id,
                application_id: app_id,
                application_to_create: Some(paperclip_db::NewToolApplication {
                    id: app_id,
                    application_key: Some(format!("app-w31dh-{conn_id}")),
                    name: "GitHub".to_owned(),
                    type_: "rest_api".to_owned(),
                }),
                name: "GitHub Main".to_owned(),
                uid: format!("app-w31dh-{conn_id}"),
                connection_kind: "managed".to_owned(),
                connection_purpose: "tool".to_owned(),
                ownership: "customer".to_owned(),
                transport: "rest_api".to_owned(),
                auth_kind: "none".to_owned(),
                credential_policy: "shared".to_owned(),
                status: "active".to_owned(),
                enabled: true,
                agent_instructions: None,
                config: json!({"sourceTemplateKey": "github"}).to_string(),
                transport_config: "{}".to_owned(),
                credential_refs: "[]".to_owned(),
                credential_secret_refs: "[]".to_owned(),
                created_by_agent_id: None,
                created_by_user_id: Some("user-1".to_owned()),
            },
        )
        .await
        .expect("seed connection");
    let (status, body) = send(
        router,
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skill-sources/repositories"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["connectionCount"], json!(1), "body: {body}");
    assert_eq!(body["failedConnectionCount"], json!(0), "body: {body}");
    let repos = body["repositories"].as_array().expect("repositories");
    assert_eq!(repos.len(), 2, "body: {body}");
    // Sorted by fullName byte order: "Owner/Repo" < "acme/widgets".
    assert_eq!(repos[0]["fullName"], json!("Owner/Repo"));
    assert_eq!(repos[0]["url"], json!("https://github.com/Owner/Repo"));
    assert_eq!(repos[0]["ownerType"], json!("personal"));
    assert_eq!(repos[0]["connections"], json!(["GitHub Main"]));
    assert_eq!(repos[1]["ownerType"], json!("organization"));
    assert_eq!(repos[1]["private"], json!(true));
}

async fn create_one_source(router: &Router, company_id: Uuid) -> (String, i64) {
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
    let source_id = body["source"]["id"].as_str().expect("source id").to_owned();
    let revision = body["source"]["revision"].as_i64().expect("revision");
    (source_id, revision)
}

#[tokio::test]
async fn selection_save_imports_newly_selected_skill() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DI").await;
    let (source_id, revision) = create_one_source(&router, company_id).await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &format!("/api/companies/{company_id}/skill-sources/{source_id}"),
            json!({
                "revision": revision,
                "selectedPaths": ["alpha/SKILL.md", "beta/SKILL.md"],
                "excludedFolders": [],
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
    assert!(body["source"]["revision"].as_i64().unwrap() > revision);
}

#[tokio::test]
async fn selection_revision_conflict_verbatim() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DJ").await;
    let (source_id, revision) = create_one_source(&router, company_id).await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &format!("/api/companies/{company_id}/skill-sources/{source_id}"),
            json!({
                "revision": revision + 5,
                "selectedPaths": ["alpha/SKILL.md"],
                "excludedFolders": [],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
    assert_eq!(
        body["error"],
        json!("This source changed. Reload before saving your selection.")
    );
}

#[tokio::test]
async fn manual_refresh_reports_unchanged() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DK").await;
    let (source_id, _) = create_one_source(&router, company_id).await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &format!("/api/companies/{company_id}/skill-sources/{source_id}/refresh"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["unchanged"], json!(1), "body: {body}");
    assert_eq!(body["imported"], json!([]), "body: {body}");
}

#[tokio::test]
async fn disconnect_copy_keeps_skill_and_removes_source() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DL").await;
    let (source_id, revision) = create_one_source(&router, company_id).await;
    let entries = store
        .list_skill_source_entries(company_id, Uuid::parse_str(&source_id).unwrap())
        .await
        .expect("entries");
    let skill_id = entries[0]["skillId"].as_str().expect("skill id").to_owned();
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &format!("/api/companies/{company_id}/skill-sources/{source_id}"),
            json!({"revision": revision, "skills": "copy"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["copiedCount"], json!(1), "body: {body}");
    assert_eq!(body["deletedCount"], json!(0), "body: {body}");
    // Skill retained (copy conversion deferred loud, W3-31b).
    let skill_uuid = Uuid::parse_str(&skill_id).unwrap();
    assert!(
        store
            .get_company_skill(company_id, skill_uuid)
            .await
            .is_ok()
    );
    let (status, _) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("/api/companies/{company_id}/skill-sources/{source_id}"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn disconnect_delete_removes_skill_and_source() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DM").await;
    let (source_id, revision) = create_one_source(&router, company_id).await;
    let entries = store
        .list_skill_source_entries(company_id, Uuid::parse_str(&source_id).unwrap())
        .await
        .expect("entries");
    let skill_id = entries[0]["skillId"].as_str().expect("skill id").to_owned();
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &format!("/api/companies/{company_id}/skill-sources/{source_id}"),
            json!({"revision": revision, "skills": "delete"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["deletedCount"], json!(1), "body: {body}");
    let skill_uuid = Uuid::parse_str(&skill_id).unwrap();
    assert!(
        store
            .get_company_skill(company_id, skill_uuid)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn disconnect_revision_conflict_verbatim() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "W31DN").await;
    let (source_id, revision) = create_one_source(&router, company_id).await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &format!("/api/companies/{company_id}/skill-sources/{source_id}"),
            json!({"revision": revision + 9, "skills": "copy"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
    assert_eq!(
        body["error"],
        json!("This source changed. Reload before disconnecting.")
    );
}
