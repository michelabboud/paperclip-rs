//! Phase 43 SVC e2e (contract
//! `docs/plans/2026-12-09-phase43-contract.md` section 9):
//! a grant-pinned due source scans end to end through the
//! worker with stub + PATH-shim local git — probe and scan
//! share the pinned grant triple (pair rotation), every
//! stub `Authorization` is the grant token (never the
//! shared connection token), and the published row stamps
//! `(connection_id, refresh_grant_id)`. A denied-probe
//! twin pins grant-probe fallthrough (E43-7/E43-10).
//!
//! Fixtures are local only: a hand-rolled `127.0.0.1:0`
//! recording stub, in-memory SQLite, secrets minted
//! through an injected `LocalEncryptedProvider`, and a
//! temp local git repo reached through a PATH `git` shim.
//! Zero external network. Rig mirrors `phase42_worker` /
//! `phase41_grant_routes`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use paperclip_db::{NewSecret, NewToolApplication, NewToolConnection, Store};
use paperclip_server::auth::sha256_hex;
use paperclip_server::services::secrets::{LocalEncryptedProvider, SecretProvider};
use paperclip_server::services::skill_source_worker::{SkillWorkerDeps, tick_once};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const PAST: &str = "2000-01-01T00:00:00.000Z";
const TREE_SHA: &str = "1111111111111111111111111111111111111111";
const OTHER_TREE_SHA: &str = "2222222222222222222222222222222222222222";
const SHARED_TOKEN: &str = "shared-token-43";
const GRANT_TOKEN: &str = "grant-token-43";
const GITHUB_CONFIG: &str = r#"{"sourceTemplateKey":"github"}"#;

/// The snapshot opener's process-wide download slot admits
/// fewer concurrent opens than parallel scan tests.
static SCAN_SERIAL: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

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

/// Repo info + `main` commit (probe + resolve, with tree);
/// the grant token is denied with 401 when `deny_grant`.
fn github_responder(head_sha: String, deny_grant: bool) -> Responder {
    Arc::new(move |path: &str, auth: Option<&str>| {
        if deny_grant && auth == Some(format!("Bearer {}", GRANT_TOKEN).as_str()) {
            return (401, "{}".to_string());
        }
        let lower = path.to_ascii_lowercase();
        if lower == "/repos/owner/repo" {
            (
                200,
                r#"{"id":4242,"full_name":"owner/repo","default_branch":"main"}"#.to_string(),
            )
        } else if lower == "/repos/owner/repo/commits/main" {
            (
                200,
                format!(r#"{{"sha":"{head_sha}","commit":{{"tree":{{"sha":"{TREE_SHA}"}}}}}}"#),
            )
        } else if lower.starts_with("/repos/") && lower.contains("/commits/") {
            (404, "{}".to_string())
        } else {
            (200, "{}".to_string())
        }
    })
}

// ---- local git repo + PATH shim (two commits) -------------------------

struct GitFixture {
    sha1: String,
    sha2: String,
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

fn rev_parse(git: &Path, repo: &Path) -> String {
    let output = std::process::Command::new(git)
        .args(["rev-parse", "HEAD"])
        .current_dir(repo)
        .output()
        .expect("rev-parse");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn git_fixture() -> &'static GitFixture {
    GIT_FIXTURE.get_or_init(|| {
        let real_git = find_real_git();
        let root = std::env::temp_dir().join(format!(
            "paperclip-phase43-e2e-fixture-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("alpha")).expect("repo dirs");
        let skill = |title: &str| {
            format!("---\nname: Test Skill\ndescription: A test skill.\n---\n\n# {title}\n")
        };
        std::fs::write(repo.join("alpha/SKILL.md"), skill("Alpha v1")).expect("alpha v1");
        run_git_raw(&real_git, &repo, &["init", "-b", "main", "--quiet"]);
        run_git_raw(&real_git, &repo, &["add", "-A"]);
        run_git_raw(
            &real_git,
            &repo,
            &[
                "-c",
                "user.name=Phase43 Test",
                "-c",
                "user.email=phase43@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "fixture-1",
            ],
        );
        let sha1 = rev_parse(&real_git, &repo);
        std::fs::write(repo.join("alpha/SKILL.md"), skill("Alpha v2")).expect("alpha v2");
        run_git_raw(&real_git, &repo, &["add", "-A"]);
        run_git_raw(
            &real_git,
            &repo,
            &[
                "-c",
                "user.name=Phase43 Test",
                "-c",
                "user.email=phase43@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "fixture-2",
            ],
        );
        let sha2 = rev_parse(&real_git, &repo);
        assert_eq!(sha1.len(), 40, "sha1: {sha1}");
        assert_eq!(sha2.len(), 40, "sha2: {sha2}");
        assert_ne!(sha1, sha2);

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
        // SAFETY: runs once inside OnceLock::get_or_init.
        unsafe {
            std::env::set_var("PATH", std::env::join_paths(paths).expect("join PATH"));
        }
        GitFixture { sha1, sha2 }
    })
}

// ---- store fixtures -----------------------------------------------------

fn test_provider() -> Arc<dyn SecretProvider> {
    Arc::new(LocalEncryptedProvider::from_master_key(&[43u8; 32]))
}

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_member(store: &Store, company_id: Uuid, slug: &str) -> (Uuid, String) {
    let user = store
        .create_user(
            &format!("User {slug}"),
            &format!("{slug}@example.test"),
            None,
        )
        .await
        .expect("create user");
    store
        .ensure_membership(company_id, "user", &user.id.to_string(), Some("member"))
        .await
        .expect("membership");
    (user.id, user.id.to_string())
}

/// Shared-policy connection with a DISTINCT shared binding
/// secret (the grant must win over it everywhere).
async fn wired_connection(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    company_id: Uuid,
) -> Uuid {
    let unique = Uuid::new_v4();
    let app_id = Uuid::new_v4();
    let conn_id = Uuid::new_v4();
    store
        .create_tool_connection(
            company_id,
            &NewToolConnection {
                id: conn_id,
                application_id: app_id,
                application_to_create: Some(NewToolApplication {
                    id: app_id,
                    application_key: Some(format!("app-43-{unique}")),
                    name: format!("App 43 {unique}"),
                    type_: "rest_api".to_owned(),
                }),
                name: format!("Conn 43 {unique}"),
                uid: format!("app-43-{unique}/conn-{unique}"),
                connection_kind: "managed".to_owned(),
                connection_purpose: "tool".to_owned(),
                ownership: "customer".to_owned(),
                transport: "rest_api".to_owned(),
                auth_kind: "none".to_owned(),
                credential_policy: "shared".to_owned(),
                status: "active".to_owned(),
                enabled: true,
                agent_instructions: None,
                config: GITHUB_CONFIG.to_owned(),
                transport_config: "{}".to_owned(),
                credential_refs: "[]".to_owned(),
                credential_secret_refs: "[]".to_owned(),
                created_by_agent_id: None,
                created_by_user_id: Some("user-1".to_owned()),
            },
        )
        .await
        .expect("create connection");
    let ciphertext = provider
        .encrypt(&company_id.to_string(), SHARED_TOKEN)
        .expect("encrypt fixture");
    let secret_id = store
        .create_secret_wide(NewSecret {
            company_id,
            name: "s-shared-43".to_owned(),
            key: Some("s-shared-43".to_owned()),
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
            value_sha256: sha256_hex(SHARED_TOKEN),
            fingerprint_sha256: sha256_hex(&ciphertext),
        })
        .await
        .expect("seed shared secret")
        .id;
    sqlx::query(
        "INSERT INTO company_secret_bindings \
         (id, company_id, secret_id, target_type, target_id, config_path, \
          version_selector, required, label, projection_class, \
          projection_allowlist_key, created_at, updated_at) \
         VALUES (?, ?, ?, 'tool_connection', ?, 'oauth.access_token', 'latest', 1, NULL, 'unclassified', NULL, \
          '2026-12-09T00:00:00.000Z', '2026-12-09T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(secret_id.to_string())
    .bind(conn_id.to_string())
    .execute(store.pool())
    .await
    .expect("insert binding");
    conn_id
}

/// Seeds the member's user-scope grant secret + user grant
/// row pinned to the connection.
async fn seed_user_grant(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    company_id: Uuid,
    conn_id: Uuid,
    member_text: &str,
) {
    let ciphertext = provider
        .encrypt(&company_id.to_string(), GRANT_TOKEN)
        .expect("encrypt fixture");
    sqlx::query(
        "INSERT OR IGNORE INTO user_secret_definitions \
         (id, company_id, key, name, created_at, updated_at) \
         VALUES ('def-43', ?, 'def-43', 'def-43', '2026-12-09T00:00:00.000Z', '2026-12-09T00:00:00.000Z')",
    )
    .bind(company_id.to_string())
    .execute(store.pool())
    .await
    .expect("seed definition");
    sqlx::query(
        "INSERT OR IGNORE INTO user_secret_declarations \
         (id, company_id, user_secret_definition_id, target_type, target_id, \
          config_path, env_key, created_at, updated_at) \
         VALUES ('decl-43', ?, 'def-43', 'tool_connection', ?, 'oauth.access_token', \
          'GH_TOKEN', '2026-12-09T00:00:00.000Z', '2026-12-09T00:00:00.000Z')",
    )
    .bind(company_id.to_string())
    .bind(conn_id.to_string())
    .execute(store.pool())
    .await
    .expect("seed declaration");
    let secret_id = store
        .create_secret_wide(NewSecret {
            company_id,
            name: "s-grant-43".to_owned(),
            key: Some("s-grant-43".to_owned()),
            scope: "user".to_owned(),
            ciphertext: ciphertext.clone(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: Some("local_encrypted".to_owned()),
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: Some(member_text.to_owned()),
            user_secret_definition_id: Some("def-43".to_owned()),
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: sha256_hex(GRANT_TOKEN),
            fingerprint_sha256: sha256_hex(&ciphertext),
        })
        .await
        .expect("seed grant secret")
        .id;
    let refs = format!(
        r#"[{{"secretId":"{secret_id}","versionSelector":"latest","configPath":"oauth.access_token"}}]"#
    );
    sqlx::query(
        "INSERT INTO connection_grants \
         (id, company_id, connection_id, kind, subject_user_id, \
          credential_secret_refs, status, is_default, created_at, updated_at) \
         VALUES ('grant-43', ?, ?, 'user', ?, ?, 'active', 0, \
          '2026-12-09T00:00:00.000Z', '2026-12-09T00:00:00.000Z')",
    )
    .bind(company_id.to_string())
    .bind(conn_id.to_string())
    .bind(member_text)
    .bind(refs)
    .execute(store.pool())
    .await
    .expect("seed grant");
}

async fn seed_due_source(
    store: &Store,
    company_id: Uuid,
    member_text: String,
    conn_id: Uuid,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO company_skill_sources (id, company_id, access_scope, \
         repository_url, full_name, tracking_ref, package_mode, \
         excluded_folders, enabled, automatic_updates, import_new_skills, \
         next_sync_at, revision, failure_count, repository_id, \
         last_scan_commit, last_scan_tree_sha, automatic_budget_bytes, \
         automatic_budget_at, refresh_user_id, refresh_agent_id, \
         refresh_local_trusted, refresh_grant_id, connection_id, created_at) \
         VALUES (?, ?, 'company', ?, \
         'owner/repo', 'main', 'skills', '[]', 1, 1, 1, ?, 3, 0, '4242', \
         ?, ?, 400000000, ?, ?, NULL, 0, 'grant-43', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind("https://github.com/owner/repo")
    .bind(PAST)
    .bind(git_fixture().sha1.as_str())
    .bind(OTHER_TREE_SHA)
    .bind(PAST)
    .bind(member_text)
    .bind(conn_id.to_string())
    .bind(PAST)
    .execute(store.pool())
    .await
    .expect("seed source");
    id
}

async fn stub_deps(
    deny_grant: bool,
) -> (
    SkillWorkerDeps,
    Arc<Mutex<Vec<Recorded>>>,
    Arc<dyn SecretProvider>,
) {
    let (base_url, recorded) =
        spawn_stub(github_responder(git_fixture().sha2.clone(), deny_grant)).await;
    let provider = test_provider();
    let deps = SkillWorkerDeps {
        shared: paperclip_server::services::skill_github_http::SharedGitHubDeps::new(),
        base_url,
        audit: Arc::new(paperclip_server::services::skill_audit::LocalSkillAudit),
        provider: Some(Arc::clone(&provider)),
    };
    (deps, recorded, provider)
}

#[tokio::test]
async fn grant_pinned_due_source_probe_and_scan_share_grant_triple() {
    // True e2e (E43-9/E43-10): changed-head due source
    // pinned to (connection, user grant) — checkCommit
    // probe succeeds with the grant token, the SAME triple
    // rotates first for the scan (pair-rotate), publish
    // stamps the pair, entries land. Events: probe decrypt
    // + scan decrypt = 2 (lazy per-attempt resolution).
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let (deps, recorded, provider) = stub_deps(false).await;
    let company_id = make_company(&store, "G43").await;
    let (_member, member_text) = make_member(&store, company_id, "g43").await;
    let conn_id = wired_connection(&store, &provider, company_id).await;
    seed_user_grant(&store, &provider, company_id, conn_id, &member_text).await;
    let source_id = seed_due_source(&store, company_id, member_text, conn_id).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 1);
    assert_eq!(outcome.imported, 0);

    let hits = recorded.lock().unwrap().clone();
    assert!(!hits.is_empty(), "probe + scan hits expected");
    assert!(
        hits.iter()
            .any(|h| h.path == "/repos/owner/repo/commits/main"),
        "checkCommit probe ran: {:?}",
        hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>()
    );
    let expected_auth = format!("Bearer {}", GRANT_TOKEN);
    for hit in &hits {
        assert_eq!(
            hit.authorization.as_deref(),
            Some(expected_auth.as_str()),
            "path {} must carry the grant token, never the shared token",
            hit.path
        );
    }
    let events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM secret_access_events WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("events");
    assert_eq!(events, 2, "probe decrypt + scan decrypt");

    let (revision, last_error, lease_token): (i64, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT revision, last_error, lease_token \
             FROM company_skill_sources WHERE id = ?",
        )
        .bind(source_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("source row");
    assert_eq!(revision, 4, "changed head publishes revision+1");
    assert_eq!(last_error, None);
    assert_eq!(lease_token, None);
    let (stamp_conn, stamp_grant): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT connection_id, refresh_grant_id FROM company_skill_sources WHERE id = ?",
    )
    .bind(source_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("source stamp");
    assert_eq!(stamp_conn.as_deref(), Some(conn_id.to_string().as_str()));
    assert_eq!(stamp_grant.as_deref(), Some("grant-43"));
    let entries = store
        .list_skill_source_entries(company_id, source_id)
        .await
        .expect("entries");
    assert!(!entries.is_empty(), "published entries");
}

#[tokio::test]
async fn grant_pinned_due_source_denied_probe_falls_through_to_stamp() {
    // Probe fallthrough for grant candidates (E43-7): the
    // stub 401s the grant token — the probe loop falls
    // through the (single) grant descriptor, exhausts, and
    // stamps the denied failure via N6 with zero shared-
    // token use and no publish.
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let (deps, recorded, provider) = stub_deps(true).await;
    let company_id = make_company(&store, "G43D").await;
    let (_member, member_text) = make_member(&store, company_id, "g43d").await;
    let conn_id = wired_connection(&store, &provider, company_id).await;
    seed_user_grant(&store, &provider, company_id, conn_id, &member_text).await;
    let source_id = seed_due_source(&store, company_id, member_text, conn_id).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 0);
    let hits = recorded.lock().unwrap().clone();
    assert!(!hits.is_empty(), "probe attempts reached the stub");
    let expected_auth = format!("Bearer {}", GRANT_TOKEN);
    for hit in &hits {
        assert_eq!(
            hit.authorization.as_deref(),
            Some(expected_auth.as_str()),
            "path {} must carry only the grant token",
            hit.path
        );
    }
    let (revision, last_error, lease_token, failure_count): (
        i64,
        Option<String>,
        Option<String>,
        i64,
    ) = sqlx::query_as(
        "SELECT revision, last_error, lease_token, failure_count \
         FROM company_skill_sources WHERE id = ?",
    )
    .bind(source_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("source row");
    assert_eq!(revision, 3, "no publish on denied probe");
    assert_eq!(
        last_error.as_deref(),
        Some(
            "GitHub denied repository access. Reconnect GitHub or choose an authorized connection."
        )
    );
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 1);
    // GAP-FIX probe force-retry pinned: exactly one denied
    // retry — 2 probe hits (repo path, 401 twice), 2 decrypt
    // events (initial + re-resolve), then exhaustion.
    assert_eq!(hits.len(), 2, "probe attempt + one denied retry");
    let events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM secret_access_events WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("events");
    assert_eq!(events, 2, "probe decrypt + retry decrypt");
    let entries = store
        .list_skill_source_entries(company_id, source_id)
        .await
        .expect("entries");
    assert!(entries.is_empty());
}

#[tokio::test]
async fn grant_probe_denied_retry_recovers_and_scans() {
    // GAP-FIX MEDIUM (probe force-retry): the stub 401s the
    // FIRST grant-token hit only — the worker checkCommit
    // probe re-resolves the pinned grant candidate fresh
    // once and restarts, the probe succeeds, and the scan
    // publishes through the same triple. Without the retry
    // the probe exhausts and stamps the denied failure.
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let denied_once = Arc::new(AtomicBool::new(false));
    let inner = github_responder(git_fixture().sha2.clone(), false);
    let respond: Responder = Arc::new(move |path, auth| {
        if auth == Some(format!("Bearer {GRANT_TOKEN}").as_str())
            && !denied_once.swap(true, Ordering::SeqCst)
        {
            return (401, "{}".to_string());
        }
        inner(path, auth)
    });
    let (base_url, recorded) = spawn_stub(respond).await;
    let provider = test_provider();
    let deps = SkillWorkerDeps {
        shared: paperclip_server::services::skill_github_http::SharedGitHubDeps::new(),
        base_url,
        audit: Arc::new(paperclip_server::services::skill_audit::LocalSkillAudit),
        provider: Some(Arc::clone(&provider)),
    };
    let company_id = make_company(&store, "G43PR").await;
    let (_member, member_text) = make_member(&store, company_id, "g43pr").await;
    let conn_id = wired_connection(&store, &provider, company_id).await;
    seed_user_grant(&store, &provider, company_id, conn_id, &member_text).await;
    let source_id = seed_due_source(&store, company_id, member_text, conn_id).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 1, "probe retry recovered the scan");
    assert_eq!(outcome.imported, 0);
    let hits = recorded.lock().unwrap().clone();
    let expected_auth = format!("Bearer {GRANT_TOKEN}");
    for hit in &hits {
        assert_eq!(
            hit.authorization.as_deref(),
            Some(expected_auth.as_str()),
            "path {} must carry only the grant token",
            hit.path
        );
    }
    let repo_hits = hits
        .iter()
        .filter(|h| h.path == "/repos/owner/repo")
        .count();
    // Denied repo probe + fresh retry + scan resolve.
    assert_eq!(repo_hits, 3, "denied probe + retry + scan resolve");
    let events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM secret_access_events WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("events");
    assert_eq!(events, 3, "probe + probe-retry + scan decrypts");
    let (stamp_conn, stamp_grant): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT connection_id, refresh_grant_id FROM company_skill_sources WHERE id = ?",
    )
    .bind(source_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("source stamp");
    assert_eq!(stamp_conn.as_deref(), Some(conn_id.to_string().as_str()));
    assert_eq!(stamp_grant.as_deref(), Some("grant-43"));
}
