//! Phase 41 GLUE-lane route tests (contract
//! `docs/plans/2026-12-09-phase41-contract.md` E41-12/E41-13/
//! E41-14, test plan section 7 GLUE row): the manual create
//! route fences a wire `connectionId` in-company pre-scan
//! (422, zero stub hits, zero rows), scans through the
//! pinned connection's secret (single `Bearer` at the
//! stub, stamp = connection, `refresh_grant_id` null),
//! exhausts to the reconnect 422 when the pinned ref has
//! no credential, and falls back to anonymous when
//! unpinned with no connections; the managed-import arm
//! probes through the candidate fallthrough loop and scans
//! through the same chosen candidate (GAP-FIX F1/F5).
//!
//! Fixtures are local only: a hand-rolled `127.0.0.1:0`
//! recording stub, in-memory SQLite, secrets minted
//! through the process provider, and a temp local git
//! repo reached through a PATH `git` shim (the snapshot
//! fetch URL is rewritten to the local path; the shim
//! injects `protocol.file.allow`). Zero external network.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_db::{NewSecret, NewToolApplication, NewToolConnection, Store};
use paperclip_server::AppState;
use paperclip_server::auth::sha256_hex;
use paperclip_server::config::Config;
use paperclip_server::routes_skill_sources::routes as skill_source_routes;
use paperclip_server::routes_skills::routes as skills_routes;
use paperclip_server::services::secrets::{SecretProvider, global_provider};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;

const CONN_TOKEN: &str = "conn-token-41";

/// The snapshot opener's process-wide download slot admits
/// fewer concurrent opens than this binary's scan tests
/// (`Other repositories are downloading`), so scan-bearing
/// tests serialize on this lock.
static SCAN_SERIAL: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));
const GITHUB_CONFIG: &str = r#"{"sourceTemplateKey":"github"}"#;

// ---- recording stub ---------------------------------------------------

#[derive(Debug, Clone)]
struct Recorded {
    path: String,
    authorization: Option<String>,
}

type Responder = Arc<dyn Fn(&str, Option<&str>) -> (u16, String) + Send + Sync>;

async fn handle_connection(
    mut socket: tokio::net::TcpStream,
    respond: Responder,
    recorded: Arc<Mutex<Vec<Recorded>>>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let mut authorization = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("authorization")
        {
            authorization = Some(value.trim().to_owned());
        }
    }
    recorded.lock().unwrap().push(Recorded {
        path: path.clone(),
        authorization: authorization.clone(),
    });
    let (status, body) = respond(&path, authorization.as_deref());
    let response = format!(
        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn spawn_stub(respond: Responder) -> (String, Arc<Mutex<Vec<Recorded>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_writer = Arc::clone(&recorded);
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let recorded = Arc::clone(&recorded_writer);
            let respond = Arc::clone(&respond);
            tokio::spawn(handle_connection(socket, respond, recorded));
        }
    });
    (format!("http://127.0.0.1:{port}"), recorded)
}

/// GitHub API shapes the scan core reads: repo info, the
/// `main` commit (probe + resolve), 404 for any other ref
/// probe (the longest-ref loop falls through to `main`).
fn github_responder(head_sha: String) -> Responder {
    Arc::new(move |path: &str, _auth: Option<&str>| {
        // The DB URL parser preserves owner/repo casing in
        // `full_name`, so match case-insensitively.
        let lower = path.to_ascii_lowercase();
        if lower == "/repos/owner/repo" {
            (
                200,
                r#"{"id":4242,"full_name":"owner/repo","default_branch":"main"}"#.to_string(),
            )
        } else if lower == "/repos/owner/repo/commits/main" {
            (200, format!(r#"{{"sha":"{head_sha}"}}"#))
        } else if lower.starts_with("/repos/") && lower.contains("/commits/") {
            (404, "{}".to_string())
        } else {
            (200, "{}".to_string())
        }
    })
}

fn recorded_auths(recorded: &Arc<Mutex<Vec<Recorded>>>) -> Vec<Option<String>> {
    recorded
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.authorization.clone())
        .collect()
}

// ---- local git repo + PATH shim ---------------------------------------

struct GitFixture {
    head_sha: String,
}

static GIT_FIXTURE: OnceLock<GitFixture> = OnceLock::new();

fn run_git_raw(git: &Path, dir: &Path, args: &[&str]) {
    let output = std::process::Command::new(git)
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn find_real_git() -> PathBuf {
    let path_var = std::env::var_os("PATH").expect("PATH");
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("git");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("git not found on PATH");
}

/// One shared fixture repo (branch `main`, `alpha/` +
/// `beta/` SKILL.md files) plus a `git` shim first on PATH
/// rewriting the snapshot fetch URL to the local repo.
/// The production snapshot runner clears the environment
/// except PATH, so the shim is the offline seam.
fn git_fixture() -> &'static GitFixture {
    GIT_FIXTURE.get_or_init(|| {
        let real_git = find_real_git();
        let root = std::env::temp_dir().join(format!(
            "paperclip-phase41-fixture-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("alpha")).expect("repo dirs");
        std::fs::create_dir_all(repo.join("beta")).expect("repo dirs");
        let skill = |title: &str| {
            format!("---\nname: Test Skill\ndescription: A test skill.\n---\n\n# {title}\n")
        };
        std::fs::write(repo.join("alpha/SKILL.md"), skill("Alpha")).expect("alpha skill");
        std::fs::write(repo.join("beta/SKILL.md"), skill("Beta")).expect("beta skill");
        run_git_raw(&real_git, &repo, &["init", "-b", "main", "--quiet"]);
        run_git_raw(&real_git, &repo, &["add", "-A"]);
        run_git_raw(
            &real_git,
            &repo,
            &[
                "-c",
                "user.name=Phase41 Test",
                "-c",
                "user.email=phase41@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ],
        );
        let output = std::process::Command::new(&real_git)
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .expect("rev-parse");
        let head_sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        assert_eq!(head_sha.len(), 40, "fixture head: {head_sha}");

        let shim_dir = root.join("shim");
        std::fs::create_dir_all(&shim_dir).expect("shim dir");
        let script = format!(
            "#!/bin/sh\n\
             count=$#\n\
             i=0\n\
             while [ $i -lt $count ]; do\n\
             a=$1; shift\n\
             if [ \"$a\" = \"https://github.com/owner/repo.git\" ]; then a=\"{}\"; fi\n\
             set -- \"$@\" \"$a\"\n\
             i=$((i+1))\n\
             done\n\
             exec {} -c protocol.file.allow=always \"$@\"\n",
            repo.display(),
            real_git.display()
        );
        let shim_path = shim_dir.join("git");
        std::fs::write(&shim_path, script).expect("write shim");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shim_path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod shim");
        }
        let old_path = std::env::var_os("PATH").expect("PATH");
        let mut paths = vec![shim_dir];
        paths.extend(std::env::split_paths(&old_path));
        // SAFETY: runs once inside OnceLock::get_or_init
        // (callers block until init completes); the new
        // PATH only prepends the shim dir, so concurrent
        // PATH readers in this binary (snapshot git spawns
        // in sibling tests) resolve git either way.
        unsafe {
            std::env::set_var("PATH", std::env::join_paths(paths).expect("join PATH"));
        }

        GitFixture { head_sha }
    })
}

// ---- store fixtures ----------------------------------------------------

fn route_config(stub_base: &str) -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert(
        "PAPERCLIP_HOME",
        std::env::temp_dir()
            .join(format!(
                "paperclip-phase41-home-{}-{}",
                std::process::id(),
                Uuid::new_v4()
            ))
            .to_string_lossy()
            .into_owned(),
    );
    vars.insert("PAPERCLIP_GITHUB_API_BASE_URL", stub_base.to_owned());
    // Fixed raw 32-char master key: the process-global
    // provider initializes from the first test config and
    // every config in this binary carries the same key, so
    // encrypt/decrypt agree across tests.
    vars.insert(
        "PAPERCLIP_SECRETS_MASTER_KEY",
        "phase41-test-master-key-00000001".to_owned(),
    );
    Config::from_getter(|key| vars.get(key).cloned()).expect("route config")
}

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

#[allow(clippy::too_many_arguments)]
async fn make_connection(
    store: &Store,
    company_id: Uuid,
    tag: &str,
    config: &str,
    credential_policy: &str,
    status: &str,
    enabled: bool,
) -> Uuid {
    let unique = Uuid::new_v4();
    let app_id = Uuid::new_v4();
    let conn_id = Uuid::new_v4();
    let params = NewToolConnection {
        id: conn_id,
        application_id: app_id,
        application_to_create: Some(NewToolApplication {
            id: app_id,
            application_key: Some(format!("app-{tag}-{unique}")),
            name: format!("App {tag}"),
            type_: "rest_api".to_owned(),
        }),
        name: format!("Conn {tag} {unique}"),
        uid: format!("app-{tag}-{unique}/conn-{unique}"),
        connection_kind: "managed".to_owned(),
        connection_purpose: "tool".to_owned(),
        ownership: "customer".to_owned(),
        transport: "rest_api".to_owned(),
        auth_kind: "none".to_owned(),
        credential_policy: credential_policy.to_owned(),
        status: status.to_owned(),
        enabled,
        agent_instructions: None,
        config: config.to_owned(),
        transport_config: "{}".to_owned(),
        credential_refs: "[]".to_owned(),
        credential_secret_refs: "[]".to_owned(),
        created_by_agent_id: None,
        created_by_user_id: Some("user-1".to_owned()),
    };
    store
        .create_tool_connection(company_id, &params)
        .await
        .expect("create connection");
    conn_id
}

async fn seed_secret(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    company_id: Uuid,
    plaintext: &str,
    name: &str,
) -> Uuid {
    let ciphertext = provider
        .encrypt(&company_id.to_string(), plaintext)
        .expect("encrypt fixture");
    store
        .create_secret_wide(NewSecret {
            company_id,
            name: name.to_owned(),
            key: Some(name.to_owned()),
            scope: "company".to_owned(),
            ciphertext: ciphertext.clone(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: Some("local_encrypted".to_owned()),
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: None,
            user_secret_definition_id: None,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: sha256_hex(plaintext),
            fingerprint_sha256: sha256_hex(&ciphertext),
        })
        .await
        .expect("seed secret")
        .id
}

async fn insert_binding(
    store: &Store,
    company_id: Uuid,
    secret_id: Uuid,
    connection_id: Uuid,
    config_path: &str,
) {
    sqlx::query(
        "INSERT INTO company_secret_bindings \
         (id, company_id, secret_id, target_type, target_id, config_path, \
          version_selector, required, label, projection_class, \
          projection_allowlist_key, created_at, updated_at) \
         VALUES (?, ?, ?, 'tool_connection', ?, ?, 'latest', 1, NULL, 'unclassified', NULL, \
          '2026-12-09T00:00:00.000Z', '2026-12-09T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(secret_id.to_string())
    .bind(connection_id.to_string())
    .bind(config_path)
    .execute(store.pool())
    .await
    .expect("insert binding");
}

/// Enabled+active GitHub connection with one materialized
/// `oauth.access_token` binding to an encrypted secret.
async fn wired_connection(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    company_id: Uuid,
    tag: &str,
    plaintext: &str,
) -> Uuid {
    let conn = make_connection(
        store,
        company_id,
        tag,
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret_id = seed_secret(store, provider, company_id, plaintext, &format!("s-{tag}")).await;
    insert_binding(store, company_id, secret_id, conn, "oauth.access_token").await;
    conn
}

async fn source_count(store: &Store, company_id: Uuid) -> usize {
    store
        .list_nonremoved_company_skill_sources(company_id)
        .await
        .expect("sources")
        .len()
}

#[tokio::test]
async fn managed_probe_rejected_by_limiter_never_decrypts() {
    let (state, store, provider) = setup("file:///invalid-api-base").await;
    let company = make_company(&store, "G41LIMIT").await;
    wired_connection(&store, &provider, company, "active", CONN_TOKEN).await;
    let _running = state
        .skill_scan_shared
        .limiter
        .acquire(&company.to_string(), "board:local_implicit")
        .unwrap();
    let router = skills_routes().with_state(state);
    let uri = format!("/api/companies/{company}/skills/import");
    let (status, body) = send(
        router,
        request(
            Method::POST,
            &uri,
            json!({
                "source": "https://github.com/Owner/Repo/tree/main/alpha"
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    let audit_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM secret_access_events WHERE company_id = ?")
            .bind(company.to_string())
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(audit_count, 0);
    assert_eq!(source_count(&store, company).await, 0);
}

// ---- HTTP helpers ------------------------------------------------------

/// Production-slot state (untouched `skill_scan`): routes
/// take the resolver path (E41-11). The stub base rides
/// config, so resolved readers hit the recording stub.
async fn setup(stub_base: &str) -> (AppState, Store, Arc<dyn SecretProvider>) {
    let store = Store::connect_memory().await.expect("memory store");
    let config = route_config(stub_base);
    let provider = global_provider(&config).expect("global provider");
    let state = AppState::new(store.clone(), config);
    (state, store, provider)
}

fn request(method: Method, uri: &str, body: Value) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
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

fn create_body(connection_id: Option<Uuid>) -> Value {
    create_body_for_commit(connection_id, &git_fixture().head_sha)
}

fn create_body_for_commit(connection_id: Option<Uuid>, commit_sha: &str) -> Value {
    let mut body = json!({
        "repositoryUrl": "https://github.com/Owner/Repo",
        "commitSha": commit_sha,
        "selectedPaths": ["alpha/SKILL.md"],
    });
    if let Some(id) = connection_id {
        body["connectionId"] = json!(id.to_string());
    }
    body
}

#[tokio::test]
async fn create_pinned_connection_scans_with_secret_and_stamps() {
    let _scan_guard = SCAN_SERIAL.lock().await;
    let fixture = git_fixture();
    let (base, recorded) = spawn_stub(github_responder(fixture.head_sha.clone())).await;
    let (state, store, provider) = setup(&base).await;
    let router = skill_source_routes().with_state(state);
    let company_id = make_company(&store, "G41PIN").await;
    let conn = wired_connection(&store, &provider, company_id, "pin", CONN_TOKEN).await;

    let uri = format!("/api/companies/{company_id}/skill-sources");
    let (status, body) = send(router, request(Method::POST, &uri, create_body(Some(conn)))).await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");

    // Every API read carried the connection secret exactly
    // once-prefixed (no deployment/anonymous fallback).
    let auths = recorded_auths(&recorded);
    assert!(!auths.is_empty(), "stub saw no requests");
    assert!(
        auths
            .iter()
            .all(|a| a.as_deref() == Some("Bearer conn-token-41")),
        "{auths:?}"
    );
    assert_eq!(
        body["source"]["connectionId"],
        json!(conn.to_string()),
        "body: {body}"
    );
    let grant: Option<String> = sqlx::query_scalar(
        "SELECT refresh_grant_id FROM company_skill_sources WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("grant row");
    assert_eq!(grant, None);
    assert_eq!(source_count(&store, company_id).await, 1);
}

#[tokio::test]
async fn create_cross_company_or_disabled_connection_422_zero_rows() {
    let (state, store, provider) = setup("file:///invalid-api-base").await;
    let router = skill_source_routes().with_state(state);
    let company_a = make_company(&store, "G41A").await;
    let company_b = make_company(&store, "G41B").await;
    let foreign = wired_connection(&store, &provider, company_b, "foreign", CONN_TOKEN).await;
    let uri = format!("/api/companies/{company_a}/skill-sources");

    // Cross-company wire id: 422 naming connectionId,
    // before any scan (Phase 39 LOW fix, E41-12 step 2).
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &uri,
            create_body_for_commit(Some(foreign), &"a".repeat(40)),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert!(
        body["error"].as_str().unwrap().contains("connectionId"),
        "body: {body}"
    );
    assert_eq!(source_count(&store, company_a).await, 0);

    // Same-company but gate-failing (disabled): same 422.
    let disabled = make_connection(
        &store,
        company_a,
        "disabled",
        GITHUB_CONFIG,
        "shared",
        "active",
        false,
    )
    .await;
    let (status, body) = send(
        router,
        request(
            Method::POST,
            &uri,
            create_body_for_commit(Some(disabled), &"a".repeat(40)),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert!(
        body["error"].as_str().unwrap().contains("connectionId"),
        "body: {body}"
    );
    assert_eq!(source_count(&store, company_a).await, 0);
}

#[tokio::test]
async fn create_pinned_missing_ref_exhausts_to_reconnect_422() {
    let (state, store, _provider) = setup("file:///invalid-api-base").await;
    let router = skill_source_routes().with_state(state);
    let company_id = make_company(&store, "G41MISS").await;
    // Gate passes but no materialized binding: resolution
    // yields zero candidates; the E41-8 loop exhausts to
    // the reconnect message with zero publish rows.
    let conn = make_connection(
        &store,
        company_id,
        "noref",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;

    let uri = format!("/api/companies/{company_id}/skill-sources");
    let body = create_body_for_commit(Some(conn), &"a".repeat(40));
    let (status, body) = send(router, request(Method::POST, &uri, body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
    assert_eq!(
        body["error"],
        json!("Reconnect an active GitHub authorization to read this repository.")
    );
    assert_eq!(source_count(&store, company_id).await, 0);
}

#[tokio::test]
async fn create_unpinned_without_connections_scans_anonymously() {
    let _scan_guard = SCAN_SERIAL.lock().await;
    let fixture = git_fixture();
    let (base, recorded) = spawn_stub(github_responder(fixture.head_sha.clone())).await;
    let (state, store, _provider) = setup(&base).await;
    let router = skill_source_routes().with_state(state);
    let company_id = make_company(&store, "G41ANON").await;

    let uri = format!("/api/companies/{company_id}/skill-sources");
    let (status, body) = send(router, request(Method::POST, &uri, create_body(None))).await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");

    let auths = recorded_auths(&recorded);
    assert!(!auths.is_empty(), "stub saw no requests");
    assert!(auths.iter().all(|a| a.is_none()), "{auths:?}");
    assert_eq!(body["source"]["connectionId"], Value::Null);
    assert_eq!(source_count(&store, company_id).await, 1);
}

#[tokio::test]
async fn managed_import_probe_and_scan_share_first_candidate_authorization() {
    let _scan_guard = SCAN_SERIAL.lock().await;
    let fixture = git_fixture();
    let (base, recorded) = spawn_stub(github_responder(fixture.head_sha.clone())).await;
    let (state, store, provider) = setup(&base).await;
    let router = skills_routes().with_state(state);
    let company_id = make_company(&store, "G41MIU").await;
    let conn = wired_connection(&store, &provider, company_id, "miu", CONN_TOKEN).await;

    let uri = format!("/api/companies/{company_id}/skills/import");
    let (status, body) = send(
        router,
        request(
            Method::POST,
            &uri,
            json!({"source": "https://github.com/Owner/Repo/tree/main/alpha"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    let imported = body["imported"].as_array().expect("imported array");
    assert_eq!(imported.len(), 1, "body: {body}");

    // GAP-FIX F1 probe fallthrough: for the longest ref
    // (`main/alpha`) every candidate is tried — the wired
    // connection 404s, then anonymous 404s — before the
    // shorter `main` ref succeeds via the wired connection;
    // the scan then rides that same chosen candidate.
    let (probe_seen, auths_ok, anon_probe_seen) = {
        let recorded = recorded.lock().unwrap();
        (
            recorded.iter().any(|r| {
                r.path.contains("/commits/main")
                    && r.authorization.as_deref() == Some("Bearer conn-token-41")
            }),
            recorded.iter().all(|r| {
                r.authorization.as_deref() == Some("Bearer conn-token-41")
                    || r.authorization.is_none()
            }),
            recorded
                .iter()
                .any(|r| r.path.contains("/commits/") && r.authorization.is_none()),
        )
    };
    assert!(probe_seen, "probe missing");
    assert!(auths_ok, "probe/scan authorization mismatch");
    assert!(anon_probe_seen, "longest-ref probe must try anonymous too");

    // Stamp follows the chosen reader (E41-14).
    let stamped: Option<String> =
        sqlx::query_scalar("SELECT connection_id FROM company_skill_sources WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("stamp row");
    assert_eq!(stamped.as_deref(), Some(conn.to_string().as_str()));
}

#[tokio::test]
async fn managed_import_probe_falls_through_denied_newest_to_valid_older() {
    // GAP-FIX F1: the newest connection's token is revoked
    // (403 on every path); the probe loop must fall through
    // to the older valid connection instead of aborting the
    // import at the first candidate (upstream authorized()).
    let _scan_guard = SCAN_SERIAL.lock().await;
    let fixture = git_fixture();
    let head_sha = fixture.head_sha.clone();
    let respond: Responder = Arc::new(move |path, auth| {
        if auth == Some("Bearer revoked-token-41") {
            return (403, "{}".to_string());
        }
        let lower = path.to_ascii_lowercase();
        if lower == "/repos/owner/repo" {
            (
                200,
                r#"{"id":4242,"full_name":"owner/repo","default_branch":"main"}"#.to_string(),
            )
        } else if lower == "/repos/owner/repo/commits/main" {
            (200, format!(r#"{{"sha":"{head_sha}"}}"#))
        } else if lower.starts_with("/repos/") && lower.contains("/commits/") {
            (404, "{}".to_string())
        } else {
            (200, "{}".to_string())
        }
    });
    let (base, recorded) = spawn_stub(respond).await;
    let (state, store, provider) = setup(&base).await;
    let router = skills_routes().with_state(state);
    let company_id = make_company(&store, "G41F1").await;
    let valid = wired_connection(&store, &provider, company_id, "valid", "valid-token-41").await;
    let revoked =
        wired_connection(&store, &provider, company_id, "revoked", "revoked-token-41").await;
    // Deterministic candidate order: revoked newest.
    for (conn, stamp) in [
        (revoked, "2026-12-02T00:00:00.000Z"),
        (valid, "2026-12-01T00:00:00.000Z"),
    ] {
        sqlx::query("UPDATE tool_connections SET updated_at = ? WHERE id = ?")
            .bind(stamp)
            .bind(conn.to_string())
            .execute(store.pool())
            .await
            .expect("set updated_at");
    }

    let uri = format!("/api/companies/{company_id}/skills/import");
    let (status, body) = send(
        router,
        request(
            Method::POST,
            &uri,
            json!({"source": "https://github.com/Owner/Repo/tree/main/alpha"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(
        body["imported"].as_array().expect("imported").len(),
        1,
        "body: {body}"
    );
    let auths = recorded_auths(&recorded);
    assert!(
        auths
            .iter()
            .any(|a| a.as_deref() == Some("Bearer revoked-token-41")),
        "revoked candidate was probed first: {auths:?}"
    );
    assert!(
        auths
            .iter()
            .any(|a| a.as_deref() == Some("Bearer valid-token-41")),
        "valid candidate served probe/scan: {auths:?}"
    );
    let stamped: Option<String> =
        sqlx::query_scalar("SELECT connection_id FROM company_skill_sources WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("stamp row");
    assert_eq!(
        stamped.as_deref(),
        Some(valid.to_string().as_str()),
        "stamp follows the candidate that actually served"
    );
}

#[tokio::test]
async fn managed_import_probe_denied_retry_recovers_same_candidate() {
    // GAP-FIX MEDIUM (probe force-retry): the stub 401s the
    // FIRST wired-connection hit on the `main` probe path
    // only — the routes probe loop re-resolves the same
    // candidate fresh once and re-probes; the retry succeeds
    // and the scan rides that candidate (stamp = wired
    // connection). Without the retry the probe falls
    // through to anonymous and the stamp would be NULL.
    let _scan_guard = SCAN_SERIAL.lock().await;
    let fixture = git_fixture();
    let denied_once = Arc::new(AtomicBool::new(false));
    let inner = github_responder(fixture.head_sha.clone());
    let respond: Responder = Arc::new(move |path, auth| {
        let lower = path.to_ascii_lowercase();
        if lower == "/repos/owner/repo/commits/main"
            && auth == Some(format!("Bearer {CONN_TOKEN}").as_str())
            && !denied_once.swap(true, Ordering::SeqCst)
        {
            return (401, "{}".to_string());
        }
        inner(path, auth)
    });
    let (base, recorded) = spawn_stub(respond).await;
    let (state, store, provider) = setup(&base).await;
    let router = skills_routes().with_state(state);
    let company_id = make_company(&store, "G41PR").await;
    let conn = wired_connection(&store, &provider, company_id, "pr", CONN_TOKEN).await;

    let uri = format!("/api/companies/{company_id}/skills/import");
    let (status, body) = send(
        router,
        request(
            Method::POST,
            &uri,
            json!({"source": "https://github.com/Owner/Repo/tree/main/alpha"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(
        body["imported"].as_array().expect("imported").len(),
        1,
        "body: {body}"
    );
    let main_probe_hits = recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|r| {
            r.path.to_ascii_lowercase().ends_with("/commits/main")
                && r.authorization.as_deref() == Some(format!("Bearer {CONN_TOKEN}").as_str())
        })
        .count();
    // Denied probe + fresh retry re-probe + scan resolve.
    assert_eq!(main_probe_hits, 3, "denied probe + retry + scan resolve");
    let stamped: Option<String> =
        sqlx::query_scalar("SELECT connection_id FROM company_skill_sources WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("stamp row");
    assert_eq!(
        stamped.as_deref(),
        Some(conn.to_string().as_str()),
        "retry served probe+scan, not the anonymous fallthrough"
    );
}
