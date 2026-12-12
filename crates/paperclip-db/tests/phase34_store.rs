//! Phase 34 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase34-contract.md` pins
//! E34-12/E34-13/E34-14/E34-17/E34-18/E34-23; migration
//! 0053): 0053 round-trip, ordered list, idempotent
//! duplicate insert, subject CHECK, project-delete
//! cascade; authorization-inputs loader matrix;
//! single workspace read; worker-preload capture;
//! adopt authorize-callback deny/allow.
//!
//! In-memory SQLite only (`Store::connect_memory`),
//! created by each test itself. Fake fixtures only.

use std::future::Future;
use std::sync::{Arc, Mutex};

use paperclip_db::{
    AdoptProjectAuth, AuthorizationInputs, ProjectSkillSourceSetup, Store, StoreError,
};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-12-09T00:00:00.000Z";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_user(store: &Store, email: &str) -> Uuid {
    store
        .create_user("Fake User", email, None)
        .await
        .expect("create user")
        .id
}

async fn seed_workspace(
    store: &Store,
    company_id: Uuid,
    project_id: Uuid,
    name: &str,
    repo_url: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_workspaces (id, company_id, project_id, name, \
         source_type, repo_url, repo_ref, default_ref, created_at, \
         updated_at) VALUES (?, ?, ?, ?, 'local_path', ?, NULL, NULL, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(name)
    .bind(repo_url)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed workspace");
    id
}

fn allow_adopt() -> impl FnMut(&AdoptProjectAuth) -> Result<(), String> {
    |_| Ok(())
}

#[test]
fn migration_0053_roundtrip_list_order_and_duplicate_insert() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        // Ledger carries 0053 and FK enforcement is on
        // for the memory pool (cascade substrate).
        let version: Option<String> = sqlx::query_scalar(
            "SELECT version FROM schema_migrations WHERE version = '0053_project_access_members'",
        )
        .fetch_optional(store.pool())
        .await
        .expect("ledger read");
        assert_eq!(version.as_deref(), Some("0053_project_access_members"));
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(store.pool())
            .await
            .expect("fk pragma");
        assert_eq!(fk, 1);

        let company_id = make_company(&store, "P34A").await;
        let project = store
            .create_project(company_id, None, "Access Proj", None)
            .await
            .expect("project");
        store
            .insert_project_access_member(company_id, project.id, "user", "fake-user-1")
            .await
            .expect("insert user member");
        store
            .insert_project_access_member(company_id, project.id, "agent", "fake-agent-1")
            .await
            .expect("insert agent member");
        // Deterministic created_at order for the list pin.
        sqlx::query(
            "UPDATE project_access_members SET created_at = \
             CASE subject_type WHEN 'user' THEN '2026-01-01T00:00:00.000Z' \
             ELSE '2026-01-02T00:00:00.000Z' END WHERE project_id = ?",
        )
        .bind(project.id.to_string())
        .execute(store.pool())
        .await
        .expect("stamp members");

        let members = store
            .list_project_access_members(company_id, project.id)
            .await
            .expect("list members");
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].subject_type, "user");
        assert_eq!(members[0].subject_id, "fake-user-1");
        assert_eq!(members[0].company_id, company_id);
        assert_eq!(members[0].project_id, project.id);
        assert_eq!(members[1].subject_type, "agent");
        assert_eq!(members[1].subject_id, "fake-agent-1");

        // Duplicate insert is idempotent: count stays 2.
        store
            .insert_project_access_member(company_id, project.id, "user", "fake-user-1")
            .await
            .expect("duplicate insert");
        assert_eq!(
            store
                .list_project_access_members(company_id, project.id)
                .await
                .expect("list after duplicate")
                .len(),
            2
        );
    });
}

#[test]
fn access_member_check_rejects_group_and_project_delete_cascades() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P34B").await;
        let project = store
            .create_project(company_id, None, "Cascade Proj", None)
            .await
            .expect("project");

        let rejected = store
            .insert_project_access_member(company_id, project.id, "group", "fake-group-1")
            .await;
        assert!(rejected.is_err(), "subject_type CHECK must reject 'group'");

        store
            .insert_project_access_member(company_id, project.id, "user", "fake-user-9")
            .await
            .expect("insert member");
        assert_eq!(
            store
                .list_project_access_members(company_id, project.id)
                .await
                .expect("list before delete")
                .len(),
            1
        );
        sqlx::query("DELETE FROM projects WHERE id = ?")
            .bind(project.id.to_string())
            .execute(store.pool())
            .await
            .expect("delete project");
        assert!(
            store
                .list_project_access_members(company_id, project.id)
                .await
                .expect("list after delete")
                .is_empty(),
            "project delete cascades member rows"
        );
    });
}

#[test]
fn loader_user_membership_grants_and_instance_admin() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P34C").await;
        let user_id = make_user(&store, "loader-user@example.test").await;
        store
            .ensure_membership(company_id, "user", &user_id.to_string(), Some("viewer"))
            .await
            .expect("membership");
        store
            .set_principal_grants(
                company_id,
                "user",
                &user_id.to_string(),
                &[
                    ("skills:create".to_owned(), None),
                    (
                        "skills:suggest-changes".to_owned(),
                        Some(json!({"projectId": "fake-project-1"})),
                    ),
                ],
                None,
            )
            .await
            .expect("grants");

        let inputs = store
            .load_authorization_inputs(company_id, "user", &user_id.to_string(), None, None)
            .await
            .expect("load inputs");
        let membership = inputs.membership.expect("membership snapshot");
        assert_eq!(membership.status, "active");
        assert_eq!(membership.role.as_deref(), Some("viewer"));
        assert_eq!(inputs.grants.len(), 2);
        assert_eq!(inputs.grants[0].permission_key, "skills:create");
        assert_eq!(inputs.grants[0].scope, None);
        assert_eq!(inputs.grants[1].permission_key, "skills:suggest-changes");
        assert_eq!(
            inputs.grants[1].scope,
            Some(json!({"projectId": "fake-project-1"}))
        );
        assert!(!inputs.is_instance_admin);
        assert_eq!(inputs.agent_company_id, None);
        assert_eq!(inputs.responsible, None);
        assert_eq!(inputs.project_visibility, None);

        store
            .set_user_instance_admin(user_id, true)
            .await
            .expect("set instance admin");
        let inputs = store
            .load_authorization_inputs(company_id, "user", &user_id.to_string(), None, None)
            .await
            .expect("reload inputs");
        assert!(inputs.is_instance_admin);
    });
}

#[test]
fn loader_non_uuid_principal_is_empty_and_never_errors() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P34D").await;
        let project = store
            .create_project(company_id, None, "Loader Proj", None)
            .await
            .expect("project");

        let inputs = store
            .load_authorization_inputs(
                company_id,
                "user",
                "local-board",
                Some("   "),
                Some(project.id),
            )
            .await
            .expect("load with non-UUID principal");
        assert_eq!(inputs.membership, None);
        assert!(inputs.grants.is_empty());
        assert!(!inputs.is_instance_admin);
        assert_eq!(inputs.agent_company_id, None);
        assert_eq!(inputs.responsible, None);
        assert_eq!(inputs.project_visibility.as_deref(), Some("open"));
        assert!(inputs.project_access_subjects.is_empty());

        let inputs = store
            .load_authorization_inputs(company_id, "user", "local-board", Some("not-a-uuid"), None)
            .await
            .expect("load with non-UUID responsible");
        let responsible = inputs.responsible.expect("responsible snapshot");
        assert!(!responsible.user_exists);
        assert_eq!(responsible.membership, None);
        assert!(responsible.grants.is_empty());
    });
}

#[test]
fn loader_agent_principal_and_responsible_snapshot() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P34E").await;
        let user_id = make_user(&store, "responsible-user@example.test").await;
        store
            .ensure_membership(company_id, "user", &user_id.to_string(), Some("admin"))
            .await
            .expect("responsible membership");
        store
            .set_principal_grants(
                company_id,
                "user",
                &user_id.to_string(),
                &[("skills:create".to_owned(), None)],
                None,
            )
            .await
            .expect("responsible grants");
        let agent = store
            .create_agent(
                company_id,
                "Fake Agent",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("create agent");
        store
            .ensure_membership(company_id, "agent", &agent.id.to_string(), None)
            .await
            .expect("agent membership");

        let inputs = store
            .load_authorization_inputs(
                company_id,
                "agent",
                &agent.id.to_string(),
                Some(&user_id.to_string()),
                None,
            )
            .await
            .expect("load agent inputs");
        assert_eq!(inputs.agent_company_id, Some(company_id.to_string()));
        assert_eq!(
            inputs.membership.expect("agent membership snapshot").status,
            "active"
        );
        let responsible = inputs.responsible.expect("responsible snapshot");
        assert!(responsible.user_exists);
        assert_eq!(
            responsible
                .membership
                .expect("responsible membership")
                .status,
            "active"
        );
        assert_eq!(responsible.grants.len(), 1);
        assert_eq!(responsible.grants[0].permission_key, "skills:create");
    });
}

#[test]
fn loader_project_visibility_and_subjects_are_company_scoped() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P34F").await;
        let other_company = make_company(&store, "P34G").await;
        let project = store
            .create_project(company_id, None, "Private Proj", None)
            .await
            .expect("project");
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project.id.to_string())
            .execute(store.pool())
            .await
            .expect("make private");
        store
            .insert_project_access_member(company_id, project.id, "user", "fake-user-1")
            .await
            .expect("insert user member");
        store
            .insert_project_access_member(company_id, project.id, "agent", "fake-agent-1")
            .await
            .expect("insert agent member");

        let inputs = store
            .load_authorization_inputs(company_id, "user", "fake-user-1", None, Some(project.id))
            .await
            .expect("load in-company");
        assert_eq!(inputs.project_visibility.as_deref(), Some("private"));
        let mut subjects = inputs.project_access_subjects.clone();
        subjects.sort();
        // created_at ties break on id, so compare sorted.
        assert_eq!(
            subjects,
            vec![
                ("agent".to_owned(), "fake-agent-1".to_owned()),
                ("user".to_owned(), "fake-user-1".to_owned()),
            ]
        );

        let inputs = store
            .load_authorization_inputs(other_company, "user", "fake-user-1", None, Some(project.id))
            .await
            .expect("load cross-company");
        assert_eq!(inputs.project_visibility, None);
        assert!(inputs.project_access_subjects.is_empty());
    });
}

#[test]
fn get_project_skill_workspace_hit_miss_and_cross_company() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P34H").await;
        let other_company = make_company(&store, "P34I").await;
        let project = store
            .create_project(company_id, None, "WS Proj", None)
            .await
            .expect("project");
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project.id,
            "WS One",
            Some("https://github.com/owner/repo"),
        )
        .await;

        let hit = store
            .get_project_skill_workspace(company_id, workspace_id)
            .await
            .expect("get workspace")
            .expect("workspace hit");
        assert_eq!(hit.workspace_id, workspace_id);
        assert_eq!(hit.project_id, project.id);
        assert_eq!(hit.project_name, "WS Proj");
        assert_eq!(hit.project_visibility, "open");
        assert_eq!(
            hit.repo_url.as_deref(),
            Some("https://github.com/owner/repo")
        );

        assert!(
            store
                .get_project_skill_workspace(company_id, Uuid::new_v4())
                .await
                .expect("get missing workspace")
                .is_none()
        );
        assert!(
            store
                .get_project_skill_workspace(other_company, workspace_id)
                .await
                .expect("get cross-company workspace")
                .is_none()
        );
    });
}

fn board_setup_for(user_id: Uuid) -> ProjectSkillSourceSetup {
    ProjectSkillSourceSetup {
        refresh_user_id: Some(user_id.to_string()),
        refresh_agent_id: None,
        refresh_local_trusted: false,
        connection_id: None,
        refresh_grant_id: None,
    }
}

#[test]
fn worker_preload_captures_member_inputs() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P34J").await;
        let project = store
            .create_project(company_id, None, "Worker Proj", None)
            .await
            .expect("project");
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project.id,
            "Worker WS",
            Some("https://github.com/owner/repo"),
        )
        .await;
        let user_id = make_user(&store, "worker-user@example.test").await;
        store
            .ensure_membership(company_id, "user", &user_id.to_string(), Some("owner"))
            .await
            .expect("membership");

        store
            .adopt_project_skill_source(
                company_id,
                workspace_id,
                &board_setup_for(user_id),
                &AuthorizationInputs::default(),
                &mut allow_adopt(),
            )
            .await
            .expect("adopt binding");
        // Adopt stamps wall-clock next_sync_at; make the
        // row due in the past for the fixed-stamp claim.
        sqlx::query(
            "UPDATE project_skill_sources SET next_sync_at = '2000-01-01T00:00:00.000Z' \
             WHERE company_id = ? AND source_id IS NULL",
        )
        .bind(company_id.to_string())
        .execute(store.pool())
        .await
        .expect("mark adopted binding due");

        // Phase 42 E42-6(d): the inputs preload rides
        // the claimed snapshot (per claimed row only).
        let claimed = store
            .claim_pending_skill_source_bindings(
                company_id,
                10,
                "2026-12-09T00:00:00.000Z",
                "2026-12-09T00:10:00.000Z",
            )
            .await
            .expect("claim bindings");
        assert_eq!(claimed.len(), 1);
        let inputs = &claimed[0].auth.inputs;
        let membership = inputs.membership.clone().expect("preloaded membership");
        assert_eq!(membership.status, "active");
        assert_eq!(membership.role.as_deref(), Some("owner"));
        assert_eq!(inputs.project_visibility.as_deref(), Some("open"));
    });
}

#[test]
fn adopt_deny_closure_is_not_found_verbatim_then_allow_creates_binding() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P34K").await;
        let project = store
            .create_project(company_id, None, "Adopt Proj", None)
            .await
            .expect("project");
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project.id,
            "Adopt WS",
            Some("https://github.com/owner/repo"),
        )
        .await;
        let user_id = make_user(&store, "adopt-user@example.test").await;

        let captured: Arc<Mutex<Option<AdoptProjectAuth>>> = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&captured);
        let mut deny = |auth: &AdoptProjectAuth| -> Result<(), String> {
            *capture.lock().expect("capture lock") = Some(auth.clone());
            Err("Project repository not found".to_owned())
        };
        let denied = store
            .adopt_project_skill_source(
                company_id,
                workspace_id,
                &board_setup_for(user_id),
                &AuthorizationInputs::default(),
                &mut deny,
            )
            .await;
        match denied {
            Err(StoreError::NotFound(message)) => {
                assert_eq!(message, "Project repository not found")
            }
            other => panic!("expected NotFound verbatim, got {other:?}"),
        }
        let auth = captured
            .lock()
            .expect("capture lock")
            .clone()
            .expect("adopt auth captured");
        assert_eq!(auth.company_id, company_id);
        assert_eq!(auth.project_id, project.id);
        assert_eq!(auth.workspace_id, workspace_id);
        assert_eq!(auth.repository_url, "https://github.com/owner/repo");
        assert!(
            store
                .list_project_skill_sources(company_id)
                .await
                .expect("list bindings after deny")
                .is_empty(),
            "denied adopt writes zero binding rows"
        );

        let binding_id = store
            .adopt_project_skill_source(
                company_id,
                workspace_id,
                &board_setup_for(user_id),
                &AuthorizationInputs::default(),
                &mut allow_adopt(),
            )
            .await
            .expect("allow adopt");
        let bindings = store
            .list_project_skill_sources(company_id)
            .await
            .expect("list bindings after allow");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].id, binding_id);
    });
}
