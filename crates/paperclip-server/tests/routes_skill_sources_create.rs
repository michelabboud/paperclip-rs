//! Phase 39 MC slice tests (contract
//! `docs/plans/2026-12-09-phase39-contract.md` E39-10..E39-14):
//! manual create route over the DL-A scan core + DL-B publish
//! service with FAKE readers only (test_fakes, E39-2) — zero
//! network/git. Covers 201 happy path + computed snapshotHash,
//! wire-hash ban 422, duplicate 409, scan-error 422 passthrough
//! with zero rows, oversize/bogus/invalid selectedPaths 422s,
//! agent 403 / cross-company 404 gates, and the deferred
//! production reader's loud 500.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::auth::hash_agent_key;
use paperclip_server::config::Config;
use paperclip_server::routes_skill_sources::routes as skill_source_routes;
use paperclip_server::services::skill_scan::test_fakes::{
    FakeAudit, Rig, blob_entry, make_rig, sha40, skill_md,
};
use paperclip_server::services::skill_scan::{
    InventoryFile, SkillScanReaders, skill_snapshot_hash,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const DUPLICATE_409: &str =
    "This repository and branch are already in Sources. Manage its skills there.";
const SELECTED_NOT_FOUND: &str = "A selected skill was not found in this repository scan.";

fn alpha_content() -> String {
    "---\nname: Test Skill\ndescription: A test skill.\n---\n\n# Alpha\n".to_string()
}

fn beta_content() -> String {
    "---\nname: Test Skill\ndescription: A test skill.\n---\n\n# Beta\n".to_string()
}

fn two_skill_rig() -> Rig {
    let mut blobs = std::collections::HashMap::new();
    let entries = vec![
        skill_md("alpha/SKILL.md", "# Alpha", &mut blobs),
        skill_md("beta/SKILL.md", "# Beta", &mut blobs),
        blob_entry("README.md", b"# Repo\n", &mut blobs),
    ];
    make_rig(entries, blobs)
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

/// Deferred readers assigned post-construction (E40-16:
/// `AppState::new` now installs production readers, so the
/// deferred bundle is assigned explicitly like the fakes).
async fn setup_deferred() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let mut state = AppState::new(store.clone(), config);
    state.skill_scan = Arc::new(SkillScanReaders::deferred());
    (skill_source_routes().with_state(state), store)
}

fn request(method: Method, uri: &str, bearer: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json");
    if let Some(token) = bearer {
        builder = builder.header("authorization", format!("Bearer {token}"));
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

fn sources_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/skill-sources")
}

fn create_body(selected: Vec<&str>) -> Value {
    json!({
        "repositoryUrl": "https://github.com/Owner/Repo",
        "commitSha": sha40('B'),
        "selectedPaths": selected,
    })
}

async fn source_count(store: &paperclip_db::Store, company_id: Uuid) -> usize {
    store
        .list_nonremoved_company_skill_sources(company_id)
        .await
        .expect("sources")
        .len()
}

async fn seed_agent(store: &paperclip_db::Store, company_id: Uuid, raw_key: &str) -> Uuid {
    let agent = store
        .create_agent(
            company_id,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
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
            &hash_agent_key(raw_key),
            "user-1",
        )
        .await
        .expect("agent key");
    agent.id
}

fn expected_hash(content: &str) -> String {
    skill_snapshot_hash(&[InventoryFile {
        path: "SKILL.md".to_string(),
        kind: "skill".to_string(),
        content: content.to_string(),
        encoding: None,
        executable: false,
    }])
}

#[tokio::test]
async fn create_201_persists_source_entries_and_computed_hash() {
    let mut rig = two_skill_rig();
    let connection_id = Uuid::new_v4().to_string();
    let grant_id = Uuid::new_v4().to_string();
    rig.read.connection_id = Some(connection_id.clone());
    rig.read.grant_id = Some(grant_id.clone());
    let (router, store) = setup_with_rig(rig).await;
    let company_id = make_company(&store, "MC39A").await;
    let mut body = create_body(vec!["alpha/SKILL.md", "beta/SKILL.md"]);
    body["connectionId"] = json!(Uuid::new_v4().to_string());
    let (status, body) = send(
        router.clone(),
        request(Method::POST, &sources_uri(company_id), None, body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 2, "body: {body}");
    assert_eq!(body["updated"], json!([]));
    assert_eq!(body["unchanged"], json!(0));
    assert!(body["warnings"].is_array());
    // Source detail re-read with entries rows.
    let source = &body["source"];
    assert_eq!(source["companyId"], json!(company_id.to_string()));
    assert_eq!(source["connectionId"], json!(connection_id));
    let stamped_grant: Option<String> = sqlx::query_scalar(
        "SELECT refresh_grant_id FROM company_skill_sources WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(stamped_grant, Some(grant_id));
    // Scan canonicalizes owner/repo casing (lowercase).
    assert_eq!(
        source["repositoryUrl"],
        json!("https://github.com/owner/repo")
    );
    let entries = source["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 2, "entries: {entries:?}");
    assert_eq!(entries[0]["path"], json!("alpha/SKILL.md"));
    assert_eq!(entries[1]["path"], json!("beta/SKILL.md"));
    assert!(entries.iter().all(|e| e["present"] == json!(true)));
    assert!(entries.iter().all(|e| e["selection"] == json!("selected")));
    // Stored row exists exactly once.
    assert_eq!(source_count(&store, company_id).await, 1);
    // Stored snapshotHash is the service-computed byte-order
    // hash of the skill files (never anything from the wire).
    let mut seen: Vec<String> = Vec::new();
    for id_value in imported {
        let skill_id = Uuid::parse_str(id_value.as_str().expect("skill id")).expect("uuid");
        let skill = store
            .get_company_skill(company_id, skill_id)
            .await
            .expect("skill");
        let path = skill["metadata"]["skillSourcePath"]
            .as_str()
            .expect("source path")
            .to_string();
        let want = match path.as_str() {
            "alpha/SKILL.md" => expected_hash(&alpha_content()),
            "beta/SKILL.md" => expected_hash(&beta_content()),
            other => panic!("unexpected skill path {other}"),
        };
        assert_eq!(
            skill["metadata"]["snapshotHash"],
            json!(want),
            "path {path}"
        );
        seen.push(path);
    }
    assert_eq!(seen.len(), 2);
}

#[tokio::test]
async fn create_wire_hash_key_422_unknown_field_and_zero_rows() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "MC39B").await;
    let mut body = create_body(vec!["alpha/SKILL.md"]);
    body["snapshotHash"] = json!("bogus-wire-hash");
    let (status, value) = send(
        router.clone(),
        request(Method::POST, &sources_uri(company_id), None, body),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {value}");
    assert_eq!(value["error"], json!("unknown field: snapshotHash"));
    assert_eq!(source_count(&store, company_id).await, 0);
    // The `hash` spelling is banned identically.
    let mut body = create_body(vec!["alpha/SKILL.md"]);
    body["hash"] = json!("bogus");
    let (status, value) = send(
        router.clone(),
        request(Method::POST, &sources_uri(company_id), None, body),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {value}");
    assert_eq!(value["error"], json!("unknown field: hash"));
    assert_eq!(source_count(&store, company_id).await, 0);
}

#[tokio::test]
async fn create_optional_scan_fields_reject_null_except_connection_id() {
    let rig = two_skill_rig();
    let opens = rig.opens.clone();
    let (router, store) = setup_with_rig(rig).await;
    let company_id = make_company(&store, "MC39N").await;
    let uri = sources_uri(company_id);
    for field in ["packageMode", "trackingRef", "excludedFolders"] {
        let mut body = create_body(vec!["alpha/SKILL.md"]);
        body[field] = Value::Null;
        let (status, value) = send(router.clone(), request(Method::POST, &uri, None, body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {value}");
        assert!(value["error"].as_str().unwrap().contains(field));
    }
    assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(source_count(&store, company_id).await, 0);

    let mut body = create_body(vec!["alpha/SKILL.md"]);
    body["connectionId"] = Value::Null;
    let (status, value) = send(router, request(Method::POST, &uri, None, body)).await;
    assert_eq!(status, StatusCode::CREATED, "{value}");
}

#[tokio::test]
async fn create_duplicate_409_verbatim_and_row_count_unchanged() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "MC39C").await;
    let body = create_body(vec!["alpha/SKILL.md"]);
    let (status, _) = send(
        router.clone(),
        request(Method::POST, &sources_uri(company_id), None, body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, value) = send(
        router.clone(),
        request(Method::POST, &sources_uri(company_id), None, body),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body: {value}");
    assert_eq!(value["error"], json!(DUPLICATE_409));
    assert_eq!(source_count(&store, company_id).await, 1);
}

#[tokio::test]
async fn create_scan_error_422_passthrough_and_zero_rows() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "MC39D").await;
    // Owner/Missing is not in the fake api map: the scan's
    // 404 carrier maps verbatim to 422 (E39-5/E39-9).
    let body = json!({
        "repositoryUrl": "https://github.com/Owner/Missing",
        "commitSha": sha40('c'),
        "selectedPaths": ["alpha/SKILL.md"],
    });
    let (status, value) = send(
        router.clone(),
        request(Method::POST, &sources_uri(company_id), None, body),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {value}");
    assert_eq!(value["error"], json!("GitHub resource not found (404)"));
    assert_eq!(source_count(&store, company_id).await, 0);
}

#[tokio::test]
async fn create_bogus_invalid_and_oversize_selected_paths_422() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "MC39E").await;
    // Bogus path (valid repoPath, absent from scan): the
    // db selected-not-found cap maps to 422 (E39-4/E39-14).
    let (status, value) = send(
        router.clone(),
        request(
            Method::POST,
            &sources_uri(company_id),
            None,
            create_body(vec!["nope/SKILL.md"]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {value}");
    assert_eq!(value["error"], json!(SELECTED_NOT_FOUND));
    assert_eq!(source_count(&store, company_id).await, 0);
    // Invalid repoPath: rejected pre-scan.
    let (status, value) = send(
        router.clone(),
        request(
            Method::POST,
            &sources_uri(company_id),
            None,
            create_body(vec!["../x/SKILL.md"]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {value}");
    assert_eq!(
        value["error"],
        json!("selectedPaths[0] must be a valid repository path")
    );
    assert_eq!(source_count(&store, company_id).await, 0);
    // Oversize: >10000 repoPaths rejected pre-scan.
    let many: Vec<String> = (0..10_001).map(|i| format!("dir{i}/SKILL.md")).collect();
    let body = json!({
        "repositoryUrl": "https://github.com/Owner/Repo",
        "commitSha": sha40('c'),
        "selectedPaths": many,
    });
    let (status, value) = send(
        router.clone(),
        request(Method::POST, &sources_uri(company_id), None, body),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {value}");
    assert_eq!(
        value["error"],
        json!("selectedPaths must contain at most 10000 entries")
    );
    assert_eq!(source_count(&store, company_id).await, 0);
}

#[tokio::test]
async fn create_agent_403_and_cross_company_404() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company_id = make_company(&store, "MC39F").await;
    let other_company = make_company(&store, "MC39G").await;
    seed_agent(&store, company_id, "agent-key").await;
    // Same-company agent: board gate 403.
    let (status, value) = send(
        router.clone(),
        request(
            Method::POST,
            &sources_uri(company_id),
            Some("agent-key"),
            create_body(vec!["alpha/SKILL.md"]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "body: {value}");
    assert_eq!(value["error"], json!("board access required"));
    assert_eq!(source_count(&store, company_id).await, 0);
    // Cross-company agent: 404 mask before the board gate.
    let (status, value) = send(
        router.clone(),
        request(
            Method::POST,
            &sources_uri(other_company),
            Some("agent-key"),
            create_body(vec!["alpha/SKILL.md"]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {value}");
    assert_eq!(source_count(&store, other_company).await, 0);
}

#[tokio::test]
async fn create_deferred_reader_loud_500_and_zero_rows() {
    let (router, store) = setup_deferred().await;
    let company_id = make_company(&store, "MC39H").await;
    let (status, value) = send(
        router.clone(),
        request(
            Method::POST,
            &sources_uri(company_id),
            None,
            create_body(vec!["alpha/SKILL.md"]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {value}");
    assert_eq!(value["error"], json!("internal server error"));
    assert_eq!(source_count(&store, company_id).await, 0);
}

#[tokio::test]
async fn create_invalid_inputs_stop_before_the_reader() {
    use std::sync::atomic::Ordering;

    let rig = two_skill_rig();
    let calls = rig.api_calls.clone();
    let (router, store) = setup_with_rig(rig).await;
    let company_id = make_company(&store, "MC39I").await;
    for (field, value) in [
        ("trackingRef", json!("-invalid")),
        ("trackingRef", json!("main/../other")),
        ("trackingRef", json!("main?query")),
        ("trackingRef", json!("main\0")),
        ("repositoryUrl", json!("http://github.com/Owner/Repo")),
        (
            "repositoryUrl",
            json!("https://user:password@github.com/Owner/Repo"),
        ),
        (
            "repositoryUrl",
            json!("https://github.com/Owner/Repo?secret=fake"),
        ),
        ("commitSha", json!("not-a-commit")),
        ("excludedFolders", json!(["folder/.."])),
        ("excludedFolders", json!(vec!["folder"; 10_001])),
    ] {
        let mut body = create_body(vec!["alpha/SKILL.md"]);
        body[field] = value;
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &sources_uri(company_id), None, body),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field} {body}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{field} {body}");
    }
    assert_eq!(source_count(&store, company_id).await, 0);
}

#[tokio::test]
async fn create_snapshot_must_match_the_reviewed_commit() {
    use std::sync::atomic::Ordering;

    let rig = two_skill_rig();
    let releases = rig.release_count.clone();
    let (router, store) = setup_with_rig(rig).await;
    let company_id = make_company(&store, "MC39J").await;
    let mut body = create_body(vec!["alpha/SKILL.md"]);
    body["commitSha"] = json!(sha40('c'));
    let (status, body) = send(
        router,
        request(Method::POST, &sources_uri(company_id), None, body),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert_eq!(source_count(&store, company_id).await, 0);
}

/// Delegates to the rig reader but reports NO connection
/// id (the trait default), so the slot scan's chosen id is
/// `None` and only the unverified wire fallback could stamp.
struct NoStampRead {
    inner: paperclip_server::services::skill_scan::test_fakes::FakeGitHubRead,
}

#[async_trait::async_trait]
impl paperclip_server::services::skill_scan::GitHubRead for NoStampRead {
    async fn api_path(
        &self,
        api_path: &str,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Value, paperclip_server::services::skill_scan::ScanError> {
        self.inner.api_path(api_path, cancel).await
    }

    async fn open_snapshot(
        &self,
        input: paperclip_server::services::skill_scan::OpenSnapshotInput,
        opts: paperclip_server::services::skill_scan::SnapshotOptions,
    ) -> Result<
        Arc<dyn paperclip_server::services::skill_scan::GitSkillSnapshot>,
        paperclip_server::services::skill_scan::ScanError,
    > {
        self.inner.open_snapshot(input, opts).await
    }
}

#[tokio::test]
async fn create_slot_path_never_stamps_unverified_wire_connection_id() {
    // GAP-FIX slot stamp: on the fake-assigned slot path the
    // wire `connectionId` is never fenced, so it must never
    // be stamped either — the source stamps exactly the slot
    // scan's chosen id (None here), not a random unverified
    // wire id.
    let rig = two_skill_rig();
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let mut state = AppState::new(store.clone(), config);
    state.skill_scan = Arc::new(SkillScanReaders {
        github: Arc::new(NoStampRead { inner: rig.read }),
        audit: Arc::new(FakeAudit::empty()),
    });
    let router = skill_source_routes().with_state(state);
    let company_id = make_company(&store, "MC39SLOT").await;
    let wire_id = Uuid::new_v4();
    let mut body = create_body(vec!["alpha/SKILL.md"]);
    body["connectionId"] = json!(wire_id.to_string());
    let (status, body) = send(
        router,
        request(Method::POST, &sources_uri(company_id), None, body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(
        body["source"]["connectionId"],
        Value::Null,
        "unverified wire connectionId must not be stamped: {body}"
    );
    assert_eq!(source_count(&store, company_id).await, 1);
}

/// The per-skill import check names the repository and the generated skill
/// separately (upstream `skill-sources.ts:239`), so a repository rule governs
/// both the request check and each skill check.
#[tokio::test]
async fn create_per_skill_policy_matches_the_repository_rule() {
    for (locator, expected) in [
        ("https://github.com/owner/repo", StatusCode::CREATED),
        ("https://github.com/owner/other", StatusCode::FORBIDDEN),
    ] {
        let (router, store) = setup_with_rig(two_skill_rig()).await;
        let company_id = make_company(&store, "MC43P").await;
        store
            .replace_skill_policy(
                company_id,
                0,
                &json!({
                    "schemaVersion": 1, "defaultEffect": "deny", "rules": [{
                        "id": "one-repository", "priority": 0, "effect": "allow",
                        "subject": {"type": "roles", "roles": ["board"]},
                        "actions": ["skills.import"],
                        "resources": {"sourceTypes": ["git"], "sourceLocators": [locator]},
                    }]
                }),
            )
            .await
            .expect("policy");
        let (status, body) = send(
            router,
            request(
                Method::POST,
                &sources_uri(company_id),
                None,
                create_body(vec!["alpha/SKILL.md"]),
            ),
        )
        .await;
        assert_eq!(status, expected, "{locator}: {body}");
        let sources = usize::from(expected == StatusCode::CREATED);
        assert_eq!(source_count(&store, company_id).await, sources);
    }
}
