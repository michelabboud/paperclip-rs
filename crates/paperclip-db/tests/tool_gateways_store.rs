//! W3-21 store ops: named gateways (+ gateway-tier
//! binding tx), tokens (insert/reveal-claim/revoke),
//! protocol rate counters, audit gateway FK round-trip.
//! In-memory only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{
    NewToolAccessAuditEvent, NewToolMcpGateway, NewToolMcpGatewayToken, Store, StoreError,
    ToolMcpGatewayPatch,
};
use serde_json::json;
use uuid::Uuid;

macro_rules! db_test {
    ($name:ident, $body:block) => {
        #[test]
        fn $name() {
            run(async $body)
        }
    };
}

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn store() -> Store {
    Store::connect_memory().await.expect("in-memory store")
}

async fn seed_company(store: &Store) -> Uuid {
    let slug = format!("acme-{}", &Uuid::new_v4().to_string()[..8]);
    store
        .create_company("Acme", &slug)
        .await
        .expect("seed company")
        .id
}

fn new_gateway(profile_id: Uuid, name: &str, slug: &str) -> NewToolMcpGateway {
    NewToolMcpGateway {
        name: name.to_owned(),
        slug: slug.to_owned(),
        display_slug: slug.to_owned(),
        description: None,
        status: "active".to_owned(),
        profile_id,
        default_profile_mode: "gateway_only".to_owned(),
        context_scope_type: "none".to_owned(),
        context_scope_id: None,
        agent_id: None,
        project_id: None,
        issue_id: None,
        approval_issue_id: None,
        auth_config: json!({"version": 1}),
        header_policy: json!({"version": 1}),
        metadata_policy: json!({"version": 1}),
        on_demand_tools_config: json!({"enabled": false}),
        metadata: json!({}),
        created_by_agent_id: None,
        created_by_user_id: Some("user-1".to_owned()),
    }
}

async fn seed_profile(store: &Store, company_id: Uuid, key: &str) -> Uuid {
    store
        .create_tool_profile(
            company_id,
            &paperclip_db::NewToolProfile {
                profile_key: key.to_owned(),
                name: key.to_owned(),
                description: None,
                status: "active".to_owned(),
                default_action: "deny".to_owned(),
                metadata: json!({}),
                entries: vec![],
            },
        )
        .await
        .expect("seed profile")
        .id
}

db_test!(create_writes_binding_and_public_id, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let profile_id = seed_profile(&store, cid, "gw-prof").await;
    let gateway = store
        .create_named_gateway(cid, &new_gateway(profile_id, "Main GW", "main-gw"))
        .await
        .expect("create gateway");
    assert!(gateway.gateway_public_id.starts_with("gw_"));
    assert_eq!(gateway.gateway_public_id.len(), 35);
    assert_eq!(gateway.status, "active");
    assert_eq!(gateway.default_profile_mode, "gateway_only");

    let bindings = store
        .list_profile_bindings(profile_id)
        .await
        .expect("bindings");
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].target_type, "gateway");
    assert_eq!(bindings[0].target_id, gateway.id.to_string());
    assert_eq!(bindings[0].priority, 10);
    assert_eq!(bindings[0].metadata["source"], json!("named_mcp_gateway"));

    // Duplicate slug or name -> Conflict.
    let err = store
        .create_named_gateway(cid, &new_gateway(profile_id, "Other", "main-gw"))
        .await
        .expect_err("dup slug");
    assert!(matches!(err, StoreError::Conflict(_)));
    let err = store
        .create_named_gateway(cid, &new_gateway(profile_id, "Main GW", "other"))
        .await
        .expect_err("dup name");
    assert!(matches!(err, StoreError::Conflict(_)));
});

db_test!(update_profile_inserts_new_binding_keeps_old, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let profile_a = seed_profile(&store, cid, "prof-a").await;
    let profile_b = seed_profile(&store, cid, "prof-b").await;
    let gateway = store
        .create_named_gateway(cid, &new_gateway(profile_a, "GW", "gw"))
        .await
        .expect("create");
    let patch = ToolMcpGatewayPatch {
        profile_id: Some(profile_b),
        ..Default::default()
    };
    let updated = store
        .update_named_gateway(cid, gateway.id, &patch)
        .await
        .expect("update")
        .expect("updated row");
    assert_eq!(updated.profile_id, profile_b);
    assert_eq!(
        store
            .list_profile_bindings(profile_a)
            .await
            .expect("a")
            .len(),
        1
    );
    assert_eq!(
        store
            .list_profile_bindings(profile_b)
            .await
            .expect("b")
            .len(),
        1
    );
    // Missing gateway -> None.
    assert!(
        store
            .update_named_gateway(cid, Uuid::new_v4(), &patch)
            .await
            .expect("missing update")
            .is_none()
    );
});

db_test!(list_excludes_archived, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let profile_id = seed_profile(&store, cid, "prof-x").await;
    let kept = store
        .create_named_gateway(cid, &new_gateway(profile_id, "Kept", "kept"))
        .await
        .expect("kept");
    let archived = store
        .create_named_gateway(cid, &new_gateway(profile_id, "Arch", "arch"))
        .await
        .expect("arch");
    let patch = ToolMcpGatewayPatch {
        status: Some("archived".to_owned()),
        ..Default::default()
    };
    store
        .update_named_gateway(cid, archived.id, &patch)
        .await
        .expect("archive")
        .expect("archived row");
    let listed = store.list_named_gateways(cid).await.expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, kept.id);
});

fn new_token(gateway_id: Uuid, hash: &str, pending: bool) -> NewToolMcpGatewayToken {
    NewToolMcpGatewayToken {
        gateway_id,
        name: "tok".to_owned(),
        token_hash: hash.to_owned(),
        token_prefix: "pcgw_ab12cd34".to_owned(),
        subject_type: "gateway_client".to_owned(),
        subject_id: None,
        client_label: "label".to_owned(),
        responsible_user_id: Some("user-1".to_owned()),
        owner_note: String::new(),
        pending_reveal: pending,
        allowed_actions: json!(["tools/list", "tools/call"]),
        expires_at: None,
        expiry_override_reason: None,
        expiry_override_by_user_id: None,
        expiry_override_by_agent_id: None,
        created_by_agent_id: None,
        created_by_user_id: Some("user-1".to_owned()),
    }
}

db_test!(token_lifecycle_insert_reveal_revoke, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let profile_id = seed_profile(&store, cid, "prof-t").await;
    let gateway = store
        .create_named_gateway(cid, &new_gateway(profile_id, "GW", "gw"))
        .await
        .expect("gateway");
    let token = store
        .insert_gateway_token(
            cid,
            Uuid::new_v4(),
            &new_token(gateway.id, "hash-pending", true),
        )
        .await
        .expect("insert token");
    assert!(token.pending_reveal);
    assert_eq!(token.token_prefix, "pcgw_ab12cd34");

    let found = store
        .find_gateway_token_by_hash("hash-pending")
        .await
        .expect("find by hash")
        .expect("token row");
    assert_eq!(found.id, token.id);

    store
        .touch_gateway_token(cid, token.id)
        .await
        .expect("touch");
    let touched = store
        .get_gateway_token_in_company(cid, token.id)
        .await
        .expect("get")
        .expect("row");
    assert!(touched.last_used_at.is_some());

    // Reveal claim swaps hash exactly once.
    let claimed = store
        .claim_gateway_token_reveal(cid, token.id, "hash-real")
        .await
        .expect("claim")
        .expect("claimed row");
    assert!(!claimed.pending_reveal);
    assert_eq!(claimed.token_hash, "hash-real");
    let again = store
        .claim_gateway_token_reveal(cid, token.id, "hash-other")
        .await
        .expect("second claim");
    assert_eq!(again.expect("row").token_hash, "hash-real");

    // Revoke is unconditional and re-stamps.
    let revoked = store
        .revoke_gateway_token(cid, token.id)
        .await
        .expect("revoke")
        .expect("revoked row");
    assert!(revoked.revoked_at.is_some());
    let revoked_again = store
        .revoke_gateway_token(cid, token.id)
        .await
        .expect("re-revoke")
        .expect("row");
    assert!(revoked_again.revoked_at.is_some());
});

db_test!(rate_counter_limits_and_window_bounds, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let window_start = "2026-12-12T00:00:00.000Z";
    let reset = "2026-12-12T00:01:00.000Z";
    let first = store
        .consume_gateway_rate_counter(cid, "k", window_start, 60_000, 2, reset)
        .await
        .expect("consume 1");
    assert_eq!(first, Some(1));
    let second = store
        .consume_gateway_rate_counter(cid, "k", window_start, 60_000, 2, reset)
        .await
        .expect("consume 2");
    assert_eq!(second, Some(2));
    let third = store
        .consume_gateway_rate_counter(cid, "k", window_start, 60_000, 2, reset)
        .await
        .expect("consume 3");
    assert_eq!(third, None);

    // CHECK window_ms>0 AND limit>0 AND count>=0.
    let bad = sqlx::query(
        "INSERT INTO tool_gateway_rate_limit_counters \
         (id, company_id, counter_key, window_start_at, window_ms, \
          \"limit\", count, reset_at, created_at, updated_at) \
         VALUES (?, ?, 'bad', ?, 0, 0, 0, ?, ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(cid.to_string())
    .bind(window_start)
    .bind(reset)
    .bind("2026-12-12T00:00:00.000Z")
    .bind("2026-12-12T00:00:00.000Z")
    .execute(store.pool())
    .await;
    assert!(bad.is_err());
});

db_test!(audit_gateway_columns_round_trip_and_fk_set_null, {
    let store = store().await;
    let cid = seed_company(&store).await;
    let profile_id = seed_profile(&store, cid, "prof-g").await;
    let gateway = store
        .create_named_gateway(cid, &new_gateway(profile_id, "GW", "gw"))
        .await
        .expect("gateway");
    let token = store
        .insert_gateway_token(cid, Uuid::new_v4(), &new_token(gateway.id, "hash-a", false))
        .await
        .expect("token");
    let event = NewToolAccessAuditEvent {
        gateway_id: Some(gateway.id),
        gateway_token_id: Some(token.id),
        gateway_public_id: Some(gateway.gateway_public_id.clone()),
        client_name: Some("client-x".to_owned()),
        correlation_id: Some("corr-1".to_owned()),
        connection_id: None,
        catalog_entry_id: None,
        actor_type: "agent".to_owned(),
        actor_id: Some("agent-1".to_owned()),
        action: "tool_access.policy_decision".to_owned(),
        outcome: "success".to_owned(),
        reason_code: Some("allow_profile".to_owned()),
        details: json!({"k": 1}),
    };
    let inserted = store
        .insert_audit_event(cid, &event)
        .await
        .expect("insert audit");
    assert_eq!(
        inserted.gateway_id.as_deref(),
        Some(gateway.id.to_string().as_str())
    );
    assert_eq!(
        inserted.gateway_token_id.as_deref(),
        Some(token.id.to_string().as_str())
    );
    assert_eq!(
        inserted.gateway_public_id.as_deref(),
        Some(gateway.gateway_public_id.as_str())
    );
    assert_eq!(inserted.client_name.as_deref(), Some("client-x"));
    assert_eq!(inserted.correlation_id.as_deref(), Some("corr-1"));

    // Deleting the gateway cascades tokens and SET NULLs
    // the audit FKs (never the audit row itself).
    sqlx::query("DELETE FROM tool_mcp_gateways WHERE id = ?")
        .bind(gateway.id.to_string())
        .execute(store.pool())
        .await
        .expect("delete gateway");
    let after = store
        .get_audit_event_by_id(inserted.id)
        .await
        .expect("re-read")
        .expect("audit row survives");
    assert_eq!(after.gateway_id, None);
    assert_eq!(after.gateway_token_id, None);
    assert_eq!(
        after.gateway_public_id.as_deref(),
        Some(gateway.gateway_public_id.as_str())
    );
});
