//! Phase 35 visibility-consumer route tests (contract
//! `docs/plans/2026-12-09-phase35-contract.md` pins
//! E35-5..E35-9): skills list/detail/resolve surfaces,
//! catalog categories, source list/settings,
//! project-repositories board/agent parity, and the
//! activity skill/source arms — all gated by the
//! `decideReads` substrate over bound projects.
//!
//! Mutation sensitivity (contract section 6): every
//! projects-scope visibility case flips when its binding
//! row is deleted or the actor's access row is removed.
//! Oneshot + in-memory SQLite only; fake fixtures only.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_db::Store;
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::routes_catalog;
use paperclip_server::routes_issues;
use paperclip_server::routes_mcp5;
use paperclip_server::routes_skill_sources;
use paperclip_server::routes_skills;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const STAMP: &str = "2026-12-09T00:00:00.000Z";

async fn setup() -> (AppState, Store) {
    let store = Store::connect_memory().await.expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    (state, store)
}

fn peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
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
    req.extensions_mut().insert(ConnectInfo(peer()));
    req
}

/// Session-cookie request (extractor session arm; the
/// local-implicit harness actor would bypass the privacy
/// overlay, so board cases use a real session member).
fn session_request(method: Method, uri: &str, raw_session: &str, body: Value) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("cookie", format!("pc_session={raw_session}"))
        .body(Body::from(body.to_string()))
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(peer()));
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

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn seed_source(
    store: &Store,
    company_id: Uuid,
    access_scope: &str,
    full_name: &str,
    removed_at: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO company_skill_sources (id, company_id, access_scope, \
         repository_url, full_name, tracking_ref, removed_at, created_at) \
         VALUES (?, ?, ?, ?, ?, 'main', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(access_scope)
    .bind(format!("https://github.com/{full_name}"))
    .bind(full_name)
    .bind(removed_at)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed source");
    id
}

async fn seed_binding(store: &Store, company_id: Uuid, project_id: Uuid, source_id: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_skill_sources (id, company_id, project_id, \
         source_id, repository_url, tracking_ref, active, status, \
         created_at) VALUES (?, ?, ?, ?, \
         'https://github.com/owner/repo', 'main', 1, 'ready', ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(source_id.to_string())
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed binding");
    id
}

async fn seed_project(store: &Store, company_id: Uuid, name: &str, private: bool) -> Uuid {
    let project = store
        .create_project(company_id, None, name, None)
        .await
        .expect("project");
    if private {
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project.id.to_string())
            .execute(store.pool())
            .await
            .expect("make private");
    }
    project.id
}

async fn seed_skill(
    store: &Store,
    company_id: Uuid,
    key: &str,
    access_source_id: Option<Uuid>,
    categories: &[&str],
) -> Uuid {
    let skill_id = store
        .insert_company_skill(company_id, key, key, "# Seeded")
        .await
        .expect("seed skill");
    sqlx::query("UPDATE company_skills SET access_source_id = ?, categories_json = ? WHERE id = ?")
        .bind(access_source_id.map(|id| id.to_string()))
        .bind(json!(categories).to_string())
        .bind(skill_id.to_string())
        .execute(store.pool())
        .await
        .expect("stamp skill");
    skill_id
}

/// Seed a board user with an active company membership and
/// a live session; returns `(user_id, raw_session)`.
async fn seed_member_session(store: &Store, company_id: Uuid, email: &str) -> (Uuid, String) {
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

/// Seed an agent whose API key carries `responsible` as
/// the responsible-user id (the extractor's session arm
/// for agents reads the key row, not the agent row).
async fn seed_agent_responsible(
    store: &Store,
    company_id: Uuid,
    raw_key: &str,
    responsible: &str,
) -> Uuid {
    let agent = store
        .create_agent(
            company_id,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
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
            responsible,
        )
        .await
        .expect("agent key");
    agent.id
}

async fn seed_workspace(store: &Store, company_id: Uuid, project_id: Uuid, repo_url: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_workspaces (id, company_id, project_id, name, \
         source_type, repo_url, repo_ref, is_primary, created_at, updated_at) \
         VALUES (?, ?, ?, 'Main WS', 'local_path', ?, 'main', 1, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(repo_url)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed workspace");
    id
}

fn skill_keys(body: &Value) -> HashSet<String> {
    body.as_array()
        .expect("skills array")
        .iter()
        .filter_map(|row| row["key"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn restricted_admin_board_key_cannot_read_private_project_skill() {
    let (state, store) = setup().await;
    let router = routes_mcp5::routes().with_state(state);
    let company_id = make_company(&store, "V35K").await;
    let (user_id, _) = seed_member_session(&store, company_id, "admin@v35.test").await;
    assert!(store.claim_first_admin(user_id).await.expect("claim admin"));

    let project_id = seed_project(&store, company_id, "Private", true).await;
    let source_id = seed_source(&store, company_id, "projects", "owner/private", None).await;
    seed_binding(&store, company_id, project_id, source_id).await;
    seed_skill(&store, company_id, "private-skill", Some(source_id), &[]).await;

    let uri = format!("/api/companies/{company_id}/skills");
    for (raw, scope, visible) in [
        ("unrestricted-admin", None, true),
        ("restricted-admin", Some(company_id), false),
    ] {
        store
            .create_board_key(user_id, scope, "test", &sha256_hex(raw), None, None, None)
            .await
            .expect("board key");
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &uri, Some(raw), Value::Null),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            skill_keys(&body).contains("private-skill"),
            visible,
            "{raw}: {body}"
        );
    }
}

/// E35-5.1: the skills list shows a projects-scope skill
/// only with a readable binding (open project, or private
/// project with an access row for the session board);
/// company-scope and NULL-source skills always show.
/// Mutations: deleting the binding row, then deleting the
/// access row, each hide their skill.
#[tokio::test]
async fn skills_list_visibility_and_binding_mutations() {
    let (state, store) = setup().await;
    let router = routes_mcp5::routes().with_state(state);
    let company_id = make_company(&store, "V35A").await;
    let (user_id, raw_session) = seed_member_session(&store, company_id, "member@v35.test").await;

    let open_project = seed_project(&store, company_id, "Open", false).await;
    let private_project = seed_project(&store, company_id, "Private", true).await;
    let member_project = seed_project(&store, company_id, "Private Member", true).await;
    store
        .insert_project_access_member(company_id, member_project, "user", &user_id.to_string())
        .await
        .expect("access row");

    let company_source = seed_source(&store, company_id, "company", "owner/company", None).await;
    let open_source = seed_source(&store, company_id, "projects", "owner/open", None).await;
    let private_source = seed_source(&store, company_id, "projects", "owner/private", None).await;
    let member_source = seed_source(&store, company_id, "projects", "owner/member", None).await;
    let unbound_source = seed_source(&store, company_id, "projects", "owner/unbound", None).await;
    let open_binding = seed_binding(&store, company_id, open_project, open_source).await;
    seed_binding(&store, company_id, private_project, private_source).await;
    seed_binding(&store, company_id, member_project, member_source).await;

    seed_skill(&store, company_id, "null-skill", None, &[]).await;
    seed_skill(
        &store,
        company_id,
        "company-skill",
        Some(company_source),
        &[],
    )
    .await;
    seed_skill(&store, company_id, "open-skill", Some(open_source), &[]).await;
    seed_skill(
        &store,
        company_id,
        "private-skill",
        Some(private_source),
        &[],
    )
    .await;
    seed_skill(&store, company_id, "member-skill", Some(member_source), &[]).await;
    seed_skill(
        &store,
        company_id,
        "unbound-skill",
        Some(unbound_source),
        &[],
    )
    .await;

    let uri = format!("/api/companies/{company_id}/skills");
    let (status, body) = send(
        router.clone(),
        session_request(Method::GET, &uri, &raw_session, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        skill_keys(&body),
        HashSet::from([
            "null-skill".to_owned(),
            "company-skill".to_owned(),
            "open-skill".to_owned(),
            "member-skill".to_owned(),
        ]),
        "{body}"
    );

    // Mutation 1: delete the open binding row.
    sqlx::query("DELETE FROM project_skill_sources WHERE id = ?")
        .bind(open_binding.to_string())
        .execute(store.pool())
        .await
        .expect("delete binding");
    let (status, body) = send(
        router.clone(),
        session_request(Method::GET, &uri, &raw_session, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!skill_keys(&body).contains("open-skill"), "{body}");
    assert!(skill_keys(&body).contains("member-skill"), "{body}");

    // Mutation 2: delete the private project's access row.
    sqlx::query("DELETE FROM project_access_members WHERE company_id = ? AND project_id = ?")
        .bind(company_id.to_string())
        .bind(member_project.to_string())
        .execute(store.pool())
        .await
        .expect("delete access row");
    let (status, body) = send(
        router.clone(),
        session_request(Method::GET, &uri, &raw_session, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        skill_keys(&body),
        HashSet::from(["null-skill".to_owned(), "company-skill".to_owned(),]),
        "{body}"
    );
}

/// E35-5.1 agent arm: a same-company agent with a live
/// responsible user sees open + subject-granted private
/// bound skills; deactivating the responsible user's
/// membership (responsible intersection) hides every
/// projects-scope skill while company/NULL stay visible.
#[tokio::test]
async fn skills_list_agent_responsible_intersection() {
    let (state, store) = setup().await;
    let router = routes_mcp5::routes().with_state(state);
    let company_id = make_company(&store, "V35B").await;
    let (user_id, _raw) = seed_member_session(&store, company_id, "resp@v35.test").await;

    let open_project = seed_project(&store, company_id, "Agent Open", false).await;
    let private_project = seed_project(&store, company_id, "Agent Private", true).await;
    let company_source = seed_source(&store, company_id, "company", "owner/company", None).await;
    let open_source = seed_source(&store, company_id, "projects", "owner/aopen", None).await;
    let private_source = seed_source(&store, company_id, "projects", "owner/aprivate", None).await;
    seed_binding(&store, company_id, open_project, open_source).await;
    seed_binding(&store, company_id, private_project, private_source).await;
    seed_skill(&store, company_id, "null-skill", None, &[]).await;
    seed_skill(
        &store,
        company_id,
        "company-skill",
        Some(company_source),
        &[],
    )
    .await;
    seed_skill(&store, company_id, "open-skill", Some(open_source), &[]).await;
    seed_skill(
        &store,
        company_id,
        "private-skill",
        Some(private_source),
        &[],
    )
    .await;

    let agent_id =
        seed_agent_responsible(&store, company_id, "agent-live", &user_id.to_string()).await;
    let uri = format!("/api/companies/{company_id}/skills");
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &uri, Some("agent-live"), json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        skill_keys(&body),
        HashSet::from([
            "null-skill".to_owned(),
            "company-skill".to_owned(),
            "open-skill".to_owned(),
        ]),
        "{body} (agent {agent_id})"
    );

    // Grant the private project to agent + delegate user.
    store
        .insert_project_access_member(company_id, private_project, "agent", &agent_id.to_string())
        .await
        .expect("agent subject");
    store
        .insert_project_access_member(company_id, private_project, "user", &user_id.to_string())
        .await
        .expect("user subject");
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &uri, Some("agent-live"), json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(skill_keys(&body).contains("private-skill"), "{body}");

    // Deactivate the responsible user's membership:
    // the intersection denies every projects read.
    sqlx::query(
        "UPDATE company_memberships SET status = 'suspended' \
         WHERE company_id = ? AND principal_type = 'user' AND principal_id = ?",
    )
    .bind(company_id.to_string())
    .bind(user_id.to_string())
    .execute(store.pool())
    .await
    .expect("deactivate responsible");
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &uri, Some("agent-live"), json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        skill_keys(&body),
        HashSet::from(["null-skill".to_owned(), "company-skill".to_owned(),]),
        "{body}"
    );
}

/// E35-5.2/E35-5.3: catalog detail (UUID and by-ref arms)
/// and the `resolve_skill` choke point (fork-precheck)
/// answer the byte-identical 404 `Skill not found` for an
/// invisible projects-scope skill as for an absent one;
/// a readable binding flips it to 200; deleting the
/// binding flips it back.
#[tokio::test]
async fn skill_detail_and_resolve_invisible_match_absent_404() {
    let (state, store) = setup().await;
    let catalog = routes_catalog::routes().with_state(state.clone());
    let skills = routes_skills::routes().with_state(state);
    let company_id = make_company(&store, "V35C").await;
    let open_project = seed_project(&store, company_id, "Detail Open", false).await;
    let source = seed_source(&store, company_id, "projects", "owner/detail", None).await;
    let binding = seed_binding(&store, company_id, open_project, source).await;
    let skill_id = seed_skill(&store, company_id, "detail-skill", Some(source), &[]).await;

    // Visible (local board + open bound project): 200 both arms.
    for reference in [skill_id.to_string(), "detail-skill".to_owned()] {
        let uri = format!("/api/companies/{company_id}/skills/{reference}");
        let (status, body) = send(
            catalog.clone(),
            request(Method::GET, &uri, None, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body} ref={reference}");
    }
    let precheck_uri = format!("/api/companies/{company_id}/skills/{skill_id}/fork-precheck");
    let (status, body) = send(
        skills.clone(),
        request(Method::GET, &precheck_uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Mutation: delete the binding. Detail (both arms),
    // fork-precheck, and an absent id now read identically.
    sqlx::query("DELETE FROM project_skill_sources WHERE id = ?")
        .bind(binding.to_string())
        .execute(store.pool())
        .await
        .expect("delete binding");
    // Absent by-ref answers the assert message itself, so
    // the invisible body must byte-match it. Absent UUID
    // masks identically too (Phase 35 MEDIUM fix remaps
    // the store body at both UUID arms).
    let absent_uri = format!("/api/companies/{company_id}/skills/no-such-skill");
    let (absent_status, absent_body) = send(
        catalog.clone(),
        request(Method::GET, &absent_uri, None, json!(null)),
    )
    .await;
    assert_eq!(absent_status, StatusCode::NOT_FOUND, "{absent_body}");
    assert_eq!(
        absent_body,
        json!({"error": "Skill not found"}),
        "{absent_body}"
    );
    let absent_uuid_uri = format!("/api/companies/{company_id}/skills/{}", Uuid::nil());
    let (status, body) = send(
        catalog.clone(),
        request(Method::GET, &absent_uuid_uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, absent_body, "absent UUID must mask as absent");
    for reference in [skill_id.to_string(), "detail-skill".to_owned()] {
        let uri = format!("/api/companies/{company_id}/skills/{reference}");
        let (status, body) = send(
            catalog.clone(),
            request(Method::GET, &uri, None, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body} ref={reference}");
        assert_eq!(body, absent_body, "invisible must mask as absent");
    }
    let (status, body) = send(
        skills.clone(),
        request(Method::GET, &precheck_uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, absent_body, "resolve choke point masks identically");
}

/// E35-5.4: the HTTP category-counts surface tallies only
/// visible skills — an invisible skill's unique category
/// must not leak, and its shared category must not count.
#[tokio::test]
async fn catalog_categories_count_visible_only() {
    let (state, store) = setup().await;
    let catalog = routes_catalog::routes().with_state(state);
    let company_id = make_company(&store, "V35D").await;
    let (_user_id, raw_session) = seed_member_session(&store, company_id, "member@v35d.test").await;
    let unbound_source = seed_source(&store, company_id, "projects", "owner/cats", None).await;
    seed_skill(&store, company_id, "visible-skill", None, &["docs"]).await;
    seed_skill(
        &store,
        company_id,
        "hidden-skill",
        Some(unbound_source),
        &["docs", "secret-cat"],
    )
    .await;

    let uri = format!("/api/companies/{company_id}/skills/categories");
    let (status, body) = send(
        catalog,
        session_request(Method::GET, &uri, &raw_session, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([{"slug": "docs", "count": 1}]), "{body}");
}

/// E35-6.1: the sources list shows a projects-scope
/// source iff ≥1 bound project is readable; a removed
/// source stays absent even with a binding; an agent
/// with a live responsible user sees permitted
/// projects-scope sources (company-only before).
/// Mutation: deleting the binding hides the source.
#[tokio::test]
async fn sources_list_visibility_agent_and_mutation() {
    let (state, store) = setup().await;
    let sources = routes_skill_sources::routes().with_state(state);
    let company_id = make_company(&store, "V35E").await;
    let (user_id, raw_session) = seed_member_session(&store, company_id, "member@v35e.test").await;
    seed_agent_responsible(&store, company_id, "agent-live", &user_id.to_string()).await;

    let open_project = seed_project(&store, company_id, "Src Open", false).await;
    let private_project = seed_project(&store, company_id, "Src Private", true).await;
    let company_source = seed_source(&store, company_id, "company", "owner/co", None).await;
    let open_source = seed_source(&store, company_id, "projects", "owner/open", None).await;
    let private_source = seed_source(&store, company_id, "projects", "owner/priv", None).await;
    let removed_source =
        seed_source(&store, company_id, "projects", "owner/gone", Some(STAMP)).await;
    let open_binding = seed_binding(&store, company_id, open_project, open_source).await;
    seed_binding(&store, company_id, private_project, private_source).await;
    seed_binding(&store, company_id, open_project, removed_source).await;

    let uri = format!("/api/companies/{company_id}/skill-sources");
    let listed_ids = |body: &Value| -> HashSet<String> {
        body.as_array()
            .expect("sources array")
            .iter()
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .collect()
    };
    for (label, req) in [
        (
            "session",
            session_request(Method::GET, &uri, &raw_session, json!(null)),
        ),
        (
            "agent",
            request(Method::GET, &uri, Some("agent-live"), json!(null)),
        ),
    ] {
        let (status, body) = send(sources.clone(), req).await;
        assert_eq!(status, StatusCode::OK, "{body} ({label})");
        assert_eq!(
            listed_ids(&body),
            HashSet::from([company_source.to_string(), open_source.to_string(),]),
            "{body} ({label})"
        );
    }

    // Mutation: delete the open binding.
    sqlx::query("DELETE FROM project_skill_sources WHERE id = ?")
        .bind(open_binding.to_string())
        .execute(store.pool())
        .await
        .expect("delete binding");
    let (status, body) = send(
        sources.clone(),
        session_request(Method::GET, &uri, &raw_session, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        listed_ids(&body),
        HashSet::from([company_source.to_string()]),
        "{body}"
    );
}

/// E35-6.2: a visible projects-scope source PATCHes
/// through the settings CAS (200, revision bumps);
/// deleting its binding flips the same request to the
/// no-period assert 404, while an absent id keeps the
/// period 404 (both strings pinned on one surface).
#[tokio::test]
async fn sources_settings_visible_projects_cas_and_404_strings() {
    let (state, store) = setup().await;
    let sources = routes_skill_sources::routes().with_state(state);
    let company_id = make_company(&store, "V35F").await;
    let open_project = seed_project(&store, company_id, "Settings Open", false).await;
    let source = seed_source(&store, company_id, "projects", "owner/settings", None).await;
    let binding = seed_binding(&store, company_id, open_project, source).await;

    let uri = format!("/api/companies/{company_id}/skill-sources/{source}/settings");
    let payload = json!({"revision": 0, "automaticUpdates": false});
    let (status, body) = send(
        sources.clone(),
        request(Method::PATCH, &uri, None, payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["automaticUpdates"], json!(false), "{body}");
    assert_eq!(body["revision"], json!(1), "{body}");

    // Mutation: delete the binding → invisible → no-period.
    sqlx::query("DELETE FROM project_skill_sources WHERE id = ?")
        .bind(binding.to_string())
        .execute(store.pool())
        .await
        .expect("delete binding");
    let (status, body) = send(sources.clone(), request(Method::PATCH, &uri, None, payload)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("Skill source not found"), "{body}");

    // Absent id keeps the period message.
    let absent_uri = format!(
        "/api/companies/{company_id}/skill-sources/{}/settings",
        Uuid::new_v4()
    );
    let (status, body) = send(
        sources.clone(),
        request(Method::PATCH, &absent_uri, None, json!({"revision": 0})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("Skill source not found."), "{body}");
}

/// E35-8: project-repositories skips unreadable projects
/// for board and agent alike (no 403, row absent); the
/// agent `[]` shortcut is gone — a same-company agent
/// with a live responsible user sees open and
/// subject-granted private rows.
#[tokio::test]
async fn project_repositories_board_agent_parity() {
    let (state, store) = setup().await;
    let sources = routes_skill_sources::routes().with_state(state);
    let company_id = make_company(&store, "V35G").await;
    let (user_id, raw_session) = seed_member_session(&store, company_id, "member@v35g.test").await;
    let agent_id =
        seed_agent_responsible(&store, company_id, "agent-live", &user_id.to_string()).await;

    let open_project = seed_project(&store, company_id, "Repos Open", false).await;
    let private_project = seed_project(&store, company_id, "Repos Private", true).await;
    let member_project = seed_project(&store, company_id, "Repos Member", true).await;
    store
        .insert_project_access_member(company_id, member_project, "user", &user_id.to_string())
        .await
        .expect("user subject");
    store
        .insert_project_access_member(company_id, member_project, "agent", &agent_id.to_string())
        .await
        .expect("agent subject");
    for (name, project_id) in [
        ("open", open_project),
        ("private", private_project),
        ("member", member_project),
    ] {
        seed_workspace(
            &store,
            company_id,
            project_id,
            &format!("https://github.com/owner/{name}"),
        )
        .await;
    }

    let uri = format!("/api/companies/{company_id}/skill-sources/project-repositories");
    let project_ids = |body: &Value| -> HashSet<String> {
        body.as_array()
            .expect("repositories array")
            .iter()
            .filter_map(|row| row["projectId"].as_str().map(str::to_owned))
            .collect()
    };
    for (label, req) in [
        (
            "session",
            session_request(Method::GET, &uri, &raw_session, json!(null)),
        ),
        (
            "agent",
            request(Method::GET, &uri, Some("agent-live"), json!(null)),
        ),
    ] {
        let (status, body) = send(sources.clone(), req).await;
        assert_eq!(status, StatusCode::OK, "{body} ({label})");
        assert_eq!(
            project_ids(&body),
            HashSet::from([open_project.to_string(), member_project.to_string(),]),
            "{body} ({label})"
        );
    }
}

/// E35-9: the activity feed drops `company_skill` rows
/// for invisible/absent skills and `company_skill_source`
/// rows outside the visible set; visible rows and
/// unrelated entity types (including `project`, whose
/// arm is deferred) pass through unchanged.
#[tokio::test]
async fn activity_skill_and_source_arms_filtered() {
    let (state, store) = setup().await;
    let issues = routes_issues::routes().with_state(state);
    let company_id = make_company(&store, "V35H").await;
    let (user_id, raw_session) = seed_member_session(&store, company_id, "member@v35h.test").await;

    let company_source = seed_source(&store, company_id, "company", "owner/act", None).await;
    let hidden_source = seed_source(&store, company_id, "projects", "owner/acthid", None).await;
    let visible_skill =
        seed_skill(&store, company_id, "act-visible", Some(company_source), &[]).await;
    let hidden_skill = seed_skill(&store, company_id, "act-hidden", Some(hidden_source), &[]).await;
    let absent_skill = Uuid::new_v4();
    let project_id = seed_project(&store, company_id, "Act Proj", false).await;

    for (entity_type, entity_id) in [
        ("company_skill", visible_skill.to_string()),
        ("company_skill", hidden_skill.to_string()),
        ("company_skill", absent_skill.to_string()),
        ("company_skill_source", company_source.to_string()),
        ("company_skill_source", hidden_source.to_string()),
        ("project", project_id.to_string()),
        ("issue", "issue-1".to_owned()),
    ] {
        store
            .log_activity(
                company_id,
                "user",
                &user_id.to_string(),
                "test.action",
                entity_type,
                &entity_id,
                None,
                None,
                &json!({}),
            )
            .await
            .expect("log activity");
    }

    let uri = format!("/api/companies/{company_id}/activity");
    let (status, body) = send(
        issues,
        session_request(Method::GET, &uri, &raw_session, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pairs: HashSet<(String, String)> = body
        .as_array()
        .expect("activity array")
        .iter()
        .filter_map(|row| {
            Some((
                row["entityType"].as_str()?.to_owned(),
                row["entityId"].as_str()?.to_owned(),
            ))
        })
        .collect();
    assert_eq!(
        pairs,
        HashSet::from([
            ("company_skill".to_owned(), visible_skill.to_string()),
            (
                "company_skill_source".to_owned(),
                company_source.to_string()
            ),
            ("project".to_owned(), project_id.to_string()),
            ("issue".to_owned(), "issue-1".to_owned()),
        ]),
        "{body}"
    );
}
