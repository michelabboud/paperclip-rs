//! Phase 31 S2 skill-sources route tests (contract
//! `docs/plans/2026-12-09-phase31-contract.md` section 12
//! E31-12 L-SRV-S2): list empty/populated detail shape
//! (stripped keys absent, `entries`/`projects` `[]`,
//! syncState/repairAction), settings round-trip + stale
//! 409 + connectionId/trackingRef deferred 422s +
//! unknown/projects-scope 404, adopt 202 `{bindingId}` +
//! binding visible in project-repositories + activity
//! persisted, agent 403 on mutations, agent `[]` on
//! repositories when its responsible user is missing
//! (Phase 35 E35-8 decide pin; the same-company agent
//! with a live responsible user sees readable rows),
//! cross-company 404s, invalid bodies 422.
//!
//! Oneshot + in-memory SQLite only; no ports, no network.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::routes_skill_sources::routes as skill_source_routes;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const STAMP: &str = "2026-12-09T00:00:00.000Z";
const DEFERRED_422: &str =
    "connectionId and trackingRef changes are deferred in the bounded skill-sources slice";
const STRIPPED_KEYS: &[&str] = &[
    "leaseToken",
    "leaseExpiresAt",
    "createdAt",
    "removedAt",
    "refreshUserId",
    "refreshAgentId",
    "refreshLocalTrusted",
    "refreshGrantId",
    "failureCount",
    "nextSyncAt",
    "lastScanTreeSha",
    "automaticBudgetBytes",
    "automaticBudgetAt",
];

async fn setup() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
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

fn settings_uri(company_id: Uuid, source_id: Uuid) -> String {
    format!("/api/companies/{company_id}/skill-sources/{source_id}/settings")
}

/// Seed one `company_skill_sources` row (0050+0051
/// columns; omitted columns take the 0051 defaults).
async fn seed_source(
    store: &paperclip_db::Store,
    company_id: Uuid,
    access_scope: &str,
    full_name: &str,
    removed_at: Option<&str>,
    last_error: Option<&str>,
    last_success_at: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO company_skill_sources (id, company_id, access_scope, \
         repository_url, full_name, tracking_ref, removed_at, last_error, \
         last_success_at, created_at) VALUES (?, ?, ?, ?, ?, 'main', ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(access_scope)
    .bind(format!("https://github.com/{full_name}"))
    .bind(full_name)
    .bind(removed_at)
    .bind(last_error)
    .bind(last_success_at)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed source");
    id
}

async fn seed_workspace(
    store: &paperclip_db::Store,
    company_id: Uuid,
    project_id: Uuid,
    repo_url: Option<&str>,
    repo_ref: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_workspaces (id, company_id, project_id, name, \
         source_type, repo_url, repo_ref, is_primary, created_at, updated_at) \
         VALUES (?, ?, ?, 'Main WS', 'local_path', ?, ?, 1, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(repo_url)
    .bind(repo_ref)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed workspace");
    id
}

/// Session-cookie request (no `Authorization` header, so
/// the extractor takes the session arm; Phase 34 AD tests
/// need a non-local board actor the privacy overlay gates).
fn session_request(method: Method, uri: &str, raw_session: &str, body: Value) -> Request<Body> {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("cookie", format!("pc_session={raw_session}"))
        .body(Body::from(body.to_string()))
        .expect("request");
    let mut req = req;
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    req
}

/// Seed a board user with an active company membership and
/// a live session; returns `(user_id, raw_session)`.
async fn seed_member_session(
    store: &paperclip_db::Store,
    company_id: Uuid,
    email: &str,
) -> (Uuid, String) {
    let user = store
        .create_user("Member", email, None)
        .await
        .expect("member user");
    store
        .ensure_membership(company_id, "user", &user.id.to_string(), Some("operator"))
        .await
        .expect("member membership");
    let raw = format!("test-session-{}", Uuid::new_v4());
    store
        .create_session(
            user.id,
            &sha256_hex(&raw),
            paperclip_domain::now() + time::Duration::hours(4),
        )
        .await
        .expect("member session");
    (user.id, raw)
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

#[tokio::test]
async fn list_empty_then_populated_detail_shape() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "L31A").await;
    let uri = sources_uri(company_id);

    // Empty list answers a bare array.
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]));

    let ready_id = seed_source(
        &store,
        company_id,
        "company",
        "aaa/ready",
        None,
        None,
        Some(STAMP),
    )
    .await;
    let error_id = seed_source(
        &store,
        company_id,
        "company",
        "bbb/broken",
        None,
        Some("The tracked GitHub branch or revision is unavailable. (404)"),
        Some(STAMP),
    )
    .await;
    // Hidden fail-closed (E31-8): projects-scope + removed.
    seed_source(
        &store,
        company_id,
        "projects",
        "ccc/hidden",
        None,
        None,
        None,
    )
    .await;
    seed_source(
        &store,
        company_id,
        "company",
        "ddd/removed",
        Some(STAMP),
        None,
        None,
    )
    .await;

    let (status, body) = send(
        router.clone(),
        request(Method::GET, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("list array");
    assert_eq!(rows.len(), 2, "{body}");
    // full_name order.
    assert_eq!(rows[0]["id"], json!(ready_id.to_string()), "{body}");
    assert_eq!(rows[1]["id"], json!(error_id.to_string()), "{body}");

    let ready = &rows[0];
    assert_eq!(ready["companyId"], json!(company_id.to_string()));
    assert_eq!(ready["fullName"], json!("aaa/ready"));
    assert_eq!(
        ready["repositoryUrl"],
        json!("https://github.com/aaa/ready")
    );
    assert_eq!(ready["trackingRef"], json!("main"));
    assert_eq!(ready["accessScope"], json!("company"));
    assert_eq!(ready["packageMode"], json!("skills"));
    assert_eq!(ready["repositoryPackage"], Value::Null);
    assert_eq!(ready["excludedFolders"], json!([]));
    assert_eq!(ready["enabled"], json!(true));
    assert_eq!(ready["automaticUpdates"], json!(true));
    assert_eq!(ready["importNewSkills"], json!(false));
    assert_eq!(ready["revision"], json!(0));
    assert_eq!(ready["lastSuccessAt"], json!(STAMP));
    assert_eq!(ready["lastAttemptAt"], Value::Null);
    assert_eq!(ready["lastScanCommit"], Value::Null);
    assert_eq!(ready["lastError"], Value::Null);
    assert_eq!(ready["repositoryId"], Value::Null);
    assert_eq!(ready["connectionId"], Value::Null);
    assert_eq!(ready["repairAction"], Value::Null);
    assert_eq!(ready["trackingActive"], json!(true));
    assert_eq!(ready["syncState"], json!("ready"));
    assert_eq!(ready["entries"], json!([]));
    assert_eq!(ready["projects"], json!([]));
    for key in STRIPPED_KEYS {
        assert!(
            ready.get(key).is_none(),
            "stripped key {key} present: {ready}"
        );
    }

    let broken = &rows[1];
    assert_eq!(broken["syncState"], json!("error"), "{broken}");
    assert_eq!(broken["repairAction"], json!("branch"), "{broken}");
    assert_eq!(
        broken["lastError"],
        json!("The tracked GitHub branch or revision is unavailable. (404)")
    );
}

#[tokio::test]
async fn settings_round_trip_stale_conflict_and_deferred_arms() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "L31B").await;
    let source_id = seed_source(
        &store,
        company_id,
        "company",
        "owner/repo",
        None,
        None,
        Some(STAMP),
    )
    .await;
    let uri = settings_uri(company_id, source_id);

    // Happy patch: bool lands, revision bumps, paused
    // because automaticUpdates is now false.
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &uri,
            None,
            json!({"revision": 0, "automaticUpdates": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["automaticUpdates"], json!(false));
    assert_eq!(body["importNewSkills"], json!(false));
    assert_eq!(body["revision"], json!(1));
    assert_eq!(body["syncState"], json!("paused"));

    // Stale revision -> 409, message verbatim (E31-7).
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &uri,
            None,
            json!({"revision": 0, "automaticUpdates": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"],
        json!("This source is refreshing or changed. Reload before saving.")
    );

    // A patch naming neither bool still CAS-bumps
    // revision (upstream-verbatim, E31-7).
    let (status, body) = send(
        router.clone(),
        request(Method::PATCH, &uri, None, json!({"revision": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], json!(2));
    assert_eq!(body["automaticUpdates"], json!(false));

    // connectionId / trackingRef keys at all (null
    // included) -> pinned deferred 422, revision intact.
    for deferred in [
        json!({"revision": 2, "connectionId": null}),
        json!({"revision": 2, "connectionId": Uuid::new_v4().to_string()}),
        json!({"revision": 2, "trackingRef": "dev"}),
    ] {
        let (status, body) =
            send(router.clone(), request(Method::PATCH, &uri, None, deferred)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!(DEFERRED_422), "{body}");
    }

    // Revision still 2 after the deferred 422s.
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &uri,
            None,
            json!({"revision": 2, "importNewSkills": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], json!(3));
    assert_eq!(body["importNewSkills"], json!(true));

    // Invalid bodies -> 422 (validator mirror, E31-7).
    for bad in [
        json!({}),
        json!({"revision": -1}),
        json!({"revision": 3, "automaticUpdates": "yes"}),
        json!({"revision": 1.5}),
        json!({"revision": "3"}),
        json!(null),
    ] {
        let (status, body) = send(router.clone(), request(Method::PATCH, &uri, None, bad)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
}

#[tokio::test]
async fn settings_unknown_projects_scope_and_cross_company_404() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "L31C").await;
    let other_company = make_company(&store, "L31D").await;
    let foreign_source = seed_source(
        &store,
        other_company,
        "company",
        "owner/foreign",
        None,
        None,
        None,
    )
    .await;
    let projects_source = seed_source(
        &store,
        company_id,
        "projects",
        "owner/scoped",
        None,
        None,
        None,
    )
    .await;
    let removed_source = seed_source(
        &store,
        company_id,
        "company",
        "owner/removed",
        Some(STAMP),
        None,
        None,
    )
    .await;

    // Absent / cross-company / removed answer the DB op's
    // period message (E35-6.2 first arm).
    for source_id in [Uuid::new_v4(), foreign_source, removed_source] {
        let uri = settings_uri(company_id, source_id);
        let (status, body) = send(
            router.clone(),
            request(Method::PATCH, &uri, None, json!({"revision": 0})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Skill source not found."), "{body}");
    }

    // Present, live, but invisible projects-scope source
    // (no binding) answers the upstream assertSource
    // no-period message (E35-6.2 second arm) — pinned
    // distinct from the period string above.
    let uri = settings_uri(company_id, projects_source);
    let (status, body) = send(
        router.clone(),
        request(Method::PATCH, &uri, None, json!({"revision": 0})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("Skill source not found"), "{body}");

    // Malformed source segment answers the same 404.
    let uri = format!("/api/companies/{company_id}/skill-sources/nope/settings");
    let (status, body) = send(
        router.clone(),
        request(Method::PATCH, &uri, None, json!({"revision": 0})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("Skill source not found."), "{body}");
}

#[tokio::test]
async fn adopt_202_binding_visible_and_activity_persisted() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "L31E").await;
    let project = store
        .create_project(company_id, None, "Adopt Proj", None)
        .await
        .expect("project");
    let workspace_id = seed_workspace(
        &store,
        company_id,
        project.id,
        Some("git@github.com:Owner/Repo.git"),
        Some("dev"),
    )
    .await;
    let unparseable_id = seed_workspace(
        &store,
        company_id,
        project.id,
        Some("https://example.com/owner/repo"),
        None,
    )
    .await;
    let adopt_uri = format!("{}/adopt-project", sources_uri(company_id));

    // Invalid bodies -> 422 before any store work.
    for bad in [json!({}), json!({"workspaceId": "nope"}), json!(null)] {
        let (status, body) =
            send(router.clone(), request(Method::POST, &adopt_uri, None, bad)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // Unknown workspace and unparseable repo both read
    // the verbatim store 404 (no trailing period, E31-5).
    for workspace in [Uuid::new_v4().to_string(), unparseable_id.to_string()] {
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &adopt_uri,
                None,
                json!({"workspaceId": workspace}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            body["error"],
            json!("Project repository not found"),
            "{body}"
        );
    }

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &adopt_uri,
            None,
            json!({"workspaceId": workspace_id.to_string()}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let binding_id = body["bindingId"].as_str().expect("bindingId").to_owned();
    assert!(Uuid::parse_str(&binding_id).is_ok(), "{body}");
    assert_eq!(body.as_object().expect("object").len(), 1, "{body}");

    // Idempotent re-adopt returns the same binding.
    let (status, again) = send(
        router.clone(),
        request(
            Method::POST,
            &adopt_uri,
            None,
            json!({"workspaceId": workspace_id.to_string()}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["bindingId"], json!(binding_id));

    // Binding-only (E31-5): no source row became visible.
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &sources_uri(company_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]));

    // The binding is visible in project-repositories;
    // the unparseable workspace is skipped.
    let repos_uri = format!("{}/project-repositories", sources_uri(company_id));
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &repos_uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("repositories array");
    assert_eq!(rows.len(), 1, "{body}");
    let row = &rows[0];
    assert_eq!(row["projectId"], json!(project.id.to_string()));
    assert_eq!(row["projectName"], json!("Adopt Proj"));
    assert_eq!(row["workspaceId"], json!(workspace_id.to_string()));
    assert_eq!(row["repositoryUrl"], json!("https://github.com/owner/repo"));
    assert_eq!(row["trackingRef"], json!("dev"));
    assert_eq!(row["bindingId"], json!(binding_id));
    assert_eq!(row["sourceId"], Value::Null);
    assert_eq!(row["status"], json!("pending"));
    assert_eq!(row["importState"], json!("queued"));
    assert_eq!(row["lastError"], Value::Null);

    // Activity persisted in-tx (E31-10): two adopts, two
    // rows, entity project with workspace+binding details.
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activity_log \
         WHERE action = 'project.skills_import_requested' AND entity_id = ?",
    )
    .bind(project.id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("activity count");
    assert_eq!(count, 2);
}

#[tokio::test]
async fn gates_agent_403_mutations_readable_repositories_and_cross_company_404() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "L31F").await;
    let other_company = make_company(&store, "L31G").await;
    let _agent_id = seed_agent(&store, company_id, "agent-key").await;
    let source_id = seed_source(
        &store,
        company_id,
        "company",
        "owner/repo",
        None,
        None,
        None,
    )
    .await;
    let project = store
        .create_project(company_id, None, "Gate Proj", None)
        .await
        .expect("project");
    let workspace_id = seed_workspace(
        &store,
        company_id,
        project.id,
        Some("https://github.com/owner/repo"),
        None,
    )
    .await;

    // The agent reads the list in its own company. Its key's label,
    // `user-1`, is no user ID, so it reads with its own rights (W2-17
    // D73): an open project's repositories, not a private one's.
    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &sources_uri(company_id),
            Some("agent-key"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().expect("array").len(), 1, "{body}");

    let repos_uri = format!("{}/project-repositories", sources_uri(company_id));
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &repos_uri, Some("agent-key"), json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().expect("array").len(), 1, "{body}");
    assert_eq!(body[0]["projectId"], json!(project.id.to_string()));
    sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
        .bind(project.id.to_string())
        .execute(store.pool())
        .await
        .expect("make private");
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &repos_uri, Some("agent-key"), json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]));
    sqlx::query("UPDATE projects SET visibility = 'open' WHERE id = ?")
        .bind(project.id.to_string())
        .execute(store.pool())
        .await
        .expect("make open again");

    // Agent mutations are board-only: 403 same-company.
    let adopt_uri = format!("{}/adopt-project", sources_uri(company_id));
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &adopt_uri,
            Some("agent-key"),
            json!({"workspaceId": workspace_id.to_string()}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!("board access required"), "{body}");

    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &settings_uri(company_id, source_id),
            Some("agent-key"),
            json!({"revision": 0, "automaticUpdates": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Cross-company agent reads/mutations answer 404
    // (require_company before the board check).
    for (method, uri, payload) in [
        (Method::GET, sources_uri(other_company), json!(null)),
        (
            Method::POST,
            format!("{}/adopt-project", sources_uri(other_company)),
            json!({"workspaceId": workspace_id.to_string()}),
        ),
        (
            Method::PATCH,
            settings_uri(other_company, source_id),
            json!({"revision": 0}),
        ),
        (
            Method::GET,
            format!("{}/project-repositories", sources_uri(other_company)),
            json!(null),
        ),
    ] {
        let (status, body) = send(
            router.clone(),
            request(method, &uri, Some("agent-key"), payload),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{status} {body}");
    }
}

/// Phase 34 AD lane (E34-17/E34-18): a session member board
/// adopting into a PRIVATE project without an access row
/// answers the verbatim masked 404 and creates no binding
/// or activity; inserting the access row flips the same
/// request to 202. The local-implicit harness actor would
/// bypass the privacy overlay, hence the session member.
#[tokio::test]
async fn adopt_private_project_masks_404_until_access_row() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "L34A").await;
    let (user_id, raw_session) = seed_member_session(&store, company_id, "member@l34.test").await;
    let project = store
        .create_project(company_id, None, "Private Proj", None)
        .await
        .expect("project");
    sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
        .bind(project.id.to_string())
        .execute(store.pool())
        .await
        .expect("make private");
    let workspace_id = seed_workspace(
        &store,
        company_id,
        project.id,
        Some("git@github.com:Owner/Repo.git"),
        Some("dev"),
    )
    .await;
    let adopt_uri = format!("{}/adopt-project", sources_uri(company_id));
    let payload = json!({"workspaceId": workspace_id.to_string()});

    let (status, body) = send(
        router.clone(),
        session_request(Method::POST, &adopt_uri, &raw_session, payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        body["error"],
        json!("Project repository not found"),
        "{body}"
    );

    // No binding and no activity were created.
    let bindings: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM project_skill_sources WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("binding count");
    assert_eq!(bindings, 0);
    let activity: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activity_log \
         WHERE action = 'project.skills_import_requested' AND entity_id = ?",
    )
    .bind(project.id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("activity count");
    assert_eq!(activity, 0);

    // Grant the access row: the same request now adopts.
    store
        .insert_project_access_member(company_id, project.id, "user", &user_id.to_string())
        .await
        .expect("access row");
    let (status, body) = send(
        router.clone(),
        session_request(Method::POST, &adopt_uri, &raw_session, payload),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(
        Uuid::parse_str(body["bindingId"].as_str().expect("bindingId")).is_ok(),
        "{body}"
    );
}

// -- Phase 39 ER: detail entries widening (E39-21..E39-23) ----

fn detail_uri(company_id: Uuid, source_id: &str) -> String {
    format!("/api/companies/{company_id}/skill-sources/{source_id}")
}

/// Seed one entries row (0055 table; `description` NULL).
#[allow(clippy::too_many_arguments)]
async fn seed_entry(
    store: &paperclip_db::Store,
    company_id: Uuid,
    source_id: Uuid,
    path: &str,
    name: &str,
    selection: &str,
    present: bool,
    error: Option<&str>,
    skill_id: Option<Uuid>,
    inspection_json: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO company_skill_source_entries (id, company_id, source_id, \
         path, name, description, inspection_json, skill_id, selection, \
         present, error) VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(source_id.to_string())
    .bind(path)
    .bind(name)
    .bind(inspection_json)
    .bind(skill_id.map(|id| id.to_string()))
    .bind(selection)
    .bind(i64::from(present))
    .bind(error)
    .execute(store.pool())
    .await
    .expect("seed entry");
}

#[tokio::test]
async fn detail_entries_widen_list_settings_and_get() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "E39ER").await;
    let source_id = seed_source(
        &store,
        company_id,
        "company",
        "owner/repo",
        None,
        None,
        Some(STAMP),
    )
    .await;
    let skill_id = store
        .insert_company_skill(company_id, "beta-skill", "Beta Skill", "# Beta\n")
        .await
        .expect("skill");
    // Inserted beta-first: wire order is path ASC regardless.
    seed_entry(
        &store,
        company_id,
        source_id,
        "beta/SKILL.md",
        "Beta Skill",
        "selected",
        true,
        None,
        Some(skill_id),
        Some(r#"{"commitSha":"abc","files":[]}"#),
    )
    .await;
    // Present-false + error + null-skill rows are returned
    // verbatim (source-level visibility only, E39-23).
    seed_entry(
        &store,
        company_id,
        source_id,
        "alpha/SKILL.md",
        "Alpha Skill",
        "excluded",
        false,
        Some("scan blew up"),
        None,
        None,
    )
    .await;

    let check_entries = |body: &Value| {
        let entries = body["entries"].as_array().expect("entries array");
        assert_eq!(entries.len(), 2, "entries: {entries:?}");
        let alpha = &entries[0];
        assert_eq!(alpha["path"], json!("alpha/SKILL.md"));
        assert_eq!(alpha["companyId"], json!(company_id.to_string()));
        assert_eq!(alpha["sourceId"], json!(source_id.to_string()));
        assert_eq!(alpha["present"], json!(false));
        assert_eq!(alpha["selection"], json!("excluded"));
        assert_eq!(alpha["error"], json!("scan blew up"));
        assert_eq!(alpha["skillId"], Value::Null);
        assert_eq!(alpha["inspection"], Value::Null);
        let beta = &entries[1];
        assert_eq!(beta["path"], json!("beta/SKILL.md"));
        assert_eq!(beta["present"], json!(true));
        assert_eq!(beta["selection"], json!("selected"));
        assert_eq!(beta["skillId"], json!(skill_id.to_string()));
        assert_eq!(beta["error"], Value::Null);
        assert_eq!(beta["inspection"]["commitSha"], json!("abc"));
    };

    // List carries the widened entries per row.
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &sources_uri(company_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("list array");
    assert_eq!(rows.len(), 1, "{body}");
    check_entries(&rows[0]);

    // GET detail answers the same widened projection.
    let uri = detail_uri(company_id, &source_id.to_string());
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], json!(source_id.to_string()));
    assert_eq!(body["projects"], json!([]));
    check_entries(&body);

    // Settings PATCH return is widened identically.
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &settings_uri(company_id, source_id),
            None,
            json!({"revision": 0, "automaticUpdates": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    check_entries(&body);
}

#[tokio::test]
async fn get_detail_404_message_pair_and_no_board_gate() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "E39E4").await;
    let other_company = make_company(&store, "E39E5").await;
    let live_id = seed_source(
        &store,
        company_id,
        "company",
        "owner/live",
        None,
        None,
        Some(STAMP),
    )
    .await;
    let removed_id = seed_source(
        &store,
        company_id,
        "company",
        "owner/removed",
        Some(STAMP),
        None,
        None,
    )
    .await;
    let scoped_id = seed_source(
        &store,
        company_id,
        "projects",
        "owner/scoped",
        None,
        None,
        None,
    )
    .await;
    let foreign_id = seed_source(
        &store,
        other_company,
        "company",
        "owner/foreign",
        None,
        None,
        None,
    )
    .await;

    // Absent / malformed / invisible / foreign ⇒ the
    // no-period assert message (E39-22 step 2-3).
    for id in [
        Uuid::new_v4().to_string(),
        "not-a-uuid".to_string(),
        scoped_id.to_string(),
        foreign_id.to_string(),
    ] {
        let uri = detail_uri(company_id, &id);
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &uri, None, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
        assert_eq!(
            body["error"],
            json!("Skill source not found"),
            "{id}: {body}"
        );
    }
    // Removed-but-visible ⇒ the period row message (step 4).
    let uri = detail_uri(company_id, &removed_id.to_string());
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("Skill source not found."), "{body}");

    // No board gate: a same-company agent reads the detail.
    seed_agent(&store, company_id, "agent-key").await;
    let uri = detail_uri(company_id, &live_id.to_string());
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &uri, Some("agent-key"), json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], json!(live_id.to_string()));
}
