//! W3-08 store tests: oauth-state widening (0092) round-trip +
//! atomic consume, and generic connection-grant insert shapes.
//! In-memory only.

use std::future::Future;

use paperclip_db::{NewToolApplicationFull, NewToolConnection, NewToolOauthState, Store};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

fn state_input(company_id: Uuid, connection_id: Uuid, hash: &str) -> NewToolOauthState {
    NewToolOauthState {
        state_hash: hash.to_owned(),
        company_id,
        connection_id,
        code_verifier_enc: "enc-verifier".to_owned(),
        client_id: "client-1".to_owned(),
        redirect_uri: "https://paperclip.example.com/api/tools/oauth/callback".to_owned(),
        credential_policy: "per_agent".to_owned(),
        created_by_user_id: "user-1".to_owned(),
        session_id: "session-1".to_owned(),
        subject_user_id: None,
        subject_agent_id: Some(Uuid::now_v7().to_string()),
        return_to: Some("/apps/x/permissions".to_owned()),
        issue_id: Some("issue-1".to_owned()),
        interaction_id: Some("interaction-1".to_owned()),
        requested_scopes: Some("read write".to_owned()),
        expires_at: "2026-06-01T12:10:00.000Z".to_owned(),
        created_at: STAMP.to_owned(),
    }
}

struct Fixture {
    store: Store,
    company_id: Uuid,
    connection_id: Uuid,
}

async fn fixture() -> Fixture {
    let store = Store::connect_memory().await.expect("memory store");
    let company = store
        .create_company("Wide Co", "WIDE1")
        .await
        .expect("company");
    let app = store
        .create_tool_application(
            company.id,
            &NewToolApplicationFull {
                application_key: Some("github".to_owned()),
                name: "GitHub".to_owned(),
                type_: "mcp_http".to_owned(),
                status: "draft".to_owned(),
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
                transport: "mcp_remote".to_owned(),
                auth_kind: "oauth".to_owned(),
                credential_policy: "per_agent".to_owned(),
                status: "draft".to_owned(),
                enabled: false,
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
    Fixture {
        store,
        company_id: company.id,
        connection_id: conn.id,
    }
}

#[test]
fn widened_fields_round_trip_and_consume_once() {
    run(async {
        let fx = fixture().await;
        let inserted = fx
            .store
            .insert_tool_oauth_state(&state_input(fx.company_id, fx.connection_id, "hash-wide"))
            .await
            .expect("insert");
        assert_eq!(inserted.return_to.as_deref(), Some("/apps/x/permissions"));
        assert_eq!(inserted.issue_id.as_deref(), Some("issue-1"));
        assert_eq!(inserted.interaction_id.as_deref(), Some("interaction-1"));
        assert_eq!(inserted.requested_scopes.as_deref(), Some("read write"));
        assert!(inserted.subject_agent_id.is_some());

        let consumed = fx
            .store
            .consume_tool_oauth_state("hash-wide")
            .await
            .expect("consume");
        assert_eq!(
            consumed.map(|row| row.state_hash),
            Some("hash-wide".to_owned())
        );
        let again = fx
            .store
            .consume_tool_oauth_state("hash-wide")
            .await
            .expect("consume again");
        assert!(again.is_none(), "second consume must answer None");
        let missing = fx
            .store
            .consume_tool_oauth_state("hash-absent")
            .await
            .expect("consume absent");
        assert!(missing.is_none());
    });
}

#[test]
fn generic_grant_insert_shapes() {
    run(async {
        let fx = fixture().await;
        let agent = fx
            .store
            .create_agent(
                fx.company_id,
                "Grant Agent",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter"),
                &serde_json::json!({}),
                None,
                false,
            )
            .await
            .expect("agent");

        // organization: both subjects NULL.
        let org = fx
            .store
            .insert_connection_grant(
                fx.company_id,
                fx.connection_id,
                "organization",
                None,
                None,
                "{}",
                "[]",
                true,
                Some("user-1"),
                None,
                STAMP,
            )
            .await
            .expect("org grant");
        assert_eq!(org.kind, "organization");
        assert!(org.is_default);
        assert_eq!(org.status, "active");

        // user with subject.
        let user = fx
            .store
            .insert_connection_grant(
                fx.company_id,
                fx.connection_id,
                "user",
                Some("user-1"),
                None,
                "{}",
                "[]",
                false,
                Some("user-1"),
                None,
                STAMP,
            )
            .await
            .expect("user grant");
        assert_eq!(user.subject_user_id.as_deref(), Some("user-1"));

        // agent with subject.
        let agent_grant = fx
            .store
            .insert_connection_grant(
                fx.company_id,
                fx.connection_id,
                "agent",
                None,
                Some(&agent.id.to_string()),
                "{}",
                "[]",
                false,
                Some("user-1"),
                None,
                STAMP,
            )
            .await
            .expect("agent grant");
        assert_eq!(
            agent_grant.subject_agent_id.as_deref(),
            Some(agent.id.to_string().as_str())
        );

        // Shape violations are refused in Rust before SQL.
        for (kind, subject_user, subject_agent, is_default) in [
            ("user", None, None, false),
            ("user", Some("user-1"), Some("x"), false),
            ("agent", Some("user-1"), None, false),
            ("organization", Some("user-1"), None, false),
            ("user", Some("user-1"), None, true),
            ("bogus", None, None, false),
        ] {
            let outcome = fx
                .store
                .insert_connection_grant(
                    fx.company_id,
                    fx.connection_id,
                    kind,
                    subject_user,
                    subject_agent,
                    "{}",
                    "[]",
                    is_default,
                    Some("user-1"),
                    None,
                    STAMP,
                )
                .await;
            assert!(outcome.is_err(), "shape {kind} must be refused");
        }
    });
}
