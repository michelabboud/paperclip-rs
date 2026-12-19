//! W3-33 store tests: skill test inputs + run templates
//! (migration 0080). In-memory SQLite only
//! (`Store::connect_memory`), created by each test itself.
//! Harness copied from agent_project_access_store.rs.

use std::future::Future;

use paperclip_db::{NewSkillTestRunTemplate, SkillTestRunTemplatePatch, Store};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";

async fn setup(store: &Store, prefix: &str) -> (Uuid, Uuid) {
    let cid = store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id;
    let skill_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO company_skills (id, company_id, key, slug, name, created_at, updated_at) \
         VALUES (?, ?, 'demo-skill', 'demo-skill', 'Demo Skill', ?, ?)",
    )
    .bind(skill_id.to_string())
    .bind(cid.to_string())
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed skill");
    (cid, skill_id)
}

fn template_input() -> NewSkillTestRunTemplate {
    NewSkillTestRunTemplate {
        name: "Tpl".to_owned(),
        description: Some("desc".to_owned()),
        body: "hello {{skillName}}".to_owned(),
        created_by_agent_id: None,
        created_by_user_id: Some("user-1".to_owned()),
        updated_by_agent_id: None,
        updated_by_user_id: Some("user-1".to_owned()),
    }
}

#[test]
fn inputs_crud_soft_delete_and_duplicates() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, skill) = setup(&store, "SA").await;
        let first = store
            .create_skill_test_input(cid, skill, "b-name", "content-b", Some("user-1"))
            .await
            .expect("create b");
        let _dup = store
            .create_skill_test_input(cid, skill, "b-name", "content-b2", None)
            .await
            .expect("duplicate name allowed");
        let second = store
            .create_skill_test_input(cid, skill, "a-name", "  padded  ", None)
            .await
            .expect("create a");
        assert_eq!(second.content, "  padded  ", "content verbatim");
        let list = store
            .list_skill_test_inputs(cid, skill)
            .await
            .expect("list");
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].name, "a-name", "name ASC first");
        // Update scoped: wrong skill → None.
        let other_skill = Uuid::now_v7();
        assert!(
            store
                .update_skill_test_input(cid, other_skill, first.id, Some("x"), None)
                .await
                .expect("wrong skill update")
                .is_none()
        );
        let updated = store
            .update_skill_test_input(cid, skill, first.id, Some("renamed"), None)
            .await
            .expect("update")
            .expect("row");
        assert_eq!(updated.name, "renamed");
        assert_eq!(updated.content, "content-b", "content kept");
        // Soft delete returns stamped row and hides from list.
        let deleted = store
            .soft_delete_skill_test_input(cid, skill, first.id)
            .await
            .expect("delete")
            .expect("row");
        assert!(deleted.deleted_at.is_some());
        assert_eq!(
            store
                .list_skill_test_inputs(cid, skill)
                .await
                .expect("list")
                .len(),
            2
        );
        // Second delete on dead row → None.
        assert!(
            store
                .soft_delete_skill_test_input(cid, skill, first.id)
                .await
                .expect("delete again")
                .is_none()
        );
    });
}

#[test]
fn templates_crud_stamps_and_clear() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, _skill) = setup(&store, "SB").await;
        let created = store
            .create_skill_test_run_template(cid, &template_input())
            .await
            .expect("create");
        assert_eq!(created.created_by_user_id.as_deref(), Some("user-1"));
        assert!(
            store
                .find_skill_test_run_template(cid, created.id)
                .await
                .expect("find")
                .is_some()
        );
        // Patch: clear description, overwrite updated_by to nulls.
        let patched = store
            .update_skill_test_run_template(
                cid,
                created.id,
                &SkillTestRunTemplatePatch {
                    description: Some(None),
                    updated_by_user_id: Some(None),
                    ..Default::default()
                },
            )
            .await
            .expect("patch")
            .expect("row");
        assert_eq!(patched.description, None, "inner None clears");
        assert_eq!(
            patched.updated_by_user_id, None,
            "updated_by overwritten to null"
        );
        assert_eq!(patched.name, "Tpl", "name kept");
        assert_eq!(
            patched.created_by_user_id.as_deref(),
            Some("user-1"),
            "created stamps kept"
        );
        // Soft delete: updated_by untouched by delete itself.
        let deleted = store
            .soft_delete_skill_test_run_template(cid, created.id)
            .await
            .expect("delete")
            .expect("row");
        assert!(deleted.deleted_at.is_some());
        assert!(
            store
                .find_skill_test_run_template(cid, created.id)
                .await
                .expect("find after delete")
                .is_none()
        );
        assert!(
            store
                .list_skill_test_run_templates(cid)
                .await
                .expect("list")
                .is_empty()
        );
    });
}

#[test]
fn foreign_company_scopes_return_none() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, skill) = setup(&store, "SC").await;
        let (other, other_skill) = setup(&store, "SC2").await;
        let input = store
            .create_skill_test_input(cid, skill, "n", "c", None)
            .await
            .expect("create");
        assert!(
            store
                .list_skill_test_inputs(other, other_skill)
                .await
                .expect("list other")
                .is_empty()
        );
        assert!(
            store
                .update_skill_test_input(other, other_skill, input.id, Some("x"), None)
                .await
                .expect("foreign update")
                .is_none()
        );
        assert!(
            store
                .soft_delete_skill_test_input(other, other_skill, input.id)
                .await
                .expect("foreign delete")
                .is_none()
        );
        let template = store
            .create_skill_test_run_template(cid, &template_input())
            .await
            .expect("template");
        assert!(
            store
                .find_skill_test_run_template(other, template.id)
                .await
                .expect("foreign find")
                .is_none()
        );
    });
}

#[test]
fn skill_delete_cascades_inputs_agent_delete_nulls_stamps() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, skill) = setup(&store, "SD").await;
        let agent = store
            .create_agent(
                cid,
                "Maker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("agent")
            .id;
        store
            .create_skill_test_input(cid, skill, "n", "c", None)
            .await
            .expect("input");
        let mut input = template_input();
        input.created_by_agent_id = Some(agent);
        input.updated_by_agent_id = Some(agent);
        let template = store
            .create_skill_test_run_template(cid, &input)
            .await
            .expect("template");
        // Agent delete → SET NULL on agent stamp columns.
        sqlx::query("DELETE FROM agents WHERE id = ?")
            .bind(agent.to_string())
            .execute(store.pool())
            .await
            .expect("delete agent");
        let after = store
            .find_skill_test_run_template(cid, template.id)
            .await
            .expect("find")
            .expect("row");
        assert_eq!(after.created_by_agent_id, None);
        assert_eq!(after.updated_by_agent_id, None);
        // Skill delete → inputs cascade away.
        sqlx::query("DELETE FROM company_skills WHERE id = ?")
            .bind(skill.to_string())
            .execute(store.pool())
            .await
            .expect("delete skill");
        assert!(
            store
                .list_skill_test_inputs(cid, skill)
                .await
                .expect("list after cascade")
                .is_empty()
        );
    });
}
