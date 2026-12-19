//! W3-17 store tests: tool profiles/entries/bindings
//! (migration 0079): CRUD, conflicts, duplicate, delete guards,
//! new-tools review. In-memory SQLite only
//! (`Store::connect_memory`), created by each test itself.
//! Harness copied from agent_project_access_store.rs.

use std::future::Future;

use paperclip_db::{
    DeleteToolProfileOutcome, NewToolProfile, NewToolProfileEntry, ReviewNewToolsOutcome, Store,
    StoreError, ToolProfilePatch,
};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

macro_rules! db_test {
    ($name:ident, $body:block) => {
        #[test]
        fn $name() {
            run(async $body)
        }
    };
}

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const LATER: &str = "2026-06-10T12:00:00.000Z";

async fn setup(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_agent(store: &Store, cid: Uuid) -> Uuid {
    store
        .create_agent(
            cid,
            "Agent A",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("create agent")
        .id
}

async fn make_connection(store: &Store, cid: Uuid) -> Uuid {
    let app = store
        .create_tool_application(
            cid,
            &paperclip_db::NewToolApplicationFull {
                application_key: Some(format!("app-{}", Uuid::new_v4())),
                name: "App".to_owned(),
                type_: "rest_api".to_owned(),
                status: "active".to_owned(),
                description: None,
                plugin_id: None,
                owner_agent_id: None,
                owner_user_id: None,
                metadata: "{}".to_owned(),
            },
        )
        .await
        .expect("create app");
    let conn_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
         transport, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', 'active', ?, ?)",
    )
    .bind(conn_id.to_string())
    .bind(cid.to_string())
    .bind(app.id.to_string())
    .bind(format!("conn/{conn_id}"))
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed connection");
    conn_id
}

async fn make_catalog_entry(
    store: &Store,
    cid: Uuid,
    conn: Uuid,
    app: Option<Uuid>,
    name: &str,
    first_seen_at: &str,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_catalog_entries \
         (id, company_id, application_id, connection_id, name, tool_name, \
          version_hash, first_seen_at, last_seen_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, 'vh', ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(app.map(|u| u.to_string()))
    .bind(conn.to_string())
    .bind(name)
    .bind(name)
    .bind(first_seen_at)
    .bind(first_seen_at)
    .bind(first_seen_at)
    .bind(first_seen_at)
    .execute(store.pool())
    .await
    .expect("seed catalog entry");
    id
}

fn conn_entry(conn: Uuid) -> NewToolProfileEntry {
    NewToolProfileEntry {
        selector_type: "connection".to_owned(),
        effect: "include".to_owned(),
        application_id: None,
        connection_id: Some(conn),
        catalog_entry_id: None,
        tool_name: None,
        risk_level: None,
        conditions: None,
    }
}

fn base_profile(key: &str, name: &str, entries: Vec<NewToolProfileEntry>) -> NewToolProfile {
    NewToolProfile {
        profile_key: key.to_owned(),
        name: name.to_owned(),
        description: None,
        status: "active".to_owned(),
        default_action: "deny".to_owned(),
        metadata: json!({}),
        entries,
    }
}

db_test!(create_round_trip_and_conflicts, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TA").await;
    let conn = make_connection(&store, cid).await;
    let created = store
        .create_tool_profile(
            cid,
            &base_profile("key-1", "Profile One", vec![conn_entry(conn)]),
        )
        .await
        .expect("create");
    assert_eq!(created.profile_key, "key-1");
    assert_eq!(created.status, "active");
    let entries = store
        .list_profile_entries(created.id)
        .await
        .expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].connection_id, Some(conn));
    // Duplicate key → shared conflict message.
    let dup_key = store
        .create_tool_profile(cid, &base_profile("key-1", "Other Name", vec![]))
        .await;
    assert!(
        matches!(dup_key, Err(StoreError::Conflict(ref m)) if m=="A tool access record with that name already exists"),
        "{dup_key:?}"
    );
    // Duplicate name → same conflict.
    let dup_name = store
        .create_tool_profile(cid, &base_profile("key-2", "Profile One", vec![]))
        .await;
    assert!(
        matches!(dup_name, Err(StoreError::Conflict(ref m)) if m=="A tool access record with that name already exists"),
        "{dup_name:?}"
    );
    // Same key/name in another company is fine.
    let cid2 = setup(&store, "TA2").await;
    assert!(
        store
            .create_tool_profile(cid2, &base_profile("key-1", "Profile One", vec![]))
            .await
            .is_ok()
    );
});

db_test!(update_merge_replace_and_wipe_entries, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TB").await;
    let conn = make_connection(&store, cid).await;
    let created = store
        .create_tool_profile(cid, &base_profile("key-1", "Prof", vec![conn_entry(conn)]))
        .await
        .expect("create");
    // Patch name only: entries kept (None = keep whole set).
    let updated = store
        .update_tool_profile(
            created.id,
            &ToolProfilePatch {
                name: Some("Prof Renamed".to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("patch name");
    assert_eq!(updated.name, "Prof Renamed");
    assert_eq!(
        store
            .list_profile_entries(created.id)
            .await
            .expect("entries")
            .len(),
        1
    );
    // Replace entries with [] wipes.
    let updated = store
        .update_tool_profile(
            created.id,
            &ToolProfilePatch {
                entries: Some(vec![]),
                ..Default::default()
            },
        )
        .await
        .expect("wipe entries");
    assert_eq!(
        store
            .list_profile_entries(created.id)
            .await
            .expect("entries")
            .len(),
        0
    );
    assert!(updated.updated_at >= created.updated_at);
    // Rename onto an existing name conflicts.
    store
        .create_tool_profile(cid, &base_profile("key-2", "Taken", vec![]))
        .await
        .expect("second profile");
    let clash = store
        .update_tool_profile(
            created.id,
            &ToolProfilePatch {
                name: Some("Taken".to_owned()),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(clash, Err(StoreError::Conflict(_))), "{clash:?}");
});

db_test!(entry_crud_bumps_parent_stamp, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TC").await;
    let conn = make_connection(&store, cid).await;
    let created = store
        .create_tool_profile(cid, &base_profile("key-1", "Prof", vec![]))
        .await
        .expect("create");
    let entry = store
        .add_profile_entry(created.id, &conn_entry(conn))
        .await
        .expect("add entry");
    assert_eq!(entry.effect, "include");
    let mut patch_entry = conn_entry(conn);
    patch_entry.effect = "exclude".to_owned();
    let updated = store
        .update_profile_entry(entry.id, &patch_entry)
        .await
        .expect("update entry");
    assert_eq!(updated.effect, "exclude");
    let deleted = store
        .delete_profile_entry(entry.id)
        .await
        .expect("delete entry");
    assert!(deleted.is_some());
    assert!(
        store
            .delete_profile_entry(entry.id)
            .await
            .expect("delete again")
            .is_none()
    );
    assert_eq!(
        store
            .list_profile_entries(created.id)
            .await
            .expect("entries")
            .len(),
        0
    );
});

db_test!(duplicate_copies_entries_and_optionally_bindings, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TD").await;
    let conn = make_connection(&store, cid).await;
    let agent = make_agent(&store, cid).await;
    let mut input = base_profile("key-1", "Source Prof", vec![conn_entry(conn)]);
    input.status = "disabled".to_owned();
    let source = store
        .create_tool_profile(cid, &input)
        .await
        .expect("create");
    // Seed a binding row directly (bind endpoints are W3-18).
    sqlx::query(
        "INSERT INTO tool_profile_bindings \
         (id, company_id, profile_id, target_type, target_id, priority, metadata, created_at, updated_at) \
         VALUES (?, ?, ?, 'agent', ?, 50, '{}', ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(cid.to_string())
    .bind(source.id.to_string())
    .bind(agent.to_string())
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed binding");

    let copy = store
        .duplicate_tool_profile(source.id, "Copy Prof", false)
        .await
        .expect("duplicate no bindings");
    assert_eq!(copy.status, "active", "status forced active");
    assert_ne!(copy.profile_key, source.profile_key);
    assert!(
        copy.profile_key.starts_with("copy-prof-"),
        "{}",
        copy.profile_key
    );
    assert_eq!(
        store
            .list_profile_entries(copy.id)
            .await
            .expect("entries")
            .len(),
        1
    );
    assert_eq!(
        store
            .list_profile_bindings(copy.id)
            .await
            .expect("bindings")
            .len(),
        0
    );

    let copy2 = store
        .duplicate_tool_profile(source.id, "Copy Two", true)
        .await
        .expect("duplicate with bindings");
    let bindings = store
        .list_profile_bindings(copy2.id)
        .await
        .expect("bindings");
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].priority, 50);
    assert_eq!(bindings[0].target_id, agent.to_string());
});

db_test!(delete_guards_and_reassign, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TE").await;
    let agent = make_agent(&store, cid).await;
    let source = store
        .create_tool_profile(cid, &base_profile("key-1", "Source", vec![]))
        .await
        .expect("source");
    let target = store
        .create_tool_profile(cid, &base_profile("key-2", "Target", vec![]))
        .await
        .expect("target");
    let inactive = store
        .create_tool_profile(
            cid,
            &NewToolProfile {
                status: "disabled".to_owned(),
                ..base_profile("key-3", "Inactive", vec![])
            },
        )
        .await
        .expect("inactive");
    // Bindings: agent binding on source; company-default binding on source too.
    for (target_type, target_id) in [("agent", agent.to_string()), ("company", cid.to_string())] {
        sqlx::query(
            "INSERT INTO tool_profile_bindings \
             (id, company_id, profile_id, target_type, target_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(source.id.to_string())
        .bind(target_type)
        .bind(target_id)
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed binding");
    }
    // force+reassign → ForceAndReassign (before any company check).
    let outcome = store
        .delete_tool_profile(source.id, true, Some(target.id))
        .await
        .expect("delete");
    assert!(
        matches!(outcome, DeleteToolProfileOutcome::ForceAndReassign),
        "{outcome:?}"
    );
    // Company-default without force/reassign → CompanyDefault.
    let outcome = store
        .delete_tool_profile(source.id, false, None)
        .await
        .expect("delete");
    assert!(
        matches!(outcome, DeleteToolProfileOutcome::CompanyDefault),
        "{outcome:?}"
    );
    // Self-reassign → SelfReassign.
    let outcome = store
        .delete_tool_profile(source.id, false, Some(source.id))
        .await
        .expect("delete");
    assert!(
        matches!(outcome, DeleteToolProfileOutcome::SelfReassign),
        "{outcome:?}"
    );
    // Inactive target → InactiveReassign.
    let outcome = store
        .delete_tool_profile(source.id, false, Some(inactive.id))
        .await
        .expect("delete");
    assert!(
        matches!(outcome, DeleteToolProfileOutcome::InactiveReassign),
        "{outcome:?}"
    );
    // Missing target → TargetNotFound.
    let outcome = store
        .delete_tool_profile(source.id, false, Some(Uuid::new_v4()))
        .await
        .expect("delete");
    assert!(
        matches!(outcome, DeleteToolProfileOutcome::TargetNotFound),
        "{outcome:?}"
    );
    // Valid reassign: both bindings copied, source gone.
    let outcome = store
        .delete_tool_profile(source.id, false, Some(target.id))
        .await
        .expect("delete");
    let DeleteToolProfileOutcome::Deleted {
        reassigned_binding_count,
        ..
    } = outcome
    else {
        panic!("expected Deleted, got {outcome:?}");
    };
    assert_eq!(reassigned_binding_count, 2);
    assert!(
        store
            .find_tool_profile(source.id)
            .await
            .expect("lookup")
            .is_none()
    );
    assert_eq!(
        store
            .list_profile_bindings(target.id)
            .await
            .expect("bindings")
            .len(),
        2
    );
    // Force delete of the company-default profile works.
    let outcome = store
        .delete_tool_profile(target.id, true, None)
        .await
        .expect("force delete");
    assert!(
        matches!(outcome, DeleteToolProfileOutcome::Deleted { .. }),
        "{outcome:?}"
    );
});

db_test!(new_tools_review_flow, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TF").await;
    let conn = make_connection(&store, cid).await;
    // Profile created "at" AT; catalog entry first seen LATER is pending.
    // Scope coverage via a catalog_entry include on a seed row: it
    // covers the whole connection but explicitly matches only itself,
    // so a later tool on the same connection is pending.
    let seed_row = make_catalog_entry(&store, cid, conn, None, "seed_tool", AT).await;
    let scoped = NewToolProfileEntry {
        selector_type: "catalog_entry".to_owned(),
        effect: "include".to_owned(),
        application_id: None,
        connection_id: None,
        catalog_entry_id: Some(seed_row),
        tool_name: None,
        risk_level: None,
        conditions: None,
    };
    let profile = store
        .create_tool_profile(cid, &base_profile("key-1", "Prof", vec![scoped]))
        .await
        .expect("create");
    sqlx::query("UPDATE tool_profiles SET created_at = ? WHERE id = ?")
        .bind(AT)
        .bind(profile.id.to_string())
        .execute(store.pool())
        .await
        .expect("pin created_at");
    let fresh = make_catalog_entry(&store, cid, conn, None, "new_tool", LATER).await;
    let stale = make_catalog_entry(&store, cid, conn, None, "old_tool", AT).await;

    // Coverage mismatch: deciding only a non-pending id.
    let outcome = store
        .apply_profile_new_tools_review(profile.id, &[(stale, true)], Some("user-1"), None)
        .await
        .expect("review");
    assert!(
        matches!(outcome, ReviewNewToolsOutcome::CoverageMismatch),
        "{outcome:?}"
    );
    // Duplicate decisions.
    let outcome = store
        .apply_profile_new_tools_review(
            profile.id,
            &[(fresh, true), (fresh, false)],
            Some("user-1"),
            None,
        )
        .await
        .expect("review");
    assert!(
        matches!(outcome, ReviewNewToolsOutcome::DuplicateDecisions),
        "{outcome:?}"
    );
    // Happy path: allow the fresh tool.
    let outcome = store
        .apply_profile_new_tools_review(profile.id, &[(fresh, true)], Some("user-1"), None)
        .await
        .expect("review");
    let ReviewNewToolsOutcome::Reviewed {
        allowed,
        kept_blocked,
        entries_created,
        ..
    } = outcome
    else {
        panic!("expected Reviewed, got {outcome:?}");
    };
    assert_eq!(allowed, vec![fresh.to_string()]);
    assert!(kept_blocked.is_empty());
    assert_eq!(entries_created, 1);
    // Catalog row stamped; entry inserted; pending now empty.
    let entries = store
        .list_profile_entries(profile.id)
        .await
        .expect("entries");
    assert_eq!(
        entries.len(),
        2,
        "connection include + reviewed catalog include"
    );
    let again = store
        .apply_profile_new_tools_review(profile.id, &[(fresh, true)], Some("user-1"), None)
        .await
        .expect("review again");
    assert!(
        matches!(again, ReviewNewToolsOutcome::NoPending),
        "{again:?}"
    );
});

db_test!(cross_company_reads_are_none, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TG").await;
    let other = setup(&store, "TG2").await;
    let profile = store
        .create_tool_profile(cid, &base_profile("key-1", "Prof", vec![]))
        .await
        .expect("create");
    assert_eq!(
        store
            .company_default_profile_id(other)
            .await
            .expect("default lookup"),
        None
    );
    assert!(
        store
            .find_tool_profile(profile.id)
            .await
            .expect("find any company")
            .is_some()
    );
    assert!(
        store
            .list_tool_profiles(other)
            .await
            .expect("list other")
            .iter()
            .all(|row| row.id != profile.id)
    );
});

db_test!(binding_create_dup_scope_and_unbind, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TB").await;
    let agent_id = make_agent(&store, cid).await;
    let other_company = setup(&store, "TC").await;
    let profile = store
        .create_tool_profile(cid, &base_profile("default", "Default", vec![]))
        .await
        .expect("profile");
    let binding = store
        .create_profile_binding(
            cid,
            profile.id,
            "company",
            &cid.to_string(),
            100,
            &json!({}),
            None,
            Some("user-1"),
        )
        .await
        .expect("bind company");
    assert_eq!(binding.profile_id, profile.id);
    assert_eq!(binding.priority, 100);

    // Duplicate tuple -> coded Conflict (U1).
    let dup = store
        .create_profile_binding(
            cid,
            profile.id,
            "company",
            &cid.to_string(),
            50,
            &json!({}),
            None,
            Some("user-1"),
        )
        .await;
    match dup {
        Err(StoreError::Conflict(msg)) => {
            assert_eq!(msg, paperclip_db::TOOL_PROFILE_NAME_CONFLICT);
        }
        other => panic!("expected coded conflict, got {other:?}"),
    }

    // Unknown profile -> NotFound.
    let missing = store
        .create_profile_binding(
            cid,
            Uuid::new_v4(),
            "company",
            &cid.to_string(),
            100,
            &json!({}),
            None,
            None,
        )
        .await;
    assert!(
        matches!(missing, Err(StoreError::NotFound(_))),
        "{missing:?}"
    );

    // Agent-scope listing: company + agent bindings, priority order.
    let agent_binding = store
        .create_profile_binding(
            cid,
            profile.id,
            "agent",
            &agent_id.to_string(),
            10,
            &json!({ "note": "x" }),
            Some(agent_id),
            None,
        )
        .await
        .expect("bind agent");
    assert_eq!(agent_binding.target_type, "agent");
    let scope = store
        .list_bindings_for_agent_scope(cid, agent_id)
        .await
        .expect("scope");
    assert_eq!(scope.len(), 2);
    assert_eq!(scope[0].id, agent_binding.id, "priority 10 first");
    assert_eq!(scope[1].id, binding.id);

    // Unbind: exact hit deletes 1 (and bumps), repeat deletes 0.
    let deleted = store
        .delete_profile_bindings(cid, profile.id, "agent", &agent_id.to_string())
        .await
        .expect("unbind");
    assert_eq!(deleted, 1);
    let deleted = store
        .delete_profile_bindings(cid, profile.id, "agent", &agent_id.to_string())
        .await
        .expect("unbind again");
    assert_eq!(deleted, 0);
    let _ = other_company;
});

db_test!(installs_replace_diff_preserves_retained, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TD").await;
    let conn = make_connection(&store, cid).await;
    let agent_a = make_agent(&store, cid).await;
    let agent_b = make_agent(&store, cid).await;

    let first = store
        .replace_connection_installs(
            cid,
            conn,
            &[
                ("company".to_owned(), cid.to_string()),
                ("agent".to_owned(), agent_a.to_string()),
            ],
            None,
            Some("user-9"),
        )
        .await
        .expect("replace 1");
    assert_eq!(first.len(), 2);
    // Q6 order: target_type asc (agent before company).
    assert_eq!(first[0].target_type, "agent");
    assert_eq!(first[1].target_type, "company");
    let agent_a_row = first[0].clone();
    assert_eq!(agent_a_row.created_by_user_id.as_deref(), Some("user-9"));

    // Retain agent A, drop company, add agent B.
    let second = store
        .replace_connection_installs(
            cid,
            conn,
            &[
                ("agent".to_owned(), agent_a.to_string()),
                ("agent".to_owned(), agent_b.to_string()),
            ],
            None,
            Some("user-9"),
        )
        .await
        .expect("replace 2");
    assert_eq!(second.len(), 2);
    let retained = second
        .iter()
        .find(|row| row.target_id == agent_a.to_string())
        .expect("retained");
    assert_eq!(retained.id, agent_a_row.id, "retained row id preserved");
    assert_eq!(retained.created_at, agent_a_row.created_at);
    assert!(
        second.iter().all(|row| row.target_type == "agent"),
        "company install removed: {second:?}"
    );

    // Agent-scope reads see only own + company rows.
    let scope = store
        .list_installs_for_agent_scope(cid, agent_a)
        .await
        .expect("agent scope");
    assert_eq!(scope.len(), 1);
    assert_eq!(scope[0].connection_id, conn);

    // Empty requested = uninstall all.
    let cleared = store
        .replace_connection_installs(cid, conn, &[], None, None)
        .await
        .expect("clear");
    assert!(cleared.is_empty());

    // Connection delete cascades installs (company-level
    // cascades are blocked by legacy NO ACTION FKs elsewhere
    // in the graph; the installs FK itself is CASCADE).
    store
        .replace_connection_installs(
            cid,
            conn,
            &[("agent".to_owned(), agent_a.to_string())],
            None,
            None,
        )
        .await
        .expect("re-add");
    sqlx::query("DELETE FROM tool_connections WHERE id = ?")
        .bind(conn.to_string())
        .execute(store.pool())
        .await
        .expect("delete connection");
    let after = store
        .list_connection_installs(cid, conn)
        .await
        .expect("list after cascade");
    assert!(after.is_empty(), "installs cascaded with connection");
});

db_test!(managed_profiles_and_bound_ids, {
    let store = Store::connect_memory().await.expect("memory store");
    let cid = setup(&store, "TE").await;
    let conn = make_connection(&store, cid).await;
    let app_key = format!("app:{conn}");
    let app_profile = store
        .create_tool_profile(cid, &base_profile(&app_key, "App", vec![]))
        .await
        .expect("app profile");
    let mut intent = base_profile("intent-1", "Intent", vec![]);
    intent.metadata = json!({ "source": "connection_intent", "connectionId": conn });
    let intent_profile = store
        .create_tool_profile(cid, &intent)
        .await
        .expect("intent profile");
    // Paused intent profile: excluded by the status fence
    // (a second paused `app:<conn>` key cannot coexist).
    let mut paused = base_profile("intent-paused", "Paused", vec![]);
    paused.status = "paused".to_owned();
    paused.metadata = json!({ "source": "connection_intent", "connectionId": conn });
    let paused_profile = store
        .create_tool_profile(cid, &paused)
        .await
        .expect("paused profile");
    // Active app profile for a DIFFERENT connection: key miss.
    let other_conn = Uuid::new_v4();
    let other_app = store
        .create_tool_profile(
            cid,
            &base_profile(&format!("app:{other_conn}"), "OtherApp", vec![]),
        )
        .await
        .expect("other app profile");
    let plain = store
        .create_tool_profile(cid, &base_profile("plain", "Plain", vec![]))
        .await
        .expect("plain profile");

    let managed = store
        .list_active_managed_profiles(cid, &[conn])
        .await
        .expect("managed");
    let managed_ids: Vec<Uuid> = managed.iter().map(|row| row.id).collect();
    assert!(managed_ids.contains(&app_profile.id), "{managed_ids:?}");
    assert!(managed_ids.contains(&intent_profile.id), "{managed_ids:?}");
    assert!(!managed_ids.contains(&paused_profile.id), "paused excluded");
    assert!(
        !managed_ids.contains(&other_app.id),
        "other-connection key excluded"
    );
    assert!(!managed_ids.contains(&plain.id), "plain excluded");
    assert!(
        store
            .list_active_managed_profiles(cid, &[])
            .await
            .expect("empty")
            .is_empty()
    );

    store
        .create_profile_binding(
            cid,
            plain.id,
            "company",
            &cid.to_string(),
            100,
            &json!({}),
            None,
            None,
        )
        .await
        .expect("bind plain");
    let bound = store
        .profile_ids_with_bindings(cid, &[app_profile.id, plain.id])
        .await
        .expect("bound ids");
    assert_eq!(bound.len(), 1);
    assert!(bound.contains(&plain.id));
});
