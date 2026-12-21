//! W3-01 store tests: OAuth attempt CRUD + grant expiry
//! columns round-trip (migration 0090). In-memory only.

use std::future::Future;

use paperclip_db::{NewToolApplicationFull, NewToolConnection, NewToolOauthState, Store};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

fn state_input(
    company_id: Uuid,
    connection_id: Uuid,
    hash: &str,
    expires: &str,
) -> NewToolOauthState {
    NewToolOauthState {
        state_hash: hash.to_owned(),
        company_id,
        connection_id,
        code_verifier_enc: "enc-verifier".to_owned(),
        client_id: "client-1".to_owned(),
        redirect_uri: "https://paperclip.example.com/api/tools/oauth/callback".to_owned(),
        credential_policy: "per_user".to_owned(),
        created_by_user_id: "user-1".to_owned(),
        session_id: "session-1".to_owned(),
        subject_user_id: Some("user-1".to_owned()),
        expires_at: expires.to_owned(),
        created_at: STAMP.to_owned(),
        subject_agent_id: None,
        return_to: None,
        issue_id: None,
        interaction_id: None,
        requested_scopes: None,
    }
}

#[test]
fn oauth_state_crud_and_grant_expiry_round_trip() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store
            .create_company("OAuth Co", "OAUTH1")
            .await
            .expect("company");
        let app = store
            .create_tool_application(
                company.id,
                &NewToolApplicationFull {
                    application_key: Some("github".to_owned()),
                    name: "GitHub".to_owned(),
                    type_: "paperclip_plugin".to_owned(),
                    status: "active".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("application");
        let conn = store
            .create_tool_connection(
                company.id,
                &NewToolConnection {
                    id: Uuid::now_v7(),
                    application_id: app.id,
                    application_to_create: None,
                    name: "GitHub".to_owned(),
                    uid: "conn/github".to_owned(),
                    connection_kind: "managed".to_owned(),
                    connection_purpose: "tool".to_owned(),
                    ownership: "customer".to_owned(),
                    transport: "plugin".to_owned(),
                    auth_kind: "oauth".to_owned(),
                    credential_policy: "per_user".to_owned(),
                    status: "active".to_owned(),
                    enabled: true,
                    agent_instructions: None,
                    config: "{}".to_owned(),
                    transport_config: "{}".to_owned(),
                    credential_refs: "[]".to_owned(),
                    credential_secret_refs: "[]".to_owned(),
                    created_by_agent_id: None,
                    created_by_user_id: Some("user-1".to_owned()),
                },
            )
            .await
            .expect("connection");

        // Insert two attempts (one expired, one open).
        let open = store
            .insert_tool_oauth_state(&state_input(
                company.id,
                conn.id,
                "hash-open",
                "2026-06-01T12:10:00.000Z",
            ))
            .await
            .expect("insert open");
        assert_eq!(open.state_hash, "hash-open");
        assert_eq!(open.subject_user_id.as_deref(), Some("user-1"));
        store
            .insert_tool_oauth_state(&state_input(
                company.id,
                conn.id,
                "hash-old",
                "2026-06-01T11:00:00.000Z",
            ))
            .await
            .expect("insert expired");

        // Get includes expired rows; count_open only unexpired.
        assert!(
            store
                .get_tool_oauth_state("hash-old")
                .await
                .expect("get expired")
                .is_some()
        );
        assert_eq!(
            store
                .count_open_tool_oauth_states(company.id, "user-1", STAMP)
                .await
                .expect("count open"),
            1
        );
        // Sweep deletes only expired for that starter.
        assert_eq!(
            store
                .delete_expired_tool_oauth_states(company.id, "user-1", STAMP)
                .await
                .expect("sweep"),
            1
        );
        assert!(
            store
                .get_tool_oauth_state("hash-old")
                .await
                .expect("get swept")
                .is_none()
        );
        // Delete-returning-count gate (callback step 4).
        assert_eq!(
            store
                .delete_tool_oauth_state("hash-open")
                .await
                .expect("delete"),
            1
        );
        assert_eq!(
            store
                .delete_tool_oauth_state("hash-open")
                .await
                .expect("delete 2nd"),
            0
        );

        // Grant expiry columns round-trip (raw seed + list read).
        sqlx::query(
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, subject_user_id, status, access_token_expires_at, refresh_token_expires_at, refreshed_at, refresh_lease_id, refresh_lease_expires_at, created_at, updated_at) VALUES ('grant-1', ?, ?, 'user', 'user-1', 'active', '2026-06-01T20:00:00.000Z', '2026-12-01T00:00:00.000Z', ?, 'lease-1', '2026-06-01T12:02:00.000Z', ?, ?)",
        )
        .bind(company.id.to_string())
        .bind(conn.id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed grant");
        let grants = store
            .list_tool_connection_grants(company.id, conn.id)
            .await
            .expect("list grants");
        assert_eq!(grants.len(), 1);
        assert_eq!(
            grants[0].access_token_expires_at.as_deref(),
            Some("2026-06-01T20:00:00.000Z")
        );
        assert_eq!(grants[0].refresh_lease_id.as_deref(), Some("lease-1"));

        // Client-id change marking.
        assert_eq!(
            store
                .mark_connection_grants_needing_reauthorization(company.id, conn.id, STAMP)
                .await
                .expect("mark"),
            1
        );
        let grants = store
            .list_tool_connection_grants(company.id, conn.id)
            .await
            .expect("list grants 2");
        assert_eq!(grants[0].status, "needs_reauthorization");
    });
}
