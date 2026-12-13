//! Phase 42 SVC-lane worker end-to-end tests (contract
//! `docs/plans/2026-12-09-phase42-contract.md` section 7):
//! offline `tick_once` over bound-stub + temp-git
//! fixtures — pinned-secret binding happy path,
//! existing-source link-only, due changed/unchanged/
//! identity arms, lease contention, grant-pinned rows
//! (Phase 43: valid grants succeed, revoked fail closed,
//! agent-kind authorize-pass/resolve-fail-closed B3 pin),
//! initial-budget drain, provider-None stamps,
//! agent-source authorize deny.
//!
//! Fixtures are local only: a hand-rolled `127.0.0.1:0`
//! recording stub, in-memory SQLite, secrets minted
//! through an injected `LocalEncryptedProvider` (never
//! the process global), and a temp local git repo (two
//! commits) reached through a PATH `git` shim. Zero
//! external network.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use paperclip_db::{
    NewSecret, NewToolApplication, NewToolConnection, SKILL_WORK_CAPACITY_BYTES,
    SKILL_WORK_RESERVATION_BYTES, Store,
};
use paperclip_server::auth::sha256_hex;
use paperclip_server::services::secrets::{LocalEncryptedProvider, SecretProvider};
use paperclip_server::services::skill_source_worker::{SkillWorkerDeps, tick_once};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const PAST: &str = "2000-01-01T00:00:00.000Z";
const TREE_SHA: &str = "1111111111111111111111111111111111111111";
const OTHER_TREE_SHA: &str = "2222222222222222222222222222222222222222";
const CONN_TOKEN: &str = "conn-token-42";
const GITHUB_CONFIG: &str = r#"{"sourceTemplateKey":"github"}"#;

/// The snapshot opener's process-wide download slot admits
/// fewer concurrent opens than parallel scan tests, so
/// scan-bearing tests serialize on this lock.
static SCAN_SERIAL: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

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

/// GitHub API shapes: repo info (parameterized id), the
/// `main` commit (probe + resolve, with tree), provider
/// failure mode (500 on any `/repos/` path).
fn github_responder(repo_id: u64, head_sha: String, fail_provider: bool) -> Responder {
    Arc::new(move |path: &str, _auth: Option<&str>| {
        let lower = path.to_ascii_lowercase();
        if fail_provider && lower.starts_with("/repos/") {
            (500, "{}".to_string())
        } else if lower == "/repos/owner/repo" {
            (
                200,
                format!(r#"{{"id":{repo_id},"full_name":"owner/repo","default_branch":"main"}}"#),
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

fn recorded_paths(recorded: &Arc<Mutex<Vec<Recorded>>>) -> Vec<String> {
    recorded
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.path.clone())
        .collect()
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
            "paperclip-phase42-e2e-fixture-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("alpha")).expect("repo dirs");
        std::fs::create_dir_all(repo.join("beta")).expect("repo dirs");
        let skill = |title: &str| {
            format!("---\nname: Test Skill\ndescription: A test skill.\n---\n\n# {title}\n")
        };
        std::fs::write(repo.join("alpha/SKILL.md"), skill("Alpha v1")).expect("alpha v1");
        std::fs::write(repo.join("beta/SKILL.md"), skill("Beta")).expect("beta");
        run_git_raw(&real_git, &repo, &["init", "-b", "main", "--quiet"]);
        run_git_raw(&real_git, &repo, &["add", "-A"]);
        run_git_raw(
            &real_git,
            &repo,
            &[
                "-c",
                "user.name=Phase42 Test",
                "-c",
                "user.email=phase42@example.invalid",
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
                "user.name=Phase42 Test",
                "-c",
                "user.email=phase42@example.invalid",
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
        // SAFETY: runs once inside OnceLock::get_or_init;
        // concurrent PATH readers resolve git either way.
        unsafe {
            std::env::set_var("PATH", std::env::join_paths(paths).expect("join PATH"));
        }
        GitFixture { sha1, sha2 }
    })
}

// ---- deps + store fixtures --------------------------------------------

fn test_provider() -> Arc<dyn SecretProvider> {
    Arc::new(LocalEncryptedProvider::from_master_key(&[9u8; 32]))
}

fn make_deps(base_url: String, provider: Option<Arc<dyn SecretProvider>>) -> SkillWorkerDeps {
    SkillWorkerDeps {
        shared: paperclip_server::services::skill_github_http::SharedGitHubDeps::new(),
        base_url,
        audit: Arc::new(paperclip_server::services::skill_audit::LocalSkillAudit),
        provider,
    }
}

async fn stub_deps(
    repo_id: u64,
    fail_provider: bool,
) -> (SkillWorkerDeps, Arc<Mutex<Vec<Recorded>>>) {
    let (base_url, recorded) = spawn_stub(github_responder(
        repo_id,
        git_fixture().sha2.clone(),
        fail_provider,
    ))
    .await;
    (make_deps(base_url, Some(test_provider())), recorded)
}

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_project(store: &Store, company_id: Uuid) -> Uuid {
    store
        .create_project(company_id, None, "Proj", None)
        .await
        .expect("create project")
        .id
}

async fn make_member(store: &Store, company_id: Uuid, slug: &str, role: &str) -> (Uuid, String) {
    let user = store
        .create_user(
            &format!("User {slug}"),
            &format!("{slug}@example.test"),
            None,
        )
        .await
        .expect("create user");
    store
        .ensure_membership(company_id, "user", &user.id.to_string(), Some(role))
        .await
        .expect("membership");
    (user.id, user.id.to_string())
}

struct BindingSeed<'a> {
    repository_url: &'a str,
    tracking_ref: Option<&'a str>,
    connection_id: Option<Uuid>,
    refresh_grant_id: Option<&'a str>,
    refresh_user_id: Option<&'a str>,
    refresh_agent_id: Option<&'a str>,
    refresh_local_trusted: bool,
}

async fn seed_binding(
    store: &Store,
    company_id: Uuid,
    project_id: Uuid,
    seed: &BindingSeed<'_>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_skill_sources (id, company_id, project_id, \
         workspace_id, source_id, repository_url, tracking_ref, active, \
         status, next_sync_at, lease_token, lease_expires_at, last_error, \
         refresh_user_id, refresh_agent_id, refresh_local_trusted, \
         connection_id, refresh_grant_id, created_at) \
         VALUES (?, ?, ?, NULL, NULL, ?, ?, 1, 'pending', ?, NULL, \
         NULL, NULL, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(seed.repository_url)
    .bind(seed.tracking_ref)
    .bind(PAST)
    .bind(seed.refresh_user_id)
    .bind(seed.refresh_agent_id)
    .bind(i64::from(seed.refresh_local_trusted))
    .bind(seed.connection_id.map(|id| id.to_string()))
    .bind(seed.refresh_grant_id)
    .bind(PAST)
    .execute(store.pool())
    .await
    .expect("seed binding");
    id
}

fn board_binding_seed() -> BindingSeed<'static> {
    BindingSeed {
        repository_url: "https://github.com/owner/repo",
        tracking_ref: None,
        connection_id: None,
        refresh_grant_id: None,
        refresh_user_id: Some("board-user-1"),
        refresh_agent_id: None,
        refresh_local_trusted: true,
    }
}

struct SourceSeed {
    repository_url: &'static str,
    repository_id: Option<&'static str>,
    last_scan_commit: Option<String>,
    last_scan_tree_sha: Option<&'static str>,
    refresh_user_id: Option<String>,
    refresh_agent_id: Option<String>,
    refresh_grant_id: Option<&'static str>,
    connection_id: Option<Uuid>,
    revision: i64,
    automatic_budget_bytes: i64,
}

fn base_source_seed(refresh_user_id: String) -> SourceSeed {
    SourceSeed {
        repository_url: "https://github.com/owner/repo",
        repository_id: Some("4242"),
        last_scan_commit: Some(git_fixture().sha1.clone()),
        last_scan_tree_sha: Some(OTHER_TREE_SHA),
        refresh_user_id: Some(refresh_user_id),
        refresh_agent_id: None,
        refresh_grant_id: None,
        connection_id: None,
        revision: 3,
        automatic_budget_bytes: 400_000_000,
    }
}

async fn seed_source(store: &Store, company_id: Uuid, seed: &SourceSeed) -> Uuid {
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
         'owner/repo', 'main', 'skills', '[]', 1, 1, 1, ?, ?, 0, ?, \
         ?, ?, ?, ?, ?, ?, 0, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(seed.repository_url)
    .bind(PAST)
    .bind(seed.revision)
    .bind(seed.repository_id)
    .bind(seed.last_scan_commit.as_deref())
    .bind(seed.last_scan_tree_sha)
    .bind(seed.automatic_budget_bytes)
    .bind(PAST)
    .bind(seed.refresh_user_id.as_deref())
    .bind(seed.refresh_agent_id.as_deref())
    .bind(seed.refresh_grant_id)
    .bind(seed.connection_id.map(|id| id.to_string()))
    .bind(PAST)
    .execute(store.pool())
    .await
    .expect("seed source");
    id
}

async fn source_row(
    store: &Store,
    company_id: Uuid,
    source_id: Uuid,
) -> (
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
) {
    sqlx::query_as(
        "SELECT revision, last_error, lease_token, last_scan_commit, \
         failure_count, next_sync_at FROM company_skill_sources \
         WHERE company_id = ? AND id = ?",
    )
    .bind(company_id.to_string())
    .bind(source_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("source row")
}

async fn wired_connection(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    company_id: Uuid,
    tag: &str,
    plaintext: &str,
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
        .encrypt(&company_id.to_string(), plaintext)
        .expect("encrypt fixture");
    let secret_id = store
        .create_secret_wide(NewSecret {
            company_id,
            name: format!("s-{tag}"),
            key: Some(format!("s-{tag}")),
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

/// Phase 43: seed a user-scope secret owned by one user,
/// with the definition and the declaration its connection
/// needs to consume it.
#[allow(clippy::too_many_arguments)]
async fn seed_user_grant_secret(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    company_id: Uuid,
    plaintext: &str,
    name: &str,
    owner_user_id: &str,
    definition_id: &str,
    connection_id: Uuid,
) -> Uuid {
    let ciphertext = provider
        .encrypt(&company_id.to_string(), plaintext)
        .expect("encrypt fixture");
    sqlx::query(
        "INSERT OR IGNORE INTO user_secret_definitions \
         (id, company_id, key, name, created_at, updated_at) \
         VALUES (?, ?, ?, ?, '2026-12-09T00:00:00.000Z', '2026-12-09T00:00:00.000Z')",
    )
    .bind(definition_id)
    .bind(company_id.to_string())
    .bind(definition_id)
    .bind(definition_id)
    .execute(store.pool())
    .await
    .expect("seed definition");
    sqlx::query(
        "INSERT INTO user_secret_declarations \
         (id, company_id, user_secret_definition_id, target_type, target_id, \
          config_path, env_key, created_at, updated_at) \
         VALUES (?, ?, ?, 'tool_connection', ?, 'oauth.access_token', 'GH_TOKEN', \
          '2026-12-09T00:00:00.000Z', '2026-12-09T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(definition_id)
    .bind(connection_id.to_string())
    .execute(store.pool())
    .await
    .expect("seed declaration");
    store
        .create_secret_wide(NewSecret {
            company_id,
            name: name.to_owned(),
            key: Some(name.to_owned()),
            scope: "user".to_owned(),
            ciphertext: ciphertext.clone(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: Some("local_encrypted".to_owned()),
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: Some(owner_user_id.to_owned()),
            user_secret_definition_id: Some(definition_id.to_owned()),
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: sha256_hex(plaintext),
            fingerprint_sha256: sha256_hex(&ciphertext),
        })
        .await
        .expect("seed user grant secret")
        .id
}

/// Phase 43: raw-insert one `connection_grants` row (0057).
#[allow(clippy::too_many_arguments)]
async fn seed_grant(
    store: &Store,
    company_id: Uuid,
    connection_id: Uuid,
    grant_id: &str,
    kind: &str,
    subject_user_id: Option<&str>,
    subject_agent_id: Option<String>,
    credential_secret_refs: &str,
    status: &str,
) {
    sqlx::query(
        "INSERT INTO connection_grants \
         (id, company_id, connection_id, kind, subject_user_id, \
          subject_agent_id, credential_secret_refs, status, is_default, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, \
          '2026-12-09T00:00:00.000Z', '2026-12-09T00:00:00.000Z')",
    )
    .bind(grant_id)
    .bind(company_id.to_string())
    .bind(connection_id.to_string())
    .bind(kind)
    .bind(subject_user_id)
    .bind(subject_agent_id)
    .bind(credential_secret_refs)
    .bind(status)
    .execute(store.pool())
    .await
    .expect("seed grant");
}

fn grant_refs_json(secret_id: Uuid) -> String {
    format!(
        r#"[{{"secretId":"{secret_id}","versionSelector":"latest","configPath":"oauth.access_token"}}]"#
    )
}

fn fmt_local(value: time::OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("format stamp")
}

fn parse_local(text: &str) -> time::OffsetDateTime {
    time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
        .expect("parse stamp")
}

#[tokio::test]
async fn pinned_secret_binding_happy_path_scans_links_and_settles() {
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "E1").await;
    let project_id = make_project(&store, company_id).await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "e1", "member").await;
    let provider = test_provider();
    let conn_id = wired_connection(&store, &provider, company_id, "e1", CONN_TOKEN).await;
    let binding_seed = BindingSeed {
        connection_id: Some(conn_id),
        refresh_user_id: Some(user_id_text.as_str()),
        refresh_local_trusted: false,
        ..board_binding_seed()
    };
    let binding_id = seed_binding(&store, company_id, project_id, &binding_seed).await;
    let (mut deps, recorded) = stub_deps(4242, false).await;
    deps.provider = Some(provider);

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.imported, 1);
    assert_eq!(outcome.checked, 0);

    // Bearer at the stub is the connection secret on every hit.
    let hits = recorded.lock().unwrap().clone();
    assert!(!hits.is_empty(), "expected scan hits at the stub");
    let expected_auth = format!("Bearer {CONN_TOKEN}");
    for hit in &hits {
        assert_eq!(
            hit.authorization.as_deref(),
            Some(expected_auth.as_str()),
            "path {}",
            hit.path
        );
    }
    // Exactly one secret access event (one decrypt).
    let events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM secret_access_events WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("events");
    assert_eq!(events, 1);

    // Binding linked, lease cleared, failures reset.
    let (status, source_id, lease_token, failure_count): (
        String,
        Option<String>,
        Option<String>,
        i64,
    ) = sqlx::query_as(
        "SELECT status, source_id, lease_token, failure_count \
             FROM project_skill_sources WHERE id = ?",
    )
    .bind(binding_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("binding row");
    assert_eq!(status, "ready");
    let source_id = source_id.expect("linked source");
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 0);

    // Source published with the pinned connection stamp and
    // a null grant (B1 deferred, E42-5).
    let (stamp_conn, stamp_grant, revision): (Option<String>, Option<String>, i64) =
        sqlx::query_as(
            "SELECT connection_id, refresh_grant_id, revision \
             FROM company_skill_sources WHERE id = ?",
        )
        .bind(&source_id)
        .fetch_one(store.pool())
        .await
        .expect("source row");
    assert_eq!(stamp_conn.as_deref(), Some(conn_id.to_string().as_str()));
    assert_eq!(stamp_grant, None);
    assert!(revision >= 1, "revision {revision}");
    let source_uuid = Uuid::parse_str(&source_id).expect("source uuid");
    let entries = store
        .list_skill_source_entries(company_id, source_uuid)
        .await
        .expect("entries");
    assert!(!entries.is_empty(), "published entries");

    // Initial bucket: charged 128MiB, then settled refund
    // landed (available back above charge-only level).
    let available: i64 = sqlx::query_scalar(
        "SELECT available_bytes FROM company_skill_import_budgets WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("budget row");
    assert!(
        available > SKILL_WORK_CAPACITY_BYTES - SKILL_WORK_RESERVATION_BYTES,
        "settled refund expected, available={available}"
    );
    assert!(available <= SKILL_WORK_CAPACITY_BYTES);
}

#[tokio::test]
async fn existing_source_link_only_second_binding_shares_source() {
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "E2").await;
    let project_a = make_project(&store, company_id).await;
    let project_b = store
        .create_project(company_id, None, "Proj B", None)
        .await
        .expect("project b")
        .id;
    let mut seed = board_binding_seed();
    seed.tracking_ref = Some("main");
    let binding_a = seed_binding(&store, company_id, project_a, &seed).await;
    let binding_b = seed_binding(&store, company_id, project_b, &seed).await;
    let (deps, _recorded) = stub_deps(4242, false).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.imported, 2);

    let sources: Vec<(String, i64)> =
        sqlx::query_as("SELECT id, revision FROM company_skill_sources WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_all(store.pool())
            .await
            .expect("sources");
    assert_eq!(sources.len(), 1, "one published source");
    assert_eq!(sources[0].1, 1, "no second publish revision");
    for binding_id in [binding_a, binding_b] {
        let (status, source_id): (String, Option<String>) =
            sqlx::query_as("SELECT status, source_id FROM project_skill_sources WHERE id = ?")
                .bind(binding_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("binding row");
        assert_eq!(status, "ready");
        assert_eq!(source_id.as_deref(), Some(sources[0].0.as_str()));
    }
}

#[tokio::test]
async fn due_changed_head_publishes_new_revision() {
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "E4").await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "e4", "member").await;
    let source_id = seed_source(&store, company_id, &base_source_seed(user_id_text)).await;
    let (deps, recorded) = stub_deps(4242, false).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 1);
    assert_eq!(outcome.imported, 0);

    let (revision, last_error, lease_token, last_commit, _fc, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 4);
    assert_eq!(last_error, None);
    assert_eq!(lease_token, None);
    assert_eq!(last_commit.as_deref(), Some(git_fixture().sha2.as_str()));
    let entries = store
        .list_skill_source_entries(company_id, source_id)
        .await
        .expect("entries");
    assert!(!entries.is_empty(), "republished entries");
    // Probe hits happened before the scan.
    let paths = recorded_paths(&recorded);
    assert!(paths.iter().any(|p| p == "/repos/owner/repo/commits/main"));
}

#[tokio::test]
async fn due_unchanged_checkcommit_fast_path_stamps_without_reserve_or_scan() {
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "E5").await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "e5", "member").await;
    let mut seed = base_source_seed(user_id_text);
    seed.last_scan_commit = Some(git_fixture().sha2.clone());
    seed.last_scan_tree_sha = Some(TREE_SHA);
    let source_id = seed_source(&store, company_id, &seed).await;
    let (deps, recorded) = stub_deps(4242, false).await;

    let before = time::OffsetDateTime::now_utc();
    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 1);
    assert_eq!(outcome.imported, 0);

    let (revision, last_error, lease_token, last_commit, failure_count, next_sync) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 3, "unchanged stamp keeps revision");
    assert_eq!(last_error, None);
    assert_eq!(lease_token, None);
    assert_eq!(last_commit.as_deref(), Some(git_fixture().sha2.as_str()));
    assert_eq!(failure_count, 0);
    let next = parse_local(&next_sync.expect("next_sync_at"));
    assert!(
        next > before && next <= before + time::Duration::minutes(6),
        "next_sync {next} not ~now+5min from {before}"
    );
    // Reserve NOT charged on the fast path.
    let budget_bytes: i64 =
        sqlx::query_scalar("SELECT automatic_budget_bytes FROM company_skill_sources WHERE id = ?")
            .bind(source_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("budget bytes");
    assert_eq!(budget_bytes, 400_000_000);
    // No publish happened.
    let entries = store
        .list_skill_source_entries(company_id, source_id)
        .await
        .expect("entries");
    assert!(entries.is_empty(), "fast path must not publish");
    // The stub saw ONLY the two probes (no download/scan).
    let paths = recorded_paths(&recorded);
    assert!(!paths.is_empty());
    for path in &paths {
        assert!(
            path == "/repos/owner/repo" || path == "/repos/owner/repo/commits/main",
            "unexpected probe/scan path {path}"
        );
    }
    // Checked activity recorded.
    let (count, details): (i64, Option<String>) = sqlx::query_as(
        "SELECT COUNT(*), MAX(details) FROM activity_log \
         WHERE company_id = ? AND action = 'company.skill_source_checked'",
    )
    .bind(company_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("activity row");
    assert_eq!(count, 1);
    assert!(
        details
            .expect("details")
            .contains(git_fixture().sha2.as_str()),
        "details carry the checked commit"
    );
}

#[tokio::test]
async fn due_identity_mismatch_stamps_and_skips_checked() {
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "E6").await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "e6", "member").await;
    let source_id = seed_source(&store, company_id, &base_source_seed(user_id_text)).await;
    let (deps, _recorded) = stub_deps(9999, false).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 0);
    let (revision, last_error, lease_token, _last_commit, failure_count, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 3);
    assert_eq!(
        last_error.as_deref(),
        Some("The repository at this URL has changed identity. Add it as a new source.")
    );
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 1);
    let entries = store
        .list_skill_source_entries(company_id, source_id)
        .await
        .expect("entries");
    assert!(entries.is_empty());
}

#[tokio::test]
async fn lease_contention_skips_both_arms() {
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "E7").await;
    let project_id = make_project(&store, company_id).await;
    let future = fmt_local(time::OffsetDateTime::now_utc() + time::Duration::hours(1));
    let binding_id = seed_binding(&store, company_id, project_id, &board_binding_seed()).await;
    sqlx::query(
        "UPDATE project_skill_sources SET lease_token = 'held-binding', \
         lease_expires_at = ? WHERE id = ?",
    )
    .bind(&future)
    .bind(binding_id.to_string())
    .execute(store.pool())
    .await
    .expect("hold binding lease");
    let (_user_id, user_id_text) = make_member(&store, company_id, "e7", "member").await;
    let source_id = seed_source(&store, company_id, &base_source_seed(user_id_text)).await;
    sqlx::query(
        "UPDATE company_skill_sources SET lease_token = 'held-source', \
         lease_expires_at = ? WHERE id = ?",
    )
    .bind(&future)
    .bind(source_id.to_string())
    .execute(store.pool())
    .await
    .expect("hold source lease");
    let (deps, recorded) = stub_deps(4242, false).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(
        outcome,
        paperclip_server::services::skill_source_worker::WorkerSweepOutcome {
            imported: 0,
            checked: 0
        }
    );

    let (status, lease_token): (String, Option<String>) =
        sqlx::query_as("SELECT status, lease_token FROM project_skill_sources WHERE id = ?")
            .bind(binding_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("binding row");
    assert_eq!(status, "pending");
    assert_eq!(lease_token.as_deref(), Some("held-binding"));

    let (_rev, last_error, lease_token, _commit, _fc, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(lease_token.as_deref(), Some("held-source"));
    assert_eq!(last_error, None);
    assert!(recorded.lock().unwrap().is_empty(), "no provider hits");
}

#[tokio::test]
async fn grant_pinned_binding_and_source_succeed_with_valid_grants() {
    // Phase 43 flip (E43-9/E43-12): grant-pinned binding AND
    // source rows with VALID user grants are scannable —
    // every stub hit carries the grant Bearer (never the
    // shared connection token), stamps carry the pinned
    // (connection, grant) pair, one access event per arm
    // (source arm takes the unchanged fast path: probe only).
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    // Binding arm (company A).
    let company_a = make_company(&store, "E8A").await;
    let project_a = make_project(&store, company_a).await;
    let (_member_a, member_a_text) = make_member(&store, company_a, "e8a", "member").await;
    let conn_a = wired_connection(&store, &provider, company_a, "e8a", CONN_TOKEN).await;
    let grant_secret_a = seed_user_grant_secret(
        &store,
        &provider,
        company_a,
        "grant-token-a",
        "s-ga",
        &member_a_text,
        "def-e8a",
        conn_a,
    )
    .await;
    seed_grant(
        &store,
        company_a,
        conn_a,
        "grant-binding",
        "user",
        Some(member_a_text.as_str()),
        None,
        &grant_refs_json(grant_secret_a),
        "active",
    )
    .await;
    let binding_seed = BindingSeed {
        connection_id: Some(conn_a),
        refresh_grant_id: Some("grant-binding"),
        refresh_user_id: Some(member_a_text.as_str()),
        refresh_local_trusted: false,
        ..board_binding_seed()
    };
    let binding_id = seed_binding(&store, company_a, project_a, &binding_seed).await;
    // Source arm (company B), checkCommit unchanged fast path.
    let company_b = make_company(&store, "E8B").await;
    let (_member_b, member_b_text) = make_member(&store, company_b, "e8b", "member").await;
    let conn_b = wired_connection(&store, &provider, company_b, "e8b", CONN_TOKEN).await;
    let grant_secret_b = seed_user_grant_secret(
        &store,
        &provider,
        company_b,
        "grant-token-b",
        "s-gb",
        &member_b_text,
        "def-e8b",
        conn_b,
    )
    .await;
    seed_grant(
        &store,
        company_b,
        conn_b,
        "grant-source",
        "user",
        Some(member_b_text.as_str()),
        None,
        &grant_refs_json(grant_secret_b),
        "active",
    )
    .await;
    let mut source_seed = base_source_seed(member_b_text);
    source_seed.refresh_grant_id = Some("grant-source");
    source_seed.connection_id = Some(conn_b);
    source_seed.last_scan_commit = Some(git_fixture().sha2.clone());
    source_seed.last_scan_tree_sha = Some(TREE_SHA);
    let source_id = seed_source(&store, company_b, &source_seed).await;
    let (mut deps, recorded) = stub_deps(4242, false).await;
    deps.provider = Some(provider);

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.imported, 1);
    assert_eq!(outcome.checked, 1);

    // Every hit carries a grant Bearer, never the shared token.
    let hits = recorded.lock().unwrap().clone();
    assert!(!hits.is_empty(), "expected probe/scan hits");
    for hit in &hits {
        let auth = hit.authorization.as_deref().unwrap_or_default();
        assert!(
            auth == format!("Bearer {}", "grant-token-a")
                || auth == format!("Bearer {}", "grant-token-b"),
            "path {} auth must be a grant token",
            hit.path
        );
    }
    for (company, expected) in [(company_a, 1i64), (company_b, 1i64)] {
        let events: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM secret_access_events WHERE company_id = ?")
                .bind(company.to_string())
                .fetch_one(store.pool())
                .await
                .expect("events");
        assert_eq!(events, expected, "company {company}");
    }

    // Binding linked and ready, lease cleared.
    let (status, source_id_text, lease_token): (String, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT status, source_id, lease_token \
             FROM project_skill_sources WHERE id = ?",
        )
        .bind(binding_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("binding row");
    assert_eq!(status, "ready");
    assert_eq!(lease_token, None);
    // Published source stamps the pinned pair.
    let published_id = source_id_text.expect("linked source");
    let (stamp_conn, stamp_grant): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT connection_id, refresh_grant_id FROM company_skill_sources WHERE id = ?",
    )
    .bind(&published_id)
    .fetch_one(store.pool())
    .await
    .expect("published row");
    assert_eq!(stamp_conn.as_deref(), Some(conn_a.to_string().as_str()));
    assert_eq!(stamp_grant.as_deref(), Some("grant-binding"));

    // Source fast path: revision kept, stamp keeps the grant.
    let (revision, last_error, lease_token, _commit, failure_count, _next) =
        source_row(&store, company_b, source_id).await;
    assert_eq!(revision, 3, "unchanged stamp keeps revision");
    assert_eq!(last_error, None);
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 0);
    let (stamp_conn, stamp_grant): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT connection_id, refresh_grant_id FROM company_skill_sources WHERE id = ?",
    )
    .bind(source_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("source row");
    assert_eq!(stamp_conn.as_deref(), Some(conn_b.to_string().as_str()));
    assert_eq!(stamp_grant.as_deref(), Some("grant-source"));
}

#[tokio::test]
async fn grant_pinned_binding_and_source_revoked_fail_closed_without_provider_hits() {
    // Phase 43 kept twin: REVOKED grants assert the Phase 42
    // fail-closed body byte-for-byte (reconnect stamp, lease
    // NULL, failure+1, zero hits, no publish/link).
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    // Binding arm (company A).
    let company_a = make_company(&store, "E8A").await;
    let project_a = make_project(&store, company_a).await;
    let (_member_a, member_a_text) = make_member(&store, company_a, "e8ra", "member").await;
    let conn_a = wired_connection(&store, &provider, company_a, "e8ra", CONN_TOKEN).await;
    let grant_secret_a = seed_user_grant_secret(
        &store,
        &provider,
        company_a,
        "grant-token-ra",
        "s-gra",
        &member_a_text,
        "def-e8ra",
        conn_a,
    )
    .await;
    seed_grant(
        &store,
        company_a,
        conn_a,
        "grant-binding",
        "user",
        Some(member_a_text.as_str()),
        None,
        &grant_refs_json(grant_secret_a),
        "revoked",
    )
    .await;
    let binding_seed = BindingSeed {
        connection_id: Some(conn_a),
        refresh_grant_id: Some("grant-binding"),
        refresh_user_id: Some(member_a_text.as_str()),
        refresh_local_trusted: false,
        ..board_binding_seed()
    };
    let binding_id = seed_binding(&store, company_a, project_a, &binding_seed).await;
    // Source arm (company B) with the checkCommit gate armed.
    let company_b = make_company(&store, "E8B").await;
    let (_member_b, member_b_text) = make_member(&store, company_b, "e8rb", "member").await;
    let conn_b = wired_connection(&store, &provider, company_b, "e8rb", CONN_TOKEN).await;
    let grant_secret_b = seed_user_grant_secret(
        &store,
        &provider,
        company_b,
        "grant-token-rb",
        "s-grb",
        &member_b_text,
        "def-e8rb",
        conn_b,
    )
    .await;
    seed_grant(
        &store,
        company_b,
        conn_b,
        "grant-source",
        "user",
        Some(member_b_text.as_str()),
        None,
        &grant_refs_json(grant_secret_b),
        "revoked",
    )
    .await;
    let mut source_seed = base_source_seed(member_b_text);
    source_seed.refresh_grant_id = Some("grant-source");
    source_seed.connection_id = Some(conn_b);
    let source_id = seed_source(&store, company_b, &source_seed).await;
    let (deps, recorded) = stub_deps(4242, false).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.imported, 0);
    assert_eq!(outcome.checked, 0);

    let (status, last_error, lease_token, failure_count): (
        String,
        Option<String>,
        Option<String>,
        i64,
    ) = sqlx::query_as(
        "SELECT status, last_error, lease_token, failure_count \
         FROM project_skill_sources WHERE id = ?",
    )
    .bind(binding_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("binding row");
    assert_eq!(status, "error");
    assert_eq!(
        last_error.as_deref(),
        Some("Reconnect an active GitHub authorization to read this repository.")
    );
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 1);

    let (revision, last_error, lease_token, _commit, failure_count, _next) =
        source_row(&store, company_b, source_id).await;
    assert_eq!(revision, 3);
    assert_eq!(
        last_error.as_deref(),
        Some("Reconnect an active GitHub authorization to read this repository.")
    );
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 1);

    // Zero provider requests of any kind (no reader built).
    assert!(
        recorded.lock().unwrap().is_empty(),
        "grant-pinned rows must not reach the provider"
    );
    let entries = store
        .list_skill_source_entries(company_b, source_id)
        .await
        .expect("entries");
    assert!(entries.is_empty());
}

#[tokio::test]
async fn due_agent_setup_with_agent_kind_grant_authorize_passes_but_resolve_fails_closed() {
    // Phase 43 B3 pin (E43-12): an agent setup WITH a
    // connection + agent-KIND grant passes authorize, but
    // resolve evaluates as the board projection and
    // agent-kind grants skip for board actors — N6 reconnect
    // stamp, zero hits (authorize-pass != scannable until B3).
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let company_id = make_company(&store, "E12").await;
    let (_member, member_text) = make_member(&store, company_id, "e12", "member").await;
    let agent_id = {
        use paperclip_domain::{AdapterType, AgentRole};
        store
            .create_agent(
                company_id,
                "E12 Agent",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &serde_json::json!({}),
                None,
                false,
            )
            .await
            .expect("agent")
            .id
    };
    // Active agent membership without a direct skill grant
    // lands platform decide on the tolerated `deny_no_grant`
    // arm, so authorize passes (E42-11 fatal-except set).
    store
        .ensure_membership(company_id, "agent", &agent_id.to_string(), Some("member"))
        .await
        .expect("agent membership");
    let conn_id = wired_connection(&store, &provider, company_id, "e12", CONN_TOKEN).await;
    let grant_secret = seed_user_grant_secret(
        &store,
        &provider,
        company_id,
        "grant-token-e12",
        "s-e12",
        &member_text,
        "def-e12",
        conn_id,
    )
    .await;
    seed_grant(
        &store,
        company_id,
        conn_id,
        "grant-agent",
        "agent",
        None,
        Some(agent_id.to_string()),
        &grant_refs_json(grant_secret),
        "active",
    )
    .await;
    let mut seed = base_source_seed(member_text);
    seed.refresh_agent_id = Some(agent_id.to_string());
    seed.refresh_grant_id = Some("grant-agent");
    seed.connection_id = Some(conn_id);
    let source_id = seed_source(&store, company_id, &seed).await;
    let (deps, recorded) = stub_deps(4242, false).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 0);
    let (revision, last_error, lease_token, _commit, failure_count, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 3);
    assert_eq!(
        last_error.as_deref(),
        Some("Reconnect an active GitHub authorization to read this repository."),
        "authorize passed; resolve failed closed"
    );
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 1);
    assert!(
        recorded.lock().unwrap().is_empty(),
        "agent-kind grant never reaches the provider for board projections"
    );
}

#[tokio::test]
async fn initial_budget_drain_limits_fifth_import_before_provider() {
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "E9").await;
    let project_id = make_project(&store, company_id).await;
    // Five bindings, distinct member callers (limiter
    // caller buckets), all provider-failing at the stub.
    let mut user_texts = Vec::new();
    for n in 0..5 {
        let (_u, user_text) = make_member(&store, company_id, &format!("e9-{n}"), "member").await;
        user_texts.push(user_text);
    }
    let mut binding_ids = Vec::new();
    for (index, user_text) in user_texts.iter().enumerate() {
        let seed = BindingSeed {
            refresh_user_id: Some(user_text.as_str()),
            refresh_local_trusted: false,
            ..board_binding_seed()
        };
        let binding_id = seed_binding(&store, company_id, project_id, &seed).await;
        // Deterministic claim order (created_at ASC).
        sqlx::query("UPDATE project_skill_sources SET created_at = ? WHERE id = ?")
            .bind(format!("2000-01-01T00:00:0{index}.000Z"))
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .expect("order binding");
        binding_ids.push(binding_id);
    }
    let (deps, recorded) = stub_deps(4242, true).await;

    let before = time::OffsetDateTime::now_utc();
    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.imported, 0);

    // Four 128MiB charges drain the 512MiB bucket to zero;
    // failures never settle.
    let available: i64 = sqlx::query_scalar(
        "SELECT available_bytes FROM company_skill_import_budgets WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("budget row");
    assert_eq!(available, 0, "initial bucket drained");

    // The provider saw exactly the four charged attempts.
    let repo_hits = recorded_paths(&recorded)
        .iter()
        .filter(|p| p.starts_with("/repos/"))
        .count();
    assert_eq!(repo_hits, 4, "fifth import limited before provider");

    for (index, binding_id) in binding_ids.iter().enumerate() {
        let (status, last_error, next_sync): (String, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT status, last_error, next_sync_at \
                 FROM project_skill_sources WHERE id = ?",
            )
            .bind(binding_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("binding row");
        assert_eq!(status, "error", "binding {index}");
        if index < 4 {
            // Provider 500 maps to the reader's generic
            // `Unprocessable` message (client-safe verbatim,
            // E42-12 step 8); the charge is retained.
            assert_eq!(
                last_error.as_deref(),
                Some("GitHub could not complete the read. Try again."),
                "binding {index}"
            );
        } else {
            assert_eq!(
                last_error.as_deref(),
                Some(
                    "Automatic repository import is temporarily limited. It will resume when work credits refill."
                ),
                "binding {index}"
            );
            // Honored retry_after_ms (900s at zero available)
            // beats the 300s backoff.
            let next = parse_local(&next_sync.expect("next_sync_at"));
            assert!(
                next >= before + time::Duration::minutes(14)
                    && next <= before + time::Duration::minutes(16),
                "limited next_sync {next} not ~now+15min from {before}"
            );
        }
    }
}

#[tokio::test]
async fn provider_none_stamps_unavailable_and_sweep_continues() {
    let store = Store::connect_memory().await.expect("memory store");
    let company_a = make_company(&store, "E10A").await;
    let project_a = make_project(&store, company_a).await;
    let binding_a = seed_binding(&store, company_a, project_a, &board_binding_seed()).await;
    let company_b = make_company(&store, "E10B").await;
    let project_b = make_project(&store, company_b).await;
    let binding_b = seed_binding(&store, company_b, project_b, &board_binding_seed()).await;
    let deps = make_deps("http://127.0.0.1:9".to_owned(), None);

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.imported, 0);
    for (company_id, binding_id) in [(company_a, binding_a), (company_b, binding_b)] {
        let (status, last_error, lease_token, failure_count): (
            String,
            Option<String>,
            Option<String>,
            i64,
        ) = sqlx::query_as(
            "SELECT status, last_error, lease_token, failure_count \
             FROM project_skill_sources WHERE id = ?",
        )
        .bind(binding_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("binding row");
        assert_eq!(status, "error", "company {company_id}");
        assert_eq!(
            last_error.as_deref(),
            Some("Skill source worker is unavailable.")
        );
        assert_eq!(lease_token, None);
        assert_eq!(failure_count, 1);
    }
}

#[tokio::test]
async fn p43_due_source_checks_setup_liveness_before_credentials() {
    use paperclip_domain::{AdapterType, AgentRole, AgentStatus};
    use paperclip_server::services::secrets::SecretResult;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingProvider {
        inner: Arc<dyn SecretProvider>,
        decrypts: AtomicUsize,
    }

    impl SecretProvider for CountingProvider {
        fn encrypt(&self, company: &str, plaintext: &str) -> SecretResult<String> {
            self.inner.encrypt(company, plaintext)
        }
        fn decrypt(&self, company: &str, stored: &str) -> SecretResult<String> {
            self.decrypts.fetch_add(1, Ordering::Relaxed);
            self.inner.decrypt(company, stored)
        }
    }

    // Record provider request attempts at the HTTP transport boundary without
    // permitting DNS traffic, socket binds or requests to any network.
    #[derive(Default)]
    struct ProviderRequests(AtomicUsize);

    impl reqwest::dns::Resolve for ProviderRequests {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Err(std::io::Error::other("fixture refuses network").into()) })
        }
    }

    let store = Store::connect_memory().await.unwrap();
    let company_id = make_company(&store, "LIVENESS").await;
    let foreign_company_id = make_company(&store, "FOREIGN").await;
    let (_, member) = make_member(&store, company_id, "source-setup", "member").await;
    let create_agent = async |company_id, name| {
        store
            .create_agent(
                company_id,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").unwrap(),
                &serde_json::json!({}),
                None,
                false,
            )
            .await
            .unwrap()
            .id
    };
    let terminated = create_agent(company_id, "Terminated").await;
    store
        .set_agent_status(terminated, AgentStatus::Terminated)
        .await
        .unwrap();
    store
        .ensure_membership(company_id, "agent", &terminated.to_string(), Some("member"))
        .await
        .unwrap();
    let foreign = create_agent(foreign_company_id, "Foreign").await;
    let provider = test_provider();
    let connection_id =
        wired_connection(&store, &provider, company_id, "liveness", CONN_TOKEN).await;
    let grant_secret = seed_user_grant_secret(
        &store,
        &provider,
        company_id,
        "user-grant-token",
        "liveness-secret",
        &member,
        "liveness",
        connection_id,
    )
    .await;
    seed_grant(
        &store,
        company_id,
        connection_id,
        "setup-grant",
        "user",
        Some(&member),
        None,
        &grant_refs_json(grant_secret),
        "active",
    )
    .await;

    let agent_denial =
        "The agent who connected this source is unavailable. Choose a GitHub connection.";
    let member_denial = "The person who connected this source no longer has company access. Choose another GitHub connection.";
    let mut sources = Vec::new();
    let (_, nonmember) = make_member(&store, foreign_company_id, "foreign-user", "member").await;
    for (url, repository_id, user, agent_id, expected) in [
        (
            "https://github.com/owner/terminated",
            "4242",
            &member,
            Some(terminated),
            agent_denial,
        ),
        (
            "https://github.com/owner/missing",
            "4243",
            &member,
            Some(Uuid::new_v4()),
            agent_denial,
        ),
        (
            "https://github.com/owner/foreign",
            "4244",
            &member,
            Some(foreign),
            agent_denial,
        ),
        (
            "https://github.com/owner/nonmember",
            "4245",
            &nonmember,
            None,
            member_denial,
        ),
    ] {
        let seed = SourceSeed {
            repository_url: url,
            repository_id: Some(repository_id),
            last_scan_commit: Some("previous-commit".to_owned()),
            last_scan_tree_sha: None,
            refresh_user_id: Some(user.clone()),
            refresh_agent_id: agent_id.map(|id| id.to_string()),
            connection_id: Some(connection_id),
            refresh_grant_id: Some("setup-grant"),
            revision: 3,
            automatic_budget_bytes: SKILL_WORK_CAPACITY_BYTES,
        };
        sources.push((seed_source(&store, company_id, &seed).await, expected));
    }

    let provider = Arc::new(CountingProvider {
        inner: provider,
        decrypts: AtomicUsize::new(0),
    });
    let requests = Arc::new(ProviderRequests::default());
    let mut deps = make_deps(
        "https://github-provider.test".to_owned(),
        Some(provider.clone()),
    );
    deps.shared.client = reqwest::Client::builder()
        .no_proxy()
        .dns_resolver(requests.clone())
        .build()
        .unwrap();
    assert_eq!(tick_once(&store, &deps).await.unwrap().checked, 0);
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (source_id, message) in sources {
        let row = store
            .get_company_skill_source_any_scope(company_id, source_id)
            .await
            .unwrap()
            .unwrap();
        actual.push((
            row.last_error,
            row.lease_token,
            row.lease_expires_at,
            row.revision,
        ));
        expected.push((Some(message.to_owned()), None, None, 3));
    }
    assert_eq!(
        (
            actual,
            provider.decrypts.load(Ordering::Relaxed),
            requests.0.load(Ordering::Relaxed)
        ),
        (expected, 0, 0),
    );
}

#[tokio::test]
async fn due_agent_setup_without_grant_denied_at_authorize() {
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "E11").await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "e11", "member").await;
    let mut seed = base_source_seed(user_id_text);
    let agent = store
        .create_agent(
            company_id,
            "Grantless setup agent",
            paperclip_domain::AgentRole::Engineer,
            &paperclip_domain::AdapterType::new("process").unwrap(),
            &serde_json::json!({}),
            None,
            false,
        )
        .await
        .unwrap();
    seed.refresh_agent_id = Some(agent.id.to_string());
    // No connection pin, no grant pin: source-arm agent
    // setups deny at authorize (E42-11), before any probe.
    let source_id = seed_source(&store, company_id, &seed).await;
    let (deps, recorded) = stub_deps(4242, false).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 0);
    let (revision, last_error, lease_token, _commit, failure_count, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 3);
    assert_eq!(
        last_error.as_deref(),
        Some("Choose a GitHub connection to authorize this agent-created repository.")
    );
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 1);
    assert!(
        recorded.lock().unwrap().is_empty(),
        "authorize precedes probes"
    );
}

#[tokio::test]
async fn binding_head_tracking_preserved_on_insert_gapfix_c_f1() {
    // GAP-FIX C-F1: a HEAD-tracked binding stores `HEAD`
    // on the inserted source, not the resolved default
    // branch (`main` here), so default-branch renames
    // keep following HEAD.
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "G1").await;
    let project_id = make_project(&store, company_id).await;
    let seed = BindingSeed {
        tracking_ref: Some("HEAD"),
        ..board_binding_seed()
    };
    let binding_id = seed_binding(&store, company_id, project_id, &seed).await;
    let (deps, _recorded) = stub_deps(4242, false).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.imported, 1);
    let source_id: Option<String> =
        sqlx::query_scalar("SELECT source_id FROM project_skill_sources WHERE id = ?")
            .bind(binding_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("binding source");
    let tracking_ref: Option<String> =
        sqlx::query_scalar("SELECT tracking_ref FROM company_skill_sources WHERE id = ?")
            .bind(source_id.expect("linked source"))
            .fetch_one(store.pool())
            .await
            .expect("source tracking");
    assert_eq!(tracking_ref.as_deref(), Some("HEAD"));
}

#[tokio::test]
async fn due_probe_missing_repo_id_stamps_identity_gapfix_c_f7() {
    // GAP-FIX C-F7: a probe repo response without `id`
    // is the upstream identity conflict, not generic.
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "G2").await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "g2", "member").await;
    let source_id = seed_source(&store, company_id, &base_source_seed(user_id_text)).await;
    let head_sha = git_fixture().sha2.clone();
    let responder: Responder = Arc::new(move |path: &str, _auth: Option<&str>| {
        let lower = path.to_ascii_lowercase();
        if lower == "/repos/owner/repo" {
            (200, "{}".to_string())
        } else if lower == "/repos/owner/repo/commits/main" {
            (
                200,
                format!(r#"{{"sha":"{head_sha}","commit":{{"tree":{{"sha":"{TREE_SHA}"}}}}}}"#),
            )
        } else {
            (200, "{}".to_string())
        }
    });
    let (base_url, _recorded) = spawn_stub(responder).await;
    let deps = make_deps(base_url, Some(test_provider()));

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 0);
    let (revision, last_error, lease_token, _commit, failure_count, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 3);
    assert_eq!(
        last_error.as_deref(),
        Some("The repository at this URL has changed identity. Add it as a new source.")
    );
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 1);
    let entries = store
        .list_skill_source_entries(company_id, source_id)
        .await
        .expect("entries");
    assert!(entries.is_empty());
}

#[tokio::test]
async fn due_probe_missing_head_sha_falls_through_to_scan_gapfix_c_f7() {
    // GAP-FIX C-F7: a probe commit response without
    // `sha` reads as changed upstream — reserve + scan
    // publish, no generic stamp.
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "G3").await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "g3", "member").await;
    let source_id = seed_source(&store, company_id, &base_source_seed(user_id_text)).await;
    // The first `/commits/main` hit is the probe (no
    // `sha`); later hits are the scan's own resolve.
    let commits_calls = Arc::new(Mutex::new(0u32));
    let head_sha = git_fixture().sha2.clone();
    let responder: Responder = Arc::new(move |path: &str, _auth: Option<&str>| {
        let lower = path.to_ascii_lowercase();
        if lower == "/repos/owner/repo" {
            (
                200,
                r#"{"id":4242,"full_name":"owner/repo","default_branch":"main"}"#.to_string(),
            )
        } else if lower == "/repos/owner/repo/commits/main" {
            let mut calls = commits_calls.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
                (200, "{}".to_string())
            } else {
                (
                    200,
                    format!(r#"{{"sha":"{head_sha}","commit":{{"tree":{{"sha":"{TREE_SHA}"}}}}}}"#),
                )
            }
        } else {
            (200, "{}".to_string())
        }
    });
    let (base_url, _recorded) = spawn_stub(responder).await;
    let deps = make_deps(base_url, Some(test_provider()));

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 1);
    let (revision, last_error, lease_token, last_commit, _fc, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 4);
    assert_eq!(last_error, None);
    assert_eq!(lease_token, None);
    assert_eq!(last_commit.as_deref(), Some(git_fixture().sha2.as_str()));
}

#[tokio::test]
async fn due_unchanged_fast_path_with_null_full_name_gapfix_c_f5() {
    // GAP-FIX C-F5: NULL stored full_name derives the
    // probe path from the repository URL; the unchanged
    // head stamps without reserve/scan (revision kept).
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "G4").await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "g4", "member").await;
    let mut seed = base_source_seed(user_id_text);
    seed.last_scan_commit = Some(git_fixture().sha2.clone());
    seed.last_scan_tree_sha = Some(TREE_SHA);
    let source_id = seed_source(&store, company_id, &seed).await;
    sqlx::query("UPDATE company_skill_sources SET full_name = NULL WHERE id = ?")
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("null full_name");
    let (deps, _recorded) = stub_deps(4242, false).await;

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 1);
    let (revision, last_error, lease_token, _commit, failure_count, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 3, "unchanged stamp keeps revision");
    assert_eq!(last_error, None);
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 0);
    let entries = store
        .list_skill_source_entries(company_id, source_id)
        .await
        .expect("entries");
    assert!(entries.is_empty(), "fast path must not publish");
}

#[tokio::test]
async fn due_existing_connection_stamped_on_publish_gapfix_c_f6() {
    // GAP-FIX C-F6: the Existing publish stamp persists
    // the chosen connection (`skill-sources.ts:339`).
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "G5").await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "g5", "member").await;
    let provider = test_provider();
    let conn_id = wired_connection(&store, &provider, company_id, "g5", CONN_TOKEN).await;
    let source_id = seed_source(&store, company_id, &base_source_seed(user_id_text)).await;
    let (mut deps, _recorded) = stub_deps(4242, false).await;
    deps.provider = Some(provider);

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 1);
    let (revision, last_error, lease_token, _commit, _fc, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 4);
    assert_eq!(last_error, None);
    assert_eq!(lease_token, None);
    let stamped_conn: Option<String> =
        sqlx::query_scalar("SELECT connection_id FROM company_skill_sources WHERE id = ?")
            .bind(source_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("source connection");
    assert_eq!(stamped_conn.as_deref(), Some(conn_id.to_string().as_str()));
}

#[tokio::test]
async fn due_per_skill_policy_deny_blocks_publish_gapfix_c_f3() {
    // GAP-FIX C-F3: a policy denying the installed
    // skill's key blocks the refresh publish after the
    // locator-level authorize passes (`authorizeScan`).
    let _guard = SCAN_SERIAL.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "G6").await;
    let (_user_id, user_id_text) = make_member(&store, company_id, "g6", "member").await;
    let source_id = seed_source(&store, company_id, &base_source_seed(user_id_text)).await;
    let (deps, _recorded) = stub_deps(4242, false).await;

    // First tick installs the entries + skills.
    let outcome = tick_once(&store, &deps).await.expect("tick install");
    assert_eq!(outcome.checked, 1);
    let entries = store
        .list_skill_source_entries(company_id, source_id)
        .await
        .expect("entries");
    let installed = entries
        .iter()
        .find(|entry| entry.get("skillId").is_some_and(|value| !value.is_null()))
        .expect("installed entry");
    let skill_id_text = installed
        .get("skillId")
        .and_then(serde_json::Value::as_str)
        .expect("skill id")
        .to_owned();
    let skill_uuid = Uuid::parse_str(&skill_id_text).expect("skill uuid");
    let skill_row = store
        .get_company_skill(company_id, skill_uuid)
        .await
        .expect("skill row");
    let skill_key = skill_row
        .get("key")
        .and_then(serde_json::Value::as_str)
        .expect("skill key")
        .to_owned();

    // Deny updates to that one skill; make the source
    // due with a changed head again.
    let deny_doc = serde_json::json!({
        "schemaVersion": 1,
        "defaultEffect": "allow",
        "rules": [{
            "id": "deny-one-key",
            "priority": 0,
            "effect": "deny",
            "subject": {"type": "roles", "roles": ["board"]},
            "actions": ["skills.update"],
            "resources": {"skillKeys": [skill_key]},
        }],
    });
    store
        .replace_skill_policy(company_id, 0, &deny_doc)
        .await
        .expect("policy");
    sqlx::query(
        "UPDATE company_skill_sources SET next_sync_at = ?, last_scan_commit = ?, \
         last_scan_tree_sha = ? WHERE id = ?",
    )
    .bind(PAST)
    .bind(git_fixture().sha1.as_str())
    .bind(OTHER_TREE_SHA)
    .bind(source_id.to_string())
    .execute(store.pool())
    .await
    .expect("redue source");

    let outcome = tick_once(&store, &deps).await.expect("tick denied");
    assert_eq!(outcome.checked, 0);
    let (revision, last_error, lease_token, _commit, failure_count, _next) =
        source_row(&store, company_id, source_id).await;
    assert_eq!(revision, 4, "denied publish keeps revision");
    assert_eq!(
        last_error.as_deref(),
        Some("Automatic skill updates are denied by company policy.")
    );
    assert_eq!(lease_token, None);
    assert_eq!(failure_count, 1);
}

#[tokio::test]
async fn global_due_budget_caps_sweep_across_companies_gapfix_f4() {
    // GAP-FIX REV-security F4 / REV-correctness F4: one
    // global due budget per sweep (10), not a fresh
    // budget per company. Provider-None stamps mark
    // every claimed row, counting claims per company.
    let store = Store::connect_memory().await.expect("memory store");
    let company_a = make_company(&store, "G7A").await;
    let (_ua, ua_text) = make_member(&store, company_a, "g7a", "member").await;
    let mut sources_a = Vec::new();
    for index in 0..6 {
        let mut seed = base_source_seed(ua_text.clone());
        // Distinct repository ids satisfy the source
        // uniqueness constraint per company.
        seed.repository_id = Some(Box::leak(format!("900{index}").into_boxed_str()));
        seed.repository_url =
            Box::leak(format!("https://github.com/owner/repo-a{index}").into_boxed_str());
        sources_a.push(seed_source(&store, company_a, &seed).await);
    }
    let company_b = make_company(&store, "G7B").await;
    let (_ub, ub_text) = make_member(&store, company_b, "g7b", "member").await;
    let mut sources_b = Vec::new();
    for index in 0..6 {
        let mut seed = base_source_seed(ub_text.clone());
        seed.repository_id = Some(Box::leak(format!("910{index}").into_boxed_str()));
        seed.repository_url =
            Box::leak(format!("https://github.com/owner/repo-b{index}").into_boxed_str());
        sources_b.push(seed_source(&store, company_b, &seed).await);
    }
    let deps = make_deps("http://127.0.0.1:9".to_owned(), None);

    let outcome = tick_once(&store, &deps).await.expect("tick");
    assert_eq!(outcome.checked, 0);
    assert_eq!(outcome.imported, 0);

    let stamped = |ids: &[Uuid]| {
        ids.iter()
            .map(|id| {
                let id = *id;
                let pool = store.pool().clone();
                async move {
                    let row: (Option<String>, Option<String>, i64) = sqlx::query_as(
                        "SELECT last_error, lease_token, failure_count \
                         FROM company_skill_sources WHERE id = ?",
                    )
                    .bind(id.to_string())
                    .fetch_one(&pool)
                    .await
                    .expect("source row");
                    row
                }
            })
            .collect::<Vec<_>>()
    };
    let mut stamped_a = 0;
    for fut in stamped(&sources_a) {
        let (last_error, lease_token, failure_count) = fut.await;
        assert_eq!(
            last_error.as_deref(),
            Some("Skill source worker is unavailable.")
        );
        assert_eq!(lease_token, None);
        assert_eq!(failure_count, 1);
        stamped_a += 1;
    }
    assert_eq!(stamped_a, 6);
    let mut stamped_b = 0;
    for fut in stamped(&sources_b) {
        let (last_error, lease_token, failure_count) = fut.await;
        if last_error.as_deref() == Some("Skill source worker is unavailable.") {
            stamped_b += 1;
            assert_eq!(lease_token, None);
            assert_eq!(failure_count, 1);
        } else {
            assert_eq!(last_error, None, "unclaimed rows stay untouched");
            assert_eq!(lease_token, None);
            assert_eq!(failure_count, 0);
        }
    }
    assert_eq!(stamped_b, 4, "global due budget caps the sweep at 10");
}
