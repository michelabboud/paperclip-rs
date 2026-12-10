//! Phase 18 Z2 route tests (contract 5.2): the import goals
//! wave — `include.goals` legal in preview with `goalPlans`
//! (create/skip/rename + nameOverrides, pinned validation
//! errors), single-tx apply via the store goals op (links,
//! parent pass, owner, warn-and-continue unknown refs, slug
//! resolution imported ∪ existing ∪ renamed), and export
//! `include.goals` deferred loud 422. Oneshot + in-memory
//! SQLite only; fake fixtures; no ports, no network.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_domain::GoalLevel;
use paperclip_server::AppState;
use paperclip_server::config::Config;
use paperclip_server::routes_portability::routes as portability_routes;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

async fn setup() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    (portability_routes().with_state(state), store)
}

fn request(method: Method, uri: &str, body: Value) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    req
}

async fn send(router: &Router, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(request(method, uri, body))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn import_body(
    company_id: Uuid,
    manifest: Value,
    include: Value,
    strategy: &str,
    name_overrides: Value,
) -> Value {
    json!({
        "source": {
            "type": "inline",
            "files": { "manifest.json": manifest.to_string() }
        },
        "target": { "mode": "existing_company", "companyId": company_id.to_string() },
        "include": include,
        "collisionStrategy": strategy,
        "nameOverrides": name_overrides,
    })
}

fn preview_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/imports/preview")
}

fn apply_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/imports/apply")
}

fn export_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/export")
}

fn joined(body: &Value, key: &str) -> String {
    body[key]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn boss_agent() -> Value {
    json!({
        "slug": "boss", "name": "Boss", "role": "engineer", "title": null,
        "capabilities": null, "reportsToSlug": null,
        "adapterType": "claude_local", "adapterConfig": {},
        "runtimeConfig": {}, "permissions": {}, "budgetMonthlyCents": 0
    })
}

async fn join_count(store: &paperclip_db::Store, project_id: Uuid, goal_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM project_goals WHERE project_id = ? AND goal_id = ?")
        .bind(project_id.to_string())
        .bind(goal_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("join count")
}

async fn goal_join_total(store: &paperclip_db::Store, goal_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM project_goals WHERE goal_id = ?")
        .bind(goal_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("goal join total")
}

/// Preview: create/skip/rename plans byte-pinned, derived slug,
/// nameOverrides, and the excluded case (`goalPlans: []`).
#[tokio::test]
async fn preview_goal_plans_create_skip_rename_overrides_and_derived_slug() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let existing = store
        .create_goal(company.id, "Alpha Goal", GoalLevel::Task, None, None)
        .await
        .expect("existing goal");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "goals": [
            { "slug": "alpha-goal", "title": "Alpha Goal" },
            { "slug": "fresh-goal", "title": "Fresh Goal", "level": "team", "status": "active" },
            { "title": "Derived One" }
        ]
    });

    // Rename strategy + nameOverrides.
    let (status, body) = send(
        &router,
        Method::POST,
        &preview_uri(company.id),
        import_body(
            company.id,
            manifest.clone(),
            json!({ "goals": true }),
            "rename",
            json!({ "fresh-goal": "Fresh Renamed" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["include"]["goals"], json!(true), "{body}");
    assert_eq!(body["errors"], json!([]), "{body}");
    let plans = body["plan"]["goalPlans"].as_array().expect("goalPlans");
    assert_eq!(plans.len(), 3, "{body}");
    assert_eq!(
        plans[0],
        json!({
            "slug": "alpha-goal",
            "action": "create",
            "plannedTitle": "Alpha Goal 2",
            "existingGoalId": existing.id.to_string(),
            "reason": "Existing slug matched; rename strategy.",
        }),
        "{plans:?}"
    );
    assert_eq!(
        plans[1],
        json!({
            "slug": "fresh-goal",
            "action": "create",
            "plannedTitle": "Fresh Renamed",
            "existingGoalId": Value::Null,
            "reason": Value::Null,
        }),
        "{plans:?}"
    );
    assert_eq!(plans[2]["slug"], json!("derived-one"), "{plans:?}");
    assert_eq!(plans[2]["plannedTitle"], json!("Derived One"));
    assert_eq!(plans[2]["existingGoalId"], Value::Null);
    // Preview writes nothing.
    assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 1);

    // Skip strategy plans to the existing goal id.
    let (status, body) = send(
        &router,
        Method::POST,
        &preview_uri(company.id),
        import_body(
            company.id,
            manifest.clone(),
            json!({ "goals": true }),
            "skip",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let plans = body["plan"]["goalPlans"].as_array().expect("goalPlans");
    assert_eq!(
        plans[0],
        json!({
            "slug": "alpha-goal",
            "action": "skip",
            "plannedTitle": "Alpha Goal",
            "existingGoalId": existing.id.to_string(),
            "reason": "Existing slug matched; skip strategy.",
        }),
        "{plans:?}"
    );

    // Excluded: goalPlans always present but empty.
    let (status, body) = send(
        &router,
        Method::POST,
        &preview_uri(company.id),
        import_body(company.id, manifest, json!({}), "rename", json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["include"]["goals"], json!(false), "{body}");
    assert_eq!(body["plan"]["goalPlans"], json!([]), "{body}");
}

/// Preview validation: bad level/status and missing title land
/// in `errors[]` with the pinned messages; a non-bool
/// `include.goals` is the existing bool-form error.
#[tokio::test]
async fn preview_goal_validation_errors_and_non_bool_include() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "goals": [
            { "slug": "bad-level", "title": "Bad Level", "level": "bogus" },
            { "slug": "bad-status", "title": "Bad Status", "status": "nope" },
            { "slug": "no-title" },
            { "title": "!!!" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &preview_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "goals": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let errors = joined(&body, "errors");
    assert!(
        errors.contains("Goal \"bad-level\" has unknown level \"bogus\""),
        "{errors}"
    );
    assert!(
        errors.contains("Goal \"bad-status\" has unknown status \"nope\""),
        "{errors}"
    );
    assert_eq!(
        errors.matches("Goal title is required").count(),
        2,
        "{errors}"
    );

    let (status, body) = send(
        &router,
        Method::POST,
        &preview_uri(company.id),
        import_body(
            company.id,
            json!({ "agents": [], "projects": [], "goals": [] }),
            json!({ "goals": "yes" }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        joined(&body, "errors").contains("include.goals must be a boolean"),
        "{body}"
    );
    assert_eq!(body["plan"]["goalPlans"], json!([]), "{body}");
}

/// Apply create: description/level/status land, the out-of-order
/// parent pass and imported owner resolve, the singular
/// `projectSlug` alias links, and `projects.goal_id` is set.
#[tokio::test]
async fn apply_goals_create_links_parent_owner_and_response() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [boss_agent()],
        "projects": [
            { "slug": "alpha", "name": "Alpha", "status": "planned", "workspaces": [] }
        ],
        "goals": [
            {
                "slug": "child-goal", "title": "Child Goal",
                "description": "kid", "level": "team", "status": "active",
                "parentSlug": "parent-goal", "ownerAgentSlug": "boss",
                "projectSlug": "alpha"
            },
            {
                "slug": "parent-goal", "title": "Parent Goal",
                "level": "company", "status": "planned"
            }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "projects": true, "goals": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let goals_out = body["goals"].as_array().expect("goals out");
    assert_eq!(goals_out.len(), 2, "{body}");
    assert_eq!(goals_out[0]["title"], json!("Child Goal"));
    assert_eq!(goals_out[0]["action"], json!("created"));
    assert_eq!(goals_out[1]["title"], json!("Parent Goal"));
    assert_eq!(goals_out[1]["action"], json!("created"));
    assert!(
        !joined(&body, "warnings").contains("Goal \"child-goal\""),
        "{body}"
    );

    let goals = store.list_goals(company.id).await.expect("goals");
    assert_eq!(goals.len(), 2, "{goals:?}");
    let child = goals
        .iter()
        .find(|g| g.title == "Child Goal")
        .expect("child");
    let parent = goals
        .iter()
        .find(|g| g.title == "Parent Goal")
        .expect("parent");
    assert_eq!(child.description.as_deref(), Some("kid"));
    assert_eq!(child.level.as_str(), "team");
    assert_eq!(child.status.as_str(), "active");
    assert_eq!(child.parent_id, Some(parent.id));
    let boss = store
        .list_agents(company.id)
        .await
        .expect("agents")
        .into_iter()
        .find(|a| a.name == "Boss")
        .expect("boss");
    assert_eq!(child.owner_agent_id, Some(boss.id));

    let alpha = store
        .list_projects(company.id)
        .await
        .expect("projects")
        .into_iter()
        .find(|p| p.name == "Alpha")
        .expect("alpha");
    assert_eq!(alpha.goal_id, Some(child.id));
    assert_eq!(join_count(&store, alpha.id, child.id).await, 1);
    assert_eq!(join_count(&store, alpha.id, parent.id).await, 0);
}

/// Rename trap: a goal referencing a renamed project's manifest
/// slug links the NEW project id, never the matched existing one.
#[tokio::test]
async fn apply_goals_rename_trap_links_new_project() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let existing = store
        .create_project(company.id, None, "Alpha", None)
        .await
        .expect("existing project");
    let manifest = json!({
        "agents": [],
        "projects": [
            { "slug": "alpha", "name": "Alpha", "status": "planned", "workspaces": [] }
        ],
        "goals": [
            { "slug": "trap-goal", "title": "Trap Goal", "projectSlugs": ["alpha"] }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "projects": true, "goals": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["goals"][0]["action"], json!("created"), "{body}");
    let goal_id: Uuid =
        Uuid::parse_str(body["goals"][0]["id"].as_str().expect("goal id")).expect("uuid");

    let projects = store.list_projects(company.id).await.expect("projects");
    assert_eq!(projects.len(), 2, "{projects:?}");
    let renamed = projects
        .iter()
        .find(|p| p.name == "Alpha 2")
        .expect("renamed project");
    assert_eq!(join_count(&store, renamed.id, goal_id).await, 1);
    assert_eq!(join_count(&store, existing.id, goal_id).await, 0);
    assert_eq!(renamed.goal_id, Some(goal_id));
    let untouched = store.get_project(existing.id).await.expect("existing");
    assert_eq!(untouched.goal_id, None);
}

/// Skip-link: an existing goal links existing projects (slug
/// resolution via the existing fallback), `goal_id` is set only
/// where NULL, and a reapply is idempotent.
#[tokio::test]
async fn apply_goals_skip_links_existing_set_if_null_and_reapply() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let goal = store
        .create_goal(company.id, "Existing Goal", GoalLevel::Task, None, None)
        .await
        .expect("existing goal");
    let other = store
        .create_goal(company.id, "Other Goal", GoalLevel::Task, None, None)
        .await
        .expect("other goal");
    let p_one = store
        .create_project(company.id, None, "P One", None)
        .await
        .expect("project one");
    let p_two = store
        .create_project(company.id, Some(other.id), "P Two", None)
        .await
        .expect("project two");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "goals": [
            {
                "slug": "existing-goal", "title": "Existing Goal",
                "projectSlugs": ["p-one", "p-two"]
            }
        ]
    });
    for _ in 0..2 {
        let (status, body) = send(
            &router,
            Method::POST,
            &apply_uri(company.id),
            import_body(
                company.id,
                manifest.clone(),
                json!({ "goals": true }),
                "skip",
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["goals"][0]["action"], json!("skipped"), "{body}");
        assert_eq!(body["goals"][0]["id"], json!(goal.id.to_string()), "{body}");
        assert!(
            !joined(&body, "warnings").contains("references project"),
            "{body}"
        );
    }
    assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 2);
    assert_eq!(goal_join_total(&store, goal.id).await, 2);
    assert_eq!(
        store.get_project(p_one.id).await.expect("p one").goal_id,
        Some(goal.id)
    );
    assert_eq!(
        store.get_project(p_two.id).await.expect("p two").goal_id,
        Some(other.id),
        "an already-set goal_id is untouched"
    );
}

/// Unknown refs warn-and-continue with the pinned messages
/// (owner, project, parent, self-parent); the goals are still
/// created unset.
#[tokio::test]
async fn apply_goals_unknown_refs_warn_and_self_parent() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [],
        "goals": [
            {
                "slug": "lonely", "title": "Lonely",
                "ownerAgentSlug": "ghost-agent",
                "parentSlug": "ghost-parent",
                "projectSlugs": ["ghost-project"]
            },
            {
                "slug": "selfish", "title": "Selfish",
                "parentSlug": "selfish"
            }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "goals": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let warnings = joined(&body, "warnings");
    for expected in [
        "Goal \"lonely\" owner agent \"ghost-agent\" was not found among imported or existing agents; owner left unset.",
        "Goal \"lonely\" references project \"ghost-project\", which was not imported or does not exist; goal was created without that project link.",
        "Goal \"lonely\" parent goal \"ghost-parent\" was not found among imported or existing goals; parent left unset.",
        "Goal \"selfish\" cannot be its own parent; parent left unset.",
    ] {
        assert!(warnings.contains(expected), "{expected} in {warnings}");
    }
    let goals = store.list_goals(company.id).await.expect("goals");
    assert_eq!(goals.len(), 2, "{goals:?}");
    for goal in &goals {
        assert_eq!(goal.parent_id, None, "{goal:?}");
        assert_eq!(goal.owner_agent_id, None, "{goal:?}");
    }
}

/// A bad goal level aborts the whole apply 422 with zero writes
/// (agents and projects included — single tx).
#[tokio::test]
async fn apply_goals_bad_level_aborts_zero_writes() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [boss_agent()],
        "projects": [
            { "slug": "alpha", "name": "Alpha", "status": "planned", "workspaces": [] }
        ],
        "goals": [
            { "slug": "bad-goal", "title": "Bad Goal", "level": "bogus" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "projects": true, "goals": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        joined(&body, "errors").contains("Goal \"bad-goal\" has unknown level \"bogus\""),
        "{body}"
    );
    assert_eq!(
        store.list_agents(company.id).await.expect("agents").len(),
        0
    );
    assert_eq!(
        store
            .list_projects(company.id)
            .await
            .expect("projects")
            .len(),
        0
    );
    assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 0);
}

/// M:N: two project refs (with duplicates folded, singular
/// alias included) land two join rows; the legacy `goal_id`
/// lands on the first linked project only.
#[tokio::test]
async fn apply_goals_many_to_many_dedupes_and_first_link_wins() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [],
        "projects": [
            { "slug": "p-one", "name": "P One", "status": "planned", "workspaces": [] },
            { "slug": "p-two", "name": "P Two", "status": "planned", "workspaces": [] }
        ],
        "goals": [
            {
                "slug": "multi", "title": "Multi",
                "projectSlugs": ["p-one", "p-two", "p-one"],
                "projectSlug": "p-two"
            }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "projects": true, "goals": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let goal_id: Uuid =
        Uuid::parse_str(body["goals"][0]["id"].as_str().expect("goal id")).expect("uuid");
    assert_eq!(goal_join_total(&store, goal_id).await, 2);
    let projects = store.list_projects(company.id).await.expect("projects");
    let p_one = projects.iter().find(|p| p.name == "P One").expect("p one");
    let p_two = projects.iter().find(|p| p.name == "P Two").expect("p two");
    assert_eq!(join_count(&store, p_one.id, goal_id).await, 1);
    assert_eq!(join_count(&store, p_two.id, goal_id).await, 1);
    assert_eq!(
        p_one.goal_id,
        Some(goal_id),
        "first link wins the legacy FK"
    );
    assert_eq!(p_two.goal_id, None);
}

/// Export goals stays deferred loud: `include.goals=true` and a
/// top-level goals selection both answer 422 with the pinned
/// message; `false` passes and the manifest gains no goals key.
#[tokio::test]
async fn export_goals_true_is_deferred_loud_false_passes() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let deferred = "include.goals export is deferred in the bounded portability slice";

    let (status, body) = send(
        &router,
        Method::POST,
        &export_uri(company.id),
        json!({ "include": { "goals": true } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        serde_json::to_string(&body)
            .expect("serialize")
            .contains(deferred),
        "{body}"
    );

    let (status, body) = send(
        &router,
        Method::POST,
        &export_uri(company.id),
        json!({ "goals": ["some-goal"] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        serde_json::to_string(&body)
            .expect("serialize")
            .contains(deferred),
        "{body}"
    );

    let (status, body) = send(
        &router,
        Method::POST,
        &export_uri(company.id),
        json!({ "include": { "goals": false } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["manifest"].get("goals").is_none(), "{body}");
    assert!(
        body["manifest"]["includes"].get("goals").is_none(),
        "{body}"
    );
    assert_eq!(body["manifest"]["projects"], json!([]), "{body}");
}

/// Old bundle (no `goals` key) with `include.goals=true` is a
/// byte-identical no-op wave: empty plans, empty apply goals.
#[tokio::test]
async fn old_bundle_without_goals_key_is_noop() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({ "agents": [boss_agent()] });

    let (status, body) = send(
        &router,
        Method::POST,
        &preview_uri(company.id),
        import_body(
            company.id,
            manifest.clone(),
            json!({ "goals": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["plan"]["goalPlans"], json!([]), "{body}");
    assert_eq!(body["errors"], json!([]), "{body}");

    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "goals": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["goals"], json!([]), "{body}");
    assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 0);
    assert_eq!(
        store.list_agents(company.id).await.expect("agents").len(),
        1
    );
}

/// Parent cycle (Phase 18 review MEDIUM): a cyclic goals
/// manifest answers loud 422 validation with zero writes.
/// Without the route guard the apply would reach the store
/// (500) or, without either guard, persist cyclic parents.
#[tokio::test]
async fn apply_goals_parent_cycle_422_zero_writes() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let manifest = json!({
        "agents": [boss_agent()],
        "projects": [],
        "goals": [
            { "slug": "goal-a", "title": "Goal A", "parentSlug": "goal-b" },
            { "slug": "goal-b", "title": "Goal B", "parentSlug": "goal-a" }
        ]
    });
    let (status, body) = send(
        &router,
        Method::POST,
        &apply_uri(company.id),
        import_body(
            company.id,
            manifest,
            json!({ "goals": true }),
            "rename",
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let errors = joined(&body, "errors");
    assert!(
        errors.contains("parent chain contains a cycle"),
        "{errors} in {body}"
    );
    assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 0);
    assert_eq!(
        store.list_agents(company.id).await.expect("agents").len(),
        0
    );
}
