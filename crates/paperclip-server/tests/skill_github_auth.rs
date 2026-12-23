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
use paperclip_server::services::secrets::{LocalEncryptedProvider, SecretProvider, SecretResult};
use paperclip_server::services::skill_github_auth::{
    CandidateDescriptor, RECONNECT_MESSAGE, SkillScanCaller, SkillScanFallback,
    resolve_candidate_descriptors, resolve_descriptor, resolve_github_readers,
    rotate_candidate_first, scan_caller, scan_with_fallback,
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
        read_only_companies: Vec::new(),
        read_only: false,
        restricted_key: false,
    }
}

/// A session user with the active membership that saved
/// credentials require.
async fn board_member(store: &Store, company: Uuid) -> Actor {
    let user_id = Uuid::new_v4();
    store
        .ensure_membership(company, "user", &user_id.to_string(), Some("member"))
        .await
        .expect("membership");
    board_user(user_id)
}

fn board_nil(source: BoardSource) -> Actor {
    Actor::Board {
        user_id: Uuid::nil(),
        source,
        company_scope: None,
        instance_admin: true,
        memberships: Vec::new(),
        read_only_companies: Vec::new(),
        read_only: false,
        restricted_key: false,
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
    let actor = board_member(&store, company).await;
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
    let actor = board_member(&store, company).await;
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
    let actor = board_member(&store, company).await;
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
    let actor = board_member(&store, company).await;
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
    let base = "http://invalid.test";
    let store = Store::connect_memory().await.expect("memory store");
    let counts = Arc::new(CountingGrantProvider::default());
    let provider: Arc<dyn SecretProvider> = counts.clone();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P41S5").await;
    let actor = board_member(&store, company).await;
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
        "3",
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
    assert!(
        readers.is_empty(),
        "non-latest selector fails the candidate"
    );
    assert_eq!(counts.0.load(Ordering::SeqCst), 0);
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
    let actor = board_member(&store, company).await;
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
    let actor = board_member(&store, company).await;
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

    // Phase 43 flip (E43-5/E43-6): board + both pins + a
    // VALID user grant yields exactly one grant triple, the
    // scan succeeds with the GRANT token (never the shared
    // binding token seeded above), and one access event.
    let member = make_member_user(&store, company, "p43flip", "member").await;
    let grant_secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "token_grant_flip",
        "tok-grant-flip",
        "user",
        Some(member.to_string()),
        Some("def-flip".to_owned()),
    )
    .await;
    seed_tool_declaration(&store, company, "def-flip", conn, "oauth.access_token").await;
    seed_grant(
        &store,
        company,
        conn,
        "grant-flip",
        "user",
        Some(member.to_string().as_str()),
        None,
        &grant_refs_json(grant_secret),
        "active",
    )
    .await;
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let hits_before = recorded.lock().unwrap().len();
    let descriptors =
        resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), Some("grant-flip"))
            .await
            .expect("grant resolve");
    assert_eq!(
        descriptors,
        vec![CandidateDescriptor::Connection {
            connection_id: conn,
            grant_id: Some("grant-flip".to_string()),
        }]
    );
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let (_scan, chosen_conn, chosen_grant) = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect("valid pinned grant scans");
    assert_eq!(chosen_conn.as_deref(), Some(conn.to_string().as_str()));
    assert_eq!(chosen_grant.as_deref(), Some("grant-flip"));
    let auths = recorded_auths(&recorded);
    assert_eq!(
        auths[hits_before..],
        vec![Some(format!("Bearer {}", "token_grant_flip"))],
        "grant token on the wire, never the shared token"
    );
    assert_eq!(access_event_lines(&store, company).await.len(), 1);

    // Negative kept (E43-5 step 4): an UNKNOWN grant id
    // still emits its triple (enumeration touches no grant
    // rows), resolve skips it candidate-locally, and the
    // scan exhausts to the reconnect message with zero new
    // stub hits and zero new access events — never a
    // downgrade to the shared credential.
    let descriptors =
        resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), Some("grant-1"))
            .await
            .expect("grant resolve");
    assert_eq!(
        descriptors,
        vec![CandidateDescriptor::Connection {
            connection_id: conn,
            grant_id: Some("grant-1".to_string()),
        }]
    );
    let hits_before = recorded.lock().unwrap().len();
    let err = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect_err("unknown grant exhausts to reconnect");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == "Reconnect an active GitHub authorization to read this repository."),
        "{err:?}"
    );
    assert_eq!(
        recorded.lock().unwrap().len(),
        hits_before,
        "zero stub hits"
    );
    assert_eq!(access_event_lines(&store, company).await.len(), 1);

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
    let actor = board_member(&store, company).await;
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
    let actor = board_member(&store, company).await;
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
        let actor = board_member(&store, company).await;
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
            assert!(
                matches!(&err, ScanError::Http { code, .. } if code == "skill_source_github_rate_limited"),
                "{err:?}"
            );
        } else {
            assert!(
                matches!(&err, ScanError::Http { status: 422, message, .. } if message == "The tracked GitHub branch or revision is unavailable. Use the repository’s default branch or update its configured ref."),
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
    let actor = board_member(&store, company).await;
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
    let actor = board_member(&store, company).await;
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
    assert!(
        matches!(&err, ScanError::Http { status: 404, .. }),
        "{err:?}"
    );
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
        matches!(&err, ScanError::Http { status: 401 | 403, message, .. } if message == "GitHub denied repository access. Reconnect GitHub or choose an authorized connection."),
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

// ---- Phase 43 grant-arm fixtures ---------------------------------------

#[derive(Default)]
struct CountingGrantProvider(AtomicUsize);

impl SecretProvider for CountingGrantProvider {
    fn encrypt(&self, _company: &str, plaintext: &str) -> SecretResult<String> {
        Ok(plaintext.to_owned())
    }

    fn decrypt(&self, _company: &str, stored: &str) -> SecretResult<String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(stored.to_owned())
    }
}

async fn seed_tool_declaration(
    store: &Store,
    company: Uuid,
    definition: &str,
    connection: Uuid,
    path: &str,
) {
    sqlx::query(
        "INSERT INTO user_secret_declarations
         (id, company_id, user_secret_definition_id, target_type, target_id, config_path,
          env_key, created_at, updated_at)
         VALUES (?, ?, ?, 'tool_connection', ?, ?, 'GH_TOKEN',
                 '2026-12-01T00:00:00.000Z', '2026-12-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company.to_string())
    .bind(definition)
    .bind(connection.to_string())
    .bind(path)
    .execute(store.pool())
    .await
    .expect("seed tool declaration");
}

/// Creates a user + membership row (role verbatim).
async fn make_member_user(store: &Store, company: Uuid, slug: &str, role: &str) -> Uuid {
    let user = store
        .create_user(
            &format!("User {slug}"),
            &format!("{slug}@example.test"),
            None,
        )
        .await
        .expect("create user");
    store
        .ensure_membership(company, "user", &user.id.to_string(), Some(role))
        .await
        .expect("membership");
    user.id
}

/// Seeds a secret with explicit scope/owner/definition
/// shape (grant-arm ownership fixtures).
#[allow(clippy::too_many_arguments)]
async fn seed_secret_scoped(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    company: Uuid,
    plaintext: &str,
    name: &str,
    scope: &str,
    owner_user_id: Option<String>,
    definition_id: Option<String>,
) -> Uuid {
    let ciphertext = provider
        .encrypt(&company.to_string(), plaintext)
        .expect("encrypt fixture");
    // The access-event FK needs a real definition row.
    if let Some(definition) = &definition_id {
        sqlx::query(
            "INSERT OR IGNORE INTO user_secret_definitions \
             (id, company_id, key, name, created_at, updated_at) \
             VALUES (?, ?, ?, ?, '2026-12-01T00:00:00.000Z', '2026-12-01T00:00:00.000Z')",
        )
        .bind(definition)
        .bind(company.to_string())
        .bind(definition)
        .bind(definition)
        .execute(store.pool())
        .await
        .expect("seed user secret definition");
    }
    store
        .create_secret_wide(NewSecret {
            company_id: company,
            name: name.to_owned(),
            key: Some(name.to_owned()),
            scope: scope.to_owned(),
            ciphertext: ciphertext.clone(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: Some("local_encrypted".to_owned()),
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id,
            user_secret_definition_id: definition_id,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: sha256_hex(plaintext),
            fingerprint_sha256: sha256_hex(&ciphertext),
        })
        .await
        .expect("seed scoped secret")
        .id
}

/// `credential_secret_refs` TEXT in the upstream
/// `ToolCredentialSecretRef` shape.
fn grant_refs_json(secret_id: Uuid) -> String {
    format!(
        r#"[{{"secretId":"{secret_id}","versionSelector":"latest","configPath":"oauth.access_token"}}]"#
    )
}

/// Raw-insert one `connection_grants` row (0057 substrate;
/// tests seed via INSERT per contract E43-2).
#[allow(clippy::too_many_arguments)]
async fn seed_grant(
    store: &Store,
    company: Uuid,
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
          '2026-12-01T00:00:00.000Z', '2026-12-01T00:00:00.000Z')",
    )
    .bind(grant_id)
    .bind(company.to_string())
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

async fn seed_grant_member(store: &Store, company: Uuid, grant_id: &str, subject_id: &str) {
    sqlx::query(
        "INSERT INTO connection_grant_members \
         (id, company_id, grant_id, subject_type, subject_id, created_at) \
         VALUES (?, ?, ?, 'user', ?, '2026-12-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company.to_string())
    .bind(grant_id)
    .bind(subject_id)
    .execute(store.pool())
    .await
    .expect("seed grant member");
}

/// `scope|responsible|subjectType|subjectId|owner|definition`
/// per event row, insertion order (E43-6 audit pin fields).
async fn grant_event_rows(store: &Store, company: Uuid) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT secret_scope || '|' || COALESCE(responsible_user_id, '<null>') || '|' || \
         COALESCE(credential_subject_type, '<null>') || '|' || \
         COALESCE(credential_subject_id, '<null>') || '|' || \
         COALESCE(credential_owner_user_id, '<null>') || '|' || \
         COALESCE(user_secret_definition_id, '<null>') \
         FROM secret_access_events WHERE company_id = ? ORDER BY rowid ASC",
    )
    .bind(company.to_string())
    .fetch_all(store.pool())
    .await
    .expect("list grant events")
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
    let actor = board_member(&store, company).await;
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
            CandidateDescriptor::Connection {
                connection_id: newest,
                grant_id: None,
            },
            CandidateDescriptor::Connection {
                connection_id: _older,
                grant_id: None,
            },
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
    let actor = board_member(&store, company).await;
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
    let actor = board_member(&store, company).await;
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
    let actor = board_member(&store, company).await;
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
            resolve_descriptor(
                &ctx,
                &CandidateDescriptor::Connection {
                    connection_id: conn,
                    grant_id: None,
                },
            )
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
    let actor = board_member(&store, company).await;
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
        vec![CandidateDescriptor::Connection {
            connection_id: conn,
            grant_id: None,
        }],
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
    let actor = board_member(&store, company).await;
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
            CandidateDescriptor::Connection {
                connection_id: conn,
                grant_id: None,
            },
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
    let actor = board_member(&store, company).await;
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
        vec![
            CandidateDescriptor::Connection {
                connection_id: conn,
                grant_id: None,
            },
            CandidateDescriptor::Anonymous,
        ],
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
        let wrong_descriptor = CandidateDescriptor::Connection {
            connection_id: conn,
            grant_id: None,
        };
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
    // GAP-FIX F5 + Phase 43 E43-10 pair widening: the
    // reader that actually succeeded goes first on the next
    // scan (upstream chosen-first sort); match requires
    // BOTH (connection, grant) components equal.
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let conn = |connection_id: Uuid, grant_id: Option<&str>| CandidateDescriptor::Connection {
        connection_id,
        grant_id: grant_id.map(str::to_string),
    };
    let mut descriptors = vec![
        conn(a, Some("grant-a")),
        conn(b, Some("grant-b")),
        conn(b, None),
        CandidateDescriptor::Anonymous,
    ];
    rotate_candidate_first(
        &mut descriptors,
        Some((Some(b.to_string()), Some("grant-b".to_string()))),
    );
    assert_eq!(
        descriptors,
        vec![
            conn(b, Some("grant-b")),
            conn(a, Some("grant-a")),
            conn(b, None),
            CandidateDescriptor::Anonymous,
        ],
        "pair-exact chosen rotates first"
    );
    // Connection-only match must NOT rotate a grant triple
    // (two grants may share one connection).
    let mut descriptors2 = vec![
        conn(a, Some("grant-a")),
        conn(b, Some("grant-b")),
        CandidateDescriptor::Anonymous,
    ];
    rotate_candidate_first(&mut descriptors2, Some((Some(b.to_string()), None)));
    assert_eq!(
        descriptors2,
        vec![
            conn(a, Some("grant-a")),
            conn(b, Some("grant-b")),
            CandidateDescriptor::Anonymous,
        ],
        "grant mismatch leaves order unchanged"
    );
    // Anonymous chosen = Some((None, None)).
    let mut descriptors3 = vec![conn(a, None), conn(b, None), CandidateDescriptor::Anonymous];
    rotate_candidate_first(&mut descriptors3, Some((None, None)));
    assert_eq!(
        descriptors3,
        vec![CandidateDescriptor::Anonymous, conn(a, None), conn(b, None),],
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

// ---- Phase 43 resolver matrix (contract section 9) ---------------------

#[tokio::test]
async fn pinned_org_default_grant_wins_over_shared_secret() {
    // Matrix (a): org default grant + board member resolves
    // with the GRANT secret, not the shared binding secret
    // (both seeded distinct; grant wins). Audit: org grants
    // keep responsible/subject None, scope company.
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43ORG").await;
    let member = make_member_user(&store, company, "p43org", "member").await;
    let conn = wired_conn(
        &store,
        &provider,
        company,
        "orgwin",
        "token_shared_org",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let grant_secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "token_grant_org",
        "tok-grant-org",
        "company",
        None,
        None,
    )
    .await;
    seed_grant(
        &store,
        company,
        conn,
        "grant-org",
        "organization",
        None,
        None,
        &grant_refs_json(grant_secret),
        "active",
    )
    .await;
    sqlx::query("UPDATE connection_grants SET is_default = 1 WHERE id = 'grant-org'")
        .execute(store.pool())
        .await
        .expect("mark default");
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let descriptors =
        resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), Some("grant-org"))
            .await
            .expect("descriptors");
    let (_scan, _conn, grant) = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect("org grant scans");
    assert_eq!(grant.as_deref(), Some("grant-org"));
    assert_eq!(
        recorded_auths(&recorded),
        vec![Some(format!("Bearer {}", "token_grant_org"))]
    );
    assert_eq!(
        grant_event_rows(&store, company).await,
        vec!["company|<null>|<null>|<null>|<null>|<null>".to_string()]
    );
}

#[tokio::test]
async fn pinned_user_grants_select_caller_token_only() {
    // Matrix (c): two user grants on one connection with
    // distinct tokens — the caller's own grant resolves
    // with the caller's token; the other user's grant is
    // never used for this caller.
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43USR").await;
    let alice = make_member_user(&store, company, "p43alice", "member").await;
    let bob = make_member_user(&store, company, "p43bob", "member").await;
    let conn = make_connection(
        &store,
        company,
        "users",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    // A path has exactly one declaration. Both owners supply a value for it.
    let definition = "def-users";
    for (slug, subject, token) in [("alice", alice, "token_alice"), ("bob", bob, "token_bob")] {
        let secret = seed_secret_scoped(
            &store,
            &provider,
            company,
            token,
            &format!("tok-{slug}"),
            "user",
            Some(subject.to_string()),
            Some(definition.to_owned()),
        )
        .await;
        seed_grant(
            &store,
            company,
            conn,
            &format!("grant-{slug}"),
            "user",
            Some(subject.to_string().as_str()),
            None,
            &grant_refs_json(secret),
            "active",
        )
        .await;
    }
    seed_tool_declaration(&store, company, definition, conn, "oauth.access_token").await;
    let actor = board_user(alice);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let descriptors =
        resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), Some("grant-alice"))
            .await
            .expect("descriptors");
    let (_scan, _conn, grant) = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect("caller grant scans");
    assert_eq!(grant.as_deref(), Some("grant-alice"));
    assert_eq!(
        recorded_auths(&recorded),
        vec![Some(format!("Bearer {}", "token_alice"))]
    );
    assert_eq!(
        grant_event_rows(&store, company).await,
        vec![format!("user|{alice}|user|{alice}|{alice}|def-users")]
    );
    // Matrix (d): pinning BOB's grant as alice skips with
    // zero new hits and zero new events.
    let hits_before = recorded.lock().unwrap().len();
    let descriptors =
        resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), Some("grant-bob"))
            .await
            .expect("descriptors");
    assert!(
        resolve_descriptor(&ctx, &descriptors[0])
            .await
            .expect("resolve")
            .is_none(),
        "other user's grant must skip"
    );
    assert_eq!(recorded.lock().unwrap().len(), hits_before);
    assert_eq!(access_event_lines(&store, company).await.len(), 1);
}

#[tokio::test]
async fn pinned_grant_audience_matrix() {
    // Matrix (b): org-grant audience — empty audience opens
    // for a nil board and for members; a non-member board
    // user (no membership row) hard-rejects; a non-empty
    // audience requires listing.
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43AUD").await;
    let member = make_member_user(&store, company, "p43aud", "member").await;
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
    let secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "token_aud",
        "tok-aud",
        "company",
        None,
        None,
    )
    .await;
    seed_grant(
        &store,
        company,
        conn,
        "grant-aud",
        "organization",
        None,
        None,
        &grant_refs_json(secret),
        "active",
    )
    .await;
    let descriptor = CandidateDescriptor::Connection {
        connection_id: conn,
        grant_id: Some("grant-aud".to_string()),
    };

    // Nil board + empty audience resolves.
    let nil_actor = board_nil(BoardSource::LocalImplicit);
    let nil_caller = scan_caller(&nil_actor, company);
    let nil_ctx = fallback_ctx(&store, &provider, &shared, &base, &nil_caller, &nil_actor);
    assert!(
        resolve_descriptor(&nil_ctx, &descriptor)
            .await
            .expect("resolve")
            .is_some(),
        "nil board + empty audience resolves"
    );
    let events_after_nil = access_event_lines(&store, company).await.len();

    // Non-member board user (no membership row) rejects.
    let outsider = board_user(Uuid::new_v4());
    let outsider_caller = scan_caller(&outsider, company);
    let outsider_ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        &base,
        &outsider_caller,
        &outsider,
    );
    assert!(
        resolve_descriptor(&outsider_ctx, &descriptor)
            .await
            .expect("resolve")
            .is_none(),
        "non-member + non-null user hard-rejects"
    );

    // Non-empty audience: unlisted member rejects, listed
    // member resolves.
    seed_grant_member(&store, company, "grant-aud", &member.to_string()).await;
    let other = make_member_user(&store, company, "p43aud2", "member").await;
    let other_actor = board_user(other);
    let other_caller = scan_caller(&other_actor, company);
    let other_ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        &base,
        &other_caller,
        &other_actor,
    );
    assert!(
        resolve_descriptor(&other_ctx, &descriptor)
            .await
            .expect("resolve")
            .is_none(),
        "unlisted member rejects"
    );
    let member_actor = board_user(member);
    let member_caller = scan_caller(&member_actor, company);
    let member_ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        &base,
        &member_caller,
        &member_actor,
    );
    assert!(
        resolve_descriptor(&member_ctx, &descriptor)
            .await
            .expect("resolve")
            .is_some(),
        "listed member resolves"
    );
    // Only the two successful resolves recorded events;
    // resolve_descriptor never sends requests itself.
    assert_eq!(
        access_event_lines(&store, company).await.len(),
        events_after_nil + 1
    );
    assert!(recorded.lock().unwrap().is_empty());
}

#[derive(Clone, Default)]
struct GrantReadBarrier {
    state: Arc<GrantReadBarrierState>,
}

#[derive(Default)]
struct GrantReadBarrierState {
    worker: Mutex<Option<std::thread::ThreadId>>,
    pause: Mutex<Option<GrantReadPause>>,
}

struct GrantReadPause {
    reached: tokio::sync::oneshot::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for GrantReadBarrier {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        struct Statement(String);
        impl tracing::field::Visit for Statement {
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}

            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "db.statement" {
                    self.0 = value.to_owned();
                }
            }
        }

        let mut statement = Statement(String::new());
        event.record(&mut statement);
        let worker_id = std::thread::current().id();
        if statement.0.contains("phase43_grant_read_barrier") {
            *self.state.worker.lock().unwrap() = Some(worker_id);
        }
        if *self.state.worker.lock().unwrap() == Some(worker_id)
            && statement.0.contains("FROM connection_grants ")
            && let Some(pause) = self.state.pause.lock().unwrap().take()
        {
            let _ = pause.reached.send(());
            let _ = pause
                .resume
                .recv_timeout(std::time::Duration::from_secs(10));
        }
    }
}

#[tokio::test]
async fn restricted_grant_stays_denied_when_deleted_at_grant_read_boundary() {
    use tracing_subscriber::prelude::*;

    let barrier = GrantReadBarrier::default();
    tracing_subscriber::registry()
        .with(barrier.clone())
        .try_init()
        .expect("install query observer");
    let store = Store::connect_memory().await.expect("memory store");
    let counter = Arc::new(CountingGrantProvider::default());
    let provider: Arc<dyn SecretProvider> = counter.clone();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43RACE").await;
    let actor = board_nil(BoardSource::LocalImplicit);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "http://invalid.test",
        &caller,
        &actor,
    );
    let connection_id = make_connection(
        &store,
        company,
        "race",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "fixture",
        "grant-race",
        "company",
        None,
        None,
    )
    .await;
    let grant = "grant-read-race";
    seed_grant(
        &store,
        company,
        connection_id,
        grant,
        "organization",
        None,
        None,
        &grant_refs_json(secret),
        "active",
    )
    .await;
    seed_grant_member(&store, company, grant, "allowed-user").await;
    sqlx::query("SELECT 1 AS phase43_grant_read_barrier WHERE 1 = 1")
        .execute(store.pool())
        .await
        .expect("identify this fixture's SQLite worker");

    let (reached, grant_read) = tokio::sync::oneshot::channel();
    let (release, paused) = std::sync::mpsc::channel();
    *barrier.state.pause.lock().unwrap() = Some(GrantReadPause {
        reached,
        resume: paused,
    });
    let descriptor = CandidateDescriptor::Connection {
        connection_id,
        grant_id: Some(grant.to_owned()),
    };
    let delete_fixture = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), grant_read)
            .await
            .expect("grant read was observed")
            .expect("SQLite worker is paused");
        let deletion = sqlx::query("DELETE FROM connection_grants WHERE company_id = ? AND id = ?")
            .bind(company.to_string())
            .bind(grant)
            .execute(store.pool());
        let mut deletion = std::pin::pin!(deletion);
        // Queue on the single-connection pool before the paused read completes,
        // so the cascade runs before a separate audience read could acquire it.
        assert!(futures::poll!(deletion.as_mut()).is_pending());
        release.send(()).expect("release the grant read");
        assert_eq!(
            deletion
                .await
                .expect("delete fixture grant")
                .rows_affected(),
            1
        );
    };

    let (reader, ()) = tokio::join!(resolve_descriptor(&ctx, &descriptor), delete_fixture);
    assert!(
        reader.expect("resolve").is_none(),
        "a restricted grant cannot become eligible when its audience cascades away",
    );
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    assert!(access_event_lines(&store, company).await.is_empty());
}

#[tokio::test]
async fn grant_revoked_after_probe_is_refused_by_scan() {
    let store = Store::connect_memory().await.expect("memory store");
    let counter = Arc::new(CountingGrantProvider::default());
    let provider: Arc<dyn SecretProvider> = counter.clone();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43REVK").await;
    let actor = board_nil(BoardSource::LocalImplicit);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "http://invalid.test",
        &caller,
        &actor,
    );
    let conn = make_connection(
        &store,
        company,
        "revoke",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_scoped(
        &store, &provider, company, "fixture", "revoke", "company", None, None,
    )
    .await;
    let grant = "grant-revoked-after-probe";
    seed_grant(
        &store,
        company,
        conn,
        grant,
        "organization",
        None,
        None,
        &grant_refs_json(secret),
        "active",
    )
    .await;
    let candidates =
        resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), Some(grant))
            .await
            .expect("pinned candidates");

    let (_, _, probe_grant) = scan_with_fallback(&ctx, candidates.clone(), |reader| async move {
        Ok(minimal_scan(&reader))
    })
    .await
    .expect("probe resolves the live grant");
    assert_eq!(probe_grant.as_deref(), Some(grant));
    let probe_audit = access_event_lines(&store, company).await;
    assert_eq!(probe_audit.len(), 1);

    sqlx::query("UPDATE connection_grants SET status = 'revoked' WHERE id = ?")
        .bind(grant)
        .execute(store.pool())
        .await
        .expect("revoke grant after probe");
    let error = scan_with_fallback(&ctx, candidates, |_| async {
        panic!("scan must not receive a reader for the revoked grant");
    })
    .await
    .expect_err("scan exhausts the pinned candidate");
    assert!(matches!(error, ScanError::Unprocessable(ref message) if message == RECONNECT_MESSAGE));
    assert_eq!(counter.0.load(Ordering::SeqCst), 1);
    assert_eq!(access_event_lines(&store, company).await, probe_audit);
}

#[tokio::test]
async fn pinned_grant_policy_matrix() {
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43POL").await;
    let member = make_member_user(&store, company, "p43pol", "member").await;
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "http://invalid.test",
        &caller,
        &actor,
    );
    let org_secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "token_pol_org",
        "tok-pol-org",
        "company",
        None,
        None,
    )
    .await;
    let definition = "def-pol";
    let user_secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "token_pol_user",
        "tok-pol-user",
        "user",
        Some(member.to_string()),
        Some(definition.to_owned()),
    )
    .await;

    let mut expected_events = 0;
    for (policy, allow_org) in [
        ("per_user", false),
        ("per_agent", false),
        ("per_user_with_fallback", true),
    ] {
        let conn = make_connection(
            &store,
            company,
            policy,
            GITHUB_CONFIG,
            policy,
            "active",
            true,
        )
        .await;
        seed_tool_declaration(&store, company, definition, conn, "oauth.access_token").await;
        let owner = member.to_string();
        for (kind, subject, secret, allowed) in [
            ("organization", None, org_secret, allow_org),
            ("user", Some(owner.as_str()), user_secret, true),
        ] {
            let grant_id = format!("grant-{policy}-{kind}");
            seed_grant(
                &store,
                company,
                conn,
                &grant_id,
                kind,
                subject,
                None,
                &grant_refs_json(secret),
                "active",
            )
            .await;
            let descriptor = CandidateDescriptor::Connection {
                connection_id: conn,
                grant_id: Some(grant_id),
            };
            assert_eq!(
                resolve_descriptor(&ctx, &descriptor)
                    .await
                    .expect("resolve")
                    .is_some(),
                allowed,
                "{policy} / {kind}",
            );
            expected_events += usize::from(allowed);
            assert_eq!(
                access_event_lines(&store, company).await.len(),
                expected_events
            );
        }
    }

    assert_eq!(
        resolve_candidate_descriptors(&store, &caller, &actor, None, None)
            .await
            .expect("unpinned"),
        vec![CandidateDescriptor::Anonymous],
    );
}

#[tokio::test]
async fn pinned_grant_ownership_and_ref_skips_record_nothing() {
    // Matrix (e)(f)(g): ownership mismatches and bad refs
    // skip candidate-locally with zero events and zero hits.
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43OWN").await;
    let member = make_member_user(&store, company, "p43own", "member").await;
    let other = make_member_user(&store, company, "p43own2", "member").await;
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);

    async fn conn_with_grant(
        store: &Store,
        company: Uuid,
        tag: &str,
        grant_id: &str,
        kind: &str,
        subject: Option<String>,
        refs: &str,
    ) -> CandidateDescriptor {
        let conn =
            make_connection(store, company, tag, GITHUB_CONFIG, "shared", "active", true).await;
        seed_grant(
            store,
            company,
            conn,
            grant_id,
            kind,
            subject.as_deref(),
            None,
            refs,
            "active",
        )
        .await;
        CandidateDescriptor::Connection {
            connection_id: conn,
            grant_id: Some(grant_id.to_string()),
        }
    }

    // (e1) user-kind grant pointing at a company-scope secret.
    let company_secret = seed_secret_scoped(
        &store, &provider, company, "token_e1", "tok-e1", "company", None, None,
    )
    .await;
    let d = conn_with_grant(
        &store,
        company,
        "e1",
        "grant-e1",
        "user",
        Some(member.to_string()),
        &grant_refs_json(company_secret),
    )
    .await;
    assert!(
        resolve_descriptor(&ctx, &d)
            .await
            .expect("resolve")
            .is_none(),
        "e1"
    );

    // (e2) org grant pointing at a user-scope secret.
    let user_secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "token_e2",
        "tok-e2",
        "user",
        Some(member.to_string()),
        Some("def-e2".to_owned()),
    )
    .await;
    let d = conn_with_grant(
        &store,
        company,
        "e2",
        "grant-e2",
        "organization",
        None,
        &grant_refs_json(user_secret),
    )
    .await;
    assert!(
        resolve_descriptor(&ctx, &d)
            .await
            .expect("resolve")
            .is_none(),
        "e2"
    );

    // (f) user grant whose secret owner differs from subject.
    let wrong_owner_secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "token_f",
        "tok-f",
        "user",
        Some(other.to_string()),
        Some("def-f".to_owned()),
    )
    .await;
    let d = conn_with_grant(
        &store,
        company,
        "f",
        "grant-f",
        "user",
        Some(member.to_string()),
        &grant_refs_json(wrong_owner_secret),
    )
    .await;
    // Declared, so only the foreign owner can refuse it.
    let f_connection = d.connection_id().expect("connection descriptor");
    seed_tool_declaration(&store, company, "def-f", f_connection, "oauth.access_token").await;
    assert!(
        resolve_descriptor(&ctx, &d)
            .await
            .expect("resolve")
            .is_none(),
        "f"
    );

    // (g1) malformed credential_secret_refs JSON.
    let d = conn_with_grant(
        &store,
        company,
        "g1",
        "grant-g1",
        "organization",
        None,
        "not-json{[",
    )
    .await;
    assert!(
        resolve_descriptor(&ctx, &d)
            .await
            .expect("resolve")
            .is_none(),
        "g1"
    );

    // (g2) refs with no oauth.access_token-class configPath.
    let plain_secret = seed_secret_scoped(
        &store, &provider, company, "token_g2", "tok-g2", "company", None, None,
    )
    .await;
    let d = conn_with_grant(
        &store,
        company,
        "g2",
        "grant-g2",
        "organization",
        None,
        &format!(
            r#"[{{"secretId":"{plain_secret}","versionSelector":"latest","configPath":"unrelated.path"}}]"#
        ),
    )
    .await;
    assert!(
        resolve_descriptor(&ctx, &d)
            .await
            .expect("resolve")
            .is_none(),
        "g2"
    );

    // (g3) matching ref without a secretId.
    let d = conn_with_grant(
        &store,
        company,
        "g3",
        "grant-g3",
        "organization",
        None,
        r#"[{"versionSelector":"latest","configPath":"oauth.access_token"}]"#,
    )
    .await;
    assert!(
        resolve_descriptor(&ctx, &d)
            .await
            .expect("resolve")
            .is_none(),
        "g3"
    );

    assert!(
        access_event_lines(&store, company).await.is_empty(),
        "pre-fence skips record nothing"
    );
    assert!(recorded.lock().unwrap().is_empty(), "zero stub hits");
}

#[tokio::test]
async fn pinned_grant_gate_agentkind_viewer_and_status_pins() {
    // Matrix (h)(j)(k) + status negatives: gate-fail skips,
    // agent-kind grants resolve for nobody (board), the
    // viewer fence precedes the grant arm, and
    // revoked/expired/needs-re-auth/cross-company grants
    // exhaust to reconnect with zero hits/events.
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43PIN").await;
    let member = make_member_user(&store, company, "p43pin", "member").await;
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let org_secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "token_pin",
        "tok-pin",
        "company",
        None,
        None,
    )
    .await;

    // (h) gate-fail connection (disabled) with valid grant.
    let disabled_conn = make_connection(
        &store,
        company,
        "disabled",
        GITHUB_CONFIG,
        "shared",
        "active",
        false,
    )
    .await;
    seed_grant(
        &store,
        company,
        disabled_conn,
        "grant-disabled",
        "organization",
        None,
        None,
        &grant_refs_json(org_secret),
        "active",
    )
    .await;
    let d = CandidateDescriptor::Connection {
        connection_id: disabled_conn,
        grant_id: Some("grant-disabled".to_string()),
    };
    assert!(
        resolve_descriptor(&ctx, &d)
            .await
            .expect("resolve")
            .is_none(),
        "h"
    );

    // (k) agent-kind grant + board actor skips (B3 pin).
    let agent_id = {
        use paperclip_domain::{AdapterType, AgentRole};
        store
            .create_agent(
                company,
                "P43 Agent",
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
    let agent_conn = make_connection(
        &store,
        company,
        "agentk",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    seed_grant(
        &store,
        company,
        agent_conn,
        "grant-agent",
        "agent",
        None,
        Some(agent_id.to_string()),
        &grant_refs_json(org_secret),
        "active",
    )
    .await;
    let d = CandidateDescriptor::Connection {
        connection_id: agent_conn,
        grant_id: Some("grant-agent".to_string()),
    };
    assert!(
        resolve_descriptor(&ctx, &d)
            .await
            .expect("resolve")
            .is_none(),
        "k"
    );

    // (j) viewer-role member: pinned (both pins) refuses
    // with the viewer message BEFORE the grant arm;
    // unpinned is anonymous-only.
    let viewer = make_member_user(&store, company, "p43viewer", "viewer").await;
    let viewer_actor = board_user(viewer);
    let viewer_caller = scan_caller(&viewer_actor, company);
    let err = resolve_candidate_descriptors(
        &store,
        &viewer_caller,
        &viewer_actor,
        Some(agent_conn),
        Some("grant-agent"),
    )
    .await
    .expect_err("viewer pinned refused");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == "GitHub access requires an active company member."),
        "{err:?}"
    );
    let unpinned = resolve_candidate_descriptors(&store, &viewer_caller, &viewer_actor, None, None)
        .await
        .expect("viewer unpinned");
    assert_eq!(unpinned, vec![CandidateDescriptor::Anonymous]);

    // Status negatives on a healthy shared connection:
    // descriptor emitted, scan exhausts to reconnect.
    let healthy_conn = make_connection(
        &store,
        company,
        "healthy",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    for (grant_id, status) in [
        ("grant-revoked", "revoked"),
        ("grant-expired", "expired"),
        ("grant-needs", "needs_reauthorization"),
    ] {
        seed_grant(
            &store,
            company,
            healthy_conn,
            grant_id,
            "organization",
            None,
            None,
            &grant_refs_json(org_secret),
            status,
        )
        .await;
        let descriptors = resolve_candidate_descriptors(
            &store,
            &caller,
            &actor,
            Some(healthy_conn),
            Some(grant_id),
        )
        .await
        .expect("descriptors");
        assert_eq!(descriptors.len(), 1, "{status} still emits its triple");
        let err = scan_with_fallback(
            &ctx,
            descriptors,
            |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
        )
        .await
        .expect_err("non-active grant exhausts");
        assert!(
            matches!(&err, ScanError::Unprocessable(m) if m == "Reconnect an active GitHub authorization to read this repository."),
            "{status}: {err:?}"
        );
    }
    // Cross-company grant id pinned under this company:
    // indistinguishable skip, same exhaustion.
    let company_b = make_company(&store, "P43PNB").await;
    let conn_b = make_connection(
        &store,
        company_b,
        "crossb",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret_b = seed_secret_scoped(
        &store,
        &provider,
        company_b,
        "token_cross",
        "tok-cross",
        "company",
        None,
        None,
    )
    .await;
    seed_grant(
        &store,
        company_b,
        conn_b,
        "grant-cross",
        "organization",
        None,
        None,
        &grant_refs_json(secret_b),
        "active",
    )
    .await;
    let descriptors = resolve_candidate_descriptors(
        &store,
        &caller,
        &actor,
        Some(healthy_conn),
        Some("grant-cross"),
    )
    .await
    .expect("descriptors");
    assert!(
        resolve_descriptor(&ctx, &descriptors[0])
            .await
            .expect("resolve")
            .is_none(),
        "cross-company grant skips"
    );

    assert!(
        access_event_lines(&store, company).await.is_empty(),
        "all pins skip pre-fence: zero events"
    );
    assert!(recorded.lock().unwrap().is_empty(), "zero stub hits");
}

#[tokio::test]
async fn pinned_grant_stale_token_denied_retry_exhausts_without_shared_downgrade() {
    // Matrix (l) / E43-8 BLOCKED refresh pin: an expired
    // grant token resolves (no expiry gate), GitHub 401s,
    // the denied-retry-once re-resolves fresh, exhaustion
    // is the denied error — and the shared credential is
    // NEVER tried (the pinned vec carries no shared
    // descriptor; every recorded auth is the grant token).
    let respond: Responder = Arc::new(move |_path, auth| {
        if auth == Some(format!("Bearer {}", "token_stale_grant").as_str()) {
            (401, "{}".to_string())
        } else {
            (200, "{}".to_string())
        }
    });
    let (base, recorded) = spawn_stub(respond).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43STALE").await;
    let member = make_member_user(&store, company, "p43stale", "member").await;
    let conn = wired_conn(
        &store,
        &provider,
        company,
        "stale",
        "token_shared_stale",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let grant_secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "token_stale_grant",
        "tok-stale-grant",
        "user",
        Some(member.to_string()),
        Some("def-stale".to_owned()),
    )
    .await;
    seed_tool_declaration(&store, company, "def-stale", conn, "oauth.access_token").await;
    seed_grant(
        &store,
        company,
        conn,
        "grant-stale",
        "user",
        Some(member.to_string().as_str()),
        None,
        &grant_refs_json(grant_secret),
        "active",
    )
    .await;
    // GAP-FIX test fidelity: carry EXPIRED OAuth metadata
    // in `provider_tenant` (the upstream expiry carrier) so
    // a future expiry gate keyed on it would change this
    // test's outcome — RS has none (E43-8), the stale token
    // still resolves below.
    sqlx::query(
        "UPDATE connection_grants SET provider_tenant = ? WHERE id = 'grant-stale'",
    )
    .bind(
        r#"{"oauth":{"accessTokenExpiresAt":"2020-01-01T00:00:00Z","refreshTokenExpiresAt":"2020-01-01T00:00:00Z"}}"#,
    )
    .execute(store.pool())
    .await
    .expect("stamp expired oauth metadata");
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let descriptors =
        resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), Some("grant-stale"))
            .await
            .expect("descriptors");
    assert_eq!(
        descriptors,
        vec![CandidateDescriptor::Connection {
            connection_id: conn,
            grant_id: Some("grant-stale".to_string()),
        }],
        "no shared or anonymous descriptor in the pinned vec"
    );
    // No expiry gate (E43-8): the stale token still
    // RESOLVES despite the expired `provider_tenant`
    // metadata — GitHub's 401 is the only expiry signal.
    assert!(
        resolve_descriptor(&ctx, &descriptors[0])
            .await
            .expect("resolve stale")
            .is_some(),
        "expired-metadata grant still resolves (no expiry gate)"
    );
    let err = scan_with_fallback(
        &ctx,
        descriptors,
        |reader: Arc<dyn GitHubRead>| async move { probe(&reader, "/repos/o/r").await },
    )
    .await
    .expect_err("stale grant exhausts after one retry");
    assert!(
        matches!(&err, ScanError::Http { status: 401 | 403, message, .. } if message == "GitHub denied repository access. Reconnect GitHub or choose an authorized connection."),
        "{err:?}"
    );
    assert_eq!(
        recorded_auths(&recorded),
        vec![
            Some(format!("Bearer {}", "token_stale_grant")),
            Some(format!("Bearer {}", "token_stale_grant")),
        ],
        "exactly one denied-retry; shared token never sent"
    );
    assert_eq!(
        access_event_lines(&store, company).await.len(),
        3,
        "one decrypt event per attempt (pre-scan resolve + scan + denied-retry)"
    );
}

#[tokio::test]
async fn grant_only_pin_fails_closed_empty() {
    // E43-5 step 4: a grant id without its connection
    // cannot be fenced — zero candidates (agents reach the
    // same empty arm when unpinned-connection).
    let store = Store::connect_memory().await.expect("memory store");
    let company = make_company(&store, "P43ONLY").await;
    let actor = board_member(&store, company).await;
    let caller = scan_caller(&actor, company);
    let descriptors = resolve_candidate_descriptors(&store, &caller, &actor, None, Some("grant-x"))
        .await
        .expect("grant-only resolve");
    assert!(descriptors.is_empty());
    let agent = agent_actor(company, None);
    let agent_caller = scan_caller(&agent, company);
    let descriptors =
        resolve_candidate_descriptors(&store, &agent_caller, &agent, None, Some("grant-x"))
            .await
            .expect("agent grant-only resolve");
    assert!(
        descriptors.is_empty(),
        "agents never resolve board grants (B3)"
    );
}

#[tokio::test]
async fn legacy_shared_suppressed_when_grant_rows_exist() {
    // GAP-FIX HIGH/MEDIUM: upstream `legacyShared =
    // !grants.length && policy === 'shared'`
    // (`tool-access.ts:739`) — a shared-policy connection
    // carrying ANY grant row never serves the shared
    // (`grant_id: None`) credential: pinned-connection-only
    // fails closed empty, unpinned skips the row, and a
    // hand-built shared descriptor resolves `None` with no
    // decrypt/event. Shared token never reaches the stub.
    let (base, recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43LEG").await;
    let member = make_member_user(&store, company, "p43leg", "member").await;
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(&store, &provider, &shared, &base, &caller, &actor);
    let conn = wired_conn(
        &store,
        &provider,
        company,
        "leg",
        "tok-shared-legacy",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let grant_secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "tok-grant-legacy",
        "tok-grant-legacy",
        "company",
        None,
        None,
    )
    .await;
    seed_grant(
        &store,
        company,
        conn,
        "grant-leg",
        "organization",
        None,
        None,
        &grant_refs_json(grant_secret),
        "active",
    )
    .await;

    // Pinned connection-only: fail-closed empty (no
    // downgrade to the shared credential, no anonymous).
    let pinned = resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), None)
        .await
        .expect("pinned descriptors");
    assert!(pinned.is_empty(), "grant-bearing conn emits no shared");
    let err = scan_with_fallback(&ctx, pinned, |reader: Arc<dyn GitHubRead>| async move {
        probe(&reader, "/repos/o/r").await
    })
    .await
    .expect_err("exhausts to reconnect");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == RECONNECT_MESSAGE),
        "{err:?}"
    );

    // Hand-built shared descriptor: resolve-time defense.
    let manual = CandidateDescriptor::Connection {
        connection_id: conn,
        grant_id: None,
    };
    assert!(
        resolve_descriptor(&ctx, &manual)
            .await
            .expect("resolve manual")
            .is_none(),
        "shared arm never mints on a grant-bearing connection"
    );

    // Unpinned: rows with grants are skipped entirely.
    let unpinned = resolve_candidate_descriptors(&store, &caller, &actor, None, None)
        .await
        .expect("unpinned descriptors");
    assert_eq!(unpinned, vec![CandidateDescriptor::Anonymous]);

    assert!(
        recorded.lock().unwrap().is_empty(),
        "shared token never sent"
    );
    assert_eq!(
        access_event_lines(&store, company).await.len(),
        0,
        "no decrypt attempted"
    );

    // Control: a grant-free shared connection still serves.
    let plain = wired_conn(
        &store,
        &provider,
        company,
        "plain",
        "tok-shared-plain",
        "2026-12-01T00:00:00.000Z",
    )
    .await;
    let pinned_plain = resolve_candidate_descriptors(&store, &caller, &actor, Some(plain), None)
        .await
        .expect("plain pinned");
    assert_eq!(
        pinned_plain,
        vec![CandidateDescriptor::Connection {
            connection_id: plain,
            grant_id: None,
        }]
    );
}

#[tokio::test]
async fn user_grant_requires_active_definition_and_exact_declaration() {
    let store = Store::connect_memory().await.expect("memory store");
    let counter = Arc::new(CountingGrantProvider::default());
    let provider: Arc<dyn SecretProvider> = counter.clone();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43DECL").await;
    let member = make_member_user(&store, company, "p43decl", "member").await;
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "http://invalid.test",
        &caller,
        &actor,
    );
    let other = make_connection(
        &store,
        company,
        "other",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;

    let mut refused = Vec::new();
    for (tag, required) in [
        ("disabled", true),
        ("undeclared", true),
        ("other-path", true),
        ("other-connection", true),
        ("optional-undeclared", false),
        ("value-deleted", true),
        ("optional-value-deleted", false),
    ] {
        let conn = make_connection(
            &store,
            company,
            tag,
            GITHUB_CONFIG,
            "shared",
            "active",
            true,
        )
        .await;
        let secret = seed_secret_scoped(
            &store,
            &provider,
            company,
            "fixture",
            tag,
            "user",
            Some(member.to_string()),
            Some(tag.to_owned()),
        )
        .await;

        match tag {
            "disabled" => {
                seed_tool_declaration(&store, company, tag, conn, "oauth.access_token").await;
                sqlx::query("UPDATE user_secret_definitions SET status = 'disabled' WHERE id = ?")
                    .bind(tag)
                    .execute(store.pool())
                    .await
                    .expect("disable definition");
            }
            "other-path" => {
                seed_tool_declaration(&store, company, tag, conn, "oauth.refresh_token").await;
            }
            "other-connection" => {
                seed_tool_declaration(&store, company, tag, other, "oauth.access_token").await;
            }
            "value-deleted" | "optional-value-deleted" => {
                seed_tool_declaration(&store, company, tag, conn, "oauth.access_token").await;
                sqlx::query("UPDATE company_secrets SET status = 'deleted' WHERE id = ?")
                    .bind(secret.to_string())
                    .execute(store.pool())
                    .await
                    .expect("delete fixture value");
            }
            _ => {}
        }
        let refs = serde_json::json!([{
            "secretId": secret,
            "configPath": "oauth.access_token",
            "required": required,
        }]);
        seed_grant(
            &store,
            company,
            conn,
            tag,
            "user",
            Some(&member.to_string()),
            None,
            &refs.to_string(),
            "active",
        )
        .await;
        let descriptor = CandidateDescriptor::Connection {
            connection_id: conn,
            grant_id: Some(tag.to_owned()),
        };
        refused.push((
            tag,
            resolve_descriptor(&ctx, &descriptor)
                .await
                .expect("resolve")
                .is_none(),
        ));
    }

    let events = access_event_lines(&store, company).await;
    assert!(
        refused.iter().all(|(_, denied)| *denied)
            && counter.0.load(Ordering::SeqCst) == 0
            && events.is_empty(),
        "expected every case to refuse before decrypt or secret-access audit: {refused:?}, decrypts={}, access events={events:?}",
        counter.0.load(Ordering::SeqCst),
    );
}

#[tokio::test]
async fn optional_user_grant_resolves_an_available_declared_value() {
    let store = Store::connect_memory().await.expect("memory store");
    let count = Arc::new(CountingGrantProvider::default());
    let provider: Arc<dyn SecretProvider> = count.clone();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43OPTV").await;
    let member = make_member_user(&store, company, "p43optv", "member").await;
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "http://invalid.test",
        &caller,
        &actor,
    );
    let conn = make_connection(
        &store,
        company,
        "optional",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let definition = "def-optional";
    let secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "fixture",
        "optional",
        "user",
        Some(member.to_string()),
        Some(definition.to_owned()),
    )
    .await;
    seed_tool_declaration(&store, company, definition, conn, "oauth.access_token").await;
    let refs = serde_json::json!([{
        "secretId": secret,
        "configPath": "oauth.access_token",
        "required": false,
    }]);
    seed_grant(
        &store,
        company,
        conn,
        "optional",
        "user",
        Some(&member.to_string()),
        None,
        &refs.to_string(),
        "active",
    )
    .await;
    let descriptor = CandidateDescriptor::Connection {
        connection_id: conn,
        grant_id: Some("optional".to_owned()),
    };
    assert!(
        resolve_descriptor(&ctx, &descriptor)
            .await
            .expect("resolve")
            .is_some()
    );
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        access_event_lines(&store, company).await,
        vec![format!(
            "tool_connection|{conn}|oauth.access_token|success|<null>"
        )],
    );
}

#[tokio::test]
async fn grant_version_selector_only_defaults_for_absent_or_null() {
    let store = Store::connect_memory().await.expect("memory store");
    let counts = Arc::new(CountingGrantProvider::default());
    let provider: Arc<dyn SecretProvider> = counts.clone();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43VER").await;
    let actor = board_nil(BoardSource::LocalImplicit);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "http://invalid.test",
        &caller,
        &actor,
    );
    let secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "tok-verabs",
        "token_verabs",
        "company",
        None,
        None,
    )
    .await;
    let mut expected_decrypts = 0;
    let mut expected_events = Vec::new();
    for (tag, selector, resolves) in [
        ("absent", None, true),
        ("null", Some(serde_json::Value::Null), true),
        ("latest", Some(serde_json::json!("latest")), true),
        ("numeric", Some(serde_json::json!(3)), false),
        ("string", Some(serde_json::json!("3")), false),
        ("bool", Some(serde_json::json!(false)), false),
        ("object", Some(serde_json::json!({})), false),
    ] {
        let conn = make_connection(
            &store,
            company,
            tag,
            GITHUB_CONFIG,
            "shared",
            "active",
            true,
        )
        .await;
        let grant_id = format!("grant-{tag}");
        let mut reference = serde_json::json!({
            "secretId": secret,
            "configPath": "oauth.access_token",
        });
        if let Some(selector) = selector {
            reference["versionSelector"] = selector;
        }
        seed_grant(
            &store,
            company,
            conn,
            &grant_id,
            "organization",
            None,
            None,
            &serde_json::json!([reference]).to_string(),
            "active",
        )
        .await;
        let descriptor = CandidateDescriptor::Connection {
            connection_id: conn,
            grant_id: Some(grant_id),
        };
        assert_eq!(
            resolve_descriptor(&ctx, &descriptor)
                .await
                .expect("resolve")
                .is_some(),
            resolves,
            "{tag} version selector",
        );
        expected_decrypts += usize::from(resolves);
        assert_eq!(counts.0.load(Ordering::SeqCst), expected_decrypts, "{tag}");
        let outcome = if resolves {
            "success|<null>"
        } else {
            "failure|version_missing"
        };
        expected_events.push(format!(
            "tool_connection|{conn}|oauth.access_token|{outcome}"
        ));
        assert_eq!(access_event_lines(&store, company).await, expected_events);
    }
}

#[tokio::test]
async fn grant_fence_failure_event_carries_no_secret_attribution() {
    // GAP-FIX LOW audit alignment: a grant secret failing
    // the lifecycle fence (soft-deleted) records exactly
    // one `provider_error` event with NO secret attribution
    // — the shared arm's posture (only fence-passing
    // secrets supply audit metadata).
    let base = "http://invalid.test";
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43FENCE").await;
    let member = make_member_user(&store, company, "p43fence", "member").await;
    let actor = board_user(member);
    let caller = scan_caller(&actor, company);
    let ctx = fallback_ctx(&store, &provider, &shared, base, &caller, &actor);
    let conn = make_connection(
        &store,
        company,
        "fence",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "tok-fence",
        "token_fence",
        "user",
        Some(member.to_string()),
        Some("def-fence".to_owned()),
    )
    .await;
    seed_grant(
        &store,
        company,
        conn,
        "grant-fence",
        "user",
        Some(member.to_string().as_str()),
        None,
        &grant_refs_json(secret),
        "active",
    )
    .await;
    seed_tool_declaration(&store, company, "def-fence", conn, "oauth.access_token").await;
    soft_delete_secret(&store, secret).await;
    let descriptor = CandidateDescriptor::Connection {
        connection_id: conn,
        grant_id: Some("grant-fence".to_string()),
    };
    assert!(
        resolve_descriptor(&ctx, &descriptor)
            .await
            .expect("resolve")
            .is_none(),
        "deleted secret fails the fence"
    );
    let row: (Option<String>, String, String, Option<String>) = sqlx::query_as(
        "SELECT secret_id, secret_scope, outcome, error_code \
         FROM secret_access_events WHERE company_id = ?",
    )
    .bind(company.to_string())
    .fetch_one(store.pool())
    .await
    .expect("one event");
    assert_eq!(row.0, None, "fence-fail carries no secret id");
    assert_eq!(row.1, "user");
    assert_eq!(row.2, "failure");
    assert_eq!(row.3.as_deref(), Some("provider_error"));
    assert_eq!(access_event_lines(&store, company).await.len(), 1);
}

#[tokio::test]
async fn instance_admin_without_membership_cannot_use_saved_credentials() {
    let store = Store::connect_memory().await.expect("memory store");
    let counter = Arc::new(CountingGrantProvider::default());
    let provider: Arc<dyn SecretProvider> = counter.clone();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43ADM").await;
    let conn = make_connection(
        &store,
        company,
        "admin",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_scoped(
        &store, &provider, company, "fixture", "admin", "company", None, None,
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
    // `board_user` is an instance administrator; this one
    // belongs to no company.
    let admin = board_user(Uuid::new_v4());
    let caller = scan_caller(&admin, company);
    let ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        "http://invalid.test",
        &caller,
        &admin,
    );

    let unpinned = resolve_candidate_descriptors(&store, &caller, &admin, None, None)
        .await
        .expect("unpinned candidates");
    let pinned = resolve_candidate_descriptors(&store, &caller, &admin, Some(conn), None).await;
    let direct = resolve_descriptor(
        &ctx,
        &CandidateDescriptor::Connection {
            connection_id: conn,
            grant_id: None,
        },
    )
    .await
    .expect("resolve");

    assert_eq!(unpinned, vec![CandidateDescriptor::Anonymous]);
    assert!(
        matches!(&pinned, Err(ScanError::Unprocessable(message))
            if message == "GitHub access requires an active company member."),
        "{pinned:?}"
    );
    assert!(direct.is_none());
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    assert!(access_event_lines(&store, company).await.is_empty());
}

#[tokio::test]
async fn viewer_grant_only_pin_fails_closed() {
    let store = Store::connect_memory().await.expect("memory store");
    let company = make_company(&store, "P43VGO").await;
    let viewer = make_member_user(&store, company, "p43vgo", "viewer").await;
    let actor = board_user(viewer);
    let caller = scan_caller(&actor, company);
    let conn = make_connection(
        &store,
        company,
        "vgo",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let grant_only = resolve_candidate_descriptors(&store, &caller, &actor, None, Some("grant-x"))
        .await
        .expect("viewer grant-only");
    assert!(
        grant_only.is_empty(),
        "incomplete pin must have no candidates: {grant_only:?}"
    );
    let err = resolve_candidate_descriptors(&store, &caller, &actor, Some(conn), Some("grant-x"))
        .await
        .expect_err("viewer pinned connection refused");
    assert!(
        matches!(&err, ScanError::Unprocessable(m) if m == "GitHub access requires an active company member."),
        "{err:?}"
    );
}

#[tokio::test]
async fn nil_session_board_denied_org_grant_local_implicit_allowed() {
    // GAP-FIX LOW latent: a nil NON-trusted (Session) board
    // user never resolves an org grant — upstream
    // `gitHubReadGrantAccess` throws for
    // `!localTrusted && userId == null` before audience
    // evaluation. A nil LocalImplicit (trusted) board keeps
    // the empty-audience open.
    let (base, _recorded) = spawn_stub(fixed(200)).await;
    let store = Store::connect_memory().await.expect("memory store");
    let provider = test_provider();
    let shared = production_shared_github_deps();
    let company = make_company(&store, "P43NIL").await;
    let conn = make_connection(
        &store,
        company,
        "nilorg",
        GITHUB_CONFIG,
        "shared",
        "active",
        true,
    )
    .await;
    let secret = seed_secret_scoped(
        &store,
        &provider,
        company,
        "tok-nilorg",
        "token_nilorg",
        "company",
        None,
        None,
    )
    .await;
    seed_grant(
        &store,
        company,
        conn,
        "grant-nilorg",
        "organization",
        None,
        None,
        &grant_refs_json(secret),
        "active",
    )
    .await;
    let descriptor = CandidateDescriptor::Connection {
        connection_id: conn,
        grant_id: Some("grant-nilorg".to_string()),
    };

    let session_nil = board_nil(BoardSource::Session);
    let session_caller = scan_caller(&session_nil, company);
    let session_ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        &base,
        &session_caller,
        &session_nil,
    );
    assert!(
        resolve_descriptor(&session_ctx, &descriptor)
            .await
            .expect("resolve session nil")
            .is_none(),
        "nil Session board denied even with empty audience"
    );
    assert_eq!(access_event_lines(&store, company).await.len(), 0);

    let trusted_nil = board_nil(BoardSource::LocalImplicit);
    let trusted_caller = scan_caller(&trusted_nil, company);
    let trusted_ctx = fallback_ctx(
        &store,
        &provider,
        &shared,
        &base,
        &trusted_caller,
        &trusted_nil,
    );
    assert!(
        resolve_descriptor(&trusted_ctx, &descriptor)
            .await
            .expect("resolve trusted nil")
            .is_some(),
        "nil LocalImplicit (trusted) keeps empty-audience open"
    );
    assert_eq!(access_event_lines(&store, company).await.len(), 1);
}
