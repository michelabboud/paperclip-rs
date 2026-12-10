//! Phase 15 W1 skills DELETE matrix (contract
//! `docs/plans/2026-12-09-phase15-contract.md` section 5.1
//! pin 5): board-gated guarded DELETE — protected 422 (exact
//! upstream wording, absent/malformed/pinning variants block,
//! terminal+finished proceeds), in-use 422 naming sorted
//! agents then detach → 200, clean delete returning the
//! pre-delete row by equality with cascades + fork-child
//! nulling + second DELETE 404, folder-file DELETE / SKILL.md
//! 422 unchanged, gates (agent 403, cross-company 404, anon
//! local-board precedent), and the TOCTOU proxy (blocker
//! seeded after precheck-style reads still blocks in-tx).
//!
//! Oneshot + in-memory SQLite only; no ports, no network.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::auth::hash_agent_key;
use paperclip_server::config::Config;
use paperclip_server::routes_skills::routes as skills_routes;
use serde_json::{Value, json};
use sqlx::Row as _;
use tower::ServiceExt;
use uuid::Uuid;

const STAMP: &str = "2026-06-01T12:00:00.000Z";

async fn setup() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    (skills_routes().with_state(state), store)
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

fn skill_uri(company_id: Uuid, skill_id: Uuid) -> String {
    format!("/api/companies/{company_id}/skills/{skill_id}")
}

async fn seed_agent(
    store: &paperclip_db::Store,
    company_id: Uuid,
    name: &str,
    raw_key: &str,
    adapter_config: Value,
) -> Uuid {
    let agent = store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &adapter_config,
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

async fn make_skill(
    store: &paperclip_db::Store,
    company_id: Uuid,
    key: &str,
    slug: &str,
    name: &str,
) -> Uuid {
    let row = store
        .create_company_skill_managed(
            company_id,
            &json!({ "key": key, "slug": slug, "name": name, "markdown": "# Skill" }),
        )
        .await
        .expect("managed skill");
    Uuid::parse_str(row["id"].as_str().expect("id")).expect("uuid")
}

async fn seed_run(
    store: &paperclip_db::Store,
    company_id: Uuid,
    agent_id: Uuid,
    status: &str,
    finished_at: Option<&str>,
    snapshot: Option<Value>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, \
         status, finished_at, context_snapshot, created_at, updated_at) \
         VALUES (?, ?, ?, 'company', ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(status)
    .bind(finished_at)
    .bind(snapshot.map(|value| value.to_string()))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

async fn assert_skill_intact(store: &paperclip_db::Store, company_id: Uuid, skill_id: Uuid) {
    store
        .get_company_skill(company_id, skill_id)
        .await
        .expect("skill row intact");
}

fn protected_body(name: &str) -> Value {
    json!({
        "error": format!(
            "Cannot delete skill \"{name}\" while an active or recovering run may still need it."
        )
    })
}

#[tokio::test]
async fn protected_variants_block_then_terminal_proceeds() {
    let (router, store) = setup().await;

    // Absent pins on an active run block; flipping the same
    // run terminal+finished lets the same delete proceed.
    let company = store
        .create_company("Acme A", "PAA")
        .await
        .expect("company");
    let agent = seed_agent(&store, company.id, "Runner", "runner-key", json!({})).await;
    let skill_id = make_skill(&store, company.id, "company/pa", "pa-skill", "Skill A").await;
    let run_id = seed_run(&store, company.id, agent, "running", None, None).await;
    let uri = skill_uri(company.id, skill_id);
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, protected_body("Skill A"), "{body}");
    assert_skill_intact(&store, company.id, skill_id).await;
    sqlx::query("UPDATE heartbeat_runs SET status = 'succeeded', finished_at = ? WHERE id = ?")
        .bind(STAMP)
        .bind(run_id.to_string())
        .execute(store.pool())
        .await
        .expect("finish run");
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], json!(skill_id.to_string()), "{body}");

    // Malformed pins block: non-string value, then non-UUID.
    for (prefix, snapshot) in [
        ("PAB", json!({ "skillVersions": { "k": 7 } })),
        ("PAC", json!({ "skillVersions": { "k": "not-a-uuid" } })),
    ] {
        let company = store
            .create_company(&format!("Acme {prefix}"), prefix)
            .await
            .expect("company");
        let agent = seed_agent(
            &store,
            company.id,
            "Runner",
            &format!("{prefix}-key"),
            json!({}),
        )
        .await;
        let name = format!("Skill {prefix}");
        let skill_id = make_skill(
            &store,
            company.id,
            &format!("company/{prefix}"),
            &format!("{prefix}-skill"),
            &name,
        )
        .await;
        seed_run(&store, company.id, agent, "running", None, Some(snapshot)).await;
        let (status, body) = send(
            router.clone(),
            request(
                Method::DELETE,
                &skill_uri(company.id, skill_id),
                None,
                json!(null),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body, protected_body(&name), "{body}");
        assert_skill_intact(&store, company.id, skill_id).await;
    }

    // A pin naming the skill's own version blocks.
    let company = store
        .create_company("Acme PAD", "PAD")
        .await
        .expect("company");
    let agent = seed_agent(&store, company.id, "Runner", "pad-key", json!({})).await;
    let skill_id = make_skill(&store, company.id, "company/pad", "pad-skill", "Skill D").await;
    let versions = store
        .list_skill_versions(company.id, skill_id)
        .await
        .expect("versions");
    let own_version = versions[0]["id"].as_str().expect("version id").to_owned();
    seed_run(
        &store,
        company.id,
        agent,
        "running",
        None,
        Some(json!({ "skillVersions": { "k": own_version } })),
    )
    .await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &skill_uri(company.id, skill_id),
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, protected_body("Skill D"), "{body}");
    assert_skill_intact(&store, company.id, skill_id).await;
}

#[tokio::test]
async fn in_use_422_names_sorted_agents_then_detach_proceeds() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PBU").await.expect("company");
    let skill_id = make_skill(
        &store,
        company.id,
        "company/pbu-used",
        "pbu-used",
        "Used Skill",
    )
    .await;
    // Reverse name order on purpose: Zeta by exact key, Alpha
    // by slug; the bystander references a different skill.
    let zeta = seed_agent(
        &store,
        company.id,
        "Zeta Agent",
        "zeta-key",
        json!({ "paperclipSkillSync": { "desiredSkills": ["company/pbu-used"] } }),
    )
    .await;
    let alpha = seed_agent(
        &store,
        company.id,
        "Alpha Agent",
        "alpha-key",
        json!({ "paperclipSkillSync": { "desiredSkills": ["pbu-used"] } }),
    )
    .await;
    let _bystander = seed_agent(
        &store,
        company.id,
        "Bystander Agent",
        "bystander-key",
        json!({ "paperclipSkillSync": { "desiredSkills": ["company/pbu-other"] } }),
    )
    .await;
    let uri = skill_uri(company.id, skill_id);
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({
            "error": "Cannot delete skill \"Used Skill\" while it is still used by Alpha Agent, Zeta Agent. Detach it from those agents first."
        }),
        "{body}"
    );
    assert_skill_intact(&store, company.id, skill_id).await;

    for agent_id in [zeta, alpha] {
        sqlx::query("UPDATE agents SET adapter_config = '{}' WHERE id = ?")
            .bind(agent_id.to_string())
            .execute(store.pool())
            .await
            .expect("detach agent");
    }
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], json!(skill_id.to_string()), "{body}");
}

async fn skill_children_count(
    store: &paperclip_db::Store,
    company_id: Uuid,
    skill_id: Uuid,
) -> (i64, i64, i64, i64) {
    let versions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM company_skill_versions \
         WHERE company_id = ? AND company_skill_id = ?",
    )
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("versions count");
    let stars: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM company_skill_stars \
         WHERE company_id = ? AND company_skill_id = ?",
    )
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("stars count");
    let comments: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM company_skill_comments \
         WHERE company_id = ? AND company_skill_id = ?",
    )
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("comments count");
    let links: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM responsibility_links \
         WHERE company_id = ? AND skill_id = ?",
    )
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("links count");
    (versions, stars, comments, links)
}

#[tokio::test]
async fn clean_delete_returns_predelete_row_and_cascades() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PBC").await.expect("company");
    let skill_id = make_skill(
        &store,
        company.id,
        "company/pbc-parent",
        "pbc-parent",
        "Parent Skill",
    )
    .await;
    sqlx::query(
        "INSERT INTO company_skill_stars (id, company_id, company_skill_id, user_id, created_at) \
         VALUES (?, ?, ?, 'user-1', ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company.id.to_string())
    .bind(skill_id.to_string())
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed star");
    sqlx::query(
        "INSERT INTO company_skill_comments (id, company_id, company_skill_id, author_user_id, body, created_at, updated_at) \
         VALUES (?, ?, ?, 'user-1', 'Nice', ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company.id.to_string())
    .bind(skill_id.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed comment");
    let responsibility_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO responsibilities (id, company_id, owner_user_id, title, created_at, updated_at) \
         VALUES (?, ?, 'user-1', 'Skill owner', ?, ?)",
    )
    .bind(responsibility_id.to_string())
    .bind(company.id.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed responsibility");
    sqlx::query(
        "INSERT INTO responsibility_links (id, company_id, responsibility_id, skill_id, created_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company.id.to_string())
    .bind(responsibility_id.to_string())
    .bind(skill_id.to_string())
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed link");
    let child = store
        .fork_skill_db_only(company.id, skill_id, "Child Skill", "pbc-child")
        .await
        .expect("fork child");
    let child_id = Uuid::parse_str(child["id"].as_str().expect("id")).expect("uuid");
    assert_eq!(
        skill_children_count(&store, company.id, skill_id).await,
        (1, 1, 1, 1)
    );

    let before = store
        .get_company_skill(company.id, skill_id)
        .await
        .expect("pre-delete row");
    let uri = skill_uri(company.id, skill_id);
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, before, "{body}");

    let gone = store
        .get_company_skill(company.id, skill_id)
        .await
        .expect_err("deleted skill gone");
    assert!(
        matches!(gone, paperclip_db::StoreError::NotFound(_)),
        "{gone:?}"
    );
    assert_eq!(
        skill_children_count(&store, company.id, skill_id).await,
        (0, 0, 0, 0)
    );
    let surviving_child = store
        .get_company_skill(company.id, child_id)
        .await
        .expect("child survives");
    assert_eq!(surviving_child["forkedFromSkillId"], json!(null));

    // Activity: company.skill_deleted {slug, name} logged.
    let activity = sqlx::query(
        "SELECT action, details FROM activity_log \
         WHERE company_id = ? AND action = 'company.skill_deleted'",
    )
    .bind(company.id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("activity rows");
    assert_eq!(activity.len(), 1);
    let details: Value = serde_json::from_str(
        &activity[0]
            .try_get::<String, _>("details")
            .expect("details"),
    )
    .expect("details json");
    assert_eq!(
        details,
        json!({ "slug": "pbc-parent", "name": "Parent Skill" }),
        "{details}"
    );

    // Second DELETE: 404 "Skill not found".
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "Skill not found" }), "{body}");
}

#[tokio::test]
async fn folder_file_delete_and_skill_md_422_unchanged() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PBF").await.expect("company");
    let skill_id = make_skill(&store, company.id, "company/pbf", "pbf-skill", "Skill F").await;
    let files_uri = format!("{}/files", skill_uri(company.id, skill_id));

    // Add a reference file, then folder-delete the subtree.
    let (status, detail) = send(
        router.clone(),
        request(
            Method::PATCH,
            &files_uri,
            None,
            json!({ "path": "references/guide.md", "content": "# Guide\nSteps." }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let (status, deleted) = send(
        router.clone(),
        request(
            Method::DELETE,
            &files_uri,
            None,
            json!({ "path": "references", "target": "folder" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deletedPaths"], json!(["references/guide.md"]));

    // SKILL.md file delete stays 422; sibling SKILL.md intact.
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &files_uri,
            None,
            json!({ "path": "SKILL.md", "target": "file" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, detail) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("{files_uri}?path=SKILL.md"),
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["path"], json!("SKILL.md"), "{detail}");
    assert_skill_intact(&store, company.id, skill_id).await;
}

#[tokio::test]
async fn delete_gates_agent_403_cross_company_404_anon_board() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PBG").await.expect("company");
    let other = store.create_company("Other", "PBH").await.expect("company");
    let skill_id = make_skill(&store, company.id, "company/pbg", "pbg-skill", "Skill G").await;
    seed_agent(&store, company.id, "Worker", "agent-key", json!({})).await;

    // Same-company agent: 403 board-only gate, row intact.
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &skill_uri(company.id, skill_id),
            Some("agent-key"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, json!({ "error": "board access required" }), "{body}");
    assert_skill_intact(&store, company.id, skill_id).await;

    // Cross-company URI: 404, row intact in its own company.
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &skill_uri(other.id, skill_id),
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "Skill not found" }), "{body}");
    assert_skill_intact(&store, company.id, skill_id).await;

    // Anon (no bearer) follows the local-trusted board
    // precedent of `require_company_board`: clean delete 200.
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &skill_uri(company.id, skill_id),
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], json!(skill_id.to_string()), "{body}");
}

#[tokio::test]
async fn toctou_proxy_blockers_seeded_after_precheck_reads_block() {
    let (router, store) = setup().await;

    // Protected half: precheck-style reads see no pins, then
    // an active run is seeded; the guarded delete still
    // answers protected (in-tx recheck is authoritative).
    let company = store
        .create_company("Acme T", "PBT")
        .await
        .expect("company");
    let agent = seed_agent(&store, company.id, "Runner", "t-key", json!({})).await;
    let skill_id = make_skill(&store, company.id, "company/pbt", "pbt-skill", "Skill T").await;
    assert_eq!(
        store
            .heartbeat_skill_protected_pins(company.id)
            .await
            .expect("precheck pins"),
        Some(vec![])
    );
    seed_run(&store, company.id, agent, "running", None, None).await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &skill_uri(company.id, skill_id),
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, protected_body("Skill T"), "{body}");
    assert_skill_intact(&store, company.id, skill_id).await;

    // Usage half: precheck-style reads see no agents, then a
    // using agent attaches; the guarded delete still answers
    // in-use naming that agent.
    let company = store
        .create_company("Acme U", "PBU2")
        .await
        .expect("company");
    let skill_id = make_skill(&store, company.id, "company/pbu2", "pbu2-skill", "Skill U").await;
    assert_eq!(
        store
            .list_agents(company.id)
            .await
            .expect("precheck agents")
            .len(),
        0
    );
    seed_agent(
        &store,
        company.id,
        "Late Attacher",
        "late-key",
        json!({ "paperclipSkillSync": { "desiredSkills": ["company/pbu2"] } }),
    )
    .await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &skill_uri(company.id, skill_id),
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({
            "error": "Cannot delete skill \"Skill U\" while it is still used by Late Attacher. Detach it from those agents first."
        }),
        "{body}"
    );
    assert_skill_intact(&store, company.id, skill_id).await;
}
