//! Phase 35 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase35-contract.md` pins
//! E35-2/E35-11/E35-14/E35-15): batch authorization
//! loader (shared base + chunked overlay, single/batch
//! parity, empty early-return), principal existence,
//! responsible zeroing, skill-access binding reads,
//! and fork retain clone semantics.
//!
//! In-memory SQLite only (`Store::connect_memory`),
//! created by each test itself. Fake fixtures only.

use std::future::Future;

use paperclip_db::Store;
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

async fn seed_source(
    store: &Store,
    company_id: Uuid,
    access_scope: &str,
    full_name: Option<&str>,
    removed_at: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    // Phase 37: repository identity derives from
    // `full_name` so distinct seeded sources do not
    // collide under the 0055 partial uniques
    // (company,url,ref) / (company,repo_id,ref).
    let repository_id = full_name.map(|name| format!("repo-{name}"));
    let repository_url = full_name.map(|name| format!("https://github.com/{name}"));
    sqlx::query(
        "INSERT INTO company_skill_sources (id, company_id, access_scope, \
         repository_id, repository_url, full_name, tracking_ref, removed_at, \
         created_at) VALUES (?, ?, ?, ?, ?, ?, 'main', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(access_scope)
    .bind(&repository_id)
    .bind(&repository_url)
    .bind(full_name)
    .bind(removed_at)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed source");
    id
}

async fn seed_binding(
    store: &Store,
    company_id: Uuid,
    project_id: Uuid,
    source_id: Option<Uuid>,
    created_at: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_skill_sources (id, company_id, project_id, \
         source_id, repository_url, tracking_ref, active, status, \
         created_at) VALUES (?, ?, ?, ?, \
         'https://github.com/owner/repo', 'main', 1, 'ready', ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(source_id.map(|id| id.to_string()))
    .bind(created_at)
    .execute(store.pool())
    .await
    .expect("seed binding");
    id
}

async fn seed_sourced_skill(
    store: &Store,
    company_id: Uuid,
    key: &str,
    access_source_id: &str,
) -> Uuid {
    let skill_id = store
        .insert_company_skill(company_id, key, "Seeded", "# Seeded")
        .await
        .expect("seed skill");
    sqlx::query("UPDATE company_skills SET access_source_id = ? WHERE id = ?")
        .bind(access_source_id)
        .bind(skill_id.to_string())
        .execute(store.pool())
        .await
        .expect("stamp access_source_id");
    skill_id
}

async fn source_count(store: &Store) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM company_skill_sources")
        .fetch_one(store.pool())
        .await
        .expect("source count")
}

#[test]
fn batch_loader_overlays_parity_cross_company_and_duplicates() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P35A").await;
        let other_company = make_company(&store, "P35B").await;
        let user_id = make_user(&store, "batch-user@example.test").await;
        store
            .ensure_membership(company_id, "user", &user_id.to_string(), Some("viewer"))
            .await
            .expect("membership");
        store
            .set_principal_grants(
                company_id,
                "user",
                &user_id.to_string(),
                &[("skills:create".to_owned(), None)],
                None,
            )
            .await
            .expect("grants");

        let open = store
            .create_project(company_id, None, "Open Proj", None)
            .await
            .expect("open project");
        let private_member = store
            .create_project(company_id, None, "Private Member Proj", None)
            .await
            .expect("private member project");
        let private_other = store
            .create_project(company_id, None, "Private Other Proj", None)
            .await
            .expect("private other project");
        for project_id in [private_member.id, private_other.id] {
            sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
                .bind(project_id.to_string())
                .execute(store.pool())
                .await
                .expect("make private");
        }
        store
            .insert_project_access_member(company_id, private_member.id, "user", "fake-user-1")
            .await
            .expect("member row");
        store
            .insert_project_access_member(company_id, private_other.id, "agent", "fake-agent-2")
            .await
            .expect("agent subject row");
        let foreign = store
            .create_project(other_company, None, "Foreign Proj", None)
            .await
            .expect("foreign project");

        let batch = store
            .load_authorization_inputs_for_projects(
                company_id,
                "user",
                &user_id.to_string(),
                None,
                &[open.id, private_member.id, private_other.id, foreign.id],
            )
            .await
            .expect("batch load");
        assert_eq!(batch.len(), 4);
        assert_eq!(batch[0].0, open.id);
        assert_eq!(batch[0].1.project_visibility.as_deref(), Some("open"));
        assert!(batch[0].1.project_access_subjects.is_empty());
        assert_eq!(batch[1].1.project_visibility.as_deref(), Some("private"));
        assert_eq!(
            batch[1].1.project_access_subjects,
            vec![("user".to_owned(), "fake-user-1".to_owned())]
        );
        assert_eq!(batch[2].1.project_visibility.as_deref(), Some("private"));
        assert_eq!(
            batch[2].1.project_access_subjects,
            vec![("agent".to_owned(), "fake-agent-2".to_owned())]
        );
        // Cross-company id reads as absent (E34-11).
        assert_eq!(batch[3].1.project_visibility, None);
        assert!(batch[3].1.project_access_subjects.is_empty());
        // Shared base identical across entries.
        for entry in &batch {
            assert_eq!(entry.1.principal_user_exists, Some(true));
            assert_eq!(
                entry.1.membership.as_ref().expect("base membership").status,
                "active"
            );
            assert_eq!(entry.1.grants.len(), 1);
            assert_eq!(entry.1.grants[0].permission_key, "skills:create");
        }

        // Duplicates align 1:1.
        let dup = store
            .load_authorization_inputs_for_projects(
                company_id,
                "user",
                &user_id.to_string(),
                None,
                &[private_member.id, private_member.id],
            )
            .await
            .expect("duplicate batch load");
        assert_eq!(dup.len(), 2);
        assert_eq!(dup[0].1, dup[1].1);
        assert_eq!(dup[0].1, batch[1].1);

        // Single/batch parity, field-wise whole-struct equality.
        let single = store
            .load_authorization_inputs(
                company_id,
                "user",
                &user_id.to_string(),
                None,
                Some(private_member.id),
            )
            .await
            .expect("single load");
        assert_eq!(single, batch[1].1);
    });
}

#[test]
fn batch_loader_empty_early_return_skips_base() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        // Bogus company + bogus principals: any base load
        // would still succeed here, so pin the contract
        // shape directly — empty in, empty out, no error.
        let result = store
            .load_authorization_inputs_for_projects(
                Uuid::new_v4(),
                "user",
                "not-a-uuid",
                Some("also-not-a-uuid"),
                &[],
            )
            .await
            .expect("empty batch load");
        assert!(result.is_empty());
    });
}

#[test]
fn principal_existence_matrix() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P35C").await;
        let live = make_user(&store, "live-principal@example.test").await;
        store
            .ensure_membership(company_id, "user", &live.to_string(), Some("viewer"))
            .await
            .expect("live membership");

        let inputs = store
            .load_authorization_inputs(company_id, "user", &live.to_string(), None, None)
            .await
            .expect("live load");
        assert_eq!(inputs.principal_user_exists, Some(true));
        assert!(!inputs.is_instance_admin);

        // Absent UUID with an orphan active membership row.
        let ghost = Uuid::new_v4();
        store
            .ensure_membership(company_id, "user", &ghost.to_string(), Some("viewer"))
            .await
            .expect("orphan membership");
        let inputs = store
            .load_authorization_inputs(company_id, "user", &ghost.to_string(), None, None)
            .await
            .expect("ghost load");
        assert_eq!(inputs.principal_user_exists, Some(false));
        assert!(!inputs.is_instance_admin);
        assert_eq!(
            inputs.membership.expect("orphan row loaded").status,
            "active"
        );

        // Unparseable principal id.
        let inputs = store
            .load_authorization_inputs(company_id, "user", "local-board", None, None)
            .await
            .expect("unparseable load");
        assert_eq!(inputs.principal_user_exists, Some(false));

        // Agent principal: existence rides agent_company_id.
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
        let inputs = store
            .load_authorization_inputs(company_id, "agent", &agent.id.to_string(), None, None)
            .await
            .expect("agent load");
        assert_eq!(inputs.principal_user_exists, None);
        assert_eq!(inputs.agent_company_id, Some(company_id.to_string()));
    });
}

#[test]
fn responsible_zeroing_absent_user_and_live_regression() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P35D").await;

        // Absent responsible user with orphan membership + grant.
        let ghost = Uuid::new_v4();
        store
            .ensure_membership(company_id, "user", &ghost.to_string(), Some("admin"))
            .await
            .expect("orphan responsible membership");
        store
            .set_principal_grants(
                company_id,
                "user",
                &ghost.to_string(),
                &[("skills:create".to_owned(), None)],
                None,
            )
            .await
            .expect("orphan grants");
        let inputs = store
            .load_authorization_inputs(
                company_id,
                "user",
                "local-board",
                Some(&ghost.to_string()),
                None,
            )
            .await
            .expect("ghost responsible load");
        let responsible = inputs.responsible.expect("responsible snapshot");
        assert!(!responsible.user_exists);
        assert_eq!(responsible.membership, None);
        assert!(responsible.grants.is_empty());

        // Live responsible user: snapshot loaded (regression).
        let live = make_user(&store, "live-responsible@example.test").await;
        store
            .ensure_membership(company_id, "user", &live.to_string(), Some("admin"))
            .await
            .expect("live responsible membership");
        store
            .set_principal_grants(
                company_id,
                "user",
                &live.to_string(),
                &[("skills:create".to_owned(), None)],
                None,
            )
            .await
            .expect("live grants");
        let inputs = store
            .load_authorization_inputs(
                company_id,
                "user",
                "local-board",
                Some(&live.to_string()),
                None,
            )
            .await
            .expect("live responsible load");
        let responsible = inputs.responsible.expect("live snapshot");
        assert!(responsible.user_exists);
        assert_eq!(
            responsible.membership.expect("live membership").status,
            "active"
        );
        assert_eq!(responsible.grants.len(), 1);
        assert_eq!(responsible.grants[0].permission_key, "skills:create");
    });
}

#[test]
fn bindings_for_access_and_source_widening_reads() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P35E").await;
        let other_company = make_company(&store, "P35F").await;
        let project_a = store
            .create_project(company_id, None, "Bind A", None)
            .await
            .expect("project a");
        let project_b = store
            .create_project(company_id, None, "Bind B", None)
            .await
            .expect("project b");
        let projects_source =
            seed_source(&store, company_id, "projects", Some("owner/repo"), None).await;
        let company_source =
            seed_source(&store, company_id, "company", Some("owner/other"), None).await;
        let removed_source = seed_source(
            &store,
            company_id,
            "projects",
            Some("owner/gone"),
            Some(STAMP),
        )
        .await;

        seed_binding(
            &store,
            company_id,
            project_a.id,
            Some(projects_source),
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        seed_binding(
            &store,
            company_id,
            project_b.id,
            Some(projects_source),
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        // Duplicate binding row for the same pair is kept.
        seed_binding(
            &store,
            company_id,
            project_a.id,
            Some(projects_source),
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        seed_binding(
            &store,
            company_id,
            project_a.id,
            Some(company_source),
            "2026-01-04T00:00:00.000Z",
        )
        .await;
        // NULL-source binding is excluded.
        seed_binding(
            &store,
            company_id,
            project_a.id,
            None,
            "2026-01-05T00:00:00.000Z",
        )
        .await;

        let all = store
            .list_project_skill_bindings_for_access(company_id, None)
            .await
            .expect("all bindings");
        assert_eq!(all.len(), 4);
        assert!(all.iter().all(|row| row.source_id != Uuid::nil()));
        let filtered = store
            .list_project_skill_bindings_for_access(company_id, Some(projects_source))
            .await
            .expect("filtered bindings");
        assert_eq!(filtered.len(), 3);
        assert!(filtered.iter().all(|row| row.source_id == projects_source));
        assert!(
            store
                .list_project_skill_bindings_for_access(other_company, None)
                .await
                .expect("foreign bindings")
                .is_empty()
        );

        // Non-removed widening: both scopes, removed excluded.
        let live = store
            .list_nonremoved_company_skill_sources(company_id)
            .await
            .expect("non-removed list");
        let live_ids: Vec<Uuid> = live.iter().map(|row| row.id).collect();
        assert!(live_ids.contains(&projects_source));
        assert!(live_ids.contains(&company_source));
        assert!(!live_ids.contains(&removed_source));

        // Any-scope by-id read: removed row found, foreign absent.
        let found = store
            .get_company_skill_source_any_scope(company_id, removed_source)
            .await
            .expect("any-scope read")
            .expect("removed row present");
        assert_eq!(found.access_scope, "projects");
        assert!(
            store
                .get_company_skill_source_any_scope(other_company, projects_source)
                .await
                .expect("foreign any-scope read")
                .is_none()
        );
    });
}

#[test]
fn fork_retain_projects_scope_clones_with_snapshot_bindings() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P35G").await;
        let project_a = store
            .create_project(company_id, None, "Retain A", None)
            .await
            .expect("project a");
        let project_b = store
            .create_project(company_id, None, "Retain B", None)
            .await
            .expect("project b");
        let origin = seed_source(&store, company_id, "projects", Some("owner/repo"), None).await;
        seed_binding(
            &store,
            company_id,
            project_a.id,
            Some(origin),
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        seed_binding(
            &store,
            company_id,
            project_b.id,
            Some(origin),
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        // Duplicate origin binding must snapshot once (distinct).
        seed_binding(
            &store,
            company_id,
            project_a.id,
            Some(origin),
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        let skill_id =
            seed_sourced_skill(&store, company_id, "retain/origin", &origin.to_string()).await;
        let before = source_count(&store).await;

        let forked = store
            .fork_skill_db_only(company_id, skill_id, "Forked", "retain-fork")
            .await
            .expect("fork projects-scope skill");
        let clone_id_text = forked["accessSourceId"]
            .as_str()
            .expect("fork access source id")
            .to_owned();
        let clone_id = Uuid::parse_str(&clone_id_text).expect("clone uuid");
        assert_ne!(clone_id, origin);
        assert_eq!(source_count(&store).await, before + 1);

        // Clone row: removed snapshot, disabled, locators copied.
        let clone = store
            .get_company_skill_source_any_scope(company_id, clone_id)
            .await
            .expect("clone read")
            .expect("clone row");
        assert_eq!(clone.access_scope, "projects");
        assert_eq!(clone.full_name.as_deref(), Some("owner/repo"));
        assert_eq!(
            clone.repository_url.as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(clone.tracking_ref.as_deref(), Some("main"));
        assert!(!clone.enabled);
        assert!(!clone.automatic_updates);
        let removed_at: Option<String> =
            sqlx::query_scalar("SELECT removed_at FROM company_skill_sources WHERE id = ?")
                .bind(clone_id_text.as_str())
                .fetch_one(store.pool())
                .await
                .expect("clone removed_at");
        assert!(removed_at.is_some(), "clone is a removed snapshot");

        // Snapshot bindings: distinct origin projects, inactive+ready.
        let snapshots = store
            .list_project_skill_bindings_for_access(company_id, Some(clone_id))
            .await
            .expect("snapshot bindings");
        assert_eq!(snapshots.len(), 2);
        let mut snapped: Vec<Uuid> = snapshots.iter().map(|row| row.project_id).collect();
        snapped.sort();
        let mut expected = vec![project_a.id, project_b.id];
        expected.sort();
        assert_eq!(snapped, expected);
        let snapshot_state: Vec<(i64, String)> = sqlx::query_as(
            "SELECT active, status FROM project_skill_sources \
             WHERE source_id = ? ORDER BY created_at ASC, id ASC",
        )
        .bind(clone_id_text.as_str())
        .fetch_all(store.pool())
        .await
        .expect("snapshot state");
        assert_eq!(
            snapshot_state,
            vec![(0, "ready".to_owned()), (0, "ready".to_owned())]
        );
    });
}

#[test]
fn fork_verbatim_arms_company_missing_and_removed_origins() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P35H").await;
        let company_origin =
            seed_source(&store, company_id, "company", Some("owner/repo"), None).await;
        let removed_origin = seed_source(
            &store,
            company_id,
            "projects",
            Some("owner/gone"),
            Some(STAMP),
        )
        .await;
        let dangling = Uuid::new_v4();

        let cases: [(&str, &str, String); 3] = [
            ("company", "verbatim-company", company_origin.to_string()),
            ("removed", "verbatim-removed", removed_origin.to_string()),
            ("missing", "verbatim-missing", dangling.to_string()),
        ];
        for (label, slug, origin_text) in cases {
            let before = source_count(&store).await;
            let skill_id = seed_sourced_skill(
                &store,
                company_id,
                &format!("verbatim/{label}"),
                &origin_text,
            )
            .await;
            let forked = store
                .fork_skill_db_only(company_id, skill_id, "Forked", slug)
                .await
                .expect("fork verbatim arm");
            assert_eq!(
                forked["accessSourceId"].as_str(),
                Some(origin_text.as_str()),
                "{label} origin binds verbatim"
            );
            assert_eq!(
                source_count(&store).await,
                before,
                "{label} arm mints no clone row"
            );
        }
    });
}

#[test]
fn fork_of_fork_no_second_clone_and_attach_after_fork_grants_nothing() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P35I").await;
        let project_a = store
            .create_project(company_id, None, "Gen A", None)
            .await
            .expect("project a");
        let project_c = store
            .create_project(company_id, None, "Gen C", None)
            .await
            .expect("project c");
        let origin = seed_source(&store, company_id, "projects", Some("owner/repo"), None).await;
        seed_binding(
            &store,
            company_id,
            project_a.id,
            Some(origin),
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let skill_id =
            seed_sourced_skill(&store, company_id, "gen/origin", &origin.to_string()).await;

        let first = store
            .fork_skill_db_only(company_id, skill_id, "First Fork", "gen-first")
            .await
            .expect("first fork");
        let clone_text = first["accessSourceId"]
            .as_str()
            .expect("clone id")
            .to_owned();
        let clone_id = Uuid::parse_str(&clone_text).expect("clone uuid");
        let first_id = Uuid::parse_str(first["id"].as_str().expect("fork id")).expect("fork uuid");
        let after_first = source_count(&store).await;

        // Fork-of-fork: clone is removed => verbatim, no clone-of-clone.
        let second = store
            .fork_skill_db_only(company_id, first_id, "Second Fork", "gen-second")
            .await
            .expect("second fork");
        assert_eq!(second["accessSourceId"].as_str(), Some(clone_text.as_str()));
        assert_eq!(source_count(&store).await, after_first);

        // Attach-after-fork: a new origin binding grants the
        // fork nothing (no new snapshot row for the new project).
        seed_binding(
            &store,
            company_id,
            project_c.id,
            Some(origin),
            "2026-02-01T00:00:00.000Z",
        )
        .await;
        let snapshots = store
            .list_project_skill_bindings_for_access(company_id, Some(clone_id))
            .await
            .expect("clone bindings after attach");
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].project_id, project_a.id);
    });
}
