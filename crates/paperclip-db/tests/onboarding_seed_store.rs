//! W4-34 store tests: onboarding seed two-phase apply
//! (migration 0104, `company_onboarding_seeds`).
//!
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::Store;
use paperclip_domain::{AdapterType, AgentRole, GoalLevel};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn seed_ceo(store: &Store, cid: Uuid, name: &str) -> Uuid {
    store
        .create_agent(
            cid,
            name,
            AgentRole::Ceo,
            &AdapterType::new("process").expect("adapter"),
            &serde_json::json!({}),
            Some("system"),
            false,
        )
        .await
        .expect("agent")
        .id
}

#[test]
fn happy_path_creates_agent_goal_and_seed_row() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Seed Co", "SD34")
            .await
            .expect("company")
            .id;

        let agent_id = store
            .prepare_onboarding_seed_agent(cid, "rev-1", Some("Ada"), Some("Chief of Staff"))
            .await
            .expect("prepare")
            .expect("agent prepared");
        let agent = store.get_agent(agent_id).await.expect("agent row");
        assert_eq!(agent.name, "Ada");
        assert_eq!(agent.role, AgentRole::Ceo);
        assert_eq!(agent.title.as_deref(), Some("Chief of Staff"));
        assert_eq!(agent.adapter_type.as_str(), "claude_local");

        let outcome = store
            .apply_onboarding_seed(
                cid,
                "rev-1",
                Some("Build things\nSecond line"),
                Some("Ada"),
                Some("Chief of Staff"),
                Some("Ship it"),
                None,
                Some(agent_id),
                "board-user",
            )
            .await
            .expect("apply");
        assert!(outcome.changed);
        assert_eq!(outcome.agent_id, Some(agent_id));
        let goal_id = outcome.goal_id.expect("goal created");
        let goal = store.get_goal(goal_id).await.expect("goal row");
        assert_eq!(goal.title, "Build things");
        assert_eq!(goal.description.as_deref(), Some("Second line"));

        let row = store
            .get_company_onboarding_seed(cid)
            .await
            .expect("seed get")
            .expect("seed row");
        assert_eq!(row.revision, "rev-1");
        assert_eq!(row.mission.as_deref(), Some("Build things\nSecond line"));
        assert_eq!(row.agent_name.as_deref(), Some("Ada"));
        assert_eq!(row.first_task_title.as_deref(), Some("Ship it"));
        assert_eq!(row.goal_id, Some(goal_id));
        assert_eq!(row.agent_id, Some(agent_id));
        assert_eq!(row.issue_id, None);
    });
}

#[test]
fn replay_same_revision_is_zero_write_noop() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Replay Co", "RP34")
            .await
            .expect("company")
            .id;

        let agent_id = store
            .prepare_onboarding_seed_agent(cid, "rev-1", Some("Ada"), None)
            .await
            .expect("prepare")
            .expect("agent");
        let first = store
            .apply_onboarding_seed(
                cid,
                "rev-1",
                Some("Mission one"),
                Some("Ada"),
                None,
                None,
                None,
                Some(agent_id),
                "board-user",
            )
            .await
            .expect("apply");
        assert!(first.changed);

        // Same revision, different body: silently ignored.
        let prepared = store
            .prepare_onboarding_seed_agent(cid, "rev-1", Some("Ignored"), None)
            .await
            .expect("prepare replay");
        assert_eq!(prepared, Some(agent_id));
        let replay = store
            .apply_onboarding_seed(
                cid,
                "rev-1",
                Some("Mission ignored"),
                Some("Ignored"),
                None,
                None,
                None,
                prepared,
                "board-user",
            )
            .await
            .expect("replay");
        assert!(!replay.changed);
        assert_eq!(replay.goal_id, first.goal_id);
        assert_eq!(replay.agent_id, Some(agent_id));

        let row = store
            .get_company_onboarding_seed(cid)
            .await
            .expect("seed get")
            .expect("seed row");
        assert_eq!(row.mission.as_deref(), Some("Mission one"));
        assert_eq!(row.agent_name.as_deref(), Some("Ada"));
        let goal = store
            .get_goal(first.goal_id.expect("goal"))
            .await
            .expect("goal");
        assert_eq!(goal.title, "Mission one");
    });
}

#[test]
fn revision_change_reapplies_in_place_and_keeps_ids() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Change Co", "CH34")
            .await
            .expect("company")
            .id;

        let agent_id = store
            .prepare_onboarding_seed_agent(cid, "rev-1", Some("Ada"), Some("Boss"))
            .await
            .expect("prepare")
            .expect("agent");
        let first = store
            .apply_onboarding_seed(
                cid,
                "rev-1",
                Some("Mission one"),
                Some("Ada"),
                Some("Boss"),
                Some("Task one"),
                None,
                Some(agent_id),
                "board-user",
            )
            .await
            .expect("apply");

        // New revision, revision-only body: mission nulls, goal and
        // agent ids carry forward, agent snapshot nulls.
        let outcome = store
            .apply_onboarding_seed(
                cid,
                "rev-2",
                None,
                None,
                None,
                None,
                None,
                Some(agent_id),
                "board-user",
            )
            .await
            .expect("apply rev-2");
        assert!(outcome.changed);
        assert_eq!(outcome.goal_id, first.goal_id);
        assert_eq!(outcome.agent_id, Some(agent_id));

        let row = store
            .get_company_onboarding_seed(cid)
            .await
            .expect("seed get")
            .expect("seed row");
        assert_eq!(row.revision, "rev-2");
        assert_eq!(row.mission, None);
        assert_eq!(row.agent_name, None);
        assert_eq!(row.first_task_title, None);
        assert_eq!(row.goal_id, first.goal_id);

        // The pre-existing goal row is untouched when no mission.
        let goal = store
            .get_goal(first.goal_id.expect("goal"))
            .await
            .expect("goal");
        assert_eq!(goal.title, "Mission one");

        // Mission re-push updates the recorded goal in place.
        let outcome3 = store
            .apply_onboarding_seed(
                cid,
                "rev-3",
                Some("Mission three\nDetails"),
                Some("Ada Two"),
                Some("Chief"),
                None,
                None,
                Some(agent_id),
                "board-user",
            )
            .await
            .expect("apply rev-3");
        assert_eq!(outcome3.goal_id, first.goal_id);
        let goal3 = store
            .get_goal(first.goal_id.expect("goal"))
            .await
            .expect("goal");
        assert_eq!(goal3.title, "Mission three");
        assert_eq!(goal3.description.as_deref(), Some("Details"));
    });
}

#[test]
fn prepare_adopts_existing_ceo_and_skips_builtin_marked() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Adopt Co", "AD34")
            .await
            .expect("company")
            .id;

        // A pre-existing CEO is adopted and renamed in place.
        let ceo = seed_ceo(&store, cid, "Existing").await;
        let prepared = store
            .prepare_onboarding_seed_agent(cid, "rev-1", Some("Renamed"), Some("Lead"))
            .await
            .expect("prepare")
            .expect("adopted");
        assert_eq!(prepared, ceo);
        let agent = store.get_agent(ceo).await.expect("agent");
        assert_eq!(agent.name, "Renamed");
        assert_eq!(agent.title.as_deref(), Some("Lead"));

        // No name: adopt without touching.
        let prepared2 = store
            .prepare_onboarding_seed_agent(cid, "rev-2", None, None)
            .await
            .expect("prepare no-name");
        assert_eq!(prepared2, Some(ceo));
        let agent2 = store.get_agent(ceo).await.expect("agent");
        assert_eq!(agent2.name, "Renamed");

        // Whitespace-only name trims to absent: adopt unchanged.
        let prepared3 = store
            .prepare_onboarding_seed_agent(cid, "rev-3", Some("   "), None)
            .await
            .expect("prepare whitespace");
        assert_eq!(prepared3, Some(ceo));
    });
}

#[test]
fn goal_fallback_updates_default_company_goal() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Goal Co", "GL34")
            .await
            .expect("company")
            .id;
        let existing = store
            .create_goal(cid, "Existing goal", GoalLevel::Company, None, None)
            .await
            .expect("goal");

        let outcome = store
            .apply_onboarding_seed(
                cid,
                "rev-1",
                Some("New mission title"),
                None,
                None,
                None,
                None,
                None,
                "board-user",
            )
            .await
            .expect("apply");
        assert_eq!(outcome.goal_id, Some(existing.id));
        let goal = store.get_goal(existing.id).await.expect("goal");
        assert_eq!(goal.title, "New mission title");
    });
}
