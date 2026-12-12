//! Skill-source worker ticker (Phase 33 contract E33-1,
//! E33-2, E33-3, E33-6): periodically processes pending
//! project skill-source bindings for every active company
//! via the store worker op, under a per-sweep global budget
//! of 10 linked bindings in company order.
//!
//! Recorded divergences (contract E33-1..E33-3, E33-6):
//! - No delivery-work coordinator / wake-on-adopt /
//!   deadline scheduling: fixed 5000 ms polling (the
//!   literal lives at the `main.rs` spawn site). Worst-case
//!   enqueue pickup latency is one interval.
//! - Global ordering is company-creation order
//!   (`list_companies` order), NOT upstream global
//!   `nextSyncAt`; a busy early company can starve later
//!   ones until its queue drains (bounded by the budget).
//! - Platform re-decides landed in Phase 34 (E34-15):
//!   `project:read` over the stored setup actor, then
//!   `skill_config:update` fatal-except, then the
//!   `skills.import` policy evaluate. Recorded
//!   divergences: D-W1 multi-fault precedence (setup-shape
//!   rules 1-2 run before the platform arms; upstream
//!   `importBinding` decides `project:read` first), D-W2
//!   instance-admin non-member stored setups pass
//!   (upstream setup liveness would deny), E34-16
//!   403-deactivation deferred (the E33-8 retry/error-row
//!   shape stands for every denial).

use std::time::Duration;

use paperclip_db::{Store, StoreError, WorkerBindingAuth};
use paperclip_domain::CompanyStatus;
use serde_json::{Value, json};

use crate::services::authorization::{DecideAction, DecideResource, decide, stored_setup_actor};
use crate::services::skill_policy::{SkillPolicyPrincipal, evaluate};

/// Linked bindings per sweep across all companies
/// (E33-3): upstream selects at most 10 pending globally
/// per pass (`skill-source-sync.ts:257-264`).
pub const SWEEP_BUDGET: usize = 10;

/// E33-6 rule 1 verbatim (upstream `skill-source-sync.ts:120`).
const AGENT_SETUP_DENY: &str =
    "Choose a GitHub connection to authorize this agent-created repository.";
/// E33-6 rule 2 verbatim (upstream `skill-source-sync.ts:108`).
const MISSING_SETUP_DENY: &str = "Choose a GitHub connection to enable automatic updates.";
/// E33-6 rule 3 verbatim (upstream `skill-source-sync.ts:143`).
const POLICY_DENY: &str = "Automatic skill updates are denied by company policy.";
/// E34-15 arm 3 verbatim (upstream `skill-source-sync.ts:204`).
const PROJECT_ACCESS_DENY: &str =
    "Project access changed. Choose an authorized GitHub connection to retry.";
/// E34-15 arm 4 verbatim (upstream `skill-source-sync.ts:140`).
const PLATFORM_DENY: &str = "Automatic skill updates are unavailable for the setup identity.";

/// Errors returned by the skill-source worker service.
#[derive(Debug, thiserror::Error)]
pub enum SkillWorkerError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

/// One worker sweep (E33-3): iterate active companies in
/// `list_companies` order, calling the per-company worker
/// op with the remaining budget and stopping when it is
/// exhausted. The company policy document is loaded once
/// per company per sweep (E33-6). Returns the total number
/// of bindings linked across companies this sweep.
pub async fn tick_once(store: &Store) -> Result<usize, SkillWorkerError> {
    let companies = store.list_companies().await?;
    let mut linked_total: usize = 0;
    for company in &companies {
        if company.status != CompanyStatus::Active {
            continue;
        }
        if linked_total >= SWEEP_BUDGET {
            break;
        }
        let budget = SWEEP_BUDGET - linked_total;
        let policy = store.get_skill_policy(company.id).await?;
        let mut authorize =
            |auth: &WorkerBindingAuth| -> Result<(), String> { authorize_binding(&policy, auth) };
        let linked = store
            .process_pending_project_skill_source_bindings(company.id, budget, &mut authorize)
            .await?;
        linked_total += linked;
    }
    Ok(linked_total)
}

/// E33-6 + E34-15 closure rules, in order: agent-setup
/// deny, missing-setup deny, `project:read` re-decide over
/// the stored setup actor, `skill_config:update`
/// fatal-except re-decide, then `skills.import` policy
/// evaluation as the stored setup's board principal.
fn authorize_binding(policy: &Value, auth: &WorkerBindingAuth) -> Result<(), String> {
    if auth.refresh_agent_id.is_some() {
        return Err(AGENT_SETUP_DENY.to_owned());
    }
    if auth.refresh_user_id.is_none() && !auth.refresh_local_trusted {
        return Err(MISSING_SETUP_DENY.to_owned());
    }
    let actor = stored_setup_actor(auth);
    let project_decision = decide(
        &actor,
        DecideAction::ProjectRead,
        &DecideResource::Project {
            company_id: auth.company_id,
            project_id: Some(auth.project_id),
        },
        &auth.inputs,
    );
    if !project_decision.allowed {
        return Err(PROJECT_ACCESS_DENY.to_owned());
    }
    let platform_decision = decide(
        &actor,
        DecideAction::SkillConfigUpdate,
        &DecideResource::Company {
            company_id: auth.company_id,
        },
        &auth.inputs,
    );
    if !platform_decision.allowed
        && !matches!(
            platform_decision.reason,
            "deny_no_grant" | "deny_missing_consent" | "deny_missing_grant"
        )
    {
        return Err(PLATFORM_DENY.to_owned());
    }
    let principal = SkillPolicyPrincipal::board(
        auth.refresh_user_id
            .clone()
            .unwrap_or_else(|| "board".to_owned()),
    );
    let resource = json!({
        "sourceType": "git",
        "sourceLocator": auth.repository_url,
    });
    let decision = evaluate(policy, &principal, "skills.import", &resource);
    if decision.get("allowed").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(POLICY_DENY.to_owned())
    }
}

/// Spawn the skill-source ticker: `tick_once` every
/// `interval` (minimum 1ms), logging failures instead of
/// stopping (mirrors `routines::spawn_ticker`). The first
/// tick fires immediately, mirroring upstream's initial
/// run at registration.
pub fn spawn_ticker(store: Store, interval: Duration) -> tokio::task::JoinHandle<()> {
    let interval = interval.max(Duration::from_millis(1));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        loop {
            ticker.tick().await;
            if let Err(e) = tick_once(&store).await {
                tracing::error!(error = %e, "skill source ticker pass failed");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::ProjectSkillSourceRow;
    use uuid::Uuid;

    const PAST: &str = "2000-01-01T00:00:00.000Z";

    /// Stored setup shape stamped on a seeded binding
    /// (mirrors the DB-lane `board_setup` fixture).
    struct Setup<'a> {
        user: Option<&'a str>,
        agent: Option<&'a str>,
        local_trusted: bool,
    }

    fn board_setup() -> Setup<'static> {
        Setup {
            user: Some("board-user-1"),
            agent: None,
            local_trusted: true,
        }
    }

    async fn make_company(store: &Store, prefix: &str) -> Uuid {
        store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .unwrap()
            .id
    }

    async fn make_project(store: &Store, company_id: Uuid) -> Uuid {
        store
            .create_project(company_id, None, "Proj", None)
            .await
            .unwrap()
            .id
    }

    /// Raw active due pending binding (fake fixture;
    /// raw pool seeding precedent in server tests).
    async fn seed_binding(
        store: &Store,
        company_id: Uuid,
        project_id: Uuid,
        repository_url: &str,
        setup: Setup<'_>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO project_skill_sources (id, company_id, project_id, \
             workspace_id, source_id, repository_url, tracking_ref, active, \
             status, next_sync_at, lease_token, lease_expires_at, last_error, \
             refresh_user_id, refresh_agent_id, refresh_local_trusted, \
             connection_id, created_at) \
             VALUES (?, ?, ?, NULL, NULL, ?, NULL, 1, 'pending', ?, NULL, \
             NULL, NULL, ?, ?, ?, NULL, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(project_id.to_string())
        .bind(repository_url)
        .bind(PAST)
        .bind(setup.user)
        .bind(setup.agent)
        .bind(i64::from(setup.local_trusted))
        .bind(PAST)
        .execute(store.pool())
        .await
        .unwrap();
        id
    }

    async fn binding_row(
        store: &Store,
        company_id: Uuid,
        binding_id: Uuid,
    ) -> ProjectSkillSourceRow {
        store
            .list_project_skill_sources(company_id)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == binding_id)
            .expect("binding row")
    }

    async fn linked_count(store: &Store, company_id: Uuid) -> usize {
        store
            .list_project_skill_sources(company_id)
            .await
            .unwrap()
            .iter()
            .filter(|row| row.source_id.is_some())
            .count()
    }

    async fn source_count(store: &Store, company_id: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM company_skill_sources WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn tick_skips_paused_company_then_processes_when_active() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W1").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            board_setup(),
        )
        .await;

        store
            .update_company(
                company_id,
                None,
                None,
                Some(CompanyStatus::Paused),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(tick_once(&store).await.unwrap(), 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.source_id, None);
        assert_eq!(row.status, "pending");
        assert_eq!(source_count(&store, company_id).await, 0);

        store
            .update_company(
                company_id,
                None,
                None,
                Some(CompanyStatus::Active),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(tick_once(&store).await.unwrap(), 1);
        let row = binding_row(&store, company_id, binding_id).await;
        assert!(row.source_id.is_some());
        assert_eq!(row.status, "ready");
        assert_eq!(source_count(&store, company_id).await, 1);
    }

    #[tokio::test]
    async fn tick_global_budget_fills_in_company_order() {
        let store = Store::connect_memory().await.unwrap();
        let company_a = make_company(&store, "WA").await;
        let company_b = make_company(&store, "WB").await;
        // Deterministic `list_companies` order
        // (created_at, id): A strictly before B.
        for (company_id, stamp) in [
            (company_a, "2026-01-01T00:00:00.000Z"),
            (company_b, "2026-01-02T00:00:00.000Z"),
        ] {
            sqlx::query("UPDATE companies SET created_at = ? WHERE id = ?")
                .bind(stamp)
                .bind(company_id.to_string())
                .execute(store.pool())
                .await
                .unwrap();
        }
        let project_a = make_project(&store, company_a).await;
        let project_b = make_project(&store, company_b).await;
        for n in 0..7 {
            seed_binding(
                &store,
                company_a,
                project_a,
                &format!("https://github.com/owner/repo-a-{n}"),
                board_setup(),
            )
            .await;
            seed_binding(
                &store,
                company_b,
                project_b,
                &format!("https://github.com/owner/repo-b-{n}"),
                board_setup(),
            )
            .await;
        }

        // Sweep 1: budget 10 fills from A first (7), then
        // B takes the remaining 3.
        assert_eq!(tick_once(&store).await.unwrap(), 10);
        assert_eq!(linked_count(&store, company_a).await, 7);
        assert_eq!(linked_count(&store, company_b).await, 3);

        // Sweep 2: A's queue is drained; B's remainder links.
        assert_eq!(tick_once(&store).await.unwrap(), 4);
        assert_eq!(linked_count(&store, company_a).await, 7);
        assert_eq!(linked_count(&store, company_b).await, 7);
    }

    #[tokio::test]
    async fn tick_policy_deny_then_allow_flip_loads_policy_per_sweep() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W2").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            board_setup(),
        )
        .await;

        let deny_doc = json!({
            "schemaVersion": 1,
            "defaultEffect": "allow",
            "rules": [{
                "id": "deny-import",
                "priority": 0,
                "effect": "deny",
                "subject": {"type": "roles", "roles": ["board"]},
                "actions": ["skills.import"],
                "resources": {"sourceTypes": ["git"]},
            }],
        });
        store
            .replace_skill_policy(company_id, 0, &deny_doc)
            .await
            .unwrap();

        assert_eq!(tick_once(&store).await.unwrap(), 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Automatic skill updates are denied by company policy.")
        );
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);

        // Flip to allow and make the parked row due
        // again: the next sweep must re-load the policy
        // document and link the binding.
        let allow_doc = json!({
            "schemaVersion": 1,
            "defaultEffect": "allow",
            "rules": [],
        });
        store
            .replace_skill_policy(company_id, 1, &allow_doc)
            .await
            .unwrap();
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
            .bind(PAST)
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();

        assert_eq!(tick_once(&store).await.unwrap(), 1);
        let row = binding_row(&store, company_id, binding_id).await;
        assert!(row.source_id.is_some());
        assert_eq!(row.status, "ready");
        assert_eq!(source_count(&store, company_id).await, 1);
    }

    #[tokio::test]
    async fn tick_agent_setup_binding_denied_verbatim() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W3").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            Setup {
                user: Some("board-user-1"),
                agent: Some("11111111-1111-1111-1111-111111111111"),
                local_trusted: false,
            },
        )
        .await;

        assert_eq!(tick_once(&store).await.unwrap(), 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Choose a GitHub connection to authorize this agent-created repository.")
        );
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[tokio::test]
    async fn tick_missing_setup_binding_denied_verbatim() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W4").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            Setup {
                user: None,
                agent: None,
                local_trusted: false,
            },
        )
        .await;

        assert_eq!(tick_once(&store).await.unwrap(), 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Choose a GitHub connection to enable automatic updates.")
        );
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    /// Real seeded user (fake fixture) for the E34-15
    /// platform-arm tests: `local_trusted: false` setups
    /// decide through membership/grants, not local board.
    async fn make_user(store: &Store, slug: &str) -> (Uuid, String) {
        let user = store
            .create_user(
                &format!("User {slug}"),
                &format!("{slug}@example.test"),
                None,
            )
            .await
            .unwrap();
        (user.id, user.id.to_string())
    }

    async fn make_member(
        store: &Store,
        company_id: Uuid,
        slug: &str,
        role: &str,
    ) -> (Uuid, String) {
        let (user_id, user_id_text) = make_user(store, slug).await;
        store
            .ensure_membership(company_id, "user", &user_id_text, Some(role))
            .await
            .unwrap();
        (user_id, user_id_text)
    }

    fn real_setup(user: &str) -> Setup<'_> {
        Setup {
            user: Some(user),
            agent: None,
            local_trusted: false,
        }
    }

    #[tokio::test]
    async fn tick_revoked_member_denied_project_access_changed() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W5").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_member(&store, company_id, "w5", "member").await;
        sqlx::query("UPDATE company_memberships SET status = 'inactive' WHERE principal_id = ?")
            .bind(&user_id_text)
            .execute(store.pool())
            .await
            .unwrap();
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;

        assert_eq!(tick_once(&store).await.unwrap(), 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Project access changed. Choose an authorized GitHub connection to retry.")
        );
        // E34-16 pin: denial keeps the E33-8 retry shape.
        assert!(row.active);
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[tokio::test]
    async fn tick_user_without_membership_denied_project_access_changed() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W6").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_user(&store, "w6").await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;

        assert_eq!(tick_once(&store).await.unwrap(), 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Project access changed. Choose an authorized GitHub connection to retry.")
        );
        assert!(row.active);
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[tokio::test]
    async fn tick_viewer_member_open_project_links_via_tolerated_deny_no_grant() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W7").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_member(&store, company_id, "w7", "viewer").await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;

        // project:read allows a viewer; skill_config:update
        // denies deny_no_grant (no grants), which the
        // fatal-except arm tolerates through to policy.
        assert_eq!(tick_once(&store).await.unwrap(), 1);
        let row = binding_row(&store, company_id, binding_id).await;
        assert!(row.source_id.is_some());
        assert_eq!(row.status, "ready");
        assert_eq!(source_count(&store, company_id).await, 1);
    }

    #[tokio::test]
    async fn tick_scoped_skills_create_grant_denied_platform_verbatim() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W8").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_member(&store, company_id, "w8", "member").await;
        store
            .set_principal_grants(
                company_id,
                "user",
                &user_id_text,
                &[(
                    "skills:create".to_owned(),
                    Some(json!({"projectId": project_id.to_string()})),
                )],
                None,
            )
            .await
            .unwrap();
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;

        // Scoped direct grant ⇒ deny_scope, not in the
        // fatal-except set ⇒ platform denial verbatim.
        assert_eq!(tick_once(&store).await.unwrap(), 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Automatic skill updates are unavailable for the setup identity.")
        );
        assert!(row.active);
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[tokio::test]
    async fn tick_private_project_access_member_flow() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W9").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_member(&store, company_id, "w9", "member").await;
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;

        // Member but not a project access member ⇒ denied.
        assert_eq!(tick_once(&store).await.unwrap(), 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(
            row.last_error.as_deref(),
            Some("Project access changed. Choose an authorized GitHub connection to retry.")
        );
        assert_eq!(row.source_id, None);

        // Grant the access row, make the parked row due
        // again, and the next sweep links.
        store
            .insert_project_access_member(company_id, project_id, "user", &user_id_text)
            .await
            .unwrap();
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
            .bind(PAST)
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        assert_eq!(tick_once(&store).await.unwrap(), 1);
        let row = binding_row(&store, company_id, binding_id).await;
        assert!(row.source_id.is_some());
        assert_eq!(row.status, "ready");
        assert_eq!(source_count(&store, company_id).await, 1);
    }

    #[tokio::test]
    async fn tick_instance_admin_nonmember_setup_links_d_w2() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W10").await;
        let project_id = make_project(&store, company_id).await;
        let (user_id, user_id_text) = make_user(&store, "w10").await;
        store.set_user_instance_admin(user_id, true).await.unwrap();
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;

        // D-W2 pin: an instance-admin stored user without
        // company membership passes both platform arms
        // (allow_instance_admin) and links; upstream setup
        // liveness would deny. Recorded, not hidden.
        assert_eq!(tick_once(&store).await.unwrap(), 1);
        let row = binding_row(&store, company_id, binding_id).await;
        assert!(row.source_id.is_some());
        assert_eq!(row.status, "ready");
        assert_eq!(source_count(&store, company_id).await, 1);
    }
}
