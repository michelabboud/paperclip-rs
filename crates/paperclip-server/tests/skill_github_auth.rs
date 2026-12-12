//! Phase 41 SVC-lane tests (contract
//! `docs/plans/2026-12-09-phase41-contract.md` E41-3..E41-11,
//! E41-14; test plan section 7 SVC row): resolver candidate
//! order/gates/selection/fence/audit, agent arms, true
//! limiter keys, and the E41-8 fallthrough loop.
//!
//! Fixtures are local only: a hand-rolled `127.0.0.1:0`
//! recording stub (the only port bound is OS-assigned 0),
//! in-memory SQLite stores created by each test, connections
//! with materialized bindings inserted directly, and secrets
//! minted through `provider.encrypt` + `create_secret_wide`
//! (never a fake ciphertext for header cases). Zero external
//! network.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use paperclip_db::{NewSecret, NewToolApplication, NewToolConnection, Store};
use paperclip_server::auth::{Actor, BoardSource, sha256_hex};
use paperclip_server::services::secrets::{LocalEncryptedProvider, SecretProvider};
use paperclip_server::services::skill_github_auth::{
    CandidateDescriptor, SkillScanCaller, SkillScanFallback, resolve_candidate_descriptors,
    resolve_descriptor, resolve_github_readers, rotate_candidate_first, scan_caller,
    scan_with_fallback,
};
use paperclip_server::services::skill_github_http::{
    HttpGitHubRead, SharedGitHubDeps, production_shared_github_deps,
};
use paperclip_server::services::skill_scan::{GitHubRead, ScanError, ScannedSkillSource};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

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

fn fixed(status: u16) -> Responder {
    Arc::new(move |_path, _auth| (status, "{}".to_string()))
}

fn recorded_auths(recorded: &Arc<Mutex<Vec<Recorded>>>) -> Vec<Option<String>> {
    recorded
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.authorization.clone())
        .collect()
}

fn test_provider() -> Arc<dyn SecretProvider> {
    Arc::new(LocalEncryptedProvider::from_master_key(&[7u8; 32]))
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

const GITHUB_CONFIG: &str = r#"{"sourceTemplateKey":"github"}"#;

async fn set_updated_at(store: &Store, connection_id: Uuid, stamp: &str) {
    sqlx::query("UPDATE tool_connections SET updated_at = ? WHERE id = ?")
        .bind(stamp)
        .bind(connection_id.to_string())
        .execute(store.pool())
        .await
        .expect("set updated_at");
}

async fn seed_secret_encrypted(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    row_company: Uuid,
    encrypt_company: &str,
    plaintext: &str,
    name: &str,
) -> Uuid {
    let ciphertext = provider
        .encrypt(encrypt_company, plaintext)
        .expect("encrypt fixture");
    seed_secret_raw(
        store,
        row_company,
        &ciphertext,
        &sha256_hex(plaintext),
        name,
    )
    .await
}

async fn seed_secret_raw(
    store: &Store,
    row_company: Uuid,
    ciphertext: &str,
    value_fingerprint_seed: &str,
    name: &str,
) -> Uuid {
    store
        .create_secret_wide(NewSecret {
            company_id: row_company,
            name: name.to_owned(),
            key: Some(name.to_owned()),
            scope: "company".to_owned(),
            ciphertext: ciphertext.to_owned(),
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
            value_sha256: sha256_hex(value_fingerprint_seed),
            fingerprint_sha256: sha256_hex(ciphertext),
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
    version_selector: &str,
    created_at: &str,
) {
    sqlx::query(
        "INSERT INTO company_secret_bindings \
         (id, company_id, secret_id, target_type, target_id, config_path, \
          version_selector, required, label, projection_class, \
          projection_allowlist_key, created_at, updated_at) \
         VALUES (?, ?, ?, 'tool_connection', ?, ?, ?, 1, NULL, 'unclassified', NULL, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(secret_id.to_string())
    .bind(connection_id.to_string())
    .bind(config_path)
    .bind(version_selector)
    .bind(created_at)
    .bind(created_at)
    .execute(store.pool())
    .await
    .expect("insert binding");
}

async fn soft_delete_secret(store: &Store, secret_id: Uuid) {
    sqlx::query("UPDATE company_secrets SET deleted_at = ? WHERE id = ?")
        .bind("2026-12-01T00:00:00.000Z")
        .bind(secret_id.to_string())
        .execute(store.pool())
        .await
        .expect("soft delete secret");
}

/// `consumerType|consumerId|configPath|outcome|errorCode`
/// per event row, insertion order.
async fn access_event_lines(store: &Store, company_id: Uuid) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT consumer_type || '|' || consumer_id || '|' || \
         COALESCE(config_path, '<null>') || '|' || outcome || '|' || \
         COALESCE(error_code, '<null>') \
         FROM secret_access_events WHERE company_id = ? ORDER BY rowid ASC",
    )
    .bind(company_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("list access events")
}

fn board_user(user_id: Uuid) -> Actor {
    Actor::Board {
        user_id,
        source: BoardSource::Session,
        company_scope: None,
        instance_admin: true,
        memberships: Vec::new(),
        read_only: false,
    }
}

fn board_nil(source: BoardSource) -> Actor {
    Actor::Board {
        user_id: Uuid::nil(),
        source,
        company_scope: None,
        instance_admin: true,
        memberships: Vec::new(),
        read_only: false,
    }
}

fn agent_actor(company_id: Uuid, run_id: Option<Uuid>) -> Actor {
    Actor::Agent {
        agent_id: Uuid::new_v4(),
        company_id,
        responsible_user_id: "user-1".to_owned(),
        run_id,
        relayed_human_user_id: None,
    }
}

fn minimal_scan(reader: &Arc<dyn GitHubRead>) -> ScannedSkillSource {
    ScannedSkillSource {
        tree_sha: None,
        download_bytes: None,
        scan_bytes: 0,
        repository_subset: None,
        package_mode: None,
        repository_package: None,
        repository_files: None,
        connection_id: reader.connection_id().map(str::to_string),
        repository_id: "1".to_string(),
        repository_url: "https://github.com/o/r".to_string(),
        full_name: "o/r".to_string(),
        tracking_ref: "main".to_string(),
        commit_sha: "abc".to_string(),
        default_branch: "main".to_string(),
        candidates: Vec::new(),
        warnings: Vec::new(),
        skills: Vec::new(),
    }
}

async fn probe(reader: &Arc<dyn GitHubRead>, path: &str) -> Result<ScannedSkillSource, ScanError> {
    reader.api_path(path, &CancellationToken::new()).await?;
    Ok(minimal_scan(reader))
}

fn fallback_ctx<'a>(
    store: &'a Store,
    provider: &'a Arc<dyn SecretProvider>,
    shared: &'a SharedGitHubDeps,
    base_url: &'a str,
    caller: &'a SkillScanCaller,
    actor: &'a Actor,
) -> SkillScanFallback<'a> {
    SkillScanFallback {
        store,
        provider,
        shared,
        base_url,
        caller,
        actor,
    }
}

#[test]
fn scan_caller_derivation_spellings() {
    let company = Uuid::new_v4();
    let user = Uuid::new_v4();
    let session = scan_caller(&board_user(user), company);
    assert_eq!(session.company_id, company);
    assert_eq!(session.caller_id, format!("board:{user}"));

    // Nil board user: BoardSource::as_str spelling (E41-3 pin).
    assert_eq!(
        scan_caller(&board_nil(BoardSource::LocalImplicit), company).caller_id,
        "board:local_implicit"
    );
    assert_eq!(
        scan_caller(&board_nil(BoardSource::Session), company).caller_id,
        "board:session"
    );
    assert_eq!(
        scan_caller(&board_nil(BoardSource::BoardKey), company).caller_id,
        "board:board_key"
    );

    let agent_id = Uuid::new_v4();
    let agent = Actor::Agent {
        agent_id,
        company_id: company,
        responsible_user_id: "user-1".to_owned(),
        run_id: None,
        relayed_human_user_id: None,
    };
    assert_eq!(
        scan_caller(&agent, company).caller_id,
        format!("agent:{agent_id}")
    );
    assert_eq!(
        scan_caller(&Actor::None, company).caller_id,
        "board:deployment"
    );
}

#[tokio::test]
async fn pinned_resolves_exact_token_and_stamps_ids() {
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S1").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);

    // Stored plaintext already carries a Bearer prefix: the
    // wire header must carry it exactly once.
    let conn_a = make_connection(
        &store,
        company,
        "a",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret_a = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "Bearer ghp_pinned",
        "tok-a",
    )
    .await;
    insert_binding(
        &store,
        company,
        secret_a,
        conn_a,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    // `token `-prefixed plaintext strips the same way.
    let conn_b = make_connection(
        &store,
        company,
        "b",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret_b = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token ghp_tok",
        "tok-b",
    )
    .await;
    insert_binding(
        &store,
        company,
        secret_b,
        conn_b,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    for (conn, expected_auth) in [(conn_a, "Bearer ghp_pinned"), (conn_b, "Bearer ghp_tok")] {
        let readers = resolve_github_readers(
            &store,
            &provider,
            &shared,
            &base,
            &caller,
            &actor,
            Some(conn),
            None,
        )
        .await
        .expect("pinned resolve");
        assert_eq!(readers.len(), 1, "pinned yields exactly one candidate");
        assert_eq!(readers[0].connection_id(), Some(conn.to_string().as_str()));
        assert_eq!(readers[0].grant_id(), None);
        assert_eq!(
            readers[0].reader.connection_id(),
            Some(conn.to_string().as_str())
        );
        assert_eq!(readers[0].reader.grant_id(), None);
        readers[0]
            .reader
            .api_path("/repos/o/r", &CancellationToken::new())
            .await
            .expect("probe");
        let auths = recorded_auths(&recorded);
        assert_eq!(auths.last().and_then(|a| a.as_deref()), Some(expected_auth));
    }
    assert_eq!(recorded_auths(&recorded).len(), 2);
    assert_eq!(recorded.lock().unwrap()[0].path, "/repos/o/r");
}

#[tokio::test]
async fn unpinned_newest_first_anonymous_last() {
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S2").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);

    let older = make_connection(
        &store,
        company,
        "old",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let newer = make_connection(
        &store,
        company,
        "new",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let gated_out = make_connection(
        &store,
        company,
        "other",
        r#"{"sourceTemplateKey":"gitlab"}"#,
        "shared",
        "active",
        true,
    )
    .await;
    for (conn, token, name) in [
        (older, "token_old", "tok-old"),
        (newer, "token_new", "tok-new"),
        (gated_out, "token_gated", "tok-gated"),
    ] {
        let secret = seed_secret_encrypted(
            &store,
            &provider,
            company,
            &company.to_string(),
            token,
            name,
        )
        .await;
        insert_binding(
            &store,
            company,
            secret,
            conn,
            "oauth.access_token",
            "latest",
            "2026-12-01T00:00:00.000Z",
        )
        .await;
    }
    set_updated_at(&store, older, "2026-12-01T00:00:00.000Z").await;
    set_updated_at(&store, newer, "2026-12-03T00:00:00.000Z").await;
    set_updated_at(&store, gated_out, "2026-12-05T00:00:00.000Z").await;

    let readers = resolve_github_readers(
        &store, &provider, &shared, &base, &caller, &actor, None, None,
    )
    .await
    .expect("unpinned resolve");
    let ids: Vec<Option<String>> = readers
        .iter()
        .map(|r| r.connection_id().map(str::to_string))
        .collect();
    assert_eq!(
        ids,
        vec![Some(newer.to_string()), Some(older.to_string()), None,],
        "newest-first, gate-skipped excluded, anonymous last"
    );
    for reader in &readers {
        reader
            .reader
            .api_path("/repos/o/r", &CancellationToken::new())
            .await
            .expect("probe");
    }
    assert_eq!(
        recorded_auths(&recorded),
        vec![
            Some("Bearer token_new".to_string()),
            Some("Bearer token_old".to_string()),
            None,
        ]
    );
}

#[tokio::test]
async fn gate_and_policy_skip_never_downgrade() {
    let base = "invalid-api-base";
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S3").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);

    #[allow(clippy::too_many_arguments)]
    async fn wired_conn(
        store: &Store,
        provider: &Arc<dyn SecretProvider>,
        company: Uuid,
        tag: &str,
        config: &str,
        policy: &str,
        status: &str,
        enabled: bool,
    ) -> Uuid {
        let conn = make_connection(store, company, tag, config, policy, status, enabled).await;
        let secret = seed_secret_encrypted(
            store,
            provider,
            company,
            &company.to_string(),
            &format!("token-{tag}"),
            &format!("tok-{tag}"),
        )
        .await;
        insert_binding(
            store,
            company,
            secret,
            conn,
            "oauth.access_token",
            "latest",
            "2026-12-01T00:00:00.000Z",
        )
        .await;
        conn
    }

    let disabled = wired_conn(
        &store,
        &provider,
        company,
        "dis",
        GITHUB_CONFIG,
        "shared",
        "active",
        false,
    )
    .await;
    let suspended = wired_conn(
        &store,
        &provider,
        company,
        "sus",
        GITHUB_CONFIG,
        "shared",
        "suspended",
        true,
    )
    .await;
    let malformed = wired_conn(
        &store,
        &provider,
        company,
        "mal",
        "{not-json",
        "shared",
        "active",
        true,
    )
    .await;
    let per_user = wired_conn(
        &store,
        &provider,
        company,
        "pu",
        GITHUB_CONFIG,
        "per_user",
        "active",
        true,
    )
    .await;

    let readers = resolve_github_readers(
        &store, &provider, &shared, base, &caller, &actor, None, None,
    )
    .await
    .expect("unpinned resolve");
    assert_eq!(readers.len(), 1, "every gated/non-shared candidate skipped");
    assert_eq!(readers[0].connection_id(), None, "only anonymous remains");

    for conn in [disabled, suspended, malformed, per_user] {
        let pinned = resolve_github_readers(
            &store,
            &provider,
            &shared,
            base,
            &caller,
            &actor,
            Some(conn),
            None,
        )
        .await
        .expect("pinned resolve");
        assert!(
            pinned.is_empty(),
            "pinned gate/policy failure yields no candidate"
        );
    }
}

#[tokio::test]
async fn secret_selection_single_pass_newest_match_wins_and_none_skips() {
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S4").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);

    // GAP-FIX F3 upstream single-pass: bindings arrive
    // newest-first and the FIRST match (exact
    // `oauth.access_token` OR the authorization|token|
    // api_key class) wins — here the newer regex binding
    // beats the older exact one (tool-access.ts find()).
    let conn = make_connection(
        &store,
        company,
        "sel",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let exact_secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_exact",
        "tok-exact",
    )
    .await;
    let regex_secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_regex",
        "tok-regex",
    )
    .await;
    insert_binding(
        &store,
        company,
        exact_secret,
        conn,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    insert_binding(
        &store,
        company,
        regex_secret,
        conn,
        "headers.authorization",
        "latest",
        "2026-12-02T00:00:00.000Z",
    )
    .await;

    // Regex arm is case-insensitive and matches api_key.
    let conn_ci = make_connection(
        &store,
        company,
        "ci",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let ci_secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_ci",
        "tok-ci",
    )
    .await;
    insert_binding(
        &store,
        company,
        ci_secret,
        conn_ci,
        "Headers.API_KEY",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    // No matching path: candidate resolution fails.
    let conn_none = make_connection(
        &store,
        company,
        "none",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let none_secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_none",
        "tok-none",
    )
    .await;
    insert_binding(
        &store,
        company,
        none_secret,
        conn_none,
        "unrelated.path",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    for (pinned_conn, expected) in [
        (conn, Some("Bearer token_regex")),
        (conn_ci, Some("Bearer token_ci")),
    ] {
        let readers = resolve_github_readers(
            &store,
            &provider,
            &shared,
            &base,
            &caller,
            &actor,
            Some(pinned_conn),
            None,
        )
        .await
        .expect("pinned resolve");
        assert_eq!(readers.len(), 1);
        readers[0]
            .reader
            .api_path("/repos/o/r", &CancellationToken::new())
            .await
            .expect("probe");
        assert_eq!(
            recorded_auths(&recorded)
                .last()
                .cloned()
                .flatten()
                .as_deref(),
            expected
        );
    }
    let skipped = resolve_github_readers(
        &store,
        &provider,
        &shared,
        &base,
        &caller,
        &actor,
        Some(conn_none),
        None,
    )
    .await
    .expect("pinned resolve");
    assert!(
        skipped.is_empty(),
        "no matching binding fails the candidate"
    );
}

#[tokio::test]
async fn non_latest_selector_skips_with_version_missing_event() {
    let (base, _recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S5").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let conn = make_connection(
        &store,
        company,
        "ver",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_ver",
        "tok-ver",
    )
    .await;
    insert_binding(
        &store,
        company,
        secret,
        conn,
        "oauth.access_token",
        "v2",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    let readers = resolve_github_readers(
        &store,
        &provider,
        &shared,
        &base,
        &caller,
        &actor,
        Some(conn),
        None,
    )
    .await
    .expect("pinned resolve");
    assert!(
        readers.is_empty(),
        "non-latest selector fails the candidate"
    );
    let events = access_event_lines(&store, company).await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0],
        format!("tool_connection|{conn}|oauth.access_token|failure|version_missing")
    );
}

#[tokio::test]
async fn fence_cross_company_and_soft_deleted_skip_with_event_no_decrypt() {
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S6").await;
    let other_company = make_company(&store, "P41S6B").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);

    // Secret row lives in another company; ciphertext is
    // correctly encrypted under THAT company. A decrypt
    // attempt under the route company would fail provider
    // auth and abort resolution — fence-ok skip proves no
    // decrypt was attempted (E41-7).
    let conn_x = make_connection(
        &store,
        company,
        "xco",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let foreign_secret = seed_secret_encrypted(
        &store,
        &provider,
        other_company,
        &other_company.to_string(),
        "token_foreign",
        "tok-foreign",
    )
    .await;
    insert_binding(
        &store,
        company,
        foreign_secret,
        conn_x,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    // Distinctive foreign metadata (GAP-FIX audit fence): the
    // fence-failure event must NOT copy any of it into the
    // caller company's audit log.
    sqlx::query(
        "UPDATE company_secrets SET scope = 'user', \
         owner_user_id = 'foreign-owner', provider = 'foreign-provider', \
         version = 7 WHERE id = ?",
    )
    .bind(foreign_secret.to_string())
    .execute(store.pool())
    .await
    .expect("foreign metadata");

    // Soft-deleted secret row in the right company.
    let conn_d = make_connection(
        &store,
        company,
        "del",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let deleted_secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_deleted",
        "tok-deleted",
    )
    .await;
    soft_delete_secret(&store, deleted_secret).await;
    insert_binding(
        &store,
        company,
        deleted_secret,
        conn_d,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    for conn in [conn_x, conn_d] {
        let readers = resolve_github_readers(
            &store,
            &provider,
            &shared,
            "invalid-api-base",
            &caller,
            &actor,
            Some(conn),
            None,
        )
        .await
        .expect("fence failure skips, never aborts");
        assert!(readers.is_empty(), "fenced candidate yields no reader");
    }
    let events = access_event_lines(&store, company).await;
    assert_eq!(events.len(), 2, "one failure event per fenced candidate");
    assert_eq!(
        events[0],
        format!("tool_connection|{conn_x}|oauth.access_token|failure|provider_error")
    );
    assert_eq!(
        events[1],
        format!("tool_connection|{conn_d}|oauth.access_token|failure|provider_error")
    );
    for line in &events {
        assert!(!line.contains("token_foreign") && !line.contains("token_deleted"));
    }
    // The event belongs to this connection, independently of the
    // rejected secret's identity and lifecycle.
    let fence_meta: String = sqlx::query_scalar(
        "SELECT secret_scope || '|' || provider || '|' || \
         COALESCE(CAST(version AS TEXT), '<null>') || '|' || \
         COALESCE(credential_owner_user_id, '<null>') || '|' || COALESCE(secret_id, '<null>') \
         FROM secret_access_events WHERE company_id = ? AND consumer_id = ?",
    )
    .bind(company.to_string())
    .bind(conn_x.to_string())
    .fetch_one(store.pool())
    .await
    .expect("fence event row");
    assert_eq!(fence_meta, "company|local_encrypted|<null>|<null>|<null>");
}

#[tokio::test]
async fn audit_success_one_row_and_corrupt_decrypt_skips() {
    let base = "invalid-api-base";
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S7").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);

    let conn = make_connection(
        &store,
        company,
        "aud",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_auditcheck",
        "tok-audit",
    )
    .await;
    insert_binding(
        &store,
        company,
        secret,
        conn,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let readers = resolve_github_readers(
        &store,
        &provider,
        &shared,
        base,
        &caller,
        &actor,
        Some(conn),
        None,
    )
    .await
    .expect("pinned resolve");
    assert_eq!(readers.len(), 1);
    let events = access_event_lines(&store, company).await;
    assert_eq!(events.len(), 1, "exactly one event per decrypt attempt");
    assert_eq!(
        events[0],
        format!("tool_connection|{conn}|oauth.access_token|success|<null>")
    );
    assert!(
        !events[0].contains("token_auditcheck"),
        "plaintext never in events"
    );

    // Corrupt ciphertext: the decrypt attempt records a
    // failure event and the candidate is SKIPPED
    // (candidate-local, GAP-FIX F2 upstream headers-failure
    // shape) — a pinned corrupt connection resolves to zero
    // readers instead of aborting resolution for everyone.
    let conn_bad = make_connection(
        &store,
        company,
        "bad",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let bad_secret = seed_secret_raw(
        &store,
        company,
        "corrupt-not-base64!!",
        "corrupt-seed",
        "tok-corrupt",
    )
    .await;
    insert_binding(
        &store,
        company,
        bad_secret,
        conn_bad,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let skipped = resolve_github_readers(
        &store,
        &provider,
        &shared,
        base,
        &caller,
        &actor,
        Some(conn_bad),
        None,
    )
    .await
    .expect("corrupt decrypt skips the candidate");
    assert!(skipped.is_empty(), "corrupt candidate yields no reader");
    let events = access_event_lines(&store, company).await;
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[1],
        format!("tool_connection|{conn_bad}|oauth.access_token|failure|provider_error")
    );
    assert!(
        !events[1].contains("corrupt-not-base64"),
        "ciphertext never in events"
    );
    let row = store.get_secret(bad_secret).await.unwrap().unwrap();
    assert!(
        !format!("{row:?}").contains(&row.ciphertext),
        "secret rows redact ciphertext in Debug"
    );
}

#[tokio::test]
async fn agent_none_and_pinned_grant_arms() {
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S8").await;
    let conn = make_connection(
        &store,
        company,
        "arm",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_boardonly",
        "tok-arms",
    )
    .await;
    insert_binding(
        &store,
        company,
        secret,
        conn,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    // Agent + pinned fails closed verbatim before any read.
    let agent = agent_actor(company, None);
    let agent_caller = scan_caller(&agent, company);
    let err = resolve_github_readers(
        &store,
        &provider,
        &shared,
        &base,
        &agent_caller,
        &agent,
        Some(conn),
        None,
    )
    .await
    .expect_err("agent pinned fails closed");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == "Private GitHub skills require an authenticated agent run."),
        "{err:?}"
    );

    // GAP-FIX F6: agent + pinned + grant answers the same
    // private-run message (not grant-arm empty candidates ->
    // reconnect exhaustion).
    let err =
        resolve_candidate_descriptors(&store, &agent_caller, &agent, Some(conn), Some("grant-1"))
            .await
            .expect_err("agent pinned+grant fails closed");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == "Private GitHub skills require an authenticated agent run."),
        "{err:?}"
    );

    // Agent unpinned (with or without a run id) is anonymous
    // only — never the board connection secret (B3 interim).
    for run_id in [None, Some(Uuid::new_v4())] {
        let agent = agent_actor(company, run_id);
        let caller = scan_caller(&agent, company);
        let readers = resolve_github_readers(
            &store, &provider, &shared, &base, &caller, &agent, None, None,
        )
        .await
        .expect("agent unpinned resolve");
        assert_eq!(readers.len(), 1);
        assert_eq!(readers[0].connection_id(), None);
        readers[0]
            .reader
            .api_path("/repos/o/r", &CancellationToken::new())
            .await
            .expect("anon probe");
        assert_eq!(recorded_auths(&recorded).last().cloned().flatten(), None);
    }

    // Non-null pinned grant fails closed (B1): zero
    // candidates, exhaustion is the reconnect message, and
    // no request is ever sent.
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let hits_before = recorded.lock().unwrap().len();
    let descriptors =
        resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), Some("grant-1"))
            .await
            .expect("grant resolve");
    assert!(descriptors.is_empty());
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let err = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect_err("empty candidates exhaust to reconnect");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == "Reconnect an active GitHub authorization to read this repository."),
        "{err:?}"
    );
    assert_eq!(
        recorded.lock().unwrap().len(),
        hits_before,
        "zero stub hits"
    );

    // Actor::None never resolves, never anonymous-with-keys.
    let none_caller = scan_caller(&Actor::None, company);
    let err = resolve_github_readers(
        &store,
        &provider,
        &shared,
        &base,
        &none_caller,
        &Actor::None,
        None,
        None,
    )
    .await
    .expect_err("none actor rejected");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == "Reconnect an active GitHub authorization to read this repository."),
        "{err:?}"
    );
}

async fn probe_acquire(reader: &HttpGitHubRead) -> Result<ScannedSkillSource, ScanError> {
    let op: futures::future::BoxFuture<'static, Result<ScannedSkillSource, ScanError>> =
        Box::pin(async { Err(ScanError::Cancelled) });
    reader.with_scan(op).await
}

#[tokio::test]
async fn limiter_true_keys_separate_by_company_and_caller() {
    let shared = production_shared_github_deps();
    let company_a = Uuid::new_v4().to_string();
    let company_b = Uuid::new_v4().to_string();
    let mk = |company: &str, caller: &str| {
        Arc::new(HttpGitHubRead::new_with_shared(
            "http://127.0.0.1:1".to_string(),
            None,
            None,
            None,
            company.to_string(),
            caller.to_string(),
            shared.clone(),
        ))
    };

    // Hold company A / caller u1 in flight.
    let started = Arc::new(tokio::sync::Notify::new());
    let started_signal = Arc::clone(&started);
    let holder = mk(&company_a, "board:u1");
    let holder_spawned = Arc::clone(&holder);
    let handle = tokio::spawn(async move {
        let op: futures::future::BoxFuture<'static, Result<ScannedSkillSource, ScanError>> =
            Box::pin(async move {
                started_signal.notify_one();
                std::future::pending::<Result<ScannedSkillSource, ScanError>>().await
            });
        holder_spawned.with_scan(op).await
    });
    started.notified().await;

    // Another company with its own caller is not blocked by
    // company A's in-flight scan. (The caller bucket itself
    // is keyed by caller string alone — skill_scan limiter
    // `caller:{caller_id}` — so the same caller string in
    // company B would still serialize, by design.)
    let other_company = mk(&company_b, "board:u9");
    assert!(
        matches!(
            probe_acquire(&other_company).await,
            Err(ScanError::Cancelled)
        ),
        "different company+caller must acquire"
    );
    // Same company AND caller serializes at the caller cap.
    let same_caller = mk(&company_a, "board:u1");
    assert!(
        matches!(
            probe_acquire(&same_caller).await,
            Err(ScanError::TooManyRequests { .. })
        ),
        "same caller second concurrent must be limited"
    );
    // Same company, second distinct caller acquires (cap 2)…
    let second_caller = mk(&company_a, "board:u2");
    // …but each probe releases on completion; hold u2 instead
    // to prove the company cap, then check the third caller.
    let started2 = Arc::new(tokio::sync::Notify::new());
    let started2_signal = Arc::clone(&started2);
    let holder2_spawned = Arc::clone(&second_caller);
    let handle2 = tokio::spawn(async move {
        let op: futures::future::BoxFuture<'static, Result<ScannedSkillSource, ScanError>> =
            Box::pin(async move {
                started2_signal.notify_one();
                std::future::pending::<Result<ScannedSkillSource, ScanError>>().await
            });
        holder2_spawned.with_scan(op).await
    });
    started2.notified().await;
    let third_caller = mk(&company_a, "board:u3");
    assert!(
        matches!(
            probe_acquire(&third_caller).await,
            Err(ScanError::TooManyRequests { .. })
        ),
        "third concurrent caller hits the company cap"
    );
    handle.abort();
    handle2.abort();
    let _ = handle.await;
    let _ = handle2.await;

    // Legacy slot construction (board:deployment bucket, own
    // limiter): a second concurrent scan on the same instance
    // is limited.
    let slot = Arc::new(HttpGitHubRead::new("http://127.0.0.1:1".to_string(), None));
    let started3 = Arc::new(tokio::sync::Notify::new());
    let started3_signal = Arc::clone(&started3);
    let slot_spawned = Arc::clone(&slot);
    let handle3 = tokio::spawn(async move {
        let op: futures::future::BoxFuture<'static, Result<ScannedSkillSource, ScanError>> =
            Box::pin(async move {
                started3_signal.notify_one();
                std::future::pending::<Result<ScannedSkillSource, ScanError>>().await
            });
        slot_spawned.with_scan(op).await
    });
    started3.notified().await;
    assert!(
        matches!(
            probe_acquire(&slot).await,
            Err(ScanError::TooManyRequests { .. })
        ),
        "slot second concurrent must be limited"
    );
    handle3.abort();
    let _ = handle3.await;
}

#[tokio::test]
async fn denied_board_connection_force_refreshes_once_then_succeeds() {
    let hits_for_stale = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits_for_stale);
    let respond: Responder = Arc::new(move |_path, auth| {
        if auth == Some("Bearer token_stale") {
            let n = hits_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (401, "{}".to_string());
            }
        }
        (200, "{}".to_string())
    });
    let (base, recorded) = spawn_stub(respond).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S9").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let conn = make_connection(
        &store,
        company,
        "fr",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_stale",
        "tok-stale",
    )
    .await;
    insert_binding(
        &store,
        company,
        secret,
        conn,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, None, None)
        .await
        .expect("unpinned resolve");
    assert_eq!(descriptors.len(), 2, "connection candidate + anonymous");
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let (scan, chosen_conn, chosen_grant) = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect("force-refresh retry succeeds");
    assert_eq!(chosen_conn.as_deref(), Some(conn.to_string().as_str()));
    assert_eq!(chosen_grant, None);
    assert_eq!(
        scan.connection_id.as_deref(),
        Some(conn.to_string().as_str())
    );
    assert_eq!(
        recorded_auths(&recorded),
        vec![
            Some("Bearer token_stale".to_string()),
            Some("Bearer token_stale".to_string()),
        ],
        "denied once, refreshed once, succeeded — anonymous never reached"
    );
    let events = access_event_lines(&store, company).await;
    assert_eq!(
        events.len(),
        2,
        "initial decrypt + fresh re-resolve decrypt"
    );
    assert!(events.iter().all(|e| e.ends_with("|success|<null>")));
}

#[tokio::test]
async fn fallthrough_404_and_denied_advance_to_anonymous() {
    let respond: Responder = Arc::new(move |_path, auth| {
        let status = match auth {
            Some("Bearer token_404") => 404,
            Some("Bearer token_denied") => 401,
            _ => 200,
        };
        (status, "{}".to_string())
    });
    let (base, recorded) = spawn_stub(respond).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S10").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);

    // Denied connection is newest (tried first, force-refresh
    // retry also denied), then the 404 connection, then anon.
    let conn_404 = make_connection(
        &store,
        company,
        "nf",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let conn_denied = make_connection(
        &store,
        company,
        "dn",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    for (conn, token, name) in [
        (conn_404, "token_404", "tok-404"),
        (conn_denied, "token_denied", "tok-denied"),
    ] {
        let secret = seed_secret_encrypted(
            &store,
            &provider,
            company,
            &company.to_string(),
            token,
            name,
        )
        .await;
        insert_binding(
            &store,
            company,
            secret,
            conn,
            "oauth.access_token",
            "latest",
            "2026-12-01T00:00:00.000Z",
        )
        .await;
    }
    set_updated_at(&store, conn_404, "2026-12-01T00:00:00.000Z").await;
    set_updated_at(&store, conn_denied, "2026-12-02T00:00:00.000Z").await;

    let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, None, None)
        .await
        .expect("unpinned resolve");
    assert_eq!(descriptors.len(), 3);
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let (_scan, chosen_conn, _chosen_grant) = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect("anonymous succeeds last");
    assert_eq!(chosen_conn, None, "anonymous chosen");
    assert_eq!(
        recorded_auths(&recorded),
        vec![
            Some("Bearer token_denied".to_string()),
            Some("Bearer token_denied".to_string()),
            Some("Bearer token_404".to_string()),
            None,
        ],
        "denied + one force-refresh, then 404 fallthrough, then anonymous"
    );
}

#[tokio::test]
async fn fallthrough_aborts_on_ref_unavailable_rate_limit_and_cancelled() {
    // 422 on the commits path and 429 abort: the anonymous
    // candidate (which would succeed) is never reached.
    for (token, path, expect_limited) in [
        ("token_ref422", "/repos/o/r/commits/main", false),
        ("token_lim429", "/repos/o/r", true),
    ] {
        let respond: Responder = Arc::new(move |_path, auth| {
            let status = if auth == Some(&format!("Bearer {token}")) {
                if expect_limited { 429 } else { 422 }
            } else {
                200
            };
            (status, "{}".to_string())
        });
        let (base, recorded) = spawn_stub(respond).await;
        let store = Store::connect_memory().await.expect("memory store");
        let provider = test_provider();
        let shared = production_shared_github_deps();
        let company = make_company(&store, &format!("P41AB{}", token.len())).await;
        let actor = board_user(Uuid::new_v4());
        let caller = scan_caller(&actor, company);
        let conn = make_connection(
            &store,
            company,
            token,
            GITHUB_CONFIG,
            "shared",
            "active",
            true,
        )
        .await;
        let secret = seed_secret_encrypted(
            &store,
            &provider,
            company,
            &company.to_string(),
            token,
            &format!("tok-{token}"),
        )
        .await;
        insert_binding(
            &store,
            company,
            secret,
            conn,
            "oauth.access_token",
            "latest",
            "2026-12-01T00:00:00.000Z",
        )
        .await;
        let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, None, None)
            .await
            .expect("unpinned resolve");
        assert_eq!(descriptors.len(), 2);
        let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
        let err = scan_with_fallback(
            &ctx,
            descriptors,
            |reader: Arc<dyn GitHubRead>| async move { probe(&reader, path).await },
        )
        .await
        .expect_err("abort-class error");
        if expect_limited {
            assert!(matches!(err, ScanError::TooManyRequests { .. }), "{err:?}");
        } else {
            assert!(
                matches!(&err, ScanError::Unprocessable(m) if m == "The tracked GitHub branch or revision is unavailable. Use the repository’s default branch or update its configured ref."),
                "{err:?}"
            );
        }
        assert_eq!(
            recorded.lock().unwrap().len(),
            1,
            "abort never falls through"
        );
    }

    // Cancelled aborts always, even with candidates remaining.
    let (base, _recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41CAN").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, None, None)
        .await
        .expect("unpinned resolve");
    assert_eq!(descriptors.len(), 1, "anonymous only");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let err = scan_with_fallback(&ctx, descriptors, |reader: Arc<dyn GitHubRead>| {
        let calls = Arc::clone(&calls_clone);
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let _ = reader;
            Err(ScanError::Cancelled)
        }
    })
    .await
    .expect_err("cancelled aborts");
    assert!(matches!(err, ScanError::Cancelled));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn exhaustion_returns_last_error_and_agent_never_refreshes() {
    let respond: Responder = Arc::new(move |_path, auth| {
        let status = match auth {
            Some("Bearer token_gone") => 404,
            None => 401,
            _ => 200,
        };
        (status, "{}".to_string())
    });
    let (base, recorded) = spawn_stub(respond).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S11").await;

    // Pinned 404-only candidate: exhaustion returns the last
    // operation error (NotFound), no force-refresh (404 is
    // not the denied arm).
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let conn = make_connection(
        &store,
        company,
        "gone",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_encrypted(
        &store,
        &provider,
        company,
        &company.to_string(),
        "token_gone",
        "tok-gone",
    )
    .await;
    insert_binding(
        &store,
        company,
        secret,
        conn,
        "oauth.access_token",
        "latest",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), None)
        .await
        .expect("pinned resolve");
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let err = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect_err("404 exhaustion");
    assert!(matches!(&err, ScanError::NotFound(_)), "{err:?}");
    assert_eq!(recorded.lock().unwrap().len(), 1);

    // Agent anonymous denied: exactly one attempt — agents
    // never force-refresh (E41-8), so the denied error is the
    // exhaustion result.
    let agent = agent_actor(company, None);
    let agent_caller = scan_caller(&agent, company);
    let descriptors = resolve_candidate_descriptors(&store, &agent_caller, &agent, None, None)
        .await
        .expect("agent resolve");
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &agent_caller, &agent);
    let err = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect_err("agent denied exhaustion");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == "GitHub denied repository access. Reconnect GitHub or choose an authorized connection."),
        "{err:?}"
    );
    assert_eq!(
        recorded.lock().unwrap().len(),
        2,
        "agent attempted exactly once"
    );
}

// ---- GAP-FIX lane tests -------------------------------------------------

/// Wires one connection with one encrypted secret under a
/// fixed `updated_at` (candidate order control).
async fn wired_conn(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    company: Uuid,
    tag: &str,
    plaintext: &str,
    updated_at: &str,
) -> Uuid {
    let conn = make_connection(store, company, tag, GITHUB_CONFIG, "shared", "active", true).await;
    let secret = seed_secret_encrypted(
        store,
        provider,
        company,
        &company.to_string(),
        plaintext,
        &format!("{tag}-secret"),
    )
    .await;
    insert_binding(
        store,
        company,
        secret,
        conn,
        "oauth.access_token",
        "latest",
        updated_at,
    )
    .await;
    set_updated_at(store, conn, updated_at).await;
    conn
}

#[tokio::test]
async fn lazy_first_success_never_decrypts_later_candidates() {
    // GAP-FIX F2/MEDIUM: an unpinned scan whose first
    // candidate succeeds must decrypt ONLY that candidate
    // (one access event), never materialize every shared
    // connection secret up front.
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41LZ1").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let newest = wired_conn(
        &store,
        &provider,
        company,
        "lznew",
        "tok-newest",
        "2026-12-02T00:00:00.000Z",
    )
    .await;
    let _older = wired_conn(
        &store,
        &provider,
        company,
        "lzold",
        "tok-older",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, None, None)
        .await
        .expect("descriptors");
    assert_eq!(
        descriptors,
        vec![
            CandidateDescriptor::Connection(newest),
            CandidateDescriptor::Connection(_older),
            CandidateDescriptor::Anonymous,
        ]
    );
    assert!(
        access_event_lines(&store, company).await.is_empty(),
        "enumeration decrypts nothing"
    );
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let (_scan, chosen, _grant) = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect("first candidate succeeds");
    assert_eq!(chosen.as_deref(), Some(newest.to_string().as_str()));
    assert_eq!(
        recorded_auths(&recorded),
        vec![Some("Bearer tok-newest".to_string())]
    );
    let events = access_event_lines(&store, company).await;
    assert_eq!(
        events.len(),
        1,
        "exactly one decrypt (the attempted candidate)"
    );
    assert!(events[0].contains(&newest.to_string()));
}

#[tokio::test]
async fn lazy_corrupt_newest_skips_to_valid_older() {
    // GAP-FIX F2 scenario (b): newest connection has corrupt
    // ciphertext; the scan must succeed via the older valid
    // connection instead of aborting at resolution.
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41LZ2").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let older = wired_conn(
        &store,
        &provider,
        company,
        "lzvalid",
        "tok-valid",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let corrupt = make_connection(
        &store,
        company,
        "lzcorrupt",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let bad_secret = seed_secret_raw(
        &store,
        company,
        "corrupt-not-base64!!",
        "corrupt-lazy",
        "tok-corrupt-secret",
    )
    .await;
    insert_binding(
        &store,
        company,
        bad_secret,
        corrupt,
        "oauth.access_token",
        "latest",
        "2026-12-02T00:00:00.000Z",
    )
    .await;
    set_updated_at(&store, corrupt, "2026-12-02T00:00:00.000Z").await;

    let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, None, None)
        .await
        .expect("descriptors");
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let (_scan, chosen, _grant) = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect("older valid candidate succeeds");
    assert_eq!(chosen.as_deref(), Some(older.to_string().as_str()));
    assert_eq!(
        recorded_auths(&recorded),
        vec![Some("Bearer tok-valid".to_string())],
        "corrupt candidate sent no request"
    );
    let events = access_event_lines(&store, company).await;
    assert_eq!(events.len(), 2, "corrupt failure + older success");
    assert!(events[0].contains("|failure|provider_error"), "{events:?}");
    assert!(events[1].contains("|success|<null>"), "{events:?}");
}

#[tokio::test]
async fn empty_plaintext_records_failure_not_success() {
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41EMP").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    for (name, plaintext) in [
        ("empty", "   "),
        ("bearer", " bEaReR  "),
        ("token", "TOKEN  "),
    ] {
        let conn = wired_conn(
            &store,
            &provider,
            company,
            name,
            plaintext,
            "2026-12-01T00:00:00.000Z",
        )
        .await;
        let readers = resolve_github_readers(
            &store,
            &provider,
            &shared,
            "invalid-api-base",
            &caller,
            &actor,
            Some(conn),
            None,
        )
        .await
        .expect("resolve");
        assert!(readers.is_empty(), "{name} lacks a usable credential");
    }
    let events = access_event_lines(&store, company).await;
    assert_eq!(events.len(), 3);
    assert!(
        events
            .iter()
            .all(|event| event.ends_with("|failure|provider_error")),
        "empty plaintext must not record success: {events:?}"
    );
}

#[tokio::test]
async fn shared_connection_rejects_misbound_user_secrets_and_deleted_status() {
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41SCOPES").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "invalid-api-base",
        &caller,
        &actor,
    );
    for (name, scope, status) in [
        ("user", "user", "active"),
        ("disabled", "company", "disabled"),
        ("archived", "company", "archived"),
        ("deleted", "company", "deleted"),
    ] {
        let conn = wired_conn(
            &store,
            &provider,
            company,
            name,
            "fixture-credential",
            "2026-12-01T00:00:00.000Z",
        )
        .await;
        // A stored reference may survive a status change or be present in
        // older data. The shared resolver enforces scope at use time.
        sqlx::query(
            "UPDATE company_secrets SET scope = ?, status = ?, owner_user_id = ? \
             WHERE id = (SELECT secret_id FROM company_secret_bindings WHERE target_id = ?)",
        )
        .bind(scope)
        .bind(status)
        .bind((scope == "user").then(|| Uuid::new_v4().to_string()))
        .bind(conn.to_string())
        .execute(store.pool())
        .await
        .unwrap();
        assert!(
            resolve_descriptor(&ctx, &CandidateDescriptor::Connection(conn))
                .await
                .unwrap()
                .is_none(),
            "{name} secret must not be resolved"
        );
    }
    let events = access_event_lines(&store, company).await;
    assert_eq!(events.len(), 4);
    assert!(
        events
            .iter()
            .all(|event| event.ends_with("|failure|provider_error"))
    );
}

#[tokio::test]
async fn limited_scan_rejects_before_decrypting_candidate() {
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41LIMIT").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let conn = wired_conn(
        &store,
        &provider,
        company,
        "limited",
        "fixture-credential",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "invalid-api-base",
        &caller,
        &actor,
    );
    let _running = shared
        .limiter
        .acquire(&company.to_string(), &caller.caller_id)
        .unwrap();

    let result = scan_with_fallback(
        &ctx,
        vec![CandidateDescriptor::Connection(conn)],
        |reader| async move {
            reader
                .with_scan(Box::pin(async { Ok(minimal_scan(&reader)) }))
                .await
        },
    )
    .await;
    assert!(matches!(result, Err(ScanError::TooManyRequests { .. })));
    assert!(access_event_lines(&store, company).await.is_empty());
}

#[tokio::test]
async fn credential_resolution_failures_consume_candidate_budget() {
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41BAD").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let conn = wired_conn(
        &store,
        &provider,
        company,
        "empty-credential",
        "   ",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "invalid-api-base",
        &caller,
        &actor,
    );
    // The same caller has budget for one more attempt this minute.
    for _ in 0..29 {
        shared
            .limiter
            .acquire(&company.to_string(), &caller.caller_id)
            .unwrap();
    }

    let result = scan_with_fallback(
        &ctx,
        vec![
            CandidateDescriptor::Connection(conn),
            CandidateDescriptor::Anonymous,
        ],
        |reader| async move {
            reader
                .with_scan(Box::pin(async { Ok(minimal_scan(&reader)) }))
                .await
        },
    )
    .await;
    assert!(matches!(result, Err(ScanError::TooManyRequests { .. })));
    assert_eq!(access_event_lines(&store, company).await.len(), 1);
}

#[tokio::test]
async fn refresh_rechecks_viewer_role_before_decrypting_again() {
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41ROLE").await;
    let user = store
        .create_user("Member", "role41@example.com", None)
        .await
        .unwrap();
    store
        .ensure_membership(company, "user", &user.id.to_string(), Some("member"))
        .await
        .unwrap();
    let actor = board_user(user.id);
    let caller = scan_caller(&actor, company);
    let conn = wired_conn(
        &store,
        &provider,
        company,
        "role-change",
        "fixture-credential",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "invalid-api-base",
        &caller,
        &actor,
    );
    let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), None)
        .await
        .unwrap();
    let attempts = AtomicUsize::new(0);

    let result = scan_with_fallback(&ctx, descriptors, |_| async {
        assert_eq!(
            attempts.fetch_add(1, Ordering::Relaxed),
            0,
            "viewer cannot retry with a credential"
        );
        store
            .ensure_membership(company, "user", &user.id.to_string(), Some("viewer"))
            .await
            .unwrap();
        Err(ScanError::Unprocessable(
            "GitHub denied repository access. Reconnect GitHub or choose an authorized connection."
                .to_string(),
        ))
    })
    .await;

    assert!(matches!(result, Err(ScanError::Unprocessable(_))));
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(access_event_lines(&store, company).await.len(), 1);
}

#[tokio::test]
async fn successful_refresh_reuses_its_permit_and_charges_both_attempts() {
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41RETRY").await;
    let actor = board_user(Uuid::new_v4());
    let caller = scan_caller(&actor, company);
    let conn = wired_conn(
        &store,
        &provider,
        company,
        "retry",
        "fixture-credential",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "invalid-api-base",
        &caller,
        &actor,
    );
    let company_key = company.to_string();
    for _ in 0..28 {
        shared
            .limiter
            .acquire(&company_key, &caller.caller_id)
            .unwrap();
    }
    let attempts = AtomicUsize::new(0);
    let (scan, connection, grant) = scan_with_fallback(
        &ctx,
        vec![CandidateDescriptor::Connection(conn), CandidateDescriptor::Anonymous],
        |reader| {
            let attempts = &attempts;
            async move {
                reader.with_scan(Box::pin(async {
                    let result = reader.api_path("/repos/o/r", &CancellationToken::new()).await;
                    assert!(matches!(result, Err(ScanError::Provider(_))), "{result:?}");
                    if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                        return Err(ScanError::Unprocessable("GitHub denied repository access. Reconnect GitHub or choose an authorized connection.".to_string()));
                    }
                    Ok(minimal_scan(&reader))
                })).await
            }
        },
    ).await.unwrap();
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    assert_eq!(access_event_lines(&store, company).await.len(), 2);
    assert_eq!((connection, grant), (Some(conn.to_string()), None));
    assert_eq!(scan.connection_id, Some(conn.to_string()));
    assert!(matches!(
        shared.limiter.acquire(&company_key, &caller.caller_id),
        Err(ScanError::TooManyRequests {
            retry_after_seconds: 60,
            ..
        })
    ));
}

#[tokio::test]
async fn credential_resolution_rejects_non_board_actors() {
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41ACTORS").await;
    let conn = wired_conn(
        &store,
        &provider,
        company,
        "board-only",
        "fixture-credential",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    for run_id in [None, Some(Uuid::new_v4())] {
        let agent = agent_actor(company, run_id);
        let caller = scan_caller(&agent, company);
        let ctx = fallback_ctx(
            &store,
            &provider,
            &shared,
            "invalid-api-base",
            &caller,
            &agent,
        );
        let pinned = resolve_candidate_descriptors(&store, &caller, &agent, Some(conn), None).await;
        assert!(matches!(pinned, Err(ScanError::Unprocessable(_))));
        let unpinned = resolve_candidate_descriptors(&store, &caller, &agent, None, None)
            .await
            .unwrap();
        assert_eq!(unpinned, vec![CandidateDescriptor::Anonymous]);
        let wrong_descriptor = CandidateDescriptor::Connection(conn);
        assert!(
            resolve_descriptor(&ctx, &wrong_descriptor)
                .await
                .unwrap()
                .is_none()
        );
    }
    let none = Actor::None;
    let caller = scan_caller(&none, company);
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "invalid-api-base",
        &caller,
        &none,
    );
    assert!(
        resolve_descriptor(&ctx, &CandidateDescriptor::Anonymous)
            .await
            .is_err()
    );
    assert!(access_event_lines(&store, company).await.is_empty());
}

#[tokio::test]
async fn viewer_role_board_never_resolves_saved_credentials() {
    // GAP-FIX F7 (upstream tool-access.ts:721-722): an
    // active viewer-role member gets anonymous-only
    // (unpinned) and the viewer refusal (pinned) — saved
    // connection secrets are never decrypted for them.
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let company = make_company(&store, "P41VW").await;
    let viewer = store
        .create_user("Viewer", "viewer41@example.com", None)
        .await
        .expect("viewer user");
    store
        .ensure_membership(company, "user", &viewer.id.to_string(), Some("viewer"))
        .await
        .expect("viewer membership");
    let actor = board_user(viewer.id);
    let caller = scan_caller(&actor, company);
    let conn = wired_conn(
        &store,
        &provider,
        company,
        "vwconn",
        "tok-viewer",
        "2026-12-01T00:00:00.000Z",
    )
    .await;

    let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, None, None)
        .await
        .expect("viewer unpinned descriptors");
    assert_eq!(descriptors, vec![CandidateDescriptor::Anonymous]);
    let err = resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), None)
        .await
        .expect_err("viewer pinned refused");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == "GitHub access requires an active company member."),
        "{err:?}"
    );
    assert!(
        access_event_lines(&store, company).await.is_empty(),
        "viewer never decrypts a saved secret"
    );
}

#[test]
fn rotate_candidate_first_moves_chosen_front() {
    // GAP-FIX F5: the reader that actually succeeded goes
    // first on the next scan (upstream chosen-first sort).
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let mut descriptors = vec![
        CandidateDescriptor::Connection(a),
        CandidateDescriptor::Connection(b),
        CandidateDescriptor::Anonymous,
    ];
    rotate_candidate_first(&mut descriptors, Some(&b.to_string()));
    assert_eq!(
        descriptors,
        vec![
            CandidateDescriptor::Connection(b),
            CandidateDescriptor::Connection(a),
            CandidateDescriptor::Anonymous,
        ]
    );
    let mut descriptors2 = vec![
        CandidateDescriptor::Connection(a),
        CandidateDescriptor::Connection(b),
        CandidateDescriptor::Anonymous,
    ];
    rotate_candidate_first(&mut descriptors2, None);
    assert_eq!(
        descriptors2,
        vec![
            CandidateDescriptor::Anonymous,
            CandidateDescriptor::Connection(a),
            CandidateDescriptor::Connection(b),
        ],
        "anonymous chosen rotates first when it won"
    );
}

#[tokio::test]
async fn standalone_probe_api_path_acquires_limiter_permit() {
    // GAP-FIX limiter: a standalone api_path probe (no
    // with_scan lease) acquires under the stored keys, so a
    // permit already held for the same company+caller turns
    // it away with TooManyRequests and zero stub hits.
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let shared = production_shared_github_deps();
    let company = Uuid::new_v4().to_string();
    let caller = "board:probe-user".to_string();
    let reader = HttpGitHubRead::new_with_shared(
        base.clone(),
        None,
        None,
        None,
        company.clone(),
        caller.clone(),
        shared.clone(),
    );
    let held = shared
        .limiter
        .acquire(&company, &caller)
        .expect("hold the caller permit");
    let err = reader
        .api_path("/repos/o/r", &CancellationToken::new())
        .await
        .expect_err("probe must be limited while the permit is held");
    assert!(matches!(err, ScanError::TooManyRequests { .. }), "{err:?}");
    assert!(
        recorded.lock().unwrap().is_empty(),
        "limited probe sends no request"
    );
    drop(held);
    reader
        .api_path("/repos/o/r", &CancellationToken::new())
        .await
        .expect("probe acquires after release");
    assert_eq!(recorded.lock().unwrap().len(), 1);
}
