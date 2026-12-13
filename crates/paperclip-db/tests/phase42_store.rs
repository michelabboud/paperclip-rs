//! Phase 42 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase42-contract.md` E42-1..E42-3,
//! E42-6..E42-8; migration 0056): pure bucket math,
//! initial/automatic reserve+settle, binding/due lease
//! claims, link, guarded stamps, unchanged stamp,
//! find-by-ref, adverse/regression edges. In-memory
//! SQLite only (`Store::connect_memory`), created by
//! each test itself. Fake fixtures only.

use std::future::Future;

use paperclip_db::{
    AdoptProjectAuth, AuthorizationInputs, ProjectSkillSourceSetup, SKILL_WORK_CAPACITY_BYTES,
    SKILL_WORK_RESERVATION_BYTES, SkillSourceProvenance, SkillWorkReserveError, Store, StoreError,
    skill_work_available, skill_work_refund,
};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const NOW: &str = "2026-12-09T00:00:00.000Z";
const NOW_PLUS_1H: &str = "2026-12-09T01:00:00.000Z";
const PAST: &str = "2000-01-01T00:00:00.000Z";
const FUTURE: &str = "2999-01-01T00:00:00.000Z";
const LEASE_EXP: &str = "2026-12-09T00:10:00.000Z";
const NEXT: &str = "2026-12-09T00:05:00.000Z";
const WAIT: &str = "Waiting for earlier repository imports to finish.";
const MIB: i64 = 1024 * 1024;

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_project(store: &Store, company_id: Uuid, name: &str) -> Uuid {
    store
        .create_project(company_id, None, name, None)
        .await
        .expect("project")
        .id
}

async fn seed_binding(
    store: &Store,
    company_id: Uuid,
    project_id: Uuid,
    repository_url: Option<&str>,
    tracking_ref: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_skill_sources (id, company_id, project_id, \
         workspace_id, source_id, repository_url, tracking_ref, active, \
         status, next_sync_at, failure_count, created_at, refresh_user_id, refresh_local_trusted)
         VALUES (?, ?, ?, NULL, NULL, ?, ?, 1, 'pending', ?, 0, ?, 'local-board', 1)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(repository_url)
    .bind(tracking_ref)
    .bind(PAST)
    .bind(NOW)
    .execute(store.pool())
    .await
    .expect("seed binding");
    id
}

async fn seed_claimed_binding(store: &Store, company_id: Uuid, project_id: Uuid) -> (Uuid, String) {
    let id = seed_binding(
        store,
        company_id,
        project_id,
        Some("https://github.com/owner/repo"),
        Some("HEAD"),
    )
    .await;
    let token = "tok-binding-1".to_owned();
    sqlx::query("UPDATE project_skill_sources SET lease_token = ? WHERE id = ?")
        .bind(&token)
        .bind(id.to_string())
        .execute(store.pool())
        .await
        .expect("set lease");
    (id, token)
}

struct SourceSeed {
    access_scope: &'static str,
    repository_url: &'static str,
    tracking_ref: Option<&'static str>,
    enabled: i64,
    automatic_updates: i64,
    next_sync_at: Option<&'static str>,
    revision: i64,
    excluded_folders: &'static str,
}

fn due_company_source() -> SourceSeed {
    SourceSeed {
        access_scope: "company",
        repository_url: "https://github.com/owner/repo",
        tracking_ref: Some("main"),
        enabled: 1,
        automatic_updates: 1,
        next_sync_at: Some(PAST),
        revision: 3,
        excluded_folders: "[]",
    }
}

async fn seed_source(store: &Store, company_id: Uuid, seed: &SourceSeed) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO company_skill_sources (id, company_id, access_scope, \
         repository_url, full_name, tracking_ref, package_mode, \
         excluded_folders, enabled, automatic_updates, next_sync_at, \
         revision, failure_count, created_at) \
         VALUES (?, ?, ?, ?, 'owner/repo', ?, 'skills', ?, ?, ?, ?, ?, 0, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(seed.access_scope)
    .bind(seed.repository_url)
    .bind(seed.tracking_ref)
    .bind(seed.excluded_folders)
    .bind(seed.enabled)
    .bind(seed.automatic_updates)
    .bind(seed.next_sync_at)
    .bind(seed.revision)
    .bind(NOW)
    .execute(store.pool())
    .await
    .expect("seed source");
    id
}

async fn budget_row(store: &Store, company_id: Uuid) -> Option<(i64, String)> {
    sqlx::query_as(
        "SELECT available_bytes, updated_at FROM company_skill_import_budgets WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_optional(store.pool())
    .await
    .expect("budget row")
}

async fn seed_budget(store: &Store, company_id: Uuid, bytes: i64, updated_at: &str) {
    sqlx::query(
        "INSERT INTO company_skill_import_budgets (company_id, available_bytes, updated_at) \
         VALUES (?, ?, ?)",
    )
    .bind(company_id.to_string())
    .bind(bytes)
    .bind(updated_at)
    .execute(store.pool())
    .await
    .expect("seed budget");
}

#[test]
fn pure_available_refill_floor_cap_and_window() {
    // Zero elapsed: bytes unchanged.
    assert_eq!(
        skill_work_available(100 * MIB, NOW, NOW).expect("available"),
        100 * MIB
    );
    // Negative elapsed (now before stamp): zero refill.
    assert_eq!(
        skill_work_available(100 * MIB, NOW_PLUS_1H, NOW).expect("available"),
        100 * MIB
    );
    // Quarter window refills a quarter capacity (floor):
    // 15 min -> +128 MiB exactly.
    assert_eq!(
        skill_work_available(0, NOW, "2026-12-09T00:15:00.000Z").expect("available"),
        128 * MIB
    );
    // Floor: 1 ms refills floor(1 * CAP / 3_600_000) = 149 bytes
    // (536870912 / 3600000 = 149.13...).
    assert_eq!(
        skill_work_available(0, NOW, "2026-12-09T00:00:00.001Z").expect("available"),
        149
    );
    // Full window refills to cap; beyond window stays capped.
    assert_eq!(
        skill_work_available(0, NOW, NOW_PLUS_1H).expect("available"),
        SKILL_WORK_CAPACITY_BYTES
    );
    assert_eq!(
        skill_work_available(0, NOW, FUTURE).expect("available"),
        SKILL_WORK_CAPACITY_BYTES
    );
    // Partial bytes + refill cap at capacity, never above.
    assert_eq!(
        skill_work_available(500 * MIB, NOW, NOW_PLUS_1H).expect("available"),
        SKILL_WORK_CAPACITY_BYTES
    );
}

#[test]
fn pure_refund_rows() {
    // Missing fields refund 0 (upstream ?? RES arm).
    assert_eq!(skill_work_refund(None, None), 0);
    assert_eq!(skill_work_refund(Some(0), None), 0);
    assert_eq!(skill_work_refund(None, Some(0)), 0);
    // Zero measured spend refunds the full reservation.
    assert_eq!(
        skill_work_refund(Some(0), Some(0)),
        SKILL_WORK_RESERVATION_BYTES
    );
    // Reservation-sized spend refunds 0.
    assert_eq!(
        skill_work_refund(
            Some(SKILL_WORK_RESERVATION_BYTES as u64),
            Some(SKILL_WORK_RESERVATION_BYTES as u64),
        ),
        0
    );
    // Max of the two fields governs; oversize clamps to RES.
    assert_eq!(
        skill_work_refund(Some(64 * MIB as u64), Some(32 * MIB as u64)),
        64 * MIB
    );
    assert_eq!(skill_work_refund(Some(u64::MAX), Some(0)), 0);
}

#[test]
fn migration_0056_budget_table_defaults_and_ledger() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let applied: Option<String> =
            sqlx::query_scalar("SELECT version FROM schema_migrations WHERE version = ?")
                .bind("0056_skill_import_budgets")
                .fetch_optional(store.pool())
                .await
                .expect("ledger");
        assert_eq!(applied.as_deref(), Some("0056_skill_import_budgets"));
        let company_id = make_company(&store, "P42M").await;
        sqlx::query(
            "INSERT INTO company_skill_import_budgets (company_id, updated_at) VALUES (?, ?)",
        )
        .bind(company_id.to_string())
        .bind(NOW)
        .execute(store.pool())
        .await
        .expect("insert default budget");
        assert_eq!(
            budget_row(&store, company_id).await,
            Some((SKILL_WORK_CAPACITY_BYTES, NOW.to_owned()))
        );
    });
}

#[test]
fn initial_reserve_default_insert_charges_full_reservation() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42A").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        let (binding_id, token) = seed_claimed_binding(&store, company_id, project_id).await;
        store
            .reserve_initial_skill_work(company_id, binding_id, &token, NOW)
            .await
            .expect("reserve");
        // Default row 512 MiB charged 128 MiB at NOW.
        assert_eq!(
            budget_row(&store, company_id).await,
            Some((384 * MIB, NOW.to_owned()))
        );
    });
}

#[test]
fn initial_reserve_effective_now_is_monotonic() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42B").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        let (binding_id, token) = seed_claimed_binding(&store, company_id, project_id).await;
        // Stored stamp is one hour AHEAD of the reserve's now:
        // effectiveNow clamps to the stamp (zero refill, stamp
        // does not move backwards on charge).
        seed_budget(&store, company_id, 400 * MIB, NOW_PLUS_1H).await;
        store
            .reserve_initial_skill_work(company_id, binding_id, &token, NOW)
            .await
            .expect("reserve");
        assert_eq!(
            budget_row(&store, company_id).await,
            Some((272 * MIB, NOW_PLUS_1H.to_owned()))
        );
    });
}

#[test]
fn initial_reserve_limited_exact_retry_and_no_charge() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42C").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        let (binding_id, token) = seed_claimed_binding(&store, company_id, project_id).await;
        seed_budget(&store, company_id, 100 * MIB, NOW).await;
        let err = store
            .reserve_initial_skill_work(company_id, binding_id, &token, NOW)
            .await
            .expect_err("limited");
        // Deficit 28 MiB of 512 over a 3_600_000 ms window:
        // ceil(29360128 * 3600000 / 536870912) = 196875 exactly.
        assert!(
            matches!(
                err,
                SkillWorkReserveError::LimitedInitial {
                    retry_after_ms: 196_875
                }
            ),
            "expected LimitedInitial 196875, got {err:?}"
        );
        // NO charge on limited; lease untouched.
        assert_eq!(
            budget_row(&store, company_id).await,
            Some((100 * MIB, NOW.to_owned()))
        );
        let lease: Option<String> =
            sqlx::query_scalar("SELECT lease_token FROM project_skill_sources WHERE id = ?")
                .bind(binding_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("lease");
        assert_eq!(lease.as_deref(), Some(token.as_str()));
    });
}

#[test]
fn initial_reserve_binding_guard_conflicts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42D").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        let (binding_id, token) = seed_claimed_binding(&store, company_id, project_id).await;
        // Wrong token.
        let err = store
            .reserve_initial_skill_work(company_id, binding_id, "wrong-token", NOW)
            .await
            .expect_err("token mismatch");
        assert!(
            matches!(&err, SkillWorkReserveError::Conflict(msg) if msg == "Repository import changed. Retry from Skills."),
            "got {err:?}"
        );
        // Inactive binding.
        sqlx::query("UPDATE project_skill_sources SET active = 0 WHERE id = ?")
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .expect("deactivate");
        let err = store
            .reserve_initial_skill_work(company_id, binding_id, &token, NOW)
            .await
            .expect_err("inactive");
        assert!(
            matches!(err, SkillWorkReserveError::Conflict(_)),
            "got {err:?}"
        );
        // Linked binding (source_id set).
        let linked_src = seed_source(&store, company_id, &due_company_source()).await;
        sqlx::query("UPDATE project_skill_sources SET active = 1, source_id = ? WHERE id = ?")
            .bind(linked_src.to_string())
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .expect("link");
        let err = store
            .reserve_initial_skill_work(company_id, binding_id, &token, NOW)
            .await
            .expect_err("linked");
        assert!(
            matches!(err, SkillWorkReserveError::Conflict(_)),
            "got {err:?}"
        );
        // No budget row was created by any refused reserve.
        assert_eq!(budget_row(&store, company_id).await, None);
    });
}

#[test]
fn initial_settle_refund_caps_without_stamp_change() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42E").await;
        seed_budget(&store, company_id, 500 * MIB, NOW).await;
        // {} settle (missing fields): refund 0, no-op.
        store
            .settle_initial_skill_work(company_id, None, None)
            .await
            .expect("settle empty");
        assert_eq!(
            budget_row(&store, company_id).await,
            Some((500 * MIB, NOW.to_owned()))
        );
        // Full refund caps at capacity; stamp untouched.
        store
            .settle_initial_skill_work(company_id, Some(0), Some(0))
            .await
            .expect("settle full");
        assert_eq!(
            budget_row(&store, company_id).await,
            Some((SKILL_WORK_CAPACITY_BYTES, NOW.to_owned()))
        );
        // Partial refund below cap adds exactly.
        let other = make_company(&store, "P42E2").await;
        seed_budget(&store, other, 128 * MIB, NOW).await;
        store
            .settle_initial_skill_work(other, Some(64 * MIB as u64), Some(0))
            .await
            .expect("settle partial");
        assert_eq!(
            budget_row(&store, other).await,
            Some((192 * MIB, NOW.to_owned()))
        );
    });
}

async fn seed_claimed_source(store: &Store, company_id: Uuid, seed: &SourceSeed) -> (Uuid, String) {
    let source_id = seed_source(store, company_id, seed).await;
    let token = "tok-source-1".to_owned();
    sqlx::query("UPDATE company_skill_sources SET lease_token = ? WHERE id = ?")
        .bind(&token)
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("set source lease");
    (source_id, token)
}

async fn source_budget(store: &Store, source_id: Uuid) -> (i64, Option<String>) {
    sqlx::query_as(
        "SELECT automatic_budget_bytes, automatic_budget_at \
         FROM company_skill_sources WHERE id = ?",
    )
    .bind(source_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("source budget")
}

#[test]
fn automatic_reserve_charges_and_limited_seconds_ceil() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42F").await;
        let (source_id, token) =
            seed_claimed_source(&store, company_id, &due_company_source()).await;
        // Default bytes column 512 MiB, stamp NULL (0051):
        // reserve charges one reservation, stamps effectiveNow.
        store
            .reserve_automatic_skill_work(company_id, source_id, &token, NOW)
            .await
            .expect("reserve automatic");
        assert_eq!(
            source_budget(&store, source_id).await,
            (384 * MIB, Some(NOW.to_owned()))
        );
        // Drain below the reservation: exact seconds ceil
        // ceil(196875 / 1000) = 197; bytes unchanged.
        sqlx::query("UPDATE company_skill_sources SET automatic_budget_bytes = ? WHERE id = ?")
            .bind(100 * MIB)
            .bind(source_id.to_string())
            .execute(store.pool())
            .await
            .expect("drain");
        let err = store
            .reserve_automatic_skill_work(company_id, source_id, &token, NOW)
            .await
            .expect_err("limited automatic");
        assert!(
            matches!(
                err,
                SkillWorkReserveError::LimitedAutomatic {
                    retry_after_seconds: 197
                }
            ),
            "got {err:?}"
        );
        assert_eq!(source_budget(&store, source_id).await.0, 100 * MIB);
    });
}

#[test]
fn automatic_reserve_token_mismatch_conflicts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42G").await;
        let (source_id, _token) =
            seed_claimed_source(&store, company_id, &due_company_source()).await;
        let err = store
            .reserve_automatic_skill_work(company_id, source_id, "wrong-token", NOW)
            .await
            .expect_err("token mismatch");
        assert!(
            matches!(&err, SkillWorkReserveError::Conflict(msg) if msg == "Source refresh changed. Try again."),
            "got {err:?}"
        );
        // Unknown source also conflicts (no row to charge).
        let err = store
            .reserve_automatic_skill_work(company_id, Uuid::new_v4(), "wrong-token", NOW)
            .await
            .expect_err("unknown source");
        assert!(
            matches!(err, SkillWorkReserveError::Conflict(_)),
            "got {err:?}"
        );
    });
}

#[test]
fn automatic_settle_token_guarded_cap_and_stamp_kept() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42H").await;
        let (source_id, token) =
            seed_claimed_source(&store, company_id, &due_company_source()).await;
        sqlx::query(
            "UPDATE company_skill_sources \
             SET automatic_budget_bytes = ?, automatic_budget_at = ? WHERE id = ?",
        )
        .bind(500 * MIB)
        .bind(NOW)
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("seed budget cols");
        // Wrong token: no-op.
        store
            .settle_automatic_skill_work(company_id, source_id, "wrong-token", Some(0), Some(0))
            .await
            .expect("settle wrong token");
        assert_eq!(source_budget(&store, source_id).await.0, 500 * MIB);
        // Right token: full refund caps at capacity, stamp kept.
        store
            .settle_automatic_skill_work(company_id, source_id, &token, Some(0), Some(0))
            .await
            .expect("settle automatic");
        assert_eq!(
            source_budget(&store, source_id).await,
            (SKILL_WORK_CAPACITY_BYTES, Some(NOW.to_owned()))
        );
        // {} settle: refund 0 no-op.
        store
            .settle_automatic_skill_work(company_id, source_id, &token, None, None)
            .await
            .expect("settle empty");
        assert_eq!(
            source_budget(&store, source_id).await.0,
            SKILL_WORK_CAPACITY_BYTES
        );
    });
}

type BindingLeaseRow = (Option<String>, Option<String>, String, i64);

async fn binding_lease(store: &Store, binding_id: Uuid) -> BindingLeaseRow {
    sqlx::query_as(
        "SELECT lease_token, lease_expires_at, status, failure_count \
         FROM project_skill_sources WHERE id = ?",
    )
    .bind(binding_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("binding lease row")
}

#[test]
fn claim_bindings_skips_future_lease_reclaims_expired_and_skips_nongithub() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42I").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        let leased_id = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://github.com/owner/leased"),
            Some("HEAD"),
        )
        .await;
        sqlx::query(
            "UPDATE project_skill_sources \
             SET lease_token = 'held-token', lease_expires_at = ? WHERE id = ?",
        )
        .bind(FUTURE)
        .bind(leased_id.to_string())
        .execute(store.pool())
        .await
        .expect("hold lease");
        let expired_id = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://github.com/owner/expired"),
            Some("HEAD"),
        )
        .await;
        sqlx::query(
            "UPDATE project_skill_sources \
             SET lease_token = 'stale-token', lease_expires_at = ?, \
             refresh_grant_id = 'grant-1', failure_count = 2 WHERE id = ?",
        )
        .bind(PAST)
        .bind(expired_id.to_string())
        .execute(store.pool())
        .await
        .expect("expire lease");
        let gitlab_id = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://gitlab.com/owner/repo"),
            Some("main"),
        )
        .await;

        let claimed = store
            .claim_pending_skill_source_bindings(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("claim bindings");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].auth.binding_id, expired_id);
        assert_eq!(
            claimed[0].auth.repository_url,
            "https://github.com/owner/expired"
        );
        assert_eq!(claimed[0].auth.refresh_grant_id.as_deref(), Some("grant-1"));
        assert_eq!(claimed[0].auth.failure_count, 2);
        assert!(!claimed[0].lease_token.is_empty());
        assert_ne!(claimed[0].lease_token, "stale-token");
        // Minted lease persisted with the service expiry.
        let row = binding_lease(&store, expired_id).await;
        assert_eq!(row.0.as_deref(), Some(claimed[0].lease_token.as_str()));
        assert_eq!(row.1.as_deref(), Some(LEASE_EXP));
        // Future lease + non-GitHub rows untouched (byte-identical).
        assert_eq!(
            binding_lease(&store, leased_id).await.0.as_deref(),
            Some("held-token")
        );
        let gitlab = binding_lease(&store, gitlab_id).await;
        assert_eq!(gitlab.0, None);
        assert_eq!(gitlab.2, "pending");
    });
}

#[test]
fn claim_bindings_null_first_order_and_budget_limit() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42J").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        let dated_early = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://github.com/owner/early"),
            Some("HEAD"),
        )
        .await;
        let null_next = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://github.com/owner/nullnext"),
            Some("HEAD"),
        )
        .await;
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = NULL WHERE id = ?")
            .bind(null_next.to_string())
            .execute(store.pool())
            .await
            .expect("null next");
        let dated_late = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://github.com/owner/late"),
            Some("HEAD"),
        )
        .await;
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
            .bind("2000-01-02T00:00:00.000Z")
            .bind(dated_late.to_string())
            .execute(store.pool())
            .await
            .expect("late next");
        // dated_early keeps PAST (2000-01-01), earliest dated.

        let claimed = store
            .claim_pending_skill_source_bindings(company_id, 2, NOW, LEASE_EXP)
            .await
            .expect("claim budget 2");
        assert_eq!(claimed.len(), 2);
        // NULL next_sync_at first, then earliest dated.
        assert_eq!(claimed[0].auth.binding_id, null_next);
        assert_eq!(claimed[1].auth.binding_id, dated_early);
        // Over-budget row never minted.
        assert_eq!(binding_lease(&store, dated_late).await.0, None);
    });
}

#[test]
fn claim_due_scope_and_flag_exclusions_with_snapshot_fields() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42K").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        // Company-scope due source: claimed.
        let company_src = seed_source(&store, company_id, &due_company_source()).await;
        sqlx::query(
            "UPDATE company_skill_sources \
             SET excluded_folders = ?, last_scan_commit = 'abc123', \
             last_scan_tree_sha = 'tree123', refresh_user_id = 'user-1', \
             connection_id = 'conn-1' WHERE id = ?",
        )
        .bind(r#"["vendor","generated"]"#)
        .bind(company_src.to_string())
        .execute(store.pool())
        .await
        .expect("decorate company source");
        // Projects-scope WITH an active bound binding: claimed.
        let mut bound_seed = due_company_source();
        bound_seed.access_scope = "projects";
        bound_seed.repository_url = "https://github.com/owner/bound";
        let bound_src = seed_source(&store, company_id, &bound_seed).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://github.com/owner/bound"),
            Some("main"),
        )
        .await;
        sqlx::query("UPDATE project_skill_sources SET source_id = ? WHERE id = ?")
            .bind(bound_src.to_string())
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .expect("bind source");
        // Projects-scope WITHOUT a binding: excluded (unfunded).
        let mut unbound_seed = due_company_source();
        unbound_seed.access_scope = "projects";
        unbound_seed.repository_url = "https://github.com/owner/unbound";
        let unbound_src = seed_source(&store, company_id, &unbound_seed).await;
        // Disabled / non-automatic / removed / future: excluded.
        let mut disabled_seed = due_company_source();
        disabled_seed.enabled = 0;
        disabled_seed.repository_url = "https://github.com/owner/disabled";
        let disabled_src = seed_source(&store, company_id, &disabled_seed).await;
        let mut manual_seed = due_company_source();
        manual_seed.automatic_updates = 0;
        manual_seed.repository_url = "https://github.com/owner/manual";
        let manual_src = seed_source(&store, company_id, &manual_seed).await;
        let mut removed_seed = due_company_source();
        removed_seed.repository_url = "https://github.com/owner/removed";
        let removed_src = seed_source(&store, company_id, &removed_seed).await;
        sqlx::query("UPDATE company_skill_sources SET removed_at = ? WHERE id = ?")
            .bind(NOW)
            .bind(removed_src.to_string())
            .execute(store.pool())
            .await
            .expect("remove source");
        let mut future_seed = due_company_source();
        future_seed.next_sync_at = Some(FUTURE);
        future_seed.repository_url = "https://github.com/owner/future";
        let future_src = seed_source(&store, company_id, &future_seed).await;

        let claimed = store
            .claim_due_company_skill_sources(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("claim due");
        let claimed_ids: Vec<Uuid> = claimed.iter().map(|c| c.source_id).collect();
        assert!(claimed_ids.contains(&company_src), "company source claimed");
        assert!(
            claimed_ids.contains(&bound_src),
            "bound projects source claimed"
        );
        for excluded in [
            unbound_src,
            disabled_src,
            manual_src,
            removed_src,
            future_src,
        ] {
            assert!(
                !claimed_ids.contains(&excluded),
                "source {excluded} must not be claimed"
            );
        }
        let company_claim = claimed
            .iter()
            .find(|c| c.source_id == company_src)
            .expect("company claim");
        assert_eq!(
            company_claim.repository_url,
            "https://github.com/owner/repo"
        );
        assert_eq!(company_claim.tracking_ref.as_deref(), Some("main"));
        assert_eq!(company_claim.revision, 3);
        assert_eq!(company_claim.excluded_folders, vec!["vendor", "generated"]);
        assert_eq!(company_claim.last_scan_commit.as_deref(), Some("abc123"));
        assert_eq!(company_claim.last_scan_tree_sha.as_deref(), Some("tree123"));
        assert_eq!(company_claim.refresh_user_id.as_deref(), Some("user-1"));
        assert_eq!(company_claim.connection_id.as_deref(), Some("conn-1"));
        assert_eq!(company_claim.access_scope, "company");
        assert_eq!(company_claim.package_mode, "skills");
        // Claim stamps last_attempt_at = now on claimed rows only.
        let attempt: Option<String> =
            sqlx::query_scalar("SELECT last_attempt_at FROM company_skill_sources WHERE id = ?")
                .bind(company_src.to_string())
                .fetch_one(store.pool())
                .await
                .expect("attempt");
        assert_eq!(attempt.as_deref(), Some(NOW));
        let attempt_unbound: Option<String> =
            sqlx::query_scalar("SELECT last_attempt_at FROM company_skill_sources WHERE id = ?")
                .bind(unbound_src.to_string())
                .fetch_one(store.pool())
                .await
                .expect("attempt unbound");
        assert_eq!(attempt_unbound, None);
    });
}

#[test]
fn claim_due_held_lease_then_revision_bump_reclaims() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42L").await;
        let source_id = seed_source(&store, company_id, &due_company_source()).await;
        let first = store
            .claim_due_company_skill_sources(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("first claim");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].revision, 3);
        // Held lease: a second claim sees nothing due/lease-free.
        let second = store
            .claim_due_company_skill_sources(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("second claim");
        assert_eq!(second.len(), 0);
        // Revision bump + expired lease: reclaimed at the NEW
        // revision (the claim guard re-reads revision per row;
        // a stale-revision claim would lose and stay unclaimed).
        sqlx::query(
            "UPDATE company_skill_sources \
             SET revision = 4, lease_token = NULL, lease_expires_at = NULL \
             WHERE id = ?",
        )
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("bump revision");
        let third = store
            .claim_due_company_skill_sources(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("third claim");
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].source_id, source_id);
        assert_eq!(third[0].revision, 4);
    });
}

async fn seed_skill(store: &Store, company_id: Uuid, key: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO company_skills (id, company_id, key, slug, name, \
         source_type, source_locator, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'github', 'https://github.com/owner/repo', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(key)
    .bind(key)
    .bind(key)
    .bind(NOW)
    .bind(NOW)
    .execute(store.pool())
    .await
    .expect("seed skill");
    id
}

#[test]
fn link_token_guard_failure_reset_and_no_skill_relabel() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42N").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://github.com/owner/repo"),
            Some("HEAD"),
        )
        .await;
        sqlx::query("UPDATE project_skill_sources SET failure_count = 3 WHERE id = ?")
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .expect("seed failures");
        let mut projects_seed = due_company_source();
        projects_seed.access_scope = "projects";
        let projects_src = seed_source(&store, company_id, &projects_seed).await;
        let skill_id = seed_skill(&store, company_id, "repo-skill").await;

        let claimed = store
            .claim_pending_skill_source_bindings(company_id, 10, NOW, FUTURE)
            .await
            .expect("claim");
        assert_eq!(claimed.len(), 1);
        let token = claimed[0].lease_token.clone();
        // Wrong token: false, row untouched.
        let linked = store
            .link_claimed_skill_source_binding(company_id, binding_id, "wrong-token", projects_src)
            .await
            .expect("link wrong token");
        assert!(!linked);
        let row = binding_lease(&store, binding_id).await;
        assert_eq!(row.0.as_deref(), Some(token.as_str()));
        assert_eq!(row.2, "pending");
        assert_eq!(row.3, 3);
        // Right token: linked, ready, failures reset, lease cleared.
        let linked = store
            .link_claimed_skill_source_binding(company_id, binding_id, &token, projects_src)
            .await
            .expect("link");
        assert!(linked);
        let row = binding_lease(&store, binding_id).await;
        assert_eq!(row.0, None);
        assert_eq!(row.2, "ready");
        assert_eq!(row.3, 0);
        // Linking never relabels installed skills: one sharing the
        // repository URL may belong to another project or the company.
        let stamp: Option<String> =
            sqlx::query_scalar("SELECT access_source_id FROM company_skills WHERE id = ?")
                .bind(skill_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("skill stamp");
        assert_eq!(stamp, None);

        // A company-scope source links the same way.
        let binding2 = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://github.com/owner/repo"),
            Some("HEAD"),
        )
        .await;
        let mut company_seed = due_company_source();
        company_seed.repository_url = "https://github.com/owner/otherrepo";
        let company_src = seed_source(&store, company_id, &company_seed).await;
        let skill2 = seed_skill(&store, company_id, "second-skill").await;
        let claimed2 = store
            .claim_pending_skill_source_bindings(company_id, 10, NOW, FUTURE)
            .await
            .expect("claim second");
        assert_eq!(claimed2.len(), 1);
        let linked2 = store
            .link_claimed_skill_source_binding(
                company_id,
                binding2,
                &claimed2[0].lease_token,
                company_src,
            )
            .await
            .expect("link company scope");
        assert!(linked2);
        let stamp2: Option<String> =
            sqlx::query_scalar("SELECT access_source_id FROM company_skills WHERE id = ?")
                .bind(skill2.to_string())
                .fetch_one(store.pool())
                .await
                .expect("skill2 stamp");
        assert_eq!(stamp2, None);
    });
}

#[test]
fn binding_and_source_error_stamps_guard_and_effects() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42O").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        // Binding error stamp (N3).
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            Some("https://github.com/owner/repo"),
            Some("HEAD"),
        )
        .await;
        let claimed = store
            .claim_pending_skill_source_bindings(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("claim binding");
        let token = claimed[0].lease_token.clone();
        let stamped = store
            .write_claimed_skill_source_binding_error(
                company_id,
                binding_id,
                "wrong-token",
                "fake denial",
                NEXT,
            )
            .await
            .expect("stamp wrong token");
        assert!(!stamped);
        assert_eq!(binding_lease(&store, binding_id).await.2, "pending");
        let stamped = store
            .write_claimed_skill_source_binding_error(
                company_id,
                binding_id,
                &token,
                "fake denial",
                NEXT,
            )
            .await
            .expect("stamp binding error");
        assert!(stamped);
        let row: (String, Option<String>, i64, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT status, last_error, failure_count, next_sync_at, lease_token \
                 FROM project_skill_sources WHERE id = ?",
        )
        .bind(binding_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("error row");
        assert_eq!(row.0, "error");
        assert_eq!(row.1.as_deref(), Some("fake denial"));
        assert_eq!(row.2, 1);
        assert_eq!(row.3.as_deref(), Some(NEXT));
        assert_eq!(row.4, None);

        // Source error stamp (N6): revision + token guards.
        let source_claims = store
            .claim_due_company_skill_sources(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("no due source yet");
        assert_eq!(source_claims.len(), 0);
        let source_id = seed_source(&store, company_id, &due_company_source()).await;
        let claimed_src = store
            .claim_due_company_skill_sources(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("claim source");
        assert_eq!(claimed_src.len(), 1);
        let src_token = claimed_src[0].lease_token.clone();
        let stamped = store
            .write_skill_source_worker_error(
                company_id,
                source_id,
                &src_token,
                999,
                "source boom",
                NEXT,
            )
            .await
            .expect("stamp wrong revision");
        assert!(!stamped);
        let stamped = store
            .write_skill_source_worker_error(
                company_id,
                source_id,
                "wrong-token",
                3,
                "source boom",
                NEXT,
            )
            .await
            .expect("stamp wrong token");
        assert!(!stamped);
        let stamped = store
            .write_skill_source_worker_error(
                company_id,
                source_id,
                &src_token,
                3,
                "source boom",
                NEXT,
            )
            .await
            .expect("stamp source error");
        assert!(stamped);
        let row: (Option<String>, i64, Option<String>, Option<String>, i64) = sqlx::query_as(
            "SELECT last_error, failure_count, next_sync_at, lease_token, revision \
                 FROM company_skill_sources WHERE id = ?",
        )
        .bind(source_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("source error row");
        assert_eq!(row.0.as_deref(), Some("source boom"));
        assert_eq!(row.1, 1);
        assert_eq!(row.2.as_deref(), Some(NEXT));
        assert_eq!(row.3, None);
        assert_eq!(row.4, 3, "error stamp does not bump revision");
    });
}

#[test]
fn unchanged_stamp_effects_revision_kept_and_guards() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42P").await;
        let mut seed = due_company_source();
        seed.revision = 7;
        let source_id = seed_source(&store, company_id, &seed).await;
        sqlx::query(
            "UPDATE company_skill_sources \
             SET last_scan_commit = 'old-sha', last_scan_tree_sha = 'old-tree', \
             failure_count = 2, last_error = 'old error', \
             connection_id = 'conn-old', refresh_grant_id = 'grant-old' \
             WHERE id = ?",
        )
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("decorate source");
        let claimed = store
            .claim_due_company_skill_sources(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("claim source");
        assert_eq!(claimed.len(), 1);
        let token = claimed[0].lease_token.clone();
        // Wrong token: false, untouched.
        let stamped = store
            .stamp_skill_source_scan_unchanged(
                company_id,
                source_id,
                "wrong-token",
                7,
                "head-sha",
                Some("head-tree"),
                Some("conn-new"),
                Some("grant-new"),
                NOW,
                NEXT,
            )
            .await
            .expect("stamp wrong token");
        assert!(!stamped);
        // Right token+revision: effects land, revision kept.
        let stamped = store
            .stamp_skill_source_scan_unchanged(
                company_id,
                source_id,
                &token,
                7,
                "head-sha",
                Some("head-tree"),
                Some("conn-new"),
                Some("grant-new"),
                NOW,
                NEXT,
            )
            .await
            .expect("stamp unchanged");
        assert!(stamped);
        type UnchangedRow = (
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
            String,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: UnchangedRow = sqlx::query_as(
            "SELECT last_scan_commit, last_scan_tree_sha, last_success_at, \
                 failure_count, next_sync_at, revision, lease_token, \
                 connection_id, refresh_grant_id \
                 FROM company_skill_sources WHERE id = ?",
        )
        .bind(source_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("unchanged row");
        assert_eq!(row.0.as_deref(), Some("head-sha"));
        assert_eq!(row.1.as_deref(), Some("head-tree"));
        assert_eq!(row.2.as_deref(), Some(NOW));
        assert_eq!(row.3, 0);
        assert_eq!(row.4, NEXT);
        assert_eq!(row.5, 7, "revision unchanged by fast-path stamp");
        assert_eq!(row.6, None);
        assert_eq!(row.7.as_deref(), Some("conn-new"));
        assert_eq!(row.8.as_deref(), Some("grant-new"));
        let last_error: Option<String> =
            sqlx::query_scalar("SELECT last_error FROM company_skill_sources WHERE id = ?")
                .bind(source_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("last error");
        assert_eq!(last_error, None);
    });
}

#[test]
fn find_by_repository_ref_exact_null_removed_and_cross_company() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42Q").await;
        let other_company = make_company(&store, "P42Q2").await;
        let main_src = seed_source(&store, company_id, &due_company_source()).await;
        let mut null_seed = due_company_source();
        null_seed.tracking_ref = None;
        null_seed.repository_url = "https://github.com/owner/nullref";
        let null_src = seed_source(&store, company_id, &null_seed).await;
        let mut removed_seed = due_company_source();
        removed_seed.repository_url = "https://github.com/owner/removedref";
        let removed_src = seed_source(&store, company_id, &removed_seed).await;
        sqlx::query("UPDATE company_skill_sources SET removed_at = ? WHERE id = ?")
            .bind(NOW)
            .bind(removed_src.to_string())
            .execute(store.pool())
            .await
            .expect("remove");
        let cross_src = seed_source(&store, other_company, &due_company_source()).await;
        assert_ne!(cross_src, main_src);

        let hit = store
            .get_company_skill_source_by_repository_ref(
                company_id,
                "https://github.com/owner/repo",
                Some("main"),
            )
            .await
            .expect("find main")
            .expect("main source found");
        assert_eq!(hit.id, main_src);
        // NULL tracking matches only NULL.
        let hit_null = store
            .get_company_skill_source_by_repository_ref(
                company_id,
                "https://github.com/owner/nullref",
                None,
            )
            .await
            .expect("find null ref")
            .expect("null-ref source found");
        assert_eq!(hit_null.id, null_src);
        assert!(
            store
                .get_company_skill_source_by_repository_ref(
                    company_id,
                    "https://github.com/owner/nullref",
                    Some("main"),
                )
                .await
                .expect("find mismatched tracking")
                .is_none()
        );
        // Removed source invisible; cross-company invisible.
        assert!(
            store
                .get_company_skill_source_by_repository_ref(
                    company_id,
                    "https://github.com/owner/removedref",
                    Some("main"),
                )
                .await
                .expect("find removed")
                .is_none()
        );
        let cross = store
            .get_company_skill_source_by_repository_ref(
                other_company,
                "https://github.com/owner/repo",
                Some("main"),
            )
            .await
            .expect("find cross")
            .expect("cross-company own source found");
        assert_eq!(cross.id, cross_src);
        assert!(
            store
                .get_company_skill_source_by_repository_ref(
                    company_id,
                    "https://github.com/owner/absent",
                    Some("main"),
                )
                .await
                .expect("find absent")
                .is_none()
        );
    });
}

async fn seed_waiting(
    store: &Store,
    company_id: Uuid,
    project_id: Uuid,
    workspace_id: Uuid,
    repository_url: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_skill_sources (id, company_id, project_id, \
         workspace_id, source_id, repository_url, tracking_ref, active, \
         status, last_error, created_at) \
         VALUES (?, ?, ?, ?, NULL, ?, 'HEAD', 0, 'pending', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(workspace_id.to_string())
    .bind(repository_url)
    .bind(WAIT)
    .bind(NOW)
    .execute(store.pool())
    .await
    .expect("seed waiting");
    id
}

async fn seed_workspace(
    store: &Store,
    company_id: Uuid,
    project_id: Uuid,
    name: &str,
    repo_url: &str,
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
    .bind(NOW)
    .bind(NOW)
    .execute(store.pool())
    .await
    .expect("seed workspace");
    id
}

type WaitingRow = (i64, Option<String>);

async fn waiting_row(store: &Store, binding_id: Uuid) -> WaitingRow {
    sqlx::query_as("SELECT active, last_error FROM project_skill_sources WHERE id = ?")
        .bind(binding_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("waiting row")
}

#[test]
fn admit_caps_regression_company_cap_and_project_leapfrog() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        // Company cap: 100 active source-less fillers block admit.
        let company_id = make_company(&store, "P42R").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        for _ in 0..100 {
            let filler = seed_binding(
                &store,
                company_id,
                project_id,
                Some("https://github.com/owner/filler"),
                Some("HEAD"),
            )
            .await;
            sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
                .bind(FUTURE)
                .bind(filler.to_string())
                .execute(store.pool())
                .await
                .expect("park filler");
        }
        let ws = seed_workspace(
            &store,
            company_id,
            project_id,
            "WS",
            "https://github.com/owner/waitrepo",
        )
        .await;
        let waiting_id = seed_waiting(
            &store,
            company_id,
            project_id,
            ws,
            "https://github.com/owner/waitrepo",
        )
        .await;
        let claimed = store
            .claim_pending_skill_source_bindings(company_id, 0, NOW, LEASE_EXP)
            .await
            .expect("claim budget 0");
        assert_eq!(claimed.len(), 0);
        assert_eq!(
            waiting_row(&store, waiting_id).await,
            (0, Some(WAIT.to_owned())),
            "company cap blocks admit; WAIT stamp fields only change"
        );

        // Project leapfrog: project A at its 20 cap is skipped;
        // project B's waiting row admits (budget 0 still admits).
        let company2 = make_company(&store, "P42R2").await;
        let project_a = make_project(&store, company2, "ProjA").await;
        let project_b = make_project(&store, company2, "ProjB").await;
        for _ in 0..20 {
            let filler = seed_binding(
                &store,
                company2,
                project_a,
                Some("https://github.com/owner/fillera"),
                Some("HEAD"),
            )
            .await;
            sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
                .bind(FUTURE)
                .bind(filler.to_string())
                .execute(store.pool())
                .await
                .expect("park filler a");
        }
        let ws_a = seed_workspace(
            &store,
            company2,
            project_a,
            "WSA",
            "https://github.com/owner/wa",
        )
        .await;
        let waiting_a = seed_waiting(
            &store,
            company2,
            project_a,
            ws_a,
            "https://github.com/owner/wa",
        )
        .await;
        let ws_b = seed_workspace(
            &store,
            company2,
            project_b,
            "WSB",
            "https://github.com/owner/wb",
        )
        .await;
        let waiting_b = seed_waiting(
            &store,
            company2,
            project_b,
            ws_b,
            "https://github.com/owner/wb",
        )
        .await;
        let claimed_b = store
            .claim_pending_skill_source_bindings(company2, 0, NOW, LEASE_EXP)
            .await
            .expect("claim budget 0 leapfrog");
        assert_eq!(claimed_b.len(), 0);
        assert_eq!(
            waiting_row(&store, waiting_a).await,
            (0, Some(WAIT.to_owned())),
            "full project skipped"
        );
        assert_eq!(
            waiting_row(&store, waiting_b).await,
            (1, None),
            "other project leapfrogs the cap"
        );
    });
}

#[test]
fn repend_clears_lease_stale_token_dead_gapfix_f1() {
    // GAP-FIX REV-security F1: re-pending a source-less
    // binding through adopt clears the worker lease, so
    // an in-flight claim holding the pre-repend snapshot
    // token matches zero rows afterwards and the row is
    // immediately re-claimable under a fresh token.
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P42RP").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project_id,
            "WS",
            "https://github.com/owner/repo",
        )
        .await;
        let binding_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO project_skill_sources (id, company_id, project_id, \
             workspace_id, source_id, repository_url, tracking_ref, active, \
             status, next_sync_at, lease_token, lease_expires_at, \
             failure_count, last_error, created_at) \
             VALUES (?, ?, ?, ?, NULL, 'https://github.com/owner/repo', \
             'HEAD', 1, 'pending', ?, 'tok-stale', ?, 3, 'old error', ?)",
        )
        .bind(binding_id.to_string())
        .bind(company_id.to_string())
        .bind(project_id.to_string())
        .bind(workspace_id.to_string())
        .bind(PAST)
        .bind(FUTURE)
        .bind(PAST)
        .execute(store.pool())
        .await
        .expect("seed claimed binding");

        let setup = ProjectSkillSourceSetup {
            refresh_user_id: Some("board-user-1".to_owned()),
            refresh_agent_id: None,
            refresh_local_trusted: true,
            connection_id: None,
            refresh_grant_id: None,
        };
        let adopted = store
            .adopt_project_skill_source(
                company_id,
                workspace_id,
                &setup,
                &AuthorizationInputs::default(),
                &mut |_: &AdoptProjectAuth| Ok(()),
            )
            .await
            .expect("adopt re-pend");
        assert_eq!(adopted, binding_id);
        assert_eq!(
            binding_lease(&store, binding_id).await,
            (None, None, "pending".to_owned(), 0),
            "re-pend clears the stale lease and resets failures"
        );

        // The stale token is dead: its error stamp is a no-op.
        store
            .write_claimed_skill_source_binding_error(
                company_id,
                binding_id,
                "tok-stale",
                "stale write",
                NEXT,
            )
            .await
            .expect("stale stamp");
        let row: (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT lease_token, last_error FROM project_skill_sources WHERE id = ?",
        )
        .bind(binding_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("binding row");
        assert_eq!(row, (None, None), "stale token matched zero rows");

        // And the row re-claims immediately (the seeded
        // FUTURE expiry would have blocked the claim had
        // the lease survived the re-pend).
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
            .bind(PAST)
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .expect("make due");
        let claimed = store
            .claim_pending_skill_source_bindings(company_id, 10, NOW, LEASE_EXP)
            .await
            .expect("claim");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].auth.binding_id, binding_id);
        assert_ne!(claimed[0].lease_token, "tok-stale");
    });
}

/// Upstream `skill-source-sync.ts:235-238`: the source is compared with the
/// scan under its lock, so a change after the worker's lookup never links.
#[test]
fn link_rechecks_source_provenance_under_lock() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43P").await;
        let project_id = make_project(&store, company_id, "Proj").await;
        let url = "https://github.com/owner/repo";
        let binding_id =
            seed_binding(&store, company_id, project_id, Some(url), Some("HEAD")).await;
        let source_id = seed_source(&store, company_id, &due_company_source()).await;
        sqlx::query(
            "UPDATE company_skill_sources \
             SET repository_url = ?, tracking_ref = 'HEAD', repository_id = NULL WHERE id = ?",
        )
        .bind(url)
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("legacy source");
        let token = store
            .claim_pending_skill_source_bindings(company_id, 10, NOW, FUTURE)
            .await
            .expect("claim")[0]
            .lease_token
            .clone();
        let link = async || {
            let expected = SkillSourceProvenance {
                repository_url: "https://github.com/Owner/Repo",
                tracking_ref: Some("HEAD"),
                repository_id: "7",
            };
            store
                .link_claimed_skill_source_binding_and_settle(
                    company_id,
                    binding_id,
                    &token,
                    source_id,
                    Some(&expected),
                    None,
                    None,
                )
                .await
        };
        for (change, undo) in [
            ("repository_id = '8'", "repository_id = NULL"),
            ("tracking_ref = 'dev'", "tracking_ref = 'HEAD'"),
            (
                "repository_url = 'https://github.com/owner/other'",
                "repository_url = 'https://github.com/owner/repo'",
            ),
        ] {
            let set = async |assignment: &str| {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE company_skill_sources SET {assignment} WHERE id = ?"
                )))
                .bind(source_id.to_string())
                .execute(store.pool())
                .await
                .expect("change source");
            };
            set(change).await;
            match link().await {
                Err(StoreError::Conflict(message)) => assert_eq!(
                    message,
                    "Source repository or branch changed during import. Retry from Skills.",
                    "{change}"
                ),
                other => panic!("{change}: expected a conflict, got {other:?}"),
            }
            assert_eq!(
                binding_lease(&store, binding_id).await.0.as_deref(),
                Some(token.as_str()),
                "{change}: the claim stays with its holder"
            );
            set(undo).await;
        }
        assert!(link().await.expect("unchanged source links"));
    });
}
