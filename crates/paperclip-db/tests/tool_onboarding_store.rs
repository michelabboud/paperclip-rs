//! W3-20a store tests: onboarding finalize/cancel db ops.
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{NewToolApplicationFull, SigninCancelBegin, Store};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";

async fn setup(store: &Store, prefix: &str) -> (Uuid, Uuid, Uuid) {
    let cid = store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id;
    let app = store
        .create_tool_application(
            cid,
            &NewToolApplicationFull {
                application_key: Some("app-1".to_owned()),
                name: "App".to_owned(),
                type_: "rest_api".to_owned(),
                status: "active".to_owned(),
                description: None,
                plugin_id: None,
                owner_agent_id: None,
                owner_user_id: None,
                metadata: "{}".to_owned(),
            },
        )
        .await
        .expect("create app");
    let conn_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
         transport, auth_kind, credential_policy, status, config, transport_config, \
         credential_refs, credential_secret_refs, created_at, updated_at) \
         VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', 'oauth', 'per_user', 'draft', '{}', '{}', \
         '[{\"name\":\"oauth.access_token\",\"secretId\":\"s1\"}]', \
         '[{\"secretId\":\"s1\",\"configPath\":\"oauth.access_token\"}]', ?, ?)",
    )
    .bind(conn_id.to_string())
    .bind(cid.to_string())
    .bind(app.id.to_string())
    .bind(format!("conn/{conn_id}"))
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed connection");
    (cid, app.id, conn_id)
}

async fn seed_oauth_state(store: &Store, cid: Uuid, conn: Uuid) {
    sqlx::query(
        "INSERT INTO tool_oauth_states (state_hash, company_id, connection_id, \
         code_verifier_enc, client_id, redirect_uri, credential_policy, created_by_user_id, session_id, expires_at, created_at) \
         VALUES ('h1', ?, ?, 'enc', 'cid', 'https://x/cb', 'per_user', 'user-1', 'sess1', ?, ?)",
    )
    .bind(cid.to_string())
    .bind(conn.to_string())
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed oauth state");
}

async fn seed_personal_grant(
    store: &Store,
    cid: Uuid,
    conn: Uuid,
) -> paperclip_db::ConnectionGrantRow {
    store
        .insert_connection_grant(
            cid,
            conn,
            "user",
            Some("user-1"),
            None,
            "{}",
            "[{\"secretId\":\"s1\",\"configPath\":\"oauth.access_token\"}]",
            false,
            Some("user-1"),
            None,
            AT,
        )
        .await
        .expect("seed personal grant")
}

async fn seed_company_secret(store: &Store, cid: Uuid, key: &str) -> String {
    store
        .create_secret_wide(paperclip_db::NewSecret {
            company_id: cid,
            name: key.to_owned(),
            key: Some(key.to_owned()),
            scope: "company".to_owned(),
            ciphertext: "ct".to_owned(),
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
            value_sha256: "v".to_owned(),
            fingerprint_sha256: "f".to_owned(),
        })
        .await
        .expect("seed secret")
        .id
        .to_string()
}

#[test]
fn grants_list_and_getters_fenced() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, _, conn) = setup(&store, "OB1").await;
        let personal = seed_personal_grant(&store, cid, conn).await;
        let org = store
            .insert_connection_grant(
                cid,
                conn,
                "organization",
                None,
                None,
                "{}",
                "[{\"secretId\":\"s9\",\"configPath\":\"oauth.access_token\"}]",
                true,
                Some("user-1"),
                None,
                AT,
            )
            .await
            .expect("seed org grant");
        let all = store.list_connection_grants(cid, conn).await.expect("list");
        assert_eq!(all.len(), 2);
        let found = store
            .get_personal_connection_grant(cid, conn, "user-1")
            .await
            .expect("get personal")
            .expect("personal present");
        assert_eq!(found.id, personal.id);
        assert!(
            store
                .get_personal_connection_grant(cid, conn, "user-2")
                .await
                .expect("get other")
                .is_none()
        );
        let default_org = store
            .get_default_org_connection_grant(cid, conn)
            .await
            .expect("get default org")
            .expect("org present");
        assert_eq!(default_org.id, org.id);
        let (other_cid, _, other_conn) = setup(&store, "OB2").await;
        assert!(
            store
                .list_connection_grants(other_cid, conn)
                .await
                .expect("cross list")
                .is_empty()
        );
        assert!(
            store
                .get_default_org_connection_grant(other_cid, other_conn)
                .await
                .expect("cross get")
                .is_none()
        );
    });
}

#[test]
fn finalize_personal_branch_strips_and_activates() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, _, conn) = setup(&store, "OB3").await;
        let updated = store
            .apply_finalize_personal_branch(cid, conn, "[]", "[]", AT)
            .await
            .expect("apply")
            .expect("row present");
        assert_eq!(updated.credential_policy, "per_user");
        assert_eq!(updated.status, "active");
        assert!(updated.enabled);
        assert_eq!(updated.credential_refs, "[]");
        // Cancelled lock: second apply after cancel stamp fails tagged.
        sqlx::query(
            "UPDATE tool_connections SET status = 'disabled', \
             last_error = 'oauth_sign_in_cancelled' WHERE id = ?",
        )
        .bind(conn.to_string())
        .execute(store.pool())
        .await
        .expect("stamp cancelled");
        let err = store
            .apply_finalize_personal_branch(cid, conn, "[]", "[]", AT)
            .await
            .expect_err("cancelled lock must fail");
        assert!(err.to_string().contains("oauth_sign_in_cancelled"), "{err}");
        assert!(
            store
                .apply_finalize_personal_branch(cid, Uuid::now_v7(), "[]", "[]", AT)
                .await
                .expect("absent ok")
                .is_none()
        );
    });
}

#[test]
fn finalize_promotion_rewires_grants_and_connection() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, _, conn) = setup(&store, "OB4").await;
        let personal = seed_personal_grant(&store, cid, conn).await;
        let org = store
            .insert_connection_grant(
                cid,
                conn,
                "organization",
                None,
                None,
                "{\"old\":true}",
                "[]",
                true,
                Some("user-1"),
                None,
                AT,
            )
            .await
            .expect("seed org grant");
        sqlx::query(
            "INSERT INTO connection_grant_members \
             (id, company_id, grant_id, subject_type, subject_id, created_at) \
             VALUES (?, ?, ?, 'user', 'user-2', ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(&org.id)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed member");
        let promoted_refs = "[{\"secretId\":\"co1\",\"configPath\":\"oauth.access_token\"}]";
        let updated = store
            .apply_finalize_promotion(
                cid,
                conn,
                &personal.id,
                "{\"tenant\":1}",
                Some(&org.id),
                promoted_refs,
                "co1",
                "user-1",
                AT,
            )
            .await
            .expect("promote")
            .expect("row present");
        assert_eq!(updated.credential_policy, "shared");
        assert_eq!(updated.status, "active");
        assert!(updated.credential_refs.contains("\"secretId\":\"co1\""));
        assert!(updated.credential_refs.contains("\"prefix\":\"Bearer \""));
        let grants = store.list_connection_grants(cid, conn).await.expect("list");
        let org_after = grants.iter().find(|g| g.id == org.id).expect("org kept");
        assert_eq!(org_after.status, "active");
        assert_eq!(org_after.credential_secret_refs, promoted_refs);
        assert_eq!(org_after.provider_tenant, "{\"tenant\":1}");
        let personal_after = grants
            .iter()
            .find(|g| g.id == personal.id)
            .expect("personal kept");
        assert_eq!(personal_after.status, "revoked");
        assert_eq!(personal_after.credential_secret_refs, "[]");
        assert_eq!(personal_after.revoked_by_user_id.as_deref(), Some("user-1"));
        let members: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM connection_grant_members WHERE grant_id = ?")
                .bind(&org.id)
                .fetch_one(store.pool())
                .await
                .expect("count members");
        assert_eq!(members, 0);
    });
}

#[test]
fn begin_signin_cancel_kept_rolls_back_and_abandoned_stamps() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, _, conn) = setup(&store, "OB5").await;
        seed_oauth_state(&store, cid, conn).await;
        // Not awaiting: Kept, state row survives, row untouched.
        let kept = store
            .begin_signin_cancel(cid, conn, false, AT)
            .await
            .expect("begin kept");
        match kept {
            SigninCancelBegin::Kept(row) => {
                assert_eq!(row.id, conn);
                assert_eq!(row.status, "draft");
            }
            SigninCancelBegin::Abandoned => panic!("expected Kept"),
        }
        let states: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_oauth_states WHERE connection_id = ?")
                .bind(conn.to_string())
                .fetch_one(store.pool())
                .await
                .expect("count states");
        assert_eq!(states, 1);
        // Awaiting: Abandoned, states gone, stamp set.
        let begun = store
            .begin_signin_cancel(cid, conn, true, AT)
            .await
            .expect("begin abandoned");
        assert!(matches!(begun, SigninCancelBegin::Abandoned));
        let states: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_oauth_states WHERE connection_id = ?")
                .bind(conn.to_string())
                .fetch_one(store.pool())
                .await
                .expect("count states after");
        assert_eq!(states, 0);
        let row = store
            .get_tool_connection_in_company(cid, conn)
            .await
            .expect("reload")
            .expect("row");
        assert_eq!(row.status, "disabled");
        assert!(!row.enabled);
        assert_eq!(row.last_error.as_deref(), Some("oauth_sign_in_cancelled"));
        // Absent connection surfaces the pinned NotFound text.
        let err = store
            .begin_signin_cancel(cid, Uuid::now_v7(), true, AT)
            .await
            .expect_err("absent must fail");
        assert!(
            err.to_string().contains("Tool connection not found"),
            "{err}"
        );
    });
}

#[test]
fn archive_connection_archives_application_only_when_last() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, app_id, conn) = setup(&store, "OB6").await;
        // Seeded connection is the only sibling: archives both.
        let (row, archived) = store
            .archive_connection_and_maybe_application(cid, conn, AT)
            .await
            .expect("archive")
            .expect("row present");
        assert_eq!(row.status, "archived");
        assert!(archived);
        let app = store
            .get_tool_application(cid, app_id)
            .await
            .expect("load app")
            .expect("app present");
        assert_eq!(app.status, "archived");
        // Cross-company archive is a no-op None.
        let (other_cid, _, _) = setup(&store, "OB7").await;
        assert!(
            store
                .archive_connection_and_maybe_application(other_cid, conn, AT)
                .await
                .expect("cross archive")
                .is_none()
        );
    });
}

#[test]
fn catalog_token_and_grant_clear_legs() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, _, conn) = setup(&store, "OB8").await;
        let entry_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_catalog_entries (id, company_id, connection_id, entry_kind, \
             name, tool_name, input_schema, version_hash, status, risk_level, \
             first_seen_at, last_seen_at, \
             quarantined_at, quarantine_reason, created_at, updated_at) \
             VALUES (?, ?, ?, 'tool', 't1', 't1', '{}', 'h', 'quarantined', 'write', ?, ?, ?, 'new_tool', ?, ?)",
        )
        .bind(entry_id.to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed entry");
        assert!(
            store
                .stamp_catalog_entry_activated(cid, entry_id, Some("user-1"), None, AT)
                .await
                .expect("stamp")
        );
        let entries = store
            .list_tool_catalog_entries(cid, conn)
            .await
            .expect("list");
        assert_eq!(entries[0].status, "active");
        assert_eq!(entries[0].reviewed_by_user_id.as_deref(), Some("user-1"));
        assert!(entries[0].quarantined_at.is_none());
        assert_eq!(
            store
                .mark_all_catalog_entries_removed(cid, conn, AT)
                .await
                .expect("mark removed"),
            1
        );
        assert_eq!(
            store
                .mark_all_catalog_entries_removed(cid, conn, AT)
                .await
                .expect("mark again"),
            0
        );
        // Token issuance hashes clear, row stays.
        sqlx::query(
            "INSERT INTO connection_token_issuances (id, company_id, connection_id, \
             responsible_user_id, path, outcome, token_hash, created_at) \
             VALUES (?, ?, ?, 'user-1', '/x', 'success', 'hash1', ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed issuance");
        assert_eq!(
            store
                .clear_connection_token_hashes(cid, conn)
                .await
                .expect("clear"),
            1
        );
        let hash: Option<String> = sqlx::query_scalar(
            "SELECT token_hash FROM connection_token_issuances WHERE connection_id = ?",
        )
        .bind(conn.to_string())
        .fetch_one(store.pool())
        .await
        .expect("read hash");
        assert!(hash.is_none());
        // Grant revoke + refs clear legs.
        let grant = seed_personal_grant(&store, cid, conn).await;
        assert_eq!(
            store
                .revoke_all_connection_grants(cid, conn, Some("user-1"), None, AT)
                .await
                .expect("revoke"),
            1
        );
        assert_eq!(
            store
                .clear_revoked_connection_grant_refs(cid, conn, AT)
                .await
                .expect("clear refs"),
            1
        );
        let after = store
            .get_personal_connection_grant(cid, conn, "user-1")
            .await
            .expect("reload grant")
            .expect("grant present");
        assert_eq!(after.id, grant.id);
        assert_eq!(after.credential_secret_refs, "[]");
        // OAuth states delete leg.
        seed_oauth_state(&store, cid, conn).await;
        assert_eq!(
            store
                .delete_oauth_states_for_connection(cid, conn)
                .await
                .expect("delete states"),
            1
        );
    });
}

#[test]
fn referenced_elsewhere_profile_key_and_install_ignore() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, _, conn) = setup(&store, "OB9").await;
        let sx = seed_company_secret(&store, cid, "sx").await;
        let sy = seed_company_secret(&store, cid, "sy").await;
        // Binding from another target marks the secret referenced.
        sqlx::query(
            "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
             target_id, config_path, created_at, updated_at) VALUES (?, ?, ?, 'agent', 'a1', 'oauth.access_token', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(&sx)
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed binding");
        // Binding for this connection itself does not.
        sqlx::query(
            "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
             target_id, config_path, created_at, updated_at) VALUES (?, ?, ?, 'tool_connection', ?, 'oauth.access_token', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(&sy)
        .bind(conn.to_string())
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed own binding");
        let referenced = store
            .secret_ids_referenced_elsewhere(cid, conn, &[sx.clone(), sy.clone()])
            .await
            .expect("referenced");
        assert!(referenced.contains(&sx));
        assert!(!referenced.contains(&sy));
        // Profile by key + cross-company fence.
        let profile_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_profiles (id, company_id, profile_key, name, status, \
             default_action, metadata, created_at, updated_at) \
             VALUES (?, ?, ?, 'P', 'active', 'deny', '{}', ?, ?)",
        )
        .bind(profile_id.to_string())
        .bind(cid.to_string())
        .bind(format!("app:{conn}"))
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed profile");
        let found = store
            .find_tool_profile_by_key(cid, &format!("app:{conn}"))
            .await
            .expect("find profile")
            .expect("profile present");
        assert_eq!(found.id, profile_id);
        assert!(
            store
                .find_tool_profile_by_key(cid, "app:absent")
                .await
                .expect("find absent")
                .is_none()
        );
        // Install ignore is idempotent under the unique target.
        for _ in 0..2 {
            store
                .insert_connection_install_ignore(
                    cid,
                    conn,
                    "company",
                    &cid.to_string(),
                    Some("user-1"),
                    None,
                    AT,
                )
                .await
                .expect("install ignore");
        }
        let installs = store
            .list_connection_installs(cid, conn)
            .await
            .expect("installs");
        assert_eq!(installs.len(), 1);
        // Bindings/installs delete legs.
        assert_eq!(
            store
                .delete_secret_bindings_for_connection(cid, conn)
                .await
                .expect("delete bindings"),
            1
        );
        assert_eq!(
            store
                .delete_connection_installs_for_connection(cid, conn)
                .await
                .expect("delete installs"),
            1
        );
    });
}

#[test]
fn gateway_credentials_revoke_leg() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, _, conn) = setup(&store, "OBA").await;
        let profile_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_profiles (id, company_id, profile_key, name, status, \
             default_action, metadata, created_at, updated_at) \
             VALUES (?, ?, ?, 'P', 'active', 'deny', '{}', ?, ?)",
        )
        .bind(profile_id.to_string())
        .bind(cid.to_string())
        .bind(format!("app:{conn}"))
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed profile");
        let gateway_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_mcp_gateways (id, company_id, name, slug, profile_id, created_at, updated_at) \
             VALUES (?, ?, 'GW', 'gw', ?, ?, ?)",
        )
        .bind(gateway_id.to_string())
        .bind(cid.to_string())
        .bind(profile_id.to_string())
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed gateway");
        let token_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_mcp_gateway_tokens (id, company_id, gateway_id, name, token_hash, created_at, updated_at) \
             VALUES (?, ?, ?, 'TK', 'th1', ?, ?)",
        )
        .bind(token_id.to_string())
        .bind(cid.to_string())
        .bind(gateway_id.to_string())
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed token");
        let agent_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO agents (id, company_id, name, created_at, updated_at) \
             VALUES (?, ?, 'Agent', ?, ?)",
        )
        .bind(agent_id.to_string())
        .bind(cid.to_string())
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed agent");
        let run_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'running', ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed run");
        sqlx::query(
            "INSERT INTO tool_gateway_sessions (id, company_id, agent_id, run_id, gateway_id, \
             gateway_token_id, token_hash, expires_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'sh1', ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(run_id.to_string())
        .bind(gateway_id.to_string())
        .bind(token_id.to_string())
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed session");
        let (tokens, sessions) = store
            .revoke_gateway_credentials_for_gateways(cid, &[gateway_id], AT)
            .await
            .expect("revoke gateways");
        assert_eq!((tokens, sessions), (1, 1));
        let (tokens, sessions) = store
            .revoke_gateway_credentials_for_gateways(cid, &[gateway_id], AT)
            .await
            .expect("revoke again");
        assert_eq!((tokens, sessions), (0, 0));
    });
}

#[test]
fn update_profile_binding_priority_and_metadata() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, _, conn) = setup(&store, "OBB").await;
        let profile_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_profiles (id, company_id, profile_key, name, status, \
             default_action, metadata, created_at, updated_at) \
             VALUES (?, ?, ?, 'P', 'active', 'deny', '{}', ?, ?)",
        )
        .bind(profile_id.to_string())
        .bind(cid.to_string())
        .bind(format!("app:{conn}"))
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed profile");
        let binding = store
            .create_profile_binding(
                cid,
                profile_id,
                "company",
                &cid.to_string(),
                10,
                &serde_json::json!({ "source": "old" }),
                None,
                Some("user-1"),
            )
            .await
            .expect("binding");
        let updated = store
            .update_profile_binding(
                cid,
                binding.id,
                100,
                &serde_json::json!({ "source": "paperclip_example", "safeDefault": true }),
            )
            .await
            .expect("update binding")
            .expect("binding present");
        assert_eq!(updated.id, binding.id);
        assert_eq!(updated.priority, 100);
        assert_eq!(updated.metadata["source"], "paperclip_example");
        assert_eq!(updated.metadata["safeDefault"], true);
        assert!(
            store
                .update_profile_binding(Uuid::now_v7(), binding.id, 1, &serde_json::json!({}))
                .await
                .expect("cross update")
                .is_none()
        );
    });
}
