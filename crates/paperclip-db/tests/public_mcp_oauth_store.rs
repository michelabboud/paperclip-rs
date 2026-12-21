//! W3-28 store tests: public MCP OAuth tables (migration 0099).
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{
    McpOAuthGrantRow, NewMcpOAuthClient, NewMcpOAuthDeviceRequest, NewMcpOAuthGrant,
    NewMcpOAuthRequest, NewMcpOAuthToken, Store,
};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const AT2: &str = "2026-06-01T12:01:00.000Z";
const AT3: &str = "2026-06-01T12:02:00.000Z";

fn sample_client(id: &str) -> NewMcpOAuthClient {
    NewMcpOAuthClient {
        id: id.to_owned(),
        name: "Assistant".to_owned(),
        registration_source_hash: None,
        redirect_uris: "[\"https://client.example/callback\"]".to_owned(),
        grant_types: "[\"authorization_code\",\"refresh_token\"]".to_owned(),
        created_at: AT.to_owned(),
    }
}

async fn seed_client_grant(store: &Store) -> (Uuid, String, McpOAuthGrantRow) {
    let company = store.create_company("Co", "PM1").await.expect("company").id;
    let user = store
        .create_user("owner", "pm-owner@x.io", None)
        .await
        .expect("user");
    let client_id = format!("pcmcp_client_{}", Uuid::new_v4().simple());
    store
        .insert_mcp_oauth_client(&sample_client(&client_id))
        .await
        .expect("client");
    let grant = store
        .insert_mcp_oauth_grant(&NewMcpOAuthGrant {
            company_id: company,
            user_id: user.id.to_string(),
            client_id: client_id.clone(),
            resource: "https://paperclip.example/mcp/paperclip".to_owned(),
            purpose: "personal".to_owned(),
            agent_id: None,
            scopes: "[\"paperclip:read\",\"offline_access\"]".to_owned(),
            created_at: AT.to_owned(),
        })
        .await
        .expect("grant");
    (company, client_id, grant)
}

#[test]
fn client_insert_get_counts_and_prune() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let row = store
            .insert_mcp_oauth_client(&sample_client("pcmcp_client_a"))
            .await
            .expect("insert");
        assert_eq!(row.name, "Assistant");
        assert_eq!(
            store
                .get_mcp_oauth_client("pcmcp_client_a")
                .await
                .expect("get")
                .expect("row")
                .id,
            "pcmcp_client_a"
        );
        assert!(
            store
                .get_mcp_oauth_client("pcmcp_client_missing")
                .await
                .expect("get missing")
                .is_none()
        );
        let dup = store
            .insert_mcp_oauth_client(&sample_client("pcmcp_client_a"))
            .await;
        assert!(dup.is_err(), "duplicate client id must fail");
        assert_eq!(store.count_mcp_oauth_clients().await.expect("count"), 1);
        assert_eq!(
            store
                .count_recent_mcp_oauth_clients("2026-06-01T11:59:59.000Z")
                .await
                .expect("recent"),
            1
        );
        // TS admitClient window is strict-greater (created_at > since).
        assert_eq!(
            store
                .count_recent_mcp_oauth_clients(AT)
                .await
                .expect("recent boundary"),
            0
        );
        assert_eq!(
            store
                .count_recent_mcp_oauth_clients(AT2)
                .await
                .expect("recent none"),
            0
        );
        // Referenced clients are never pruned; unreferenced stale ones are.
        assert_eq!(store.prune_mcp_oauth_clients(AT2).await.expect("prune"), 1);
        assert!(
            store
                .get_mcp_oauth_client("pcmcp_client_a")
                .await
                .expect("get pruned")
                .is_none()
        );
    });
}

#[test]
fn grant_lifecycle_and_user_listing() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (_company, _client, grant) = seed_client_grant(&store).await;
        assert_eq!(grant.purpose, "personal");
        assert_eq!(grant.revocation_revision, 0);
        assert!(grant.revoked_at.is_none());
        assert_eq!(
            store
                .bump_mcp_oauth_grant_revocation(grant.id)
                .await
                .expect("bump"),
            Some(1)
        );
        assert_eq!(
            store
                .bump_mcp_oauth_grant_revocation(Uuid::new_v4())
                .await
                .expect("bump missing"),
            None
        );
        let listed = store
            .list_mcp_oauth_grants_for_user(&grant.user_id)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert!(
            store
                .revoke_mcp_oauth_grant(grant.id, AT2)
                .await
                .expect("revoke")
        );
        assert!(
            !store
                .revoke_mcp_oauth_grant(grant.id, AT3)
                .await
                .expect("revoke again")
        );
        let reread = store
            .get_mcp_oauth_grant(grant.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(reread.revoked_at.as_deref(), Some(AT2));
        // Revoked grants stay in the user listing (listConnections parity).
        let listed = store
            .list_mcp_oauth_grants_for_user(&grant.user_id)
            .await
            .expect("list revoked");
        assert_eq!(listed.len(), 1);
        assert!(
            store
                .list_mcp_oauth_grants_for_user("nobody")
                .await
                .expect("list none")
                .is_empty()
        );
    });
}

#[test]
fn request_decide_consume_and_counts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (_company, client_id, grant) = seed_client_grant(&store).await;
        let req = store
            .insert_mcp_oauth_request(&NewMcpOAuthRequest {
                id: "pcmcp_request_x".to_owned(),
                client_id: client_id.clone(),
                redirect_uri: "https://client.example/callback".to_owned(),
                resource: "https://paperclip.example/mcp/paperclip".to_owned(),
                scopes: "[\"paperclip:read\"]".to_owned(),
                state: Some("s1".to_owned()),
                challenge: "c".repeat(43),
                requested_company_id: None,
                expires_at: AT2.to_owned(),
                created_at: AT.to_owned(),
            })
            .await
            .expect("request");
        assert!(req.decided_at.is_none() && req.code_hash.is_none());
        assert_eq!(
            store
                .count_pending_mcp_oauth_requests_for_client(&client_id, AT)
                .await
                .expect("pending client"),
            1
        );
        assert_eq!(
            store
                .count_pending_mcp_oauth_requests(AT)
                .await
                .expect("pending"),
            1
        );
        // Consume before decision fails.
        assert!(
            !store
                .consume_mcp_oauth_request(&req.id, AT)
                .await
                .expect("consume early")
        );
        assert!(
            store
                .decide_mcp_oauth_request(&req.id, Some(grant.id), Some("codehash1"), AT, AT3)
                .await
                .expect("decide")
        );
        assert!(
            !store
                .decide_mcp_oauth_request(&req.id, Some(grant.id), Some("codehash2"), AT, AT3)
                .await
                .expect("decide twice")
        );
        let by_code = store
            .get_mcp_oauth_request_by_code_hash("codehash1")
            .await
            .expect("by code")
            .expect("row");
        assert_eq!(by_code.id, req.id);
        assert_eq!(
            store
                .count_pending_mcp_oauth_requests(AT)
                .await
                .expect("pending after"),
            0
        );
        assert!(
            store
                .consume_mcp_oauth_request(&req.id, AT2)
                .await
                .expect("consume")
        );
        assert!(
            !store
                .consume_mcp_oauth_request(&req.id, AT2)
                .await
                .expect("consume twice")
        );
        assert_eq!(
            store
                .prune_expired_mcp_oauth_requests(AT3)
                .await
                .expect("prune"),
            0
        );
    });
}

#[test]
fn token_insert_lookup_and_used_marking() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (_company, _client, grant) = seed_client_grant(&store).await;
        let token = store
            .insert_mcp_oauth_token(&NewMcpOAuthToken {
                grant_id: grant.id,
                token_hash: "hash-a".to_owned(),
                kind: "refresh".to_owned(),
                revocation_revision: 0,
                expires_at: Some(AT3.to_owned()),
                created_at: AT.to_owned(),
            })
            .await
            .expect("token");
        assert!(token.used_at.is_none());
        let dup = store
            .insert_mcp_oauth_token(&NewMcpOAuthToken {
                grant_id: grant.id,
                token_hash: "hash-a".to_owned(),
                kind: "access".to_owned(),
                revocation_revision: 0,
                expires_at: None,
                created_at: AT.to_owned(),
            })
            .await;
        assert!(dup.is_err(), "duplicate token_hash must fail");
        let found = store
            .get_mcp_oauth_token_by_hash("hash-a")
            .await
            .expect("lookup")
            .expect("row");
        assert_eq!(found.id, token.id);
        assert!(
            store
                .mark_mcp_oauth_token_used(token.id, AT2)
                .await
                .expect("mark used")
        );
        assert!(
            !store
                .mark_mcp_oauth_token_used(token.id, AT3)
                .await
                .expect("mark used twice")
        );
        let reread = store
            .get_mcp_oauth_token_by_hash("hash-a")
            .await
            .expect("lookup2")
            .expect("row2");
        assert_eq!(reread.used_at.as_deref(), Some(AT2));
    });
}

#[test]
fn device_request_lifecycle_and_poll_bump() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (_company, client_id, grant) = seed_client_grant(&store).await;
        let device = store
            .insert_mcp_oauth_device_request(&NewMcpOAuthDeviceRequest {
                client_id: client_id.clone(),
                device_code_hash: "devhash".to_owned(),
                user_code_hash: "userhash".to_owned(),
                resource: "https://paperclip.example/mcp/paperclip".to_owned(),
                scopes: "[\"paperclip:read\"]".to_owned(),
                requested_company_id: None,
                source_hash: "srchash".to_owned(),
                next_poll_at: AT.to_owned(),
                expires_at: AT3.to_owned(),
                created_at: AT.to_owned(),
            })
            .await
            .expect("device request");
        assert_eq!(device.status, "pending");
        assert_eq!(device.interval_seconds, 5);
        assert_eq!(device.ingress_owner, "tenant");
        assert_eq!(
            store
                .get_mcp_oauth_device_request_by_user_code_hash("userhash")
                .await
                .expect("by user code")
                .expect("row")
                .id,
            device.id
        );
        assert_eq!(
            store
                .count_pending_mcp_oauth_device_requests(AT)
                .await
                .expect("pending"),
            1
        );
        assert_eq!(
            store
                .count_pending_mcp_oauth_device_requests_for_source("srchash", AT)
                .await
                .expect("pending source"),
            1
        );
        assert!(
            store
                .bump_mcp_oauth_device_poll(device.id, 10, AT2)
                .await
                .expect("bump poll")
        );
        assert!(
            !store
                .consume_mcp_oauth_device_request(device.id)
                .await
                .expect("consume pending")
        );
        assert!(
            store
                .decide_mcp_oauth_device_request(device.id, true, Some(grant.id))
                .await
                .expect("approve")
        );
        assert!(
            !store
                .decide_mcp_oauth_device_request(device.id, false, None)
                .await
                .expect("decide twice")
        );
        assert!(
            store
                .consume_mcp_oauth_device_request(device.id)
                .await
                .expect("consume approved")
        );
        let reread = store
            .get_mcp_oauth_device_request_by_device_code_hash("devhash")
            .await
            .expect("reread")
            .expect("row");
        assert_eq!(reread.status, "consumed");
        assert_eq!(reread.interval_seconds, 10);
        assert_eq!(
            store
                .prune_expired_mcp_oauth_device_requests(AT3)
                .await
                .expect("prune"),
            0
        );
    });
}
