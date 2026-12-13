//! Phase 24 S1 import route tests (contract
//! `docs/plans/2026-12-09-phase24-contract.md` §5/§12-S):
//! local file + dir arms over absolute temp fixtures the test
//! creates, missing-path / no-SKILL.md / slug-filter 422s
//! verbatim, legacy remote arms (skills.sh, 3-seg, non-github
//! https, single-file `.md`) loud 422 deferred, non-https
//! scheme 422, body validation, and the board-only +
//! cross-company gates. Phase 39 IU adds the managed
//! GitHub arm tests at the tail (fake readers only).
//!
//! Phase 25 G1 boundary gate (contract §4.1/§12 E25-6/E25-7):
//! realpath availability 422, `__packages__` cache exclusion
//! 422, approved-roots 403 — all bespoke bodies verbatim.
//! Happy-path fixtures sit under seeded approved roots
//! (managed skills root / workspace cwd / managed folder
//! under an injected `PAPERCLIP_HOME`); the one authorized
//! flip is the missing-path body (availability, E25-1).
//!
//! Oneshot + in-memory SQLite only; no ports, no network.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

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
use tower::ServiceExt;
use uuid::Uuid;

const DEFERRED: &str = "Remote skill import is deferred pending the owner SSRF decision";

async fn setup() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    (skills_routes().with_state(state), store)
}

/// Phase-25 setup: `PAPERCLIP_HOME` injected via the Config
/// getter (E25-7) so gate roots derive under a home the test
/// created. Root dirs must actually exist — nonexistent roots
/// are dropped/no-op'd by the gate.
async fn setup_with_home(home: &Path) -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let home_text = home.to_string_lossy().into_owned();
    let config =
        Config::from_getter(move |key| (key == "PAPERCLIP_HOME").then(|| home_text.clone()))
            .expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    (skills_routes().with_state(state), store)
}

/// Seed a project (returned id) plus one primary workspace row
/// with the given cwd/repo_url (either may be NULL). There is
/// no public workspace-insert op, so the row lands via the
/// store pool, as in the db store tests.
async fn seed_project_workspace(
    store: &paperclip_db::Store,
    company_id: Uuid,
    cwd: Option<&str>,
    repo_url: Option<&str>,
) -> Uuid {
    let project = store
        .create_project(company_id, None, "Approved project", None)
        .await
        .expect("project");
    let stamp = "2026-01-01T00:00:00.000Z";
    sqlx::query(
        "INSERT INTO project_workspaces (id, company_id, project_id, name, \
         source_type, cwd, repo_url, is_primary, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'local_path', ?, ?, 1, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(project.id.to_string())
    .bind("Primary")
    .bind(cwd)
    .bind(repo_url)
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await
    .expect("workspace row");
    project.id
}

/// Approve the shared temp base as a workspace cwd so the
/// pre-gate happy-path fixtures (temp roots by construction)
/// pass the boundary gate unchanged.
async fn seed_temp_approved_workspace(store: &paperclip_db::Store, company_id: Uuid) {
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    seed_project_workspace(store, company_id, Some(&cwd), None).await;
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

fn import_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/skills/import")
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

/// Absolute temp root the test creates (and removes on drop of
/// the returned path's parent bookkeeping — tests remove
/// explicitly via `cleanup`).
fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("pl-p24-import-{tag}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&root).expect("temp root");
    root
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("fixture dir");
    }
    std::fs::write(path, content).expect("fixture file");
}

fn cleanup(root: &Path) {
    let _ = std::fs::remove_dir_all(root);
}

async fn import(
    router: Router,
    company_id: Uuid,
    bearer: Option<&str>,
    source: Value,
) -> (StatusCode, Value) {
    send(
        router,
        request(
            Method::POST,
            &import_uri(company_id),
            bearer,
            json!({ "source": source }),
        ),
    )
    .await
}

#[tokio::test]
async fn file_arm_happy_path_and_reimport_upserts() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PIF").await.expect("company");
    seed_temp_approved_workspace(&store, company.id).await;
    let root = temp_root("file");
    let skill_dir = root.join("gamma-dir");
    let file = skill_dir.join("NOTES.md");
    write_file(
        &file,
        "---\nslug: gamma-skill\nname: Gamma Skill\ndescription: The gamma skill\nmetadata:\n  owner: acme\n---\n# Gamma\n",
    );

    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(file.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["warnings"], json!([]), "{body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 1, "{body}");
    let row = &imported[0];
    // No slug/key frontmatter: slug from name, key fallback
    // local/<hash10>/<slug> over the absolute sourceDir.
    assert_eq!(row["slug"], json!("gamma-skill"), "{body}");
    assert_eq!(row["name"], json!("Gamma Skill"), "{body}");
    assert_eq!(row["description"], json!("The gamma skill"), "{body}");
    assert_eq!(row["sourceType"], json!("local_path"), "{body}");
    assert_eq!(
        row["sourceLocator"],
        json!(skill_dir.to_string_lossy()),
        "{body}"
    );
    let key = row["key"].as_str().expect("key");
    assert!(key.starts_with("local/"), "fallback key: {key}");
    assert!(key.ends_with("/gamma-skill"), "fallback key: {key}");
    assert_eq!(row["metadata"]["skillKey"], json!(key), "{body}");
    assert_eq!(row["metadata"]["owner"], json!("acme"), "{body}");
    assert_eq!(row["metadata"]["sourceKind"], json!("local_path"), "{body}");
    let first_id = row["id"].clone();
    let first_created = row["createdAt"].clone();

    // Re-import after editing: same key/id, updated content.
    write_file(
        &file,
        "---\nslug: gamma-skill\nname: Gamma Renamed\ndescription: The gamma skill\n---\n# Gamma v2\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(file.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let row = &body["imported"][0];
    assert_eq!(row["id"], first_id, "upsert preserves id: {body}");
    assert_eq!(row["createdAt"], first_created, "{body}");
    assert_eq!(row["name"], json!("Gamma Renamed"), "{body}");
    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        1,
        "one row after re-import"
    );
    cleanup(&root);
}

/// Phase 28 P2 (E28-7): frontmatter
/// `metadata.accessSourceId` stamps the column on the local
/// import path (response + store read-back); a fixture
/// without it lands NULL.
#[tokio::test]
async fn p28_import_metadata_access_source_id_stamps_column() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "P28I").await.expect("company");
    seed_temp_approved_workspace(&store, company.id).await;
    let root = temp_root("p28-access-source");
    let access_source_id = Uuid::now_v7().to_string();
    let stamped_file = root.join("stamped/NOTES.md");
    write_file(
        &stamped_file,
        &format!(
            "---\nslug: stamped-skill\nname: Stamped Skill\nmetadata:\n  accessSourceId: {access_source_id}\n---\n# Stamped\n"
        ),
    );
    let plain_file = root.join("plain/NOTES.md");
    write_file(
        &plain_file,
        "---\nslug: plain-skill\nname: Plain Skill\n---\n# Plain\n",
    );

    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(stamped_file.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let row = &body["imported"][0];
    assert_eq!(row["accessSourceId"], json!(access_source_id), "{body}");
    let skill_id = Uuid::parse_str(row["id"].as_str().expect("skill id")).expect("uuid");
    let read_back = store
        .get_company_skill(company.id, skill_id)
        .await
        .expect("store read-back");
    assert_eq!(read_back["accessSourceId"], json!(access_source_id));

    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(plain_file.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["imported"][0]["accessSourceId"], json!(null), "{body}");
    cleanup(&root);
}

#[tokio::test]
async fn dir_arm_walk_filter_and_npx_unwrap() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PID").await.expect("company");
    seed_temp_approved_workspace(&store, company.id).await;
    let root = temp_root("dir");
    write_file(
        &root.join("alpha/SKILL.md"),
        "---\nslug: alpha\ndescription: Alpha skill\n---\n# Alpha\n",
    );
    write_file(
        &root.join("beta/skill.md"),
        "---\nname: Beta Skill\nkey: Explicit/Bee Key\n---\n# Beta\n",
    );
    // Skipped subtrees never contribute candidates.
    write_file(&root.join("node_modules/skip/SKILL.md"), "# Skip\n");
    write_file(&root.join(".git/hidden/SKILL.md"), "# Hidden\n");

    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(root.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 2, "walk skips .git/node_modules: {body}");
    let slugs: Vec<&str> = imported
        .iter()
        .filter_map(|row| row["slug"].as_str())
        .collect();
    assert!(slugs.contains(&"alpha"), "{body}");
    assert!(slugs.contains(&"beta-skill"), "{body}");
    let beta = imported
        .iter()
        .find(|row| row["slug"] == "beta-skill")
        .expect("beta row");
    assert_eq!(beta["key"], json!("explicit/bee-key"), "{body}");
    assert_eq!(
        beta["metadata"]["skillKey"],
        json!("explicit/bee-key"),
        "{body}"
    );
    assert_eq!(
        beta["sourceLocator"],
        json!(root.join("beta").to_string_lossy()),
        "{body}"
    );

    // npx unwrap + --skill filter keeps only the match.
    let npx_source = format!("npx skills add {} --skill alpha", root.display());
    let (status, body) = import(router.clone(), company.id, None, json!(npx_source)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 1, "{body}");
    assert_eq!(imported[0]["slug"], json!("alpha"), "{body}");

    // Filter miss: verbatim pair, first string.
    let npx_miss = format!("npx skills add {} --skill=nope", root.display());
    let (status, body) = import(router.clone(), company.id, None, json!(npx_miss)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({ "error": "Skill nope was not found in the provided source." }),
        "{body}"
    );
    cleanup(&root);
}

#[tokio::test]
async fn missing_path_and_no_skill_md_are_verbatim_422() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PIM").await.expect("company");
    seed_temp_approved_workspace(&store, company.id).await;
    let root = temp_root("miss");
    let missing = root
        .join("does-not-exist")
        .join("deep")
        .to_string_lossy()
        .into_owned();
    let (status, body) = import(router.clone(), company.id, None, json!(missing.clone())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Phase-25 flip (contract E25-1, authorized §12): the gate
    // realpath-miss pre-empts the lexical echo on the import
    // path. The no-SKILL.md half below is unchanged.
    assert_eq!(
        body,
        json!({
            "error": "Local skill source is not available",
            "code": "skill_source_validation_failed",
            "details": { "code": "skill_source_validation_failed" },
        }),
        "{body}"
    );

    write_file(&root.join("plain/README.md"), "# Plain\n");
    let plain = root.join("plain").to_string_lossy().into_owned();
    let (status, body) = import(router.clone(), company.id, None, json!(plain)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({ "error": "No SKILL.md files were found in the provided path." }),
        "{body}"
    );
    cleanup(&root);
}

/// Phase 39 IU split (E39-15): managed GitHub forms now
/// proceed to scan+publish (see the `managed_*` tests
/// below); LEGACY remote forms keep the loud deferred 422
/// verbatim and persist nothing.
#[tokio::test]
async fn remote_arms_are_loud_deferred_and_scheme_gate_fires() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PIR").await.expect("company");
    for source in [
        "org/repo/alpha",
        "https://skills.sh/org/repo/alpha",
        "https://www.skills.sh/org/repo",
        "https://example.com/org/repo",
        "https://github.com/org/repo/blob/main/skills/alpha/SKILL.md",
    ] {
        let (status, body) = import(router.clone(), company.id, None, json!(source)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{source}: {body}");
        assert_eq!(body, json!({ "error": DEFERRED }), "{source}: {body}");
    }
    for source in ["http://github.com/org/repo", "git://github.com/org/repo"] {
        let (status, body) = import(router.clone(), company.id, None, json!(source)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{source}: {body}");
        assert_eq!(
            body,
            json!({ "error": "Remote skill sources must use HTTPS" }),
            "{source}: {body}"
        );
    }
    // Credentials/query/fragment on an https URL ⇒ the
    // pinned 422 validation (E39-15 normalization).
    for source in [
        "https://github.com/org/repo?tab=readme",
        "https://user:pw@github.com/org/repo",
        "https://github.com/org/repo#files",
    ] {
        let (status, body) = import(router.clone(), company.id, None, json!(source)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{source}: {body}");
        assert_eq!(
            body,
            json!({
                "error": "Remote skill source URLs cannot include credentials, query parameters, or fragments."
            }),
            "{source}: {body}"
        );
    }
    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        0,
        "legacy remote arms never persist rows"
    );
}

#[tokio::test]
async fn body_validation_and_gates() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PIG").await.expect("company");
    let other = store.create_company("Other", "PIH").await.expect("company");
    seed_agent(&store, company.id, "agent-key").await;

    // Missing / non-string / empty source ⇒ 422 house validation.
    for body in [json!({}), json!({ "source": 42 }), json!({ "source": "" })] {
        let (status, resp) = send(
            router.clone(),
            request(Method::POST, &import_uri(company.id), None, body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {resp}");
    }
    // Whitespace-only source passes min-length then trims empty.
    let (status, body) = import(router.clone(), company.id, None, json!("   ")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({ "error": "Skill source is required." }),
        "{body}"
    );

    // Same-company agent: board-only gate 403.
    let (status, body) = import(
        router.clone(),
        company.id,
        Some("agent-key"),
        json!("/tmp/nowhere-at-all"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, json!({ "error": "board access required" }), "{body}");

    // Agent scoped to company A hitting company B URI: scoped 404.
    let (status, body) = import(
        router.clone(),
        other.id,
        Some("agent-key"),
        json!("/tmp/nowhere-at-all"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        body,
        json!({ "error": format!("company {} not found", other.id) }),
        "{body}"
    );
}

#[tokio::test]
async fn dot_segments_are_normalized_and_reimport_upserts() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PIN").await.expect("company");
    seed_temp_approved_workspace(&store, company.id).await;
    let root = temp_root("dots");
    let skill_dir = root.join("gamma-dir");
    let file = skill_dir.join("NOTES.md");
    write_file(
        &file,
        "---\nslug: gamma-skill\nname: Gamma Skill\n---\n# Gamma\n",
    );
    // Lexically messy spelling of the same file (`sub` need not
    // exist: normalization is lexical, like Node `path.resolve`).
    let messy = format!("{}/./sub/../NOTES.md", skill_dir.display());
    let (status, body) = import(router.clone(), company.id, None, json!(messy)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let row = &body["imported"][0];
    assert_eq!(
        row["sourceLocator"],
        json!(skill_dir.to_string_lossy()),
        "locator normalized: {body}"
    );
    let first_id = row["id"].clone();
    let first_key = row["key"].clone();

    // Re-import via the clean path upserts the same row (same
    // fallback hash key), instead of creating a duplicate.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(file.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["imported"][0]["id"], first_id, "{body}");
    assert_eq!(body["imported"][0]["key"], first_key, "{body}");
    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        1,
        "one row after messy + clean re-import"
    );
    cleanup(&root);
}

#[tokio::test]
async fn reserved_paperclip_key_import_rejected() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PIR2").await.expect("company");
    seed_temp_approved_workspace(&store, company.id).await;
    let root = temp_root("reserved");
    for (tag, raw_key, normalized_key) in [
        (
            "plain",
            "paperclipai/paperclip/evil",
            "paperclipai/paperclip/evil",
        ),
        (
            "case",
            "PaperclipAI/Paperclip/Evil",
            "paperclipai/paperclip/evil",
        ),
    ] {
        let dir = root.join(tag);
        let file = dir.join("SKILL.md");
        write_file(
            &file,
            &format!("---\nslug: evil-{tag}\nkey: {raw_key}\n---\n# Evil\n"),
        );
        let (status, body) = import(
            router.clone(),
            company.id,
            None,
            json!(file.to_string_lossy()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{tag}: {body}");
        assert_eq!(
            body,
            json!({
                "error": format!(
                    "Reserved Paperclip skill key \"{normalized_key}\" cannot be imported from unbundled sources."
                )
            }),
            "{tag}: {body}"
        );
    }
    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        0,
        "reserved-key imports persist nothing"
    );
    cleanup(&root);
}

#[tokio::test]
async fn import_then_fork_summaries_copy_source_fields() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PIF2").await.expect("company");
    seed_temp_approved_workspace(&store, company.id).await;
    let root = temp_root("forksrc");
    let skill_dir = root.join("gamma-dir");
    let file = skill_dir.join("NOTES.md");
    write_file(
        &file,
        "---\nslug: gamma-skill\nname: Gamma Skill\n---\n# Gamma\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(file.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let skill_id = body["imported"][0]["id"]
        .as_str()
        .expect("skill id")
        .to_owned();
    let base = format!("/api/companies/{}/skills/{skill_id}", company.id);
    let locator = json!(skill_dir.to_string_lossy());

    // Fork-precheck `original` copies the row's real source fields.
    let (status, pre) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("{base}/fork-precheck"),
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{pre}");
    assert_eq!(pre["original"]["sourceType"], json!("local_path"), "{pre}");
    assert_eq!(pre["original"]["sourceLocator"], locator, "{pre}");

    // Fork response `original` likewise.
    let (status, forked) = send(
        router.clone(),
        request(Method::POST, &format!("{base}/fork"), None, json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{forked}");
    assert_eq!(
        forked["original"]["sourceType"],
        json!("local_path"),
        "{forked}"
    );
    assert_eq!(forked["original"]["sourceLocator"], locator, "{forked}");

    // Existing-fork summaries copy the fork row (DB-only forks
    // carry no source columns, so null — not the source's values).
    let (status, pre) = send(
        router.clone(),
        request(
            Method::GET,
            &format!("{base}/fork-precheck"),
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{pre}");
    let forks = pre["existingForks"].as_array().expect("existing forks");
    assert_eq!(forks.len(), 1, "{pre}");
    assert_eq!(forks[0]["sourceType"], Value::Null, "{pre}");
    assert_eq!(forks[0]["sourceLocator"], Value::Null, "{pre}");
    cleanup(&root);
}

// -- Phase 25 G1 boundary gate (contract §5/§12 E25-6/E25-7) --

fn boundary_denied_body() -> Value {
    json!({
        "error": "Local skill source is outside approved company workspace roots",
        "code": "skill_workspace_boundary_denied",
        "remediation": "Import from a configured Paperclip workspace or the company managed-skill directory.",
        "details": {
            "code": "skill_workspace_boundary_denied",
            "remediation": "Import from a configured Paperclip workspace or the company managed-skill directory.",
        },
    })
}

fn package_cache_denied_body() -> Value {
    json!({
        "error": "Skill package caches cannot be imported as local sources. Fork the installed skill to retain its access restrictions.",
        "code": "skill_package_cache_import_denied",
        "details": { "code": "skill_package_cache_import_denied" },
    })
}

#[tokio::test]
async fn managed_skills_root_allowed_and_package_cache_denied() {
    let home = temp_root("p25-home");
    let (router, store) = setup_with_home(&home).await;
    let company = store.create_company("Acme", "P25M").await.expect("company");
    let managed_root = home
        .join("instances/default/skills")
        .join(company.id.to_string());
    let skill_dir = managed_root.join("managed-skill");
    write_file(
        &skill_dir.join("SKILL.md"),
        "---\nslug: managed-skill\ndescription: Managed skill\n---\n# Managed\n",
    );

    // Under the company managed skills root: allowed.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(skill_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["imported"][0]["slug"],
        json!("managed-skill"),
        "{body}"
    );

    // Inside the `__packages__` cache: 422 cache body verbatim.
    let cache_skill = managed_root.join("__packages__/pkg");
    write_file(
        &cache_skill.join("SKILL.md"),
        "---\nslug: cached-skill\ndescription: Cached skill\n---\n# Cached\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(cache_skill.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, package_cache_denied_body(), "{body}");

    // Ancestor of the cache (the managed root itself): denied too.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(managed_root.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, package_cache_denied_body(), "{body}");

    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        1,
        "denied imports persist nothing"
    );
    cleanup(&home);
}

#[tokio::test]
async fn workspace_cwd_allowed_outside_and_symlink_escape_denied() {
    let home = temp_root("p25-home-ws");
    let (router, store) = setup_with_home(&home).await;
    let company = store.create_company("Acme", "P25W").await.expect("company");
    let workspace = temp_root("p25-workspace");
    let skill_dir = workspace.join("allowed");
    write_file(
        &skill_dir.join("SKILL.md"),
        "---\nslug: allowed-skill\ndescription: Allowed skill\n---\n# Allowed\n",
    );
    seed_project_workspace(&store, company.id, Some(&workspace.to_string_lossy()), None).await;

    // Under a registered project workspace cwd: allowed.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(skill_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["imported"][0]["slug"],
        json!("allowed-skill"),
        "{body}"
    );

    // Outside every approved root: 403 boundary body verbatim.
    let outside = temp_root("p25-outside");
    write_file(
        &outside.join("SKILL.md"),
        "---\nslug: outside-skill\ndescription: Outside skill\n---\n# Outside\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(outside.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, boundary_denied_body(), "{body}");

    // Symlink inside the root pointing outside: realpath
    // resolution applies, so still 403.
    #[cfg(unix)]
    {
        let link = workspace.join("escaped-link");
        std::os::unix::fs::symlink(&outside, &link).expect("symlink");
        let (status, body) = import(
            router.clone(),
            company.id,
            None,
            json!(link.to_string_lossy()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body, boundary_denied_body(), "{body}");
    }

    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        1,
        "denied imports persist nothing"
    );
    cleanup(&workspace);
    cleanup(&outside);
    cleanup(&home);
}

#[tokio::test]
async fn managed_project_folder_allowed_and_prefix_sibling_denied() {
    let home = temp_root("p25-home-mf");
    let (router, store) = setup_with_home(&home).await;
    let company = store.create_company("Acme", "P25F").await.expect("company");
    // Zero-workspace project: only the server-derived managed
    // folder (`_default` repo segment) is an approved root.
    let project = store
        .create_project(company.id, None, "Managed project", None)
        .await
        .expect("project");
    let managed_folder = home
        .join("instances/default/projects")
        .join(company.id.to_string())
        .join(project.id.to_string())
        .join("_default");
    let skill_dir = managed_folder.join("managed-allowed");
    write_file(
        &skill_dir.join("SKILL.md"),
        "---\nslug: managed-allowed\ndescription: Managed allowed\n---\n# Allowed\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(skill_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["imported"][0]["slug"],
        json!("managed-allowed"),
        "{body}"
    );

    // Prefix-adjacent sibling is NOT under the managed folder.
    let sibling = PathBuf::from(format!("{}-evil", managed_folder.display()));
    write_file(
        &sibling.join("SKILL.md"),
        "---\nslug: managed-evil\ndescription: Managed evil\n---\n# Evil\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(sibling.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, boundary_denied_body(), "{body}");
    cleanup(&home);
}

#[tokio::test]
async fn managed_folder_derives_repo_name_from_primary_workspace() {
    let home = temp_root("p25-home-repo");
    let (router, store) = setup_with_home(&home).await;
    let company = store.create_company("Acme", "P25R").await.expect("company");
    // Primary workspace carries only a repo_url (no cwd): the
    // managed folder segment derives from the repo name
    // (`repo.git` -> `repo`).
    let project_id = seed_project_workspace(
        &store,
        company.id,
        None,
        Some("https://github.com/org/repo.git"),
    )
    .await;
    let managed_folder = home
        .join("instances/default/projects")
        .join(company.id.to_string())
        .join(project_id.to_string())
        .join("repo");
    let skill_dir = managed_folder.join("repo-skill");
    write_file(
        &skill_dir.join("SKILL.md"),
        "---\nslug: repo-skill\ndescription: Repo skill\n---\n# Repo\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(skill_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["imported"][0]["slug"], json!("repo-skill"), "{body}");
    cleanup(&home);
}

// -- Phase 27 P1 provenance half (contract §12 E27-2/E27-4/E27-7) --

fn provenance_denied_body() -> Value {
    json!({
        "error": "Project-derived skill files cannot be imported as a company-wide local source. Fork the installed skill to retain project access.",
        "code": "skill_project_provenance_required",
        "details": { "code": "skill_project_provenance_required" },
    })
}

const PROVENANCE_STAMP: &str = "2026-12-09T00:00:00.000Z";

/// Seed one `company_skill_sources` row via the store pool
/// (no producer op ships, E27-3). `scope: None` omits the
/// column (DDL DEFAULT `'company'`).
async fn seed_skill_source(
    store: &paperclip_db::Store,
    company_id: Uuid,
    scope: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    match scope {
        Some(scope) => {
            sqlx::query(
                "INSERT INTO company_skill_sources (id, company_id, access_scope, created_at) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(scope)
            .bind(PROVENANCE_STAMP)
            .execute(store.pool())
            .await
            .expect("seed company skill source");
        }
        None => {
            sqlx::query(
                "INSERT INTO company_skill_sources (id, company_id, created_at) VALUES (?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(PROVENANCE_STAMP)
            .execute(store.pool())
            .await
            .expect("seed company skill source (default scope)");
        }
    }
    id
}

/// Seed a restricted company skill through the store op
/// (`insert_company_skill`), then stamp the 0050 provenance
/// fields via the pool (no writer op ships, E27-3).
/// `insert_company_skill` mirrors key into slug, so the
/// stamp also sets the slug the fixture needs.
async fn seed_restricted_skill(
    store: &paperclip_db::Store,
    company_id: Uuid,
    key: &str,
    slug: &str,
    access_source_id: Uuid,
    source_type: Option<&str>,
    source_locator: Option<&str>,
) -> Uuid {
    let skill_id = store
        .insert_company_skill(company_id, key, "Seeded restricted", "# Seeded")
        .await
        .expect("seed restricted skill");
    sqlx::query(
        "UPDATE company_skills \
         SET slug = ?, access_source_id = ?, source_type = ?, source_locator = ? WHERE id = ?",
    )
    .bind(slug)
    .bind(access_source_id.to_string())
    .bind(source_type)
    .bind(source_locator)
    .bind(skill_id.to_string())
    .execute(store.pool())
    .await
    .expect("stamp provenance on seeded skill");
    skill_id
}

#[tokio::test]
async fn provenance_locator_overlap_company_scope_is_422_verbatim() {
    let home = temp_root("p27-home-loc");
    let (router, store) = setup_with_home(&home).await;
    let company = store.create_company("Acme", "P27L").await.expect("company");
    let workspace = temp_root("p27-workspace-loc");
    seed_project_workspace(&store, company.id, Some(&workspace.to_string_lossy()), None).await;

    let skill_dir = workspace.join("protected-skill");
    write_file(
        &skill_dir.join("SKILL.md"),
        "---\nslug: protected-skill\ndescription: Protected skill\n---\n# Protected\n",
    );
    let source_id = seed_skill_source(&store, company.id, Some("company")).await;
    // Locator in SKILL.md-file form: the protected root is
    // its dirname (normalizeSourceLocatorDirectory).
    seed_restricted_skill(
        &store,
        company.id,
        "company/seeded/protected-skill",
        "protected-skill",
        source_id,
        Some("local_path"),
        Some(&skill_dir.join("SKILL.md").to_string_lossy()),
    )
    .await;

    // Import the protected dir itself: overlap, visible
    // (company-scope source) => 422 provenance verbatim.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(skill_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, provenance_denied_body(), "{body}");

    // Ancestor direction: importing the workspace root
    // (ancestor of the protected root) overlaps too.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(workspace.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, provenance_denied_body(), "{body}");

    // Only the seeded row exists: denied imports persist
    // nothing beyond it.
    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        1,
        "denied imports persist nothing"
    );
    cleanup(&workspace);
    cleanup(&home);
}

#[tokio::test]
async fn provenance_overlap_project_scope_and_orphan_are_404() {
    let home = temp_root("p27-home-404");
    let (router, store) = setup_with_home(&home).await;
    let company = store.create_company("Acme", "P27N").await.expect("company");
    let workspace = temp_root("p27-workspace-404");
    seed_project_workspace(&store, company.id, Some(&workspace.to_string_lossy()), None).await;

    // Project-scope source with NO binding row: invisible
    // under the board bound (Phase 35 E35-7) => 404, NOT
    // the 422 (E27-2: assertSkill throws first upstream).
    // The bound-readable flip is pinned by
    // `provenance_project_scope_bound_readable_is_422_...`.
    let project_dir = workspace.join("project-skill");
    write_file(
        &project_dir.join("SKILL.md"),
        "---\nslug: project-skill\ndescription: Project skill\n---\n# Project\n",
    );
    let project_source = seed_skill_source(&store, company.id, Some("projects")).await;
    seed_restricted_skill(
        &store,
        company.id,
        "company/seeded/project-skill",
        "project-skill",
        project_source,
        Some("local_path"),
        Some(&project_dir.to_string_lossy()),
    )
    .await;
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(project_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "Skill not found" }), "{body}");

    // Orphaned access_source_id (no source row): fail-closed
    // invisible => 404 as well.
    let orphan_dir = workspace.join("orphan-skill");
    write_file(
        &orphan_dir.join("SKILL.md"),
        "---\nslug: orphan-skill\ndescription: Orphan skill\n---\n# Orphan\n",
    );
    seed_restricted_skill(
        &store,
        company.id,
        "company/seeded/orphan-skill",
        "orphan-skill",
        Uuid::new_v4(),
        Some("catalog"),
        Some(&orphan_dir.to_string_lossy()),
    )
    .await;
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(orphan_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "Skill not found" }), "{body}");

    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        2,
        "denied imports persist nothing beyond the seeds"
    );
    cleanup(&workspace);
    cleanup(&home);
}

/// Phase 35 E35-7: a projects-scope overlap becomes
/// visible (422 provenance) exactly when the importing
/// board actor can read a bound project; deleting the
/// binding row flips the same import back to the 404
/// `Skill not found` mask (mutation pin).
#[tokio::test]
async fn provenance_project_scope_bound_readable_is_422_until_binding_deleted() {
    let home = temp_root("p35-home-bound");
    let (router, store) = setup_with_home(&home).await;
    let company = store.create_company("Acme", "P35B").await.expect("company");
    let workspace = temp_root("p35-workspace-bound");
    let project_id =
        seed_project_workspace(&store, company.id, Some(&workspace.to_string_lossy()), None).await;

    let skill_dir = workspace.join("bound-skill");
    write_file(
        &skill_dir.join("SKILL.md"),
        "---\nslug: bound-skill\ndescription: Bound skill\n---\n# Bound\n",
    );
    let project_source = seed_skill_source(&store, company.id, Some("projects")).await;
    seed_restricted_skill(
        &store,
        company.id,
        "company/seeded/bound-skill",
        "bound-skill",
        project_source,
        Some("local_path"),
        Some(&skill_dir.to_string_lossy()),
    )
    .await;
    let binding_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_skill_sources (id, company_id, project_id, \
         source_id, repository_url, tracking_ref, active, status, created_at) \
         VALUES (?, ?, ?, ?, 'https://github.com/owner/repo', 'main', 1, 'ready', ?)",
    )
    .bind(binding_id.to_string())
    .bind(company.id.to_string())
    .bind(project_id.to_string())
    .bind(project_source.to_string())
    .bind(PROVENANCE_STAMP)
    .execute(store.pool())
    .await
    .expect("seed binding");

    // Bound + readable (open project, local board):
    // visible ⇒ 422 provenance verbatim.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(skill_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, provenance_denied_body(), "{body}");

    // Mutation: delete the binding row ⇒ invisible ⇒ 404.
    sqlx::query("DELETE FROM project_skill_sources WHERE id = ?")
        .bind(binding_id.to_string())
        .execute(store.pool())
        .await
        .expect("delete binding");
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(skill_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "Skill not found" }), "{body}");

    cleanup(&workspace);
    cleanup(&home);
}

#[tokio::test]
async fn provenance_versions_and_runtime_roots_overlap_block_import() {
    let home = temp_root("p27-home-roots");
    let (router, store) = setup_with_home(&home).await;
    let company = store.create_company("Acme", "P27R").await.expect("company");
    let managed_root = home
        .join("instances/default/skills")
        .join(company.id.to_string());
    let source_id = seed_skill_source(&store, company.id, None).await;

    // `__versions__/<skillId>` root: a restricted skill with
    // no locator still protects its version snapshot dir.
    let version_skill = seed_restricted_skill(
        &store,
        company.id,
        "company/seeded/versioned-skill",
        "versioned-skill",
        source_id,
        None,
        None,
    )
    .await;
    let version_dir = managed_root
        .join("__versions__")
        .join(version_skill.to_string())
        .join("snapshot-skill");
    write_file(
        &version_dir.join("SKILL.md"),
        "---\nslug: snapshot-skill\ndescription: Snapshot skill\n---\n# Snapshot\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(version_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, provenance_denied_body(), "{body}");

    // `__runtime__/<name>` root: `paperclipai/paperclip/`
    // key => runtime name is the bare slug.
    seed_restricted_skill(
        &store,
        company.id,
        "paperclipai/paperclip/runtime-skill",
        "runtime-skill",
        source_id,
        None,
        None,
    )
    .await;
    let runtime_dir = managed_root.join("__runtime__/runtime-skill");
    write_file(
        &runtime_dir.join("SKILL.md"),
        "---\nslug: runtime-skill\ndescription: Runtime skill\n---\n# Runtime\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(runtime_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, provenance_denied_body(), "{body}");

    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        2,
        "denied imports persist nothing beyond the seeds"
    );
    cleanup(&home);
}

#[tokio::test]
async fn provenance_non_overlapping_restricted_skill_allows_import() {
    let home = temp_root("p27-home-free");
    let (router, store) = setup_with_home(&home).await;
    let company = store.create_company("Acme", "P27F").await.expect("company");
    let workspace = temp_root("p27-workspace-free");
    seed_project_workspace(&store, company.id, Some(&workspace.to_string_lossy()), None).await;

    // Restricted skill whose protected roots are disjoint
    // from the imported source: import proceeds.
    let elsewhere = workspace.join("elsewhere");
    write_file(
        &elsewhere.join("SKILL.md"),
        "---\nslug: elsewhere\ndescription: Elsewhere\n---\n# Elsewhere\n",
    );
    let source_id = seed_skill_source(&store, company.id, Some("company")).await;
    seed_restricted_skill(
        &store,
        company.id,
        "company/seeded/elsewhere",
        "elsewhere",
        source_id,
        Some("local_path"),
        Some(&elsewhere.to_string_lossy()),
    )
    .await;

    let free_dir = workspace.join("free-skill");
    write_file(
        &free_dir.join("SKILL.md"),
        "---\nslug: free-skill\ndescription: Free skill\n---\n# Free\n",
    );
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!(free_dir.to_string_lossy()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["imported"][0]["slug"], json!("free-skill"), "{body}");
    cleanup(&workspace);
    cleanup(&home);
}

// -- Phase 39 IU: managed GitHub arm (E39-16..E39-20) --------
// Fake readers only (test_fakes, E39-2); zero network/git.

use std::sync::Arc;

use paperclip_server::services::skill_scan::SkillScanReaders;
use paperclip_server::services::skill_scan::test_fakes::{
    FakeAudit, Rig, blob_entry, make_rig, sha40, skill_md,
};

/// Two-skill fake repo (`Owner/Repo` seeded by `make_rig`,
/// plus the lowercase api keys the normalized IU scan
/// reads: owner/repo are lowercased before scanning,
/// E39-15/E39-16).
fn two_skill_rig() -> Rig {
    let mut blobs = std::collections::HashMap::new();
    let entries = vec![
        skill_md("alpha/SKILL.md", "# Alpha", &mut blobs),
        skill_md("beta/SKILL.md", "# Beta", &mut blobs),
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
    (skills_routes().with_state(state), store)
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
    (skills_routes().with_state(state), store)
}

async fn source_ids(store: &paperclip_db::Store, company_id: Uuid) -> Vec<Uuid> {
    store
        .list_nonremoved_company_skill_sources(company_id)
        .await
        .expect("sources")
        .iter()
        .map(|row| row.id)
        .collect()
}

#[tokio::test]
async fn p43_managed_reimport_import_only_leaves_existing_source_untouched() {
    assert_managed_reimport_rejected(false).await;
}

#[tokio::test]
async fn p43_managed_reimport_same_url_with_different_identity_is_rejected() {
    assert_managed_reimport_rejected(true).await;
}

#[tokio::test]
async fn p43_managed_reimport_enforces_per_skill_actions_and_resources() {
    use paperclip_server::services::skill_publish::new_skill_key;

    let repository = "https://github.com/owner/repo";
    let alpha = json!(format!("{repository}/tree/main/alpha"));
    let beta = json!(format!("{repository}/tree/main/beta"));
    let mut statuses = Vec::new();
    for action in ["skills.update", "skills.import", "skills.edit"] {
        let (router, store) = setup_with_rig(two_skill_rig()).await;
        let company = store
            .create_company("Skill policy", "REPOLICY")
            .await
            .unwrap();
        let (status, body) = import(router.clone(), company.id, None, beta.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let beta_id = body["imported"][0]["id"].as_str().unwrap();
        let beta_key = body["imported"][0]["key"].as_str().unwrap();
        let source_id = source_ids(&store, company.id).await[0];

        // For an update, beta is outside the requested alpha path but stays
        // selected and will be refreshed. For an edit, reselect installed beta.
        let requested = if action == "skills.edit" {
            sqlx::query(
                "UPDATE company_skill_source_entries SET selection = 'excluded' WHERE skill_id = ?",
            )
            .bind(beta_id)
            .execute(store.pool())
            .await
            .unwrap();
            beta.clone()
        } else {
            alpha.clone()
        };
        let resources = if action == "skills.import" {
            json!({
                "skillKeys": [new_skill_key("7", source_id, 1, "alpha/SKILL.md", "Test Skill")],
                "sourceTypes": ["git"], "sourceLocators": [repository],
            })
        } else {
            json!({
                "skillIds": [beta_id], "skillKeys": [beta_key],
                "sourceTypes": ["git"], "sourceLocators": [repository],
            })
        };
        store
            .replace_skill_policy(
                company.id,
                0,
                &json!({
                    "schemaVersion": 1, "defaultEffect": "allow", "rules": [{
                        "id": "deny-specific-skill", "priority": 0, "effect": "deny",
                        "subject": {"type": "roles", "roles": ["board"]},
                        "actions": [action], "resources": resources,
                    }]
                }),
            )
            .await
            .unwrap();
        let (status, _) = import(router, company.id, None, requested).await;
        statuses.push(status);
    }
    assert_eq!(statuses, [StatusCode::FORBIDDEN; 3], "update, import, edit");
}

async fn assert_managed_reimport_rejected(identity_changed: bool) {
    let mut rig = two_skill_rig();
    rig.read.connection_id = Some(Uuid::new_v4().to_string());
    rig.read.grant_id = Some("scan-grant".to_owned());
    let (router, store) = setup_with_rig(rig).await;
    let company = store.create_company("Reimport", "REIMPORT").await.unwrap();
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!("https://github.com/owner/repo/tree/main/beta"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let skill_id = body["imported"][0]["id"].as_str().unwrap().parse().unwrap();
    let source_id = source_ids(&store, company.id).await[0];
    // Save a different unpinned connection so a mistaken publish would change it
    // and write the scan's grant. The configured fake still reports repository 7.
    sqlx::query(
        "UPDATE company_skill_sources SET connection_id = ?, refresh_grant_id = NULL,
         repository_id = ? WHERE id = ?",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(if identity_changed { "8" } else { "7" })
    .bind(source_id.to_string())
    .execute(store.pool())
    .await
    .unwrap();
    if !identity_changed {
        store
            .replace_skill_policy(
                company.id,
                0,
                &json!({
                    "schemaVersion": 1,
                    "defaultEffect": "allow",
                    "rules": [{
                        "id": "no-source-edit", "priority": 0, "effect": "deny",
                        "subject": {"type": "roles", "roles": ["board"]},
                        "actions": ["skills.edit"], "resources": {"sourceTypes": ["git"]}
                    }]
                }),
            )
            .await
            .unwrap();
    }

    let source_state = || async {
        sqlx::query_as::<_, (i64, String, Option<String>, Option<String>, i64)>(
            "SELECT revision, repository_id, connection_id, refresh_grant_id,
             (SELECT COUNT(*) FROM company_skills)
             FROM company_skill_sources WHERE id = ?",
        )
        .bind(source_id.to_string())
        .fetch_one(store.pool())
        .await
        .unwrap()
    };
    let before = (
        source_state().await,
        store
            .list_skill_source_entries(company.id, source_id)
            .await
            .unwrap(),
        store.get_company_skill(company.id, skill_id).await.unwrap(),
        store
            .list_skill_versions(company.id, skill_id)
            .await
            .unwrap(),
    );
    let (status, body) = import(
        router,
        company.id,
        None,
        json!("https://github.com/owner/repo/tree/main/alpha"),
    )
    .await;
    let (expected_status, expected_message) = if identity_changed {
        (
            StatusCode::CONFLICT,
            "The repository at this URL has changed identity. Add it as a new source.",
        )
    } else {
        (
            StatusCode::FORBIDDEN,
            "Skill action denied by company policy",
        )
    };
    let after = (
        source_state().await,
        store
            .list_skill_source_entries(company.id, source_id)
            .await
            .unwrap(),
        store.get_company_skill(company.id, skill_id).await.unwrap(),
        store
            .list_skill_versions(company.id, skill_id)
            .await
            .unwrap(),
    );
    assert_eq!(status, expected_status, "{body}");
    assert_eq!(body["error"], expected_message);
    assert_eq!(after, before);
}

#[tokio::test]
async fn managed_github_url_happy_path_and_replay_includes_unchanged() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company = store.create_company("Acme", "MIU1").await.expect("company");

    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!("https://github.com/Owner/Repo"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // E39-20: ONLY {imported, warnings}.
    let keys: Vec<&str> = body
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, vec!["imported", "warnings"], "{body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 2, "{body}");
    assert!(body["warnings"].is_array());
    let paths: Vec<&str> = imported
        .iter()
        .map(|row| {
            row["metadata"]["skillSourcePath"]
                .as_str()
                .expect("source path")
        })
        .collect();
    assert_eq!(paths, vec!["alpha/SKILL.md", "beta/SKILL.md"], "{body}");
    let sources = source_ids(&store, company.id).await;
    assert_eq!(sources.len(), 1, "one source persisted");
    let first_skill_ids: Vec<String> = imported
        .iter()
        .map(|row| row["id"].as_str().expect("skill id").to_string())
        .collect();

    // Replay: same source id (union, no duplicate), and the
    // rebuilt imported list still includes both skills even
    // though both are unchanged this time (E39-20).
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!("https://github.com/Owner/Repo"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 2, "unchanged re-import included: {body}");
    let replay_ids: Vec<String> = imported
        .iter()
        .map(|row| row["id"].as_str().expect("skill id").to_string())
        .collect();
    assert_eq!(replay_ids, first_skill_ids, "{body}");
    assert_eq!(source_ids(&store, company.id).await, sources);
}

#[tokio::test]
async fn managed_bare_key_form_proceeds() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company = store.create_company("Acme", "MIU2").await.expect("company");
    let (status, body) = import(router.clone(), company.id, None, json!("Owner/Repo")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["imported"].as_array().expect("array").len(),
        2,
        "{body}"
    );
    assert_eq!(source_ids(&store, company.id).await.len(), 1);
}

#[tokio::test]
async fn managed_anonymous_insert_does_not_inherit_connection_from_another_ref() {
    let mut rig = two_skill_rig();
    rig.read.connection_id = None;
    let (router, store) = setup_with_rig(rig).await;
    let company = store
        .create_company("Acme", "MISTAMP")
        .await
        .expect("company");
    let foreign_connection = Uuid::new_v4();
    // An older row can hold an unvalidated connection ID. This import scans
    // main anonymously, so the unrelated release row supplies no credential.
    sqlx::query("INSERT INTO company_skill_sources (id, company_id, repository_url, tracking_ref, connection_id, created_at) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(Uuid::new_v4().to_string())
        .bind(company.id.to_string())
        .bind("https://github.com/owner/repo")
        .bind("release")
        .bind(foreign_connection.to_string())
        .bind("2026-12-01T00:00:00.000Z")
        .execute(store.pool())
        .await
        .unwrap();

    let (status, body) = import(router, company.id, None, json!("Owner/Repo")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let provenance: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT connection_id, refresh_grant_id FROM company_skill_sources WHERE company_id = ? AND tracking_ref = 'main'",
    )
    .bind(company.id.to_string())
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(provenance, (None, None));
}

#[tokio::test]
async fn managed_reimport_stamps_chosen_credentials_and_preserves_existing_grant_pin() {
    let mut rig = two_skill_rig();
    let chosen_connection = Uuid::new_v4().to_string();
    let chosen_grant = Uuid::new_v4().to_string();
    rig.read.connection_id = Some(chosen_connection.clone());
    rig.read.grant_id = Some(chosen_grant.clone());
    let (router, store) = setup_with_rig(rig).await;
    let company = store
        .create_company("Acme", "MIREFRESH")
        .await
        .expect("company");
    let previous_connection = Uuid::new_v4().to_string();
    let previous_grant = Uuid::new_v4().to_string();
    let source_id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO company_skill_sources (id, company_id, repository_url, tracking_ref, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&source_id)
    .bind(company.id.to_string())
    .bind("https://github.com/owner/repo")
    .bind("main")
    .bind("2026-12-01T00:00:00.000Z")
    .execute(store.pool())
    .await
    .unwrap();

    // The first reimport should update both fields together. If a grant
    // was already pinned, the stored connection and grant remain paired.
    for (stored_grant, expected) in [
        (None, (Some(chosen_connection.clone()), Some(chosen_grant))),
        (
            Some(previous_grant.clone()),
            (Some(previous_connection.clone()), Some(previous_grant)),
        ),
    ] {
        sqlx::query(
            "UPDATE company_skill_sources SET connection_id = ?, refresh_grant_id = ? WHERE id = ?",
        )
        .bind(&previous_connection)
        .bind(stored_grant)
        .bind(&source_id)
        .execute(store.pool())
        .await
        .unwrap();

        let (status, body) = import(router.clone(), company.id, None, json!("Owner/Repo")).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let provenance: (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT connection_id, refresh_grant_id FROM company_skill_sources WHERE company_id = ?",
        )
        .bind(company.id.to_string())
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(provenance, expected);
    }
}

#[tokio::test]
async fn managed_tree_url_longest_ref_probe_and_prefix_subset() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company = store.create_company("Acme", "MIU3").await.expect("company");
    // Probe order: `main/alpha` (encoded) 404s in the fake,
    // then `main` hits — longest-valid-ref wins, remaining
    // suffix `alpha` is the selection prefix (E39-16).
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!("https://github.com/Owner/Repo/tree/main/alpha"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 1, "prefix selects alpha only: {body}");
    assert_eq!(
        imported[0]["metadata"]["skillSourcePath"],
        json!("alpha/SKILL.md"),
        "{body}"
    );
    assert_eq!(source_ids(&store, company.id).await.len(), 1);
}

#[tokio::test]
async fn managed_tree_resolves_longest_slash_ref_before_shorter_ref() {
    let mut rig = two_skill_rig();
    let open_inputs = rig.open_inputs.clone();
    let sha = rig.read.snapshot.commit.clone();
    for path in [
        "/repos/owner/repo/commits/release",
        "/repos/owner/repo/commits/release%2Fv2",
        "/repos/Owner/Repo/commits/release%2Fv2",
    ] {
        rig.read.api.insert(path.to_string(), json!({"sha": sha}));
    }
    let (router, store) = setup_with_rig(rig).await;
    let company = store.create_company("Acme", "MIL").await.expect("company");
    for suffix in ["release/v2/alpha", "release%2Fv2/alpha"] {
        let (status, body) = import(
            router.clone(),
            company.id,
            None,
            json!(format!(
                "https://www.github.com/Owner/Repo.git/tree/{suffix}"
            )),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let imported = body["imported"].as_array().expect("imported array");
        assert_eq!(imported.len(), 1, "{body}");
        assert_eq!(imported[0]["metadata"]["skillSourcePath"], "alpha/SKILL.md");
    }
    assert_eq!(source_ids(&store, company.id).await.len(), 1);
    let inputs = open_inputs.lock().unwrap();
    assert_eq!(inputs.len(), 2);
    assert!(inputs.iter().all(
        |input| input.ref_ == "release/v2" && input.commit_sha.as_deref() == Some(sha.as_str())
    ));
}

#[tokio::test]
async fn managed_head_match_rescans_repository_and_keeps_previous_selection() {
    let rig = two_skill_rig();
    let open_inputs = rig.open_inputs.clone();
    let snapshot_sha = rig.read.snapshot.commit.clone();
    let (router, store) = setup_with_rig(rig).await;
    let company = store.create_company("Acme", "MIH").await.expect("company");
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!("https://github.com/owner/repo/tree/main/beta"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let beta_id = body["imported"][0]["id"].clone();
    assert!(beta_id.is_string(), "{body}");
    let [source_id] = source_ids(&store, company.id).await[..] else {
        panic!("expected one source");
    };
    sqlx::query("UPDATE company_skill_sources SET tracking_ref = 'HEAD', package_mode = 'repository' WHERE id = ?")
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("seed HEAD-tracked repository source");

    let (status, body) = import(
        router,
        company.id,
        None,
        json!("https://github.com/owner/repo/tree/main/alpha"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 1, "{body}");
    assert_eq!(imported[0]["metadata"]["skillSourcePath"], "alpha/SKILL.md");
    assert_eq!(imported[0]["metadata"]["packageMode"], "repository");
    assert_eq!(source_ids(&store, company.id).await, vec![source_id]);
    let source = store
        .get_company_skill_source_any_scope(company.id, source_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.tracking_ref.as_deref(), Some("HEAD"));
    let entries = store
        .list_skill_source_entries(company.id, source_id)
        .await
        .unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["path"], "alpha/SKILL.md");
    assert_eq!(entries[0]["selection"], "selected");
    assert_eq!(entries[1]["path"], "beta/SKILL.md");
    assert_eq!(entries[1]["selection"], "selected");
    assert_eq!(entries[1]["skillId"], beta_id);
    let inputs = open_inputs.lock().unwrap();
    assert_eq!(inputs.len(), 3);
    assert_eq!(inputs[2].ref_, "main");
    assert_eq!(inputs[2].commit_sha.as_deref(), Some(snapshot_sha.as_str()));
}

#[tokio::test]
async fn managed_npx_slug_filter_uses_parent_segment() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company = store.create_company("Acme", "MIU4").await.expect("company");
    // Both fake skills share the name "Test Skill", so the
    // normalized-name arm cannot discriminate; the RAW
    // parent segment `alpha` does (E39-18).
    let source = "npx skills add https://github.com/Owner/Repo --skill alpha";
    let (status, body) = import(router.clone(), company.id, None, json!(source)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 1, "{body}");
    assert_eq!(
        imported[0]["metadata"]["skillSourcePath"],
        json!("alpha/SKILL.md"),
        "{body}"
    );
}

#[tokio::test]
async fn managed_npx_slug_uses_same_normalization_as_candidate_names() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company = store.create_company("Acme", "MIS").await.expect("company");
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!("npx skills add Owner/Repo --skill K"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "No matching SKILL.md files were found in this repository."
    );
    assert!(source_ids(&store, company.id).await.is_empty());

    let (status, body) = import(
        router,
        company.id,
        None,
        json!("npx skills add https://github.com/owner/repo --skill='Test SKill'"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["imported"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn managed_empty_selection_and_bad_ref_422_zero_rows() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company = store.create_company("Acme", "MIU5").await.expect("company");
    // Prefix hits no candidate.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!("https://github.com/Owner/Repo/tree/main/nope"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({"error": "No matching SKILL.md files were found in this repository."}),
        "{body}"
    );
    assert!(source_ids(&store, company.id).await.is_empty());
    // No probe candidate resolves.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!("https://github.com/Owner/Repo/tree/no-such-ref/alpha"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({"error": "GitHub branch or commit was not found."}),
        "{body}"
    );
    assert!(source_ids(&store, company.id).await.is_empty());
    // Non-tree/blob third segment.
    let (status, body) = import(
        router.clone(),
        company.id,
        None,
        json!("https://github.com/Owner/Repo/issues/1"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({"error": "Use a GitHub repository, folder, or SKILL.md URL."}),
        "{body}"
    );
    assert!(source_ids(&store, company.id).await.is_empty());
}

#[tokio::test]
async fn managed_traversal_owner_422_zero_rows() {
    let rig = two_skill_rig();
    let api_calls = rig.api_calls.clone();
    let (router, store) = setup_with_rig(rig).await;
    let company = store.create_company("Acme", "MIU8").await.expect("company");
    // Percent-encoded traversal in the owner segment must
    // reject before any probe interpolation (Phase 39
    // MEDIUM): `%2F` decodes to `/`, `%2E%2E` to `..`.
    for url in [
        "https://github.com/own%2Fer/repo",
        "https://github.com/%2e%2e/repo",
        "https://github.com/owner/re%2Fpo",
        "https://github.com/owner/%2egit/tree/main",
        "https://github.com/owner/%2e%2egit/tree/main",
        "https://github.com/owner/%2e%2e%2egit/tree/main",
    ] {
        let (status, body) = import(router.clone(), company.id, None, json!(url)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url} {body}");
        assert_eq!(
            body,
            json!({"error": "Invalid remote skill source URL."}),
            "{url}"
        );
    }
    assert_eq!(api_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(source_ids(&store, company.id).await.is_empty());
}

#[tokio::test]
async fn managed_invalid_urls_stop_before_the_reader() {
    use std::sync::atomic::Ordering;

    let rig = two_skill_rig();
    let calls = rig.api_calls.clone();
    let (router, store) = setup_with_rig(rig).await;
    let company = store.create_company("Acme", "MIU9").await.expect("company");
    for url in [
        "https://github.com/owner/%2e%2e%2egit/tree/main",
        "https://github.com/owner/%2e%2e.git/tree/main",
        "https://github.com/owner/.git/tree",
        "https://github.com/owner/repo/tree/%2e%2e",
        "https://github.com/owner/repo/tree/-invalid",
        "https://github.com/owner/repo/tree/not%3Fa-ref",
        "https://github.com:8443/owner/repo/tree/main",
        "https://user:password@github.com/owner/repo",
        "http://github.com/owner/repo",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain([
        format!("https://github.com/owner/repo/tree/{}", "x".repeat(256)),
        format!("https://github.com/owner/repo/tree/{}", "x/".repeat(40_000)),
    ]) {
        let (status, body) = import(router.clone(), company.id, None, json!(url)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url} {body}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{url}");
    }
    assert!(source_ids(&store, company.id).await.is_empty());
}

#[tokio::test]
async fn managed_probe_keeps_slash_and_fragment_byte_inside_ref() {
    let mut rig = two_skill_rig();
    let open_inputs = rig.open_inputs.clone();
    for repo in ["owner/repo", "Owner/Repo"] {
        rig.read.api.insert(
            format!("/repos/{repo}/commits/Release%2FV1%23build"),
            json!({"sha": sha40('b')}),
        );
    }
    let (router, store) = setup_with_rig(rig).await;
    let company = store
        .create_company("Acme", "MIU10")
        .await
        .expect("company");
    let (status, body) = import(
        router,
        company.id,
        None,
        json!("https://www.github.com:443/Owner/Repo.GIT/tree/Release%2FV1%23build/alpha"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["imported"].as_array().expect("imports").len(), 1);
    assert_eq!(
        body["imported"][0]["metadata"]["skillSourcePath"],
        json!("alpha/SKILL.md")
    );
    let inputs = open_inputs.lock().expect("open inputs");
    assert_eq!(inputs[0].ref_, "Release/V1#build");
}

#[tokio::test]
async fn managed_deferred_reader_fails_at_fetch_and_probe() {
    let (router, store) = setup_deferred().await;
    let company = store
        .create_company("Acme", "MIU11")
        .await
        .expect("company");
    for url in [
        "https://github.com/owner/repo",
        "https://github.com/owner/repo/tree/main/alpha",
    ] {
        let (status, body) = import(router.clone(), company.id, None, json!(url)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body, json!({"error": "internal server error"}));
    }
    assert!(source_ids(&store, company.id).await.is_empty());
}

#[tokio::test]
async fn managed_agent_403_and_cross_company_404() {
    let (router, store) = setup_with_rig(two_skill_rig()).await;
    let company = store.create_company("Acme", "MIU6").await.expect("company");
    let other = store
        .create_company("Other", "MIU7")
        .await
        .expect("company");
    seed_agent(&store, company.id, "agent-key").await;
    let (status, body) = import(
        router.clone(),
        company.id,
        Some("agent-key"),
        json!("https://github.com/Owner/Repo"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!("board access required"), "{body}");
    assert!(source_ids(&store, company.id).await.is_empty());
    let (status, body) = import(
        router.clone(),
        other.id,
        Some("agent-key"),
        json!("https://github.com/Owner/Repo"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(source_ids(&store, other.id).await.is_empty());
}
