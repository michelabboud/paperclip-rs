//! Phase 24 S1 import route tests (contract
//! `docs/plans/2026-12-09-phase24-contract.md` §5/§12-S):
//! local file + dir arms over absolute temp fixtures the test
//! creates, missing-path / no-SKILL.md / slug-filter 422s
//! verbatim, remote arms (https, key-form, skills.sh) loud
//! 422 deferred, non-https scheme 422, body validation, and
//! the board-only + cross-company gates.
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

#[tokio::test]
async fn dir_arm_walk_filter_and_npx_unwrap() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PID").await.expect("company");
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
    let root = temp_root("miss");
    let missing = root
        .join("does-not-exist")
        .join("deep")
        .to_string_lossy()
        .into_owned();
    let (status, body) = import(router.clone(), company.id, None, json!(missing.clone())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({ "error": format!("Skill source path does not exist: {missing}") }),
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

#[tokio::test]
async fn remote_arms_are_loud_deferred_and_scheme_gate_fires() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "PIR").await.expect("company");
    for source in [
        "https://github.com/org/repo",
        "https://github.com/org/repo/tree/main/skills/alpha",
        "org/repo",
        "org/repo/alpha",
        "https://skills.sh/org/repo/alpha",
        "https://www.skills.sh/org/repo",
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
    assert_eq!(
        store
            .list_company_skills(company.id, None)
            .await
            .expect("list")
            .len(),
        0,
        "remote arms never persist rows"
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
