//! W3-42 store tests: prompt injection prevention settings
//! (migration 0103, singleton per company).
//!
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::Store;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

#[test]
fn absent_row_reads_none_and_upsert_replaces() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store
            .create_company("Guard Co", "GD42")
            .await
            .expect("company")
            .id;

        // No row = defaults; the read must not insert one.
        assert!(
            store
                .get_prompt_injection_prevention_settings(company)
                .await
                .expect("get absent")
                .is_none()
        );

        let conn = Uuid::new_v4();
        let grant = Uuid::new_v4();
        let row = store
            .upsert_prompt_injection_prevention_settings(
                company,
                Some(conn),
                Some(grant),
                false,
                "openai/gpt-oss-safeguard-20b",
            )
            .await
            .expect("upsert");
        assert_eq!(row.company_id, company);
        assert_eq!(row.connection_id, Some(conn));
        assert_eq!(row.grant_id, Some(grant));
        assert!(!row.enabled);
        assert_eq!(row.model, "openai/gpt-oss-safeguard-20b");
        assert!(!row.updated_at.is_empty());

        // Full replace: every column overwritten together.
        let row2 = store
            .upsert_prompt_injection_prevention_settings(company, None, None, false, "custom/model")
            .await
            .expect("upsert replace");
        assert_eq!(row2.connection_id, None);
        assert_eq!(row2.grant_id, None);
        assert_eq!(row2.model, "custom/model");

        let got = store
            .get_prompt_injection_prevention_settings(company)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(got.model, "custom/model");

        // Cross-company read stays None.
        assert!(
            store
                .get_prompt_injection_prevention_settings(Uuid::new_v4())
                .await
                .expect("cross-company")
                .is_none()
        );
    });
}

#[test]
fn configured_check_pair_rule_and_company_cascade() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store
            .create_company("Check Co", "CK42")
            .await
            .expect("company")
            .id;
        let conn = Uuid::new_v4();

        // Lone connection_id violates the pair CHECK.
        let err = store
            .upsert_prompt_injection_prevention_settings(company, Some(conn), None, false, "m")
            .await;
        assert!(err.is_err(), "lone connection must violate CHECK");

        // Enabled with null ids violates the CHECK.
        let err = store
            .upsert_prompt_injection_prevention_settings(company, None, None, true, "m")
            .await;
        assert!(err.is_err(), "enabled-with-nulls must violate CHECK");

        store
            .upsert_prompt_injection_prevention_settings(company, None, None, false, "m")
            .await
            .expect("valid upsert");
        // (Company-delete cascade is FK-declared in the migration;
        // the store exposes no company-delete op to exercise it.)
    });
}
