//! W3-25 store tests: `tool_stdio_command_templates` ops (migration 0096).
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{NewToolStdioCommandTemplate, Store};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";

fn sample(key: &str) -> NewToolStdioCommandTemplate {
    NewToolStdioCommandTemplate {
        template_key: key.to_owned(),
        name: format!("Template {key}"),
        description: Some("desc".to_owned()),
        command: "node".to_owned(),
        args: "[\"server.js\"]".to_owned(),
        env_keys: "[\"MY_KEY\"]".to_owned(),
        tools: "[{\"name\":\"echo\"}]".to_owned(),
        created_by_agent_id: None,
        created_by_user_id: Some("user-1".to_owned()),
    }
}

#[test]
fn create_list_order_and_get_fenced() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "ST1").await.expect("company").id;
        let other = store
            .create_company("Other", "ST2")
            .await
            .expect("company2")
            .id;
        store
            .create_stdio_command_template(cid, &sample("zeta.tool"))
            .await
            .expect("create zeta");
        store
            .create_stdio_command_template(cid, &sample("alpha.tool"))
            .await
            .expect("create alpha");
        let all = store.list_stdio_command_templates(cid).await.expect("list");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].template_key, "alpha.tool");
        assert_eq!(all[1].template_key, "zeta.tool");
        assert_eq!(all[0].status, "active");
        assert_eq!(all[0].command, "node");
        assert_eq!(all[0].args, "[\"server.js\"]");
        let got = store
            .get_stdio_command_template(cid, "alpha.tool")
            .await
            .expect("get")
            .expect("present");
        assert_eq!(got.name, "Template alpha.tool");
        assert_eq!(got.created_by_user_id.as_deref(), Some("user-1"));
        // Cross-company fence.
        assert!(
            store
                .get_stdio_command_template(other, "alpha.tool")
                .await
                .expect("cross get")
                .is_none()
        );
        assert!(
            store
                .list_stdio_command_templates(other)
                .await
                .expect("cross list")
                .is_empty()
        );
    });
}

#[test]
fn duplicate_key_surfaces_store_error() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "ST3").await.expect("company").id;
        store
            .create_stdio_command_template(cid, &sample("dup.tool"))
            .await
            .expect("first");
        let err = store
            .create_stdio_command_template(cid, &sample("dup.tool"))
            .await
            .expect_err("duplicate must fail");
        assert!(err.to_string().contains("UNIQUE"), "{err}");
    });
}

#[test]
fn disable_stamps_and_is_idempotent() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "ST4").await.expect("company").id;
        let created = store
            .create_stdio_command_template(cid, &sample("off.tool"))
            .await
            .expect("create");
        let disabled = store
            .disable_stdio_command_template(cid, "off.tool", AT)
            .await
            .expect("disable")
            .expect("row present");
        assert_eq!(disabled.id, created.id);
        assert_eq!(disabled.status, "disabled");
        assert_eq!(disabled.disabled_at.as_deref(), Some(AT));
        // Idempotent: second disable with later stamp keeps first stamp.
        let later = "2026-06-02T12:00:00.000Z";
        let again = store
            .disable_stdio_command_template(cid, "off.tool", later)
            .await
            .expect("disable again")
            .expect("row present");
        assert_eq!(again.status, "disabled");
        assert_eq!(again.disabled_at.as_deref(), Some(AT));
        // Disabled rows still list (no status filter in op).
        let all = store.list_stdio_command_templates(cid).await.expect("list");
        assert_eq!(all.len(), 1);
        // Absent key -> None.
        assert!(
            store
                .disable_stdio_command_template(cid, "missing.tool", AT)
                .await
                .expect("disable missing")
                .is_none()
        );
        assert!(
            store
                .disable_stdio_command_template(Uuid::now_v7(), "off.tool", AT)
                .await
                .expect("disable cross")
                .is_none()
        );
    });
}
