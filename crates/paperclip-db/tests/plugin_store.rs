//! Plugin state/entities store tests (Phase 5 contract section 6).
//! In-memory SQLite only; no ports, no external services.

use std::future::Future;

use paperclip_db::Store;
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

#[test]
fn state_null_scope_dedupes_and_namespace_defaults() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        store
            .set_plugin_state("acme.a", "instance", None, "default", "k", &json!({"v": 1}))
            .await
            .expect("set v1");
        // Namespace absent-equivalent ("default") and NULL scope hit the
        // same row: the second set updates rather than duplicating.
        store
            .set_plugin_state("acme.a", "instance", None, "default", "k", &json!({"v": 2}))
            .await
            .expect("set v2");
        let got = store
            .get_plugin_state("acme.a", "instance", None, "default", "k")
            .await
            .expect("get");
        assert_eq!(got, Some(json!({"v": 2})));

        store
            .set_plugin_state(
                "acme.a",
                "instance",
                Some("s1"),
                "default",
                "k",
                &json!({"v": 3}),
            )
            .await
            .expect("set scoped");
        let scoped = store
            .get_plugin_state("acme.a", "instance", Some("s1"), "default", "k")
            .await
            .expect("get scoped");
        assert_eq!(scoped, Some(json!({"v": 3})));
        let unscoped = store
            .get_plugin_state("acme.a", "instance", None, "default", "k")
            .await
            .expect("get unscoped");
        assert_eq!(unscoped, Some(json!({"v": 2})));
    });
}

#[test]
fn state_json_null_round_trips_and_absent_is_none() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        assert_eq!(
            store
                .get_plugin_state("acme.a", "instance", None, "default", "missing")
                .await
                .expect("get missing"),
            None
        );
        store
            .set_plugin_state(
                "acme.a",
                "instance",
                None,
                "default",
                "n",
                &serde_json::Value::Null,
            )
            .await
            .expect("set null");
        assert_eq!(
            store
                .get_plugin_state("acme.a", "instance", None, "default", "n")
                .await
                .expect("get null"),
            Some(serde_json::Value::Null)
        );
        store
            .delete_plugin_state("acme.a", "instance", None, "default", "n")
            .await
            .expect("delete");
        store
            .delete_plugin_state("acme.a", "instance", None, "default", "n")
            .await
            .expect("delete again is idempotent");
        assert_eq!(
            store
                .get_plugin_state("acme.a", "instance", None, "default", "n")
                .await
                .expect("get deleted"),
            None
        );
    });
}

#[test]
fn state_is_scoped_by_plugin_id() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        store
            .set_plugin_state("acme.a", "company", Some("c1"), "default", "k", &json!("a"))
            .await
            .expect("set a");
        store
            .set_plugin_state("acme.b", "company", Some("c1"), "default", "k", &json!("b"))
            .await
            .expect("set b");
        assert_eq!(
            store
                .get_plugin_state("acme.a", "company", Some("c1"), "default", "k")
                .await
                .expect("get a"),
            Some(json!("a"))
        );
        assert_eq!(
            store
                .get_plugin_state("acme.b", "company", Some("c1"), "default", "k")
                .await
                .expect("get b"),
            Some(json!("b"))
        );
    });
}

#[test]
fn entity_upsert_updates_in_place_and_company_null_coexists() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let first = store
            .upsert_plugin_entity(
                "acme.a",
                None,
                "thing",
                "instance",
                None,
                Some("e1"),
                Some("First"),
                None,
                &json!({"n": 1}),
            )
            .await
            .expect("upsert first");
        let updated = store
            .upsert_plugin_entity(
                "acme.a",
                None,
                "thing",
                "instance",
                None,
                Some("e1"),
                Some("Second"),
                Some("active"),
                &json!({"n": 2}),
            )
            .await
            .expect("upsert update");
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.title.as_deref(), Some("Second"));
        assert_eq!(updated.data, json!({"n": 2}));
        assert_eq!(updated.created_at, first.created_at);

        let with_company = store
            .upsert_plugin_entity(
                "acme.a",
                Some(company.id),
                "thing",
                "instance",
                None,
                Some("e1"),
                Some("Company copy"),
                None,
                &json!({}),
            )
            .await
            .expect("upsert with company");
        assert_ne!(with_company.id, first.id);

        let other_plugin = store
            .upsert_plugin_entity(
                "acme.b",
                None,
                "thing",
                "instance",
                None,
                Some("e1"),
                Some("Other plugin"),
                None,
                &json!({}),
            )
            .await
            .expect("upsert other plugin");
        assert_ne!(other_plugin.id, first.id);

        // Phase 8 section 6.4: `None` company reads instance
        // rows only; the company copy is visible only under
        // its own company filter.
        let all = store
            .list_plugin_entities(
                "acme.a",
                None,
                None,
                None,
                Some("thing"),
                Some("e1"),
                100,
                0,
            )
            .await
            .expect("list");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, first.id);
        let company_rows = store
            .list_plugin_entities(
                "acme.a",
                Some(company.id),
                None,
                None,
                Some("thing"),
                Some("e1"),
                100,
                0,
            )
            .await
            .expect("list company");
        assert_eq!(company_rows.len(), 1);
        assert_eq!(company_rows[0].id, with_company.id);
    });
}

#[test]
fn entity_list_filters_and_pages() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        for index in 0..3 {
            store
                .upsert_plugin_entity(
                    "acme.a",
                    None,
                    "thing",
                    "instance",
                    None,
                    Some(&format!("e{index}")),
                    Some(&format!("T{index}")),
                    None,
                    &json!({}),
                )
                .await
                .expect("upsert");
        }
        let page = store
            .list_plugin_entities("acme.a", None, None, None, None, None, 2, 0)
            .await
            .expect("page 1");
        assert_eq!(page.len(), 2);
        let rest = store
            .list_plugin_entities("acme.a", None, None, None, None, None, 2, 2)
            .await
            .expect("page 2");
        assert_eq!(rest.len(), 1);
        let filtered = store
            .list_plugin_entities("acme.a", None, Some("company"), None, None, None, 100, 0)
            .await
            .expect("filtered");
        assert!(filtered.is_empty());
    });
}

#[test]
fn entity_upsert_with_bogus_company_is_an_error() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let result = store
            .upsert_plugin_entity(
                "acme.a",
                Some(Uuid::new_v4()),
                "thing",
                "instance",
                None,
                Some("e1"),
                None,
                None,
                &json!({}),
            )
            .await;
        assert!(result.is_err(), "bogus company must not fake success");
    });
}

#[test]
fn plugin_lifecycle_inbox_list_ack_and_unknown() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store.create_company("LcCo", "LC").await.expect("company");
        let other = store.create_company("LcOther", "LO").await.expect("other");
        let empty = store
            .list_plugin_lifecycle("acme.a", company.id)
            .await
            .expect("empty list");
        assert!(empty.is_empty());
        let id = store
            .insert_plugin_lifecycle("acme.a", company.id, "plugin_upgraded", &json!({ "v": 2 }))
            .await
            .expect("insert");
        let other_id = store
            .insert_plugin_lifecycle("acme.a", other.id, "plugin_upgraded", &json!({ "v": 3 }))
            .await
            .expect("insert other company");
        let rows = store
            .list_plugin_lifecycle("acme.a", company.id)
            .await
            .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], json!(id.to_string()));
        assert_eq!(rows[0]["kind"], json!("plugin_upgraded"));
        assert_eq!(rows[0]["payload"], json!({ "v": 2 }));
        assert_eq!(rows[0]["ackedAt"], Value::Null);
        // Cross-company ack is unknown, never a fake ack.
        assert!(
            !store
                .acknowledge_plugin_lifecycle("acme.a", company.id, other_id)
                .await
                .expect("cross ack")
        );
        assert!(
            store
                .acknowledge_plugin_lifecycle("acme.a", company.id, id)
                .await
                .expect("ack")
        );
        // Idempotent re-ack of a known row stays true.
        assert!(
            store
                .acknowledge_plugin_lifecycle("acme.a", company.id, id)
                .await
                .expect("re-ack")
        );
        assert!(
            !store
                .acknowledge_plugin_lifecycle("acme.a", company.id, Uuid::new_v4())
                .await
                .expect("unknown ack")
        );
        let rows = store
            .list_plugin_lifecycle("acme.a", company.id)
            .await
            .expect("list after ack");
        assert!(rows[0]["ackedAt"].is_string(), "ackedAt stamped: {rows:?}");
    });
}
