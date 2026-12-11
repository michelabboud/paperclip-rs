//! Phase 28 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase28-contract.md` §5 + §12
//! E28-5/E28-7/E28-9): fork inherits `access_source_id`
//! verbatim, import metadata `accessSourceId` carry
//! (insert stamp, `None` preserves, string wins), and the
//! `list_agent_user_secret_declarations` round-trip.
//!
//! In-memory SQLite only (`Store::connect_memory`), created
//! by each test itself.

use std::future::Future;

use paperclip_db::{NewUserSecretDefinition, Store, UserSecretDeclarationRef};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

#[test]
fn fork_inherits_access_source_id_verbatim() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P28A").await;
        let source_id = Uuid::now_v7();
        let skill_id = store
            .insert_company_skill(company_id, "restricted/key", "Restricted", "# Restricted")
            .await
            .expect("source skill");
        sqlx::query("UPDATE company_skills SET access_source_id = ? WHERE id = ?")
            .bind(source_id.to_string())
            .bind(skill_id.to_string())
            .execute(store.pool())
            .await
            .expect("stamp access_source_id");

        let forked = store
            .fork_skill_db_only(company_id, skill_id, "Forked", "forked")
            .await
            .expect("fork restricted");
        assert_eq!(
            forked["accessSourceId"],
            json!(source_id.to_string()),
            "fork inherits the source access_source_id verbatim (E28-5)"
        );
        let fork_id = forked["id"].as_str().expect("fork id").to_owned();
        let read_back = store
            .get_company_skill(company_id, Uuid::parse_str(&fork_id).expect("fork uuid"))
            .await
            .expect("read back fork");
        assert_eq!(read_back["accessSourceId"], json!(source_id.to_string()));

        // NULL source forks NULL (copy-through, E28-5).
        let plain_id = store
            .insert_company_skill(company_id, "plain/key", "Plain", "# Plain")
            .await
            .expect("plain skill");
        let plain_fork = store
            .fork_skill_db_only(company_id, plain_id, "Plain Fork", "plain-fork")
            .await
            .expect("fork plain");
        assert_eq!(plain_fork["accessSourceId"], json!(null));
    });
}

#[test]
fn import_access_source_id_carry() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P28B").await;
        let first = Uuid::now_v7().to_string();
        let second = Uuid::now_v7().to_string();

        let inserted = store
            .import_legacy_company_skill(
                company_id,
                "local/deadbeef00/alpha",
                "alpha",
                "Alpha",
                None,
                "local_path",
                Some("/tmp/alpha"),
                None,
                "# Alpha v1",
                Some(&first),
            )
            .await
            .expect("insert with access source");
        assert_eq!(inserted["accessSourceId"], json!(first), "insert stamps");

        let preserved = store
            .import_legacy_company_skill(
                company_id,
                "local/deadbeef00/alpha",
                "alpha",
                "Alpha",
                None,
                "local_path",
                Some("/tmp/alpha"),
                None,
                "# Alpha v2",
                None,
            )
            .await
            .expect("re-import without access source");
        assert_eq!(
            preserved["accessSourceId"],
            json!(first),
            "None preserves the existing stamp (E28-7 COALESCE)"
        );

        let replaced = store
            .import_legacy_company_skill(
                company_id,
                "local/deadbeef00/alpha",
                "alpha",
                "Alpha",
                None,
                "local_path",
                Some("/tmp/alpha"),
                None,
                "# Alpha v3",
                Some(&second),
            )
            .await
            .expect("re-import with new access source");
        assert_eq!(
            replaced["accessSourceId"],
            json!(second),
            "metadata string wins on conflict (E28-7)"
        );
    });
}

#[test]
fn list_agent_user_secret_declarations_round_trip() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P28C").await;
        let other_company = make_company(&store, "P28D").await;
        let agent = store
            .create_agent(
                company_id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("create agent");
        let definition = store
            .create_user_secret_definition(NewUserSecretDefinition {
                company_id,
                key: "greeting".to_owned(),
                name: "Greeting".to_owned(),
                description: None,
                status: None,
                provider: None,
                managed_mode: None,
                provider_config_id: None,
                provider_metadata: None,
                usage_guidance: None,
                created_by_agent_id: None,
                created_by_user_id: Some("user-1".to_owned()),
            })
            .await
            .expect("create definition")
            .id;

        // Seed via the sync op (E28-9 round-trip source).
        store
            .sync_user_secret_declarations_for_target(
                company_id,
                "agent",
                &agent.id.to_string(),
                &[
                    UserSecretDeclarationRef {
                        definition_id: definition,
                        config_path: "env.ZULU".to_owned(),
                        env_key: "ZULU".to_owned(),
                        version_selector: Some("v3".to_owned()),
                        required: Some(false),
                        allow_missing_override: Some(true),
                        label: Some("Zulu label".to_owned()),
                    },
                    UserSecretDeclarationRef {
                        definition_id: definition,
                        config_path: "env.ALPHA".to_owned(),
                        env_key: "ALPHA".to_owned(),
                        version_selector: None,
                        required: None,
                        allow_missing_override: None,
                        label: None,
                    },
                ],
                true,
                None,
            )
            .await
            .expect("seed declarations");

        let rows = store
            .list_agent_user_secret_declarations(company_id, agent.id)
            .await
            .expect("list declarations");
        assert_eq!(rows.len(), 2);
        // Ordered config_path ASC (E28-9 mirrors the plain list).
        assert_eq!(rows[0].config_path, "env.ALPHA");
        assert_eq!(rows[0].env_key, "ALPHA");
        assert_eq!(rows[0].version_selector, "latest");
        assert!(rows[0].required);
        assert!(!rows[0].allow_missing_override);
        assert_eq!(rows[0].label, None);
        assert_eq!(rows[1].config_path, "env.ZULU");
        assert_eq!(rows[1].env_key, "ZULU");
        assert_eq!(rows[1].version_selector, "v3");
        assert!(!rows[1].required);
        assert!(rows[1].allow_missing_override);
        assert_eq!(rows[1].label.as_deref(), Some("Zulu label"));
        for row in &rows {
            assert_eq!(row.company_id, company_id);
            assert_eq!(row.user_secret_definition_id, definition);
            assert_eq!(row.target_type, "agent");
            assert_eq!(row.target_id, agent.id.to_string());
        }

        // Company-scoped + target-scoped: foreign company and a
        // random agent id both list empty.
        let foreign = store
            .list_agent_user_secret_declarations(other_company, agent.id)
            .await
            .expect("list foreign company");
        assert!(foreign.is_empty());
        let absent = store
            .list_agent_user_secret_declarations(company_id, Uuid::now_v7())
            .await
            .expect("list absent agent");
        assert!(absent.is_empty());
    });
}
