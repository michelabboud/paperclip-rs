//! W3-29 store tests: MCP connection skills tables (migration 0100).
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{
    NewToolApplicationFull, NewToolConnection, NewToolMcpSkill, NewToolMcpSkillFile, Store,
    ToolMcpSkillFields,
};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const AT2: &str = "2026-06-01T12:01:00.000Z";
const AT3: &str = "2026-06-01T12:02:00.000Z";
const DIGEST_A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIGEST_B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Fixture {
    store: Store,
    company_id: Uuid,
    connection_id: Uuid,
}

async fn fixture() -> Fixture {
    let store = Store::connect_memory().await.expect("memory store");
    let company = store
        .create_company("Skills Co", "SK29")
        .await
        .expect("company");
    let app = store
        .create_tool_application(
            company.id,
            &NewToolApplicationFull {
                application_key: Some("skills-fixture".to_owned()),
                name: "Skills Fixture".to_owned(),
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
                name: "Skills Fixture".to_owned(),
                uid: "conn/skills-fixture".to_owned(),
                connection_kind: "managed".to_owned(),
                connection_purpose: "tool".to_owned(),
                ownership: "customer".to_owned(),
                transport: "mcp_remote".to_owned(),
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
                created_by_user_id: Some("owner".to_owned()),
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

fn sample_skill(fx: &Fixture, uri: &str) -> NewToolMcpSkill {
    NewToolMcpSkill {
        company_id: fx.company_id,
        connection_id: fx.connection_id,
        skill_uri: uri.to_owned(),
        name: "refunds".to_owned(),
        description: "Refund help".to_owned(),
        frontmatter: "{\"name\":\"refunds\",\"description\":\"Refund help\"}".to_owned(),
        manifest: Some(
            "[{\"uri\":\"skills://refunds/SKILL.md\",\"digest\":\"sha256:aaa\",\"size\":10}]"
                .to_owned(),
        ),
        manifest_digest: Some(DIGEST_A.to_owned()),
        status: "pending_review".to_owned(),
        status_reason: Some("new".to_owned()),
        approved_manifest_digest: None,
        allowed_tools_approved: false,
        reviewed_at: None,
        reviewed_by_user_id: None,
        last_seen_at: AT.to_owned(),
        created_at: AT.to_owned(),
        updated_at: AT.to_owned(),
    }
}

#[test]
fn skill_insert_get_list_and_conflict() {
    run(async {
        let fx = fixture().await;
        let (row, inserted) = fx
            .store
            .insert_tool_mcp_skill(&sample_skill(&fx, "skills://refunds/SKILL.md"))
            .await
            .expect("insert");
        assert!(inserted);
        assert_eq!(row.name, "refunds");
        assert_eq!(row.status, "pending_review");
        assert_eq!(row.status_reason.as_deref(), Some("new"));

        let got = fx
            .store
            .get_tool_mcp_skill(fx.company_id, row.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(got.skill_uri, "skills://refunds/SKILL.md");
        let by_uri = fx
            .store
            .get_tool_mcp_skill_by_uri(fx.company_id, fx.connection_id, "skills://refunds/SKILL.md")
            .await
            .expect("get by uri")
            .expect("row");
        assert_eq!(by_uri.id, row.id);

        // Cross-company get is fenced.
        let other = fx
            .store
            .create_company("Other Co", "SK29B")
            .await
            .expect("other company");
        assert!(
            fx.store
                .get_tool_mcp_skill(other.id, row.id)
                .await
                .expect("cross get")
                .is_none()
        );

        // Duplicate identity insert keeps the first row (TS do-nothing).
        let (dup, dup_inserted) = fx
            .store
            .insert_tool_mcp_skill(&sample_skill(&fx, "skills://refunds/SKILL.md"))
            .await
            .expect("dup insert");
        assert!(!dup_inserted);
        assert_eq!(dup.id, row.id);

        // Board list joins the application name.
        let listed = fx
            .store
            .list_tool_mcp_skills(fx.company_id)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].1, "Skills Fixture");
        assert_eq!(listed[0].0.id, row.id);
    });
}

#[test]
fn skill_approve_decline_cas_and_approved_scan() {
    run(async {
        let fx = fixture().await;
        let (row, inserted) = fx
            .store
            .insert_tool_mcp_skill(&sample_skill(&fx, "skills://refunds/SKILL.md"))
            .await
            .expect("insert");
        assert!(inserted);

        // Wrong digest refuses.
        assert!(
            !fx.store
                .approve_tool_mcp_skill_cas(row.id, DIGEST_B, false, AT2, "user-1", AT2)
                .await
                .expect("approve wrong digest")
        );
        // Reviewed digest approves and binds.
        assert!(
            fx.store
                .approve_tool_mcp_skill_cas(row.id, DIGEST_A, true, AT2, "user-1", AT2)
                .await
                .expect("approve")
        );
        let approved = fx
            .store
            .get_tool_mcp_skill(fx.company_id, row.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(approved.status, "approved");
        assert_eq!(approved.approved_manifest_digest.as_deref(), Some(DIGEST_A));
        assert!(approved.allowed_tools_approved);
        assert_eq!(approved.reviewed_by_user_id.as_deref(), Some("user-1"));

        // Usable scan + probe see the digest-bound approval.
        let usable = fx
            .store
            .list_approved_tool_mcp_skills(fx.company_id)
            .await
            .expect("approved scan");
        assert_eq!(usable.len(), 1);
        assert!(
            fx.store
                .has_approved_tool_mcp_skill(fx.company_id, fx.connection_id)
                .await
                .expect("has approved")
        );

        // Decline from approved works and clears the binding.
        assert!(
            fx.store
                .decline_tool_mcp_skill_cas(row.id, AT3, "user-1", AT3)
                .await
                .expect("decline")
        );
        let declined = fx
            .store
            .get_tool_mcp_skill(fx.company_id, row.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(declined.status, "declined");
        assert_eq!(declined.approved_manifest_digest, None);
        assert!(!declined.allowed_tools_approved);
        assert!(
            !fx.store
                .has_approved_tool_mcp_skill(fx.company_id, fx.connection_id)
                .await
                .expect("has approved after decline")
        );

        // Digest drift breaks the usable binding even at status=approved.
        fx.store
            .update_tool_mcp_skill_fields(
                row.id,
                &ToolMcpSkillFields {
                    name: "refunds".to_owned(),
                    description: "Refund help".to_owned(),
                    frontmatter: "{}".to_owned(),
                    manifest: None,
                    manifest_digest: Some(DIGEST_B.to_owned()),
                    status: "approved".to_owned(),
                    status_reason: None,
                    approved_manifest_digest: Some(DIGEST_A.to_owned()),
                    allowed_tools_approved: false,
                    reviewed_at: None,
                    reviewed_by_user_id: None,
                    last_seen_at: AT3.to_owned(),
                    updated_at: AT3.to_owned(),
                },
            )
            .await
            .expect("update fields");
        assert!(
            fx.store
                .list_approved_tool_mcp_skills(fx.company_id)
                .await
                .expect("approved scan drifted")
                .is_empty()
        );

        // Unavailable rows cannot be declined.
        fx.store
            .update_tool_mcp_skill_fields(
                row.id,
                &ToolMcpSkillFields {
                    name: "refunds".to_owned(),
                    description: "Refund help".to_owned(),
                    frontmatter: "{}".to_owned(),
                    manifest: None,
                    manifest_digest: None,
                    status: "unavailable".to_owned(),
                    status_reason: Some("removed".to_owned()),
                    approved_manifest_digest: None,
                    allowed_tools_approved: false,
                    reviewed_at: None,
                    reviewed_by_user_id: None,
                    last_seen_at: AT3.to_owned(),
                    updated_at: AT3.to_owned(),
                },
            )
            .await
            .expect("update unavailable");
        assert!(
            !fx.store
                .decline_tool_mcp_skill_cas(row.id, AT3, "user-1", AT3)
                .await
                .expect("decline unavailable")
        );

        // lastSeen bump only touches last_seen_at.
        fx.store
            .bump_tool_mcp_skill_last_seen(row.id, AT2)
            .await
            .expect("bump");
        let bumped = fx
            .store
            .get_tool_mcp_skill(fx.company_id, row.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(bumped.last_seen_at, AT2);
        assert_eq!(bumped.status, "unavailable");
    });
}

#[test]
fn skill_file_cache_and_cascades() {
    run(async {
        let fx = fixture().await;
        let file = fx
            .store
            .insert_tool_mcp_skill_file(&NewToolMcpSkillFile {
                company_id: fx.company_id,
                connection_id: fx.connection_id,
                file_uri: "skills://refunds/SKILL.md".to_owned(),
                digest: DIGEST_A.to_owned(),
                size: 5,
                content_base64: "aGVsbG8=".to_owned(),
                created_at: AT.to_owned(),
            })
            .await
            .expect("insert file");
        assert_eq!(file.content_base64, "aGVsbG8=");

        // Same key keeps first bytes (immutable cache); new digest coexists.
        let dup = fx
            .store
            .insert_tool_mcp_skill_file(&NewToolMcpSkillFile {
                company_id: fx.company_id,
                connection_id: fx.connection_id,
                file_uri: "skills://refunds/SKILL.md".to_owned(),
                digest: DIGEST_A.to_owned(),
                size: 3,
                content_base64: "eHh4".to_owned(),
                created_at: AT2.to_owned(),
            })
            .await
            .expect("dup file");
        assert_eq!(dup.id, file.id);
        assert_eq!(dup.content_base64, "aGVsbG8=");
        let other = fx
            .store
            .insert_tool_mcp_skill_file(&NewToolMcpSkillFile {
                company_id: fx.company_id,
                connection_id: fx.connection_id,
                file_uri: "skills://refunds/SKILL.md".to_owned(),
                digest: DIGEST_B.to_owned(),
                size: 3,
                content_base64: "eHh4".to_owned(),
                created_at: AT2.to_owned(),
            })
            .await
            .expect("other digest file");
        assert_ne!(other.id, file.id);

        // Skill row for cascade checks.
        let (skill, _) = fx
            .store
            .insert_tool_mcp_skill(&sample_skill(&fx, "skills://refunds/SKILL.md"))
            .await
            .expect("insert skill");

        // Connection delete cascades both tables.
        sqlx::query("DELETE FROM tool_connections WHERE id = ?")
            .bind(fx.connection_id.to_string())
            .execute(fx.store.pool())
            .await
            .expect("delete connection");
        assert!(
            fx.store
                .get_tool_mcp_skill(fx.company_id, skill.id)
                .await
                .expect("get after cascade")
                .is_none()
        );
        assert!(
            fx.store
                .get_tool_mcp_skill_file(
                    fx.company_id,
                    fx.connection_id,
                    "skills://refunds/SKILL.md",
                    DIGEST_A,
                )
                .await
                .expect("file after cascade")
                .is_none()
        );
    });
}
