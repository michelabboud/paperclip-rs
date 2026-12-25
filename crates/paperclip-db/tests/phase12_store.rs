//! Phase 12 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase12-contract.md` S2-S6;
//! migrations 0035-0037).
//!
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself (plus one staged-migration rebuild test
//! that applies 0001-0036 from disk, seeds the 0019 shape, then
//! applies 0037). Route-level gates are server-lane tests;
//! these pin store semantics: invite/join CAS, membership +
//! grants, board keys, widened secrets, annotation rebuild +
//! case vertical, atomic import with projects, inventory-aware
//! skill publish, and the `assign_issue` decision executor.

use std::collections::BTreeMap;
use std::future::Future;

use paperclip_db::{NewIssue, NewSecret, Store, StoreError};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company, Issue, IssuePriority};
use serde_json::{Value, json};
use sqlx::Executor as _;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn make_company(store: &Store, prefix: &str) -> Company {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> Agent {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("create agent")
}

async fn make_issue(store: &Store, company_id: Uuid, title: &str, agent: Option<Uuid>) -> Issue {
    store
        .create_issue(
            company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: agent,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("create issue")
}

async fn seed_run(store: &Store, company_id: Uuid, agent_id: Uuid, issue_id: Option<Uuid>) -> Uuid {
    let id = Uuid::now_v7();
    let stamp = "2026-01-01T00:00:00.000Z";
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
         context_snapshot, created_at, updated_at) VALUES (?, ?, ?, ?, ?, 'running', ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(if issue_id.is_some() {
        "issue"
    } else {
        "company"
    })
    .bind(issue_id.map(|u| u.to_string()))
    .bind(json!({ "origin": "test" }).to_string())
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

fn hours_from_now(hours: i64) -> time::OffsetDateTime {
    paperclip_domain::now() + time::Duration::hours(hours)
}

async fn make_case(store: &Store, company_id: Uuid, agent_id: Uuid, key: &str) -> Uuid {
    let (case, _) = store
        .create_case_upsert(
            company_id,
            &json!({
                "caseType": "incident",
                "key": key,
                "title": "Outage",
                "createdByAgentId": agent_id.to_string(),
            }),
        )
        .await
        .expect("create case");
    Uuid::parse_str(case["id"].as_str().expect("case id")).expect("uuid")
}

async fn seed_case_document(store: &Store, company_id: Uuid, case_id: Uuid, key: &str) -> Uuid {
    let id = Uuid::now_v7();
    let stamp = "2026-01-01T00:00:00.000Z";
    sqlx::query(
        "INSERT INTO documents (id, company_id, latest_body, created_at, updated_at) \
         VALUES (?, ?, 'body', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await
    .expect("seed document");
    sqlx::query(
        "INSERT INTO case_documents (id, company_id, case_id, document_id, key, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company_id.to_string())
    .bind(case_id.to_string())
    .bind(id.to_string())
    .bind(key)
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await
    .expect("seed case document");
    id
}

// -- S2 invites (0035) ---------------------------------------------------

#[test]
fn invite_lifecycle_cas_and_states() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "IA").await;
        let invite = store
            .create_invite(
                Some(company.id),
                "company_join",
                "hash-1",
                "both",
                Some(&json!({ "role": "engineer" })),
                hours_from_now(72),
                Some("user-1"),
            )
            .await
            .expect("create invite");
        // Projection never carries the token hash.
        assert!(invite.get("tokenHash").is_none(), "{invite}");
        let invite_id: Uuid = Uuid::parse_str(invite["id"].as_str().expect("id")).expect("uuid");
        let by_hash = store
            .get_invite_by_token_hash("hash-1")
            .await
            .expect("by hash")
            .expect("row");
        assert_eq!(by_hash["id"], invite["id"]);
        assert_eq!(by_hash["defaultsPayload"], json!({ "role": "engineer" }));
        assert!(
            store
                .get_invite_by_token_hash("nope")
                .await
                .expect("absent")
                .is_none()
        );
        // Duplicate token hash -> Conflict.
        let dup = store
            .create_invite(
                Some(company.id),
                "company_join",
                "hash-1",
                "both",
                None,
                hours_from_now(72),
                None,
            )
            .await
            .expect_err("duplicate hash");
        assert!(matches!(dup, StoreError::Conflict(_)), "{dup:?}");
        // Pending state lists it; expired state does not.
        let pending = store
            .list_company_invites(company.id, Some("pending"), 50, 0)
            .await
            .expect("pending");
        assert_eq!(pending.len(), 1);
        let expired_old = store
            .create_invite(
                Some(company.id),
                "company_join",
                "hash-old",
                "human",
                None,
                hours_from_now(-1),
                None,
            )
            .await
            .expect("create expired");
        let expired = store
            .list_company_invites(company.id, Some("expired"), 50, 0)
            .await
            .expect("expired");
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0]["id"], expired_old["id"]);
        // Accept CAS: exactly one winner; revoked/expired never win.
        assert!(store.accept_invite_cas(invite_id).await.expect("accept"));
        assert!(!store.accept_invite_cas(invite_id).await.expect("re-accept"));
        let old_id: Uuid = Uuid::parse_str(expired_old["id"].as_str().expect("id")).expect("uuid");
        assert!(
            !store
                .accept_invite_cas(old_id)
                .await
                .expect("expired accept")
        );
        // Revoke after accept -> Conflict; revoke live -> stamped.
        let conflict = store
            .revoke_invite(invite_id)
            .await
            .expect_err("revoke accepted");
        assert!(matches!(conflict, StoreError::Conflict(_)), "{conflict:?}");
        let third = store
            .create_invite(
                Some(company.id),
                "company_join",
                "hash-3",
                "both",
                None,
                hours_from_now(24),
                None,
            )
            .await
            .expect("third");
        let third_id: Uuid = Uuid::parse_str(third["id"].as_str().expect("id")).expect("uuid");
        let revoked = store.revoke_invite(third_id).await.expect("revoke");
        assert!(revoked["revokedAt"].is_string(), "{revoked}");
        assert!(
            !store
                .accept_invite_cas(third_id)
                .await
                .expect("revoked accept")
        );
        // Idempotent re-revoke returns the row; missing is NotFound.
        let again = store.revoke_invite(third_id).await.expect("re-revoke");
        assert_eq!(again["revokedAt"], revoked["revokedAt"]);
        let missing = store
            .revoke_invite(Uuid::now_v7())
            .await
            .expect_err("missing");
        assert!(matches!(missing, StoreError::NotFound(_)), "{missing:?}");
        let accepted = store
            .list_company_invites(company.id, Some("accepted"), 50, 0)
            .await
            .expect("accepted");
        assert_eq!(accepted.len(), 1);
    });
}

// -- S2 join requests (0035) ---------------------------------------------

#[test]
fn join_request_approve_claim_and_reject_cas() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "JA").await;
        let make_invite = |hash: &'static str| {
            let store = store.clone();
            let company_id = company.id;
            async move {
                store
                    .create_invite(
                        Some(company_id),
                        "company_join",
                        hash,
                        "both",
                        None,
                        hours_from_now(72),
                        Some("user-1"),
                    )
                    .await
                    .expect("invite")
            }
        };
        let invite = make_invite("jhash-1").await;
        let invite_id = Uuid::parse_str(invite["id"].as_str().expect("id")).expect("uuid");
        let request = store
            .create_join_request(
                invite_id,
                company.id,
                "human",
                "127.0.0.1",
                Some("user-9"),
                Some("Person@Example.com"),
                None,
                None,
                None,
                None,
            )
            .await
            .expect("join request");
        assert_eq!(request["status"], json!("pending_approval"));
        let request_id: Uuid = Uuid::parse_str(request["id"].as_str().expect("id")).expect("uuid");
        // One pending human request per (company,user) and per
        // lower(email): a second invite for the same human is a
        // Conflict at the partial uniques.
        let invite2 = make_invite("jhash-2").await;
        let invite2_id = Uuid::parse_str(invite2["id"].as_str().expect("id")).expect("uuid");
        let dup = store
            .create_join_request(
                invite2_id,
                company.id,
                "human",
                "127.0.0.1",
                Some("user-9"),
                Some("other@example.com"),
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("duplicate pending human");
        assert!(matches!(dup, StoreError::Conflict(_)), "{dup:?}");
        // Approve CAS attaches the claim secret; replay loses.
        assert!(
            store
                .update_join_request_status_cas(
                    request_id,
                    "pending_approval",
                    "approved",
                    Some("user-1"),
                    Some("claim-hash"),
                    Some(hours_from_now(24)),
                    None,
                )
                .await
                .expect("approve")
        );
        assert!(
            !store
                .update_join_request_status_cas(
                    request_id,
                    "pending_approval",
                    "approved",
                    Some("user-1"),
                    None,
                    None,
                    None,
                )
                .await
                .expect("re-approve")
        );
        let approved = store
            .get_join_request(request_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(approved["status"], json!("approved"));
        assert_eq!(approved["approvedByUserId"], json!("user-1"));
        assert_eq!(approved["claimSecretHash"], json!("claim-hash"));
        // Claim CAS: wrong hash loses, right hash wins exactly once.
        assert!(
            !store
                .claim_join_request_cas(request_id, "wrong-hash")
                .await
                .expect("wrong claim")
        );
        assert!(
            store
                .claim_join_request_cas(request_id, "claim-hash")
                .await
                .expect("claim")
        );
        assert!(
            !store
                .claim_join_request_cas(request_id, "claim-hash")
                .await
                .expect("replay claim")
        );
        // Reject path on a fresh agent request.
        let invite3 = make_invite("jhash-3").await;
        let invite3_id = Uuid::parse_str(invite3["id"].as_str().expect("id")).expect("uuid");
        let agent_request = store
            .create_join_request(
                invite3_id,
                company.id,
                "agent",
                "127.0.0.1",
                None,
                None,
                Some("Helpful Bot"),
                Some("process"),
                None,
                None,
            )
            .await
            .expect("agent request");
        let agent_request_id: Uuid =
            Uuid::parse_str(agent_request["id"].as_str().expect("id")).expect("uuid");
        assert!(
            store
                .update_join_request_status_cas(
                    agent_request_id,
                    "pending_approval",
                    "rejected",
                    Some("user-1"),
                    None,
                    None,
                    None,
                )
                .await
                .expect("reject")
        );
        let rejected = store
            .list_join_requests(company.id, Some("rejected"), Some("agent"), 50, 0)
            .await
            .expect("list rejected");
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0]["rejectedByUserId"], json!("user-1"));
        // Unsupported transition target is InvalidData.
        let bad = store
            .update_join_request_status_cas(
                agent_request_id,
                "rejected",
                "pending_approval",
                Some("user-1"),
                None,
                None,
                None,
            )
            .await
            .expect_err("bad transition");
        assert!(matches!(bad, StoreError::InvalidData(_, _)), "{bad:?}");
    });
}

// -- S2 memberships, grants, users, board keys ---------------------------

#[test]
fn membership_grants_users_and_board_keys() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "MA").await;
        let user = store
            .create_user("Ada Admin", "ada@example.com", None)
            .await
            .expect("user");
        let agent = make_agent(&store, company.id, "Worker").await;
        // ensure: create -> role set; re-ensure without role keeps
        // it; with role overwrites; archived reactivates.
        let member = store
            .ensure_membership(company.id, "user", &user.id.to_string(), Some("editor"))
            .await
            .expect("ensure");
        assert_eq!(member["membershipRole"], json!("editor"));
        assert_eq!(member["userName"], json!("Ada Admin"));
        assert_eq!(member["userEmail"], json!("ada@example.com"));
        assert_eq!(member["status"], json!("active"));
        let member_id: Uuid = Uuid::parse_str(member["id"].as_str().expect("id")).expect("uuid");
        let kept = store
            .ensure_membership(company.id, "user", &user.id.to_string(), None)
            .await
            .expect("ensure keep");
        assert_eq!(kept["membershipRole"], json!("editor"));
        let agent_member = store
            .ensure_membership(company.id, "agent", &agent.id.to_string(), None)
            .await
            .expect("ensure agent");
        assert_eq!(agent_member["agentName"], json!("Worker"));
        assert!(agent_member["userName"].is_null());
        // Grants: replace semantics + key order.
        let grants = store
            .set_principal_grants(
                company.id,
                "user",
                &user.id.to_string(),
                &[
                    ("issues:write".to_owned(), None),
                    (
                        "secrets:read".to_owned(),
                        Some(json!({ "scope": "company" })),
                    ),
                ],
                Some("user-1"),
            )
            .await
            .expect("set grants");
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0]["permissionKey"], json!("issues:write"));
        assert_eq!(grants[1]["scope"], json!({ "scope": "company" }));
        // update_member_tx: role change + grant replace atomically.
        let updated = store
            .update_member_tx(
                company.id,
                member_id,
                &json!({ "membershipRole": "admin" }),
                Some(&[("tasks:assign".to_owned(), None)]),
                Some("user-1"),
            )
            .await
            .expect("update member");
        assert_eq!(updated["membershipRole"], json!("admin"));
        let after = store
            .list_principal_grants(company.id, "user", &user.id.to_string())
            .await
            .expect("grants after");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0]["permissionKey"], json!("tasks:assign"));
        // Null role clears; status null refused.
        let cleared = store
            .update_member_tx(
                company.id,
                member_id,
                &json!({ "membershipRole": null }),
                None,
                None,
            )
            .await
            .expect("clear role");
        assert!(cleared["membershipRole"].is_null());
        let bad_status = store
            .update_member_tx(
                company.id,
                member_id,
                &json!({ "status": null }),
                None,
                None,
            )
            .await
            .expect_err("null status");
        assert!(
            matches!(bad_status, StoreError::InvalidData(_, _)),
            "{bad_status:?}"
        );
        // Archive wipes grants + membership status (one tx).
        let archived = store
            .archive_member_tx(company.id, member_id)
            .await
            .expect("archive");
        assert_eq!(archived["status"], json!("archived"));
        assert!(
            store
                .list_principal_grants(company.id, "user", &user.id.to_string())
                .await
                .expect("grants archived")
                .is_empty()
        );
        // Company-access switch reactivates/archives.
        assert!(
            store
                .set_user_company_access_tx(user.id, company.id, true)
                .await
                .expect("access on")
        );
        assert!(
            !store
                .set_user_company_access_tx(user.id, company.id, false)
                .await
                .expect("access off")
        );
        let members = store
            .list_company_members(company.id, None, 50, 0)
            .await
            .expect("members");
        assert_eq!(members.len(), 2);
        // User search + multi-admin (0035 dropped the unique index).
        let second = store
            .create_user("Bob Builder", "bob@example.com", None)
            .await
            .expect("second user");
        let hits = store.list_users_search("ADA", 50).await.expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, user.id);
        assert_eq!(store.count_instance_admins().await.expect("admins"), 0);
        assert!(store.claim_first_admin(user.id).await.expect("first admin"));
        let promoted = store
            .set_user_instance_admin(second.id, true)
            .await
            .expect("second admin");
        assert!(promoted.is_instance_admin);
        assert_eq!(store.count_instance_admins().await.expect("admins"), 2);
        assert!(
            !store
                .claim_first_admin(second.id)
                .await
                .expect("claim taken")
        );
        let demoted = store
            .set_user_instance_admin(second.id, false)
            .await
            .expect("demote");
        assert!(!demoted.is_instance_admin);
        // Board keys: create/list/revoke, no keyHash projection.
        let key = store
            .create_board_key(
                user.id,
                Some(company.id),
                "cli",
                "key-hash-1",
                Some("[\"issues:read\"]"),
                Some("operator"),
                None,
            )
            .await
            .expect("board key");
        assert!(key.get("keyHash").is_none(), "{key}");
        assert_eq!(key["lockedProfile"], json!("operator"));
        assert_eq!(key["scopes"], json!(["issues:read"]));
        let key_id: Uuid = Uuid::parse_str(key["id"].as_str().expect("id")).expect("uuid");
        let listed = store
            .list_board_keys(Some(user.id), None, false)
            .await
            .expect("list keys");
        assert_eq!(listed.len(), 1);
        let revoked = store.revoke_board_key(key_id).await.expect("revoke key");
        assert!(revoked["revokedAt"].is_string());
        assert!(
            store
                .list_board_keys(Some(user.id), None, false)
                .await
                .expect("live keys")
                .is_empty()
        );
        assert_eq!(
            store
                .list_board_keys(Some(user.id), None, true)
                .await
                .expect("all keys")
                .len(),
            1
        );
        let missing = store
            .revoke_board_key(Uuid::now_v7())
            .await
            .expect_err("missing key");
        assert!(matches!(missing, StoreError::NotFound(_)), "{missing:?}");
    });
}

// -- S3 widened secrets (0036) -------------------------------------------

fn wide_secret(company_id: Uuid, scope: &str) -> NewSecret {
    NewSecret {
        company_id,
        name: "API_TOKEN".to_owned(),
        key: None,
        scope: scope.to_owned(),
        ciphertext: "cipher-v1".to_owned(),
        created_by_user_id: Some("user-1".to_owned()),
        provider: None,
        description: None,
        external_ref: None,
        provider_config_id: None,
        owner_user_id: None,
        user_secret_definition_id: None,
        owner_agent_id: None,
        owner_project_id: None,
        owner_plugin_id: None,
        value_sha256: "val-v1".to_owned(),
        fingerprint_sha256: "fp-v1".to_owned(),
    }
}

#[test]
fn widened_secret_create_rotate_and_metadata() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "SC").await;
        // Company scope happy path: key defaults to name, v1 row.
        let row = store
            .create_secret_wide(wide_secret(company.id, "company"))
            .await
            .expect("wide create");
        assert_eq!(row.key, "API_TOKEN");
        assert_eq!(row.provider, "local_encrypted");
        assert_eq!(row.version, 1);
        let versions = store.list_secret_versions(row.id).await.expect("versions");
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0]["status"], json!("current"));
        assert_eq!(versions[0]["valueSha256"], json!("val-v1"));
        assert!(versions[0].get("material").is_none(), "{versions:?}");
        let by_key = store
            .get_secret_by_key(company.id, "API_TOKEN", "company")
            .await
            .expect("by key")
            .expect("row");
        assert_eq!(by_key.id, row.id);
        // Scope shapes: company+owner, user w/o owner, instance,
        // bad provider all refuse InvalidData.
        let mut with_owner = wide_secret(company.id, "company");
        with_owner.name = "OTHER".to_owned();
        with_owner.owner_user_id = Some("user-9".to_owned());
        let bad = store
            .create_secret_wide(with_owner)
            .await
            .expect_err("company+owner");
        assert!(matches!(bad, StoreError::InvalidData(_, _)), "{bad:?}");
        let no_owner = store
            .create_secret_wide(wide_secret(company.id, "user"))
            .await
            .expect_err("user w/o owner");
        assert!(
            matches!(no_owner, StoreError::InvalidData(_, _)),
            "{no_owner:?}"
        );
        let mut user_row = wide_secret(company.id, "user");
        user_row.name = "PERSONAL".to_owned();
        user_row.owner_user_id = Some("user-9".to_owned());
        let owned = store
            .create_secret_wide(user_row)
            .await
            .expect("user create");
        assert_eq!(owned.owner_user_id.as_deref(), Some("user-9"));
        let mut instance = wide_secret(company.id, "instance");
        instance.name = "INST".to_owned();
        let refused = store
            .create_secret_wide(instance)
            .await
            .expect_err("instance");
        assert!(
            matches!(refused, StoreError::InvalidData(_, _)),
            "{refused:?}"
        );
        let mut aws = wide_secret(company.id, "company");
        aws.name = "AWSKEY".to_owned();
        aws.provider = Some("aws".to_owned());
        let unsupported = store
            .create_secret_wide(aws)
            .await
            .expect_err("aws provider");
        assert!(
            matches!(unsupported, StoreError::InvalidData(_, _)),
            "{unsupported:?}"
        );
        // Rotate: version bump, superseded+current, stamps.
        let rotated = store
            .rotate_secret(row.id, "cipher-v2", "val-v2", "fp-v2", Some("user-1"), None)
            .await
            .expect("rotate");
        assert_eq!(rotated.version, 2);
        assert_eq!(rotated.ciphertext, "cipher-v2");
        assert!(rotated.last_rotated_at.is_some());
        let versions = store.list_secret_versions(row.id).await.expect("versions");
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0]["version"], json!(2));
        assert_eq!(versions[0]["status"], json!("current"));
        assert_eq!(versions[1]["version"], json!(1));
        assert_eq!(versions[1]["status"], json!("superseded"));
        // Metadata patch never touches ciphertext/version.
        let patched = store
            .update_secret_metadata(
                row.id,
                &json!({ "description": "rotated monthly", "status": "active" }),
            )
            .await
            .expect("metadata patch");
        assert_eq!(patched.description.as_deref(), Some("rotated monthly"));
        assert_eq!(patched.ciphertext, "cipher-v2");
        assert_eq!(patched.version, 2);
        // Owner patch on a company row violates the shape.
        let shape = store
            .update_secret_metadata(row.id, &json!({ "ownerUserId": "user-9" }))
            .await
            .expect_err("owner patch");
        assert!(matches!(shape, StoreError::InvalidData(_, _)), "{shape:?}");
        // Resolve stamp.
        store.touch_secret_resolved(row.id).await.expect("touch");
        let touched = store.get_secret(row.id).await.expect("read").expect("row");
        assert!(touched.last_resolved_at.is_some());
        // Legacy insert still lands key=name (catalog readable).
        let legacy_id = store
            .create_secret(company.id, "LEGACY", "company", "ct", None)
            .await
            .expect("legacy create");
        let legacy = store
            .get_secret(legacy_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(legacy.key, "LEGACY");
        assert!(
            store
                .get_secret_by_key(company.id, "LEGACY", "company")
                .await
                .expect("legacy by key")
                .is_some()
        );
    });
}

#[test]
fn legacy_create_secret_enforces_owner_shape() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "LGCY").await;
        // User scope without a creator refuses (pre-fix bypass).
        let refused = store
            .create_secret(company.id, "PERSONAL", "user", "ct", None)
            .await
            .expect_err("user w/o creator");
        assert!(
            matches!(refused, StoreError::InvalidData(_, _)),
            "{refused:?}"
        );
        let refused_blank = store
            .create_secret(company.id, "PERSONAL", "user", "ct", Some("  "))
            .await
            .expect_err("user blank creator");
        assert!(
            matches!(refused_blank, StoreError::InvalidData(_, _)),
            "{refused_blank:?}"
        );
        // With a creator, the creator is stamped as owner.
        let owned_id = store
            .create_secret(company.id, "PERSONAL", "user", "ct", Some("user-9"))
            .await
            .expect("owned legacy create");
        let owned = store
            .get_secret(owned_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(owned.owner_user_id.as_deref(), Some("user-9"));
        // Company scope stamps no owner; unknown scope refuses.
        let company_id = store
            .create_secret(company.id, "SHARED", "company", "ct", Some("user-9"))
            .await
            .expect("company legacy create");
        let shared = store
            .get_secret(company_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(shared.owner_user_id, None);
        let refused_scope = store
            .create_secret(company.id, "INST", "instance", "ct", Some("user-9"))
            .await
            .expect_err("instance scope");
        assert!(
            matches!(refused_scope, StoreError::InvalidData(_, _)),
            "{refused_scope:?}"
        );
    });
}

// -- S4 case annotations (0037) -------------------------------------------

#[test]
fn case_annotation_vertical_and_owner_xor() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "CA").await;
        let agent = make_agent(&store, company.id, "Author").await;
        let case_id = make_case(&store, company.id, agent.id, "case-1").await;
        let document_id = seed_case_document(&store, company.id, case_id, "notes").await;
        // XOR enforcement at the store boundary.
        let neither = store
            .create_annotation_thread(&json!({
                "companyId": company.id.to_string(),
                "documentId": document_id.to_string(),
                "baseRevisionNumber": 1,
            }))
            .await
            .expect_err("neither owner");
        assert!(
            matches!(neither, StoreError::InvalidData(_, _)),
            "{neither:?}"
        );
        let issue = make_issue(&store, company.id, "Owner issue", Some(agent.id)).await;
        let both = store
            .create_annotation_thread(&json!({
                "companyId": company.id.to_string(),
                "issueId": issue.id.to_string(),
                "caseId": case_id.to_string(),
                "documentId": document_id.to_string(),
                "baseRevisionNumber": 1,
            }))
            .await
            .expect_err("both owners");
        assert!(matches!(both, StoreError::InvalidData(_, _)), "{both:?}");
        // Case-owned thread + comment stamps.
        let thread = store
            .create_annotation_thread(&json!({
                "companyId": company.id.to_string(),
                "caseId": case_id.to_string(),
                "documentId": document_id.to_string(),
                "baseRevisionNumber": 1,
                "anchorSelector": { "quote": { "exact": "hello" } },
                "createdByAgentId": agent.id.to_string(),
            }))
            .await
            .expect("case thread");
        assert!(thread["issueId"].is_null(), "{thread}");
        assert_eq!(thread["caseId"], json!(case_id.to_string()));
        let thread_id: Uuid = Uuid::parse_str(thread["id"].as_str().expect("id")).expect("uuid");
        let comment = store
            .add_annotation_comment(&json!({
                "companyId": company.id.to_string(),
                "threadId": thread_id.to_string(),
                "body": "case note",
                "authorAgentId": agent.id.to_string(),
            }))
            .await
            .expect("case comment");
        assert_eq!(comment["authorType"], json!("agent"));
        assert_eq!(comment["caseId"], json!(case_id.to_string()));
        assert_eq!(comment["documentId"], json!(document_id.to_string()));
        assert!(comment["issueId"].is_null());
        // Assertions that disagree with the thread refuse.
        let mismatch = store
            .add_annotation_comment(&json!({
                "companyId": company.id.to_string(),
                "threadId": thread_id.to_string(),
                "body": "wrong owner",
                "authorUserId": "user-1",
                "issueId": issue.id.to_string(),
            }))
            .await
            .expect_err("owner mismatch");
        assert!(
            matches!(mismatch, StoreError::InvalidData(_, _)),
            "{mismatch:?}"
        );
        let wrong_type = store
            .add_annotation_comment(&json!({
                "companyId": company.id.to_string(),
                "threadId": thread_id.to_string(),
                "body": "wrong type",
                "authorUserId": "user-1",
                "authorType": "agent",
            }))
            .await
            .expect_err("authorType mismatch");
        assert!(
            matches!(wrong_type, StoreError::InvalidData(_, _)),
            "{wrong_type:?}"
        );
        // Case list (DESC) + open list; issue list stays empty.
        let listed = store
            .list_case_annotation_threads(company.id, case_id, document_id, None, true)
            .await
            .expect("case list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["comments"][0]["body"], json!("case note"));
        assert_eq!(listed[0]["comments"][0]["authorType"], json!("agent"));
        let open = store
            .list_open_case_annotation_threads(company.id, case_id, document_id)
            .await
            .expect("open case");
        assert_eq!(open.len(), 1);
        assert!(
            store
                .list_annotation_threads(company.id, issue.id, document_id, None, false)
                .await
                .expect("issue list")
                .is_empty()
        );
        // Reaction changed-signal: new=true, repeat=false,
        // remove=true, remove-again=false, revive=true.
        let comment_id: Uuid = Uuid::parse_str(comment["id"].as_str().expect("id")).expect("uuid");
        assert!(
            store
                .set_annotation_reaction(company.id, comment_id, "done", "user", "user-1", true)
                .await
                .expect("react")
        );
        assert!(
            !store
                .set_annotation_reaction(company.id, comment_id, "done", "user", "user-1", true)
                .await
                .expect("re-react")
        );
        assert!(
            store
                .set_annotation_reaction(company.id, comment_id, "done", "user", "user-1", false)
                .await
                .expect("unreact")
        );
        assert!(
            !store
                .set_annotation_reaction(company.id, comment_id, "done", "user", "user-1", false)
                .await
                .expect("re-unreact")
        );
        assert!(
            store
                .set_annotation_reaction(company.id, comment_id, "done", "user", "user-1", true)
                .await
                .expect("revive")
        );
        // Issue-owned back-compat: authorType derives, issueId kept.
        let issue_doc = seed_case_document(&store, company.id, case_id, "issue-doc").await;
        let _ = issue_doc;
        let issue_thread = store
            .create_annotation_thread(&json!({
                "companyId": company.id.to_string(),
                "issueId": issue.id.to_string(),
                "documentId": document_id.to_string(),
                "baseRevisionNumber": 1,
            }))
            .await
            .expect("issue thread still works");
        assert_eq!(issue_thread["issueId"], json!(issue.id.to_string()));
        assert!(issue_thread["caseId"].is_null());
    });
}

#[test]
fn migration_0037_rebuild_preserves_issue_rows_and_checks() {
    run(async {
        sqlx::any::install_default_drivers();
        let pool = sqlx::any::AnyPoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&pool)
            .await
            .expect("fk on");
        let mut files: Vec<String> = std::fs::read_dir("migrations")
            .expect("migrations dir")
            .filter_map(|entry| {
                entry
                    .ok()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
            })
            .filter(|name| name.as_str() <= "0036_secrets_widening.sql")
            .collect();
        files.sort();
        assert_eq!(files.len(), 36, "{files:?}");
        for name in &files {
            let sql = std::fs::read_to_string(format!("migrations/{name}")).expect("read");
            pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str())))
                .await
                .expect("apply");
        }
        let company_id = Uuid::now_v7();
        let issue_id = Uuid::now_v7();
        let document_id = Uuid::now_v7();
        let thread_id = Uuid::now_v7();
        let comment_id = Uuid::now_v7();
        let stamp = "2026-01-01T00:00:00.000Z";
        for sql in [
            "INSERT INTO companies (id, name, issue_prefix, created_at, updated_at) \
             VALUES (?, 'Co', 'CO', ?, ?)",
            "INSERT INTO issues (id, company_id, title, created_at, updated_at) \
             VALUES (?, ?, 'T', ?, ?)",
            "INSERT INTO documents (id, company_id, latest_body, created_at, updated_at) \
             VALUES (?, ?, 'body', ?, ?)",
            "INSERT INTO document_annotation_threads (id, company_id, issue_id, document_id, \
             base_revision_number, created_at, updated_at) VALUES (?, ?, ?, ?, 1, ?, ?)",
            "INSERT INTO document_annotation_comments (id, company_id, thread_id, body, \
             author_agent_id, created_at, updated_at) VALUES (?, ?, ?, 'note', 'agent-x', ?, ?)",
            "INSERT INTO document_annotation_comment_reactions (id, company_id, comment_id, \
             reaction, actor_type, actor_id, created_at) \
             VALUES (?, ?, ?, 'done', 'user', 'user-1', ?)",
        ] {
            let mut query = sqlx::query(sql);
            query = match sql {
                s if s.starts_with("INSERT INTO companies") => {
                    query.bind(company_id.to_string()).bind(stamp).bind(stamp)
                }
                s if s.starts_with("INSERT INTO issues") => query
                    .bind(issue_id.to_string())
                    .bind(company_id.to_string())
                    .bind(stamp)
                    .bind(stamp),
                s if s.starts_with("INSERT INTO documents") => query
                    .bind(document_id.to_string())
                    .bind(company_id.to_string())
                    .bind(stamp)
                    .bind(stamp),
                s if s.contains("document_annotation_threads") => query
                    .bind(thread_id.to_string())
                    .bind(company_id.to_string())
                    .bind(issue_id.to_string())
                    .bind(document_id.to_string())
                    .bind(stamp)
                    .bind(stamp),
                s if s.contains("document_annotation_comments") => query
                    .bind(comment_id.to_string())
                    .bind(company_id.to_string())
                    .bind(thread_id.to_string())
                    .bind(stamp)
                    .bind(stamp),
                _ => query
                    .bind(Uuid::now_v7().to_string())
                    .bind(company_id.to_string())
                    .bind(comment_id.to_string())
                    .bind(stamp),
            };
            query.execute(&pool).await.expect("seed");
        }
        let sql37 =
            std::fs::read_to_string("migrations/0037_case_annotations.sql").expect("read 0037");
        pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql37.as_str())))
            .await
            .expect("apply 0037");
        // Rows survive; comment backfilled from its thread.
        let owner: Option<String> =
            sqlx::query_scalar("SELECT issue_id FROM document_annotation_comments WHERE id = ?")
                .bind(comment_id.to_string())
                .fetch_one(&pool)
                .await
                .expect("owner");
        assert_eq!(owner.as_deref(), Some(issue_id.to_string().as_str()));
        let author_type: String =
            sqlx::query_scalar("SELECT author_type FROM document_annotation_comments WHERE id = ?")
                .bind(comment_id.to_string())
                .fetch_one(&pool)
                .await
                .expect("author type");
        assert_eq!(author_type, "agent");
        let reactions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM document_annotation_comment_reactions WHERE comment_id = ?",
        )
        .bind(comment_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("reactions");
        assert_eq!(reactions, 1);
        let case_null: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM document_annotation_threads WHERE id = ? AND case_id IS NULL",
        )
        .bind(thread_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("thread");
        assert_eq!(case_null, 1);
        // CHECK rejects both-null and both-set owners.
        let both_null = sqlx::query(
            "INSERT INTO document_annotation_threads (id, company_id, document_id, \
             base_revision_number, created_at, updated_at) VALUES (?, ?, ?, 1, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company_id.to_string())
        .bind(document_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .execute(&pool)
        .await;
        assert!(both_null.is_err(), "{both_null:?}");
        let case_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO cases (id, company_id, case_number, identifier, case_type, \
             title, created_at, updated_at) VALUES (?, ?, 1, 'CO-1', 'incident', 'T', ?, ?)",
        )
        .bind(case_id.to_string())
        .bind(company_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .execute(&pool)
        .await
        .expect("seed case");
        let both_set = sqlx::query(
            "INSERT INTO document_annotation_threads (id, company_id, issue_id, case_id, \
             document_id, base_revision_number, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 1, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(case_id.to_string())
        .bind(document_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .execute(&pool)
        .await;
        assert!(both_set.is_err(), "{both_set:?}");
    });
}

// -- S5 import with projects ----------------------------------------------

#[test]
fn import_apply_projects_happy_skip_and_rollback() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "IP").await;
        let agents = vec![json!({
            "slug": "boss",
            "name": "Boss",
            "role": "ceo",
            "adapter_type": "process",
            "adapter_config": {},
        })];
        let mut ciphertexts = BTreeMap::new();
        ciphertexts.insert(
            "project:alpha\x1fTOKEN".to_owned(),
            "proj-cipher".to_owned(),
        );
        let projects = vec![json!({
            "slug": "alpha",
            "name": "Alpha",
            "description": "First",
            "icon": "rocket",
            "status": "planned",
            "lead_agent_slug": "boss",
            "env": { "MODE": "safe" },
            "env_bindings": {
                "TOKEN": { "kind": "secret", "secret_key": "project:alpha\u{1f}TOKEN" },
            },
            "workspaces": [
                { "key": "ws-main", "name": "Main", "cwd": "/tmp/ws", "is_primary": true },
            ],
            "execution_workspace_policy": { "defaultProjectWorkspaceKey": "ws-main" },
        })];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &agents,
                &projects,
                &[],
                &[],
                &ciphertexts,
            )
            .await
            .expect("apply with projects");
        assert_eq!(out["agents"][0]["action"], json!("created"));
        assert_eq!(out["projects"][0]["action"], json!("created"));
        assert_eq!(out["projects"][0]["name"], json!("Alpha"));
        let project_id: Uuid =
            Uuid::parse_str(out["projects"][0]["id"].as_str().expect("id")).expect("uuid");
        let boss_id = out["agents"][0]["id"].as_str().expect("boss id").to_owned();
        assert_eq!(out["projects"][0]["leadAgentId"], json!(boss_id));
        // Project row: plain env, status, hydrated policy.
        let project = store.get_project(project_id).await.expect("project");
        assert_eq!(project.status.as_str(), "planned");
        let env_text: String = sqlx::query_scalar("SELECT env FROM projects WHERE id = ?")
            .bind(project_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("env text");
        let env: Value = serde_json::from_str(&env_text).expect("env json");
        assert_eq!(env, json!({ "MODE": "safe" }));
        let policy = store
            .get_project_execution_policy(project_id)
            .await
            .expect("policy")
            .expect("policy row");
        let workspaces: Vec<Value> = sqlx::query_scalar::<_, String>(
            "SELECT id FROM project_workspaces WHERE project_id = ?",
        )
        .bind(project_id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("workspaces")
        .into_iter()
        .map(|id| json!(id))
        .collect();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(policy["defaultProjectWorkspaceId"], workspaces[0]);
        // Secret env minted a project binding.
        let binding_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM company_secret_bindings \
             WHERE company_id = ? AND target_type = 'project' AND target_id = ? \
             AND config_path = 'env.TOKEN'",
        )
        .bind(company.id.to_string())
        .bind(project_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("project bindings");
        assert_eq!(binding_count, 1);
        // Skip resolves the existing project in-tx.
        let skip = vec![json!({
            "slug": "alpha", "name": "Alpha", "action": "skip",
            "existing_project_id": project_id.to_string(),
        })];
        let out2 = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &skip,
                &[],
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect("skip apply");
        assert_eq!(out2["projects"][0]["action"], json!("skipped"));
        assert_eq!(out2["projects"][0]["id"], json!(project_id.to_string()));
        // Unresolved lead slug -> null + warning (no abort).
        let ghost = vec![json!({
            "slug": "beta", "name": "Beta", "lead_agent_slug": "ghost",
        })];
        let out3 = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &ghost,
                &[],
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect("ghost lead apply");
        assert!(out3["projects"][0]["leadAgentId"].is_null());
        assert!(out3["projects"][0]["leadWarning"].is_string(), "{out3}");
        // Bad explicit lead id aborts the WHOLE tx (agents too).
        let agents_before = store.list_agents(company.id).await.expect("agents before");
        let bad_projects = vec![json!({
            "slug": "gamma", "name": "Gamma",
            "lead_agent_id": Uuid::now_v7().to_string(),
        })];
        let bad_agents = vec![json!({
            "slug": "newbie", "name": "Newbie", "role": "engineer",
            "adapter_type": "process", "adapter_config": {},
        })];
        let aborted = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &bad_agents,
                &bad_projects,
                &[],
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect_err("bad lead aborts");
        assert!(
            matches!(aborted, StoreError::InvalidData(_, _)),
            "{aborted:?}"
        );
        let agents_after = store.list_agents(company.id).await.expect("agents after");
        assert_eq!(agents_after.len(), agents_before.len());
        assert_eq!(
            store
                .list_projects(company.id)
                .await
                .expect("projects")
                .len(),
            2
        );
        // import_agents_atomic delegate shape unchanged.
        let delegate = store
            .import_agents_atomic(company.id, &[], &BTreeMap::new())
            .await
            .expect("delegate");
        assert!(delegate.is_empty());
    });
}

// -- S6a skill file publish ------------------------------------------------

#[test]
fn skill_publish_snapshot_retention_and_occ() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "SK").await;
        let skill_id = store
            .insert_company_skill(company.id, "company/skills/demo", "Demo", "# Demo\nBody.")
            .await
            .expect("skill");
        // Fallback snapshot (pre-version) is single-file.
        let v1 = store
            .create_skill_version_snapshot(company.id, skill_id, None, "user", "user-1")
            .await
            .expect("snapshot v1");
        let v1_id: Uuid = Uuid::parse_str(v1["id"].as_str().expect("id")).expect("uuid");
        assert_eq!(v1["fileInventory"].as_array().expect("inventory").len(), 1);
        // Publish a second file: new revision, current flips.
        let v2 = store
            .publish_skill_file_version(
                company.id,
                skill_id,
                "scripts/run.sh",
                Some(&json!({ "kind": "script", "content": "echo hi" })),
                Some(v1_id),
                None,
                "user",
                "user-1",
            )
            .await
            .expect("publish run.sh");
        assert_eq!(v2["revisionNumber"], json!(2));
        let inv2 = v2["fileInventory"].as_array().expect("inventory v2");
        assert_eq!(inv2.len(), 2);
        // Snapshot after publish RETAINS written files (S6a pin).
        let v3 = store
            .create_skill_version_snapshot(company.id, skill_id, None, "user", "user-1")
            .await
            .expect("snapshot after publish");
        let inv3 = v3["fileInventory"].as_array().expect("inventory v3");
        assert_eq!(inv3.len(), 2, "{inv3:?}");
        assert!(
            inv3.iter().any(|e| e["path"] == json!("scripts/run.sh")),
            "{inv3:?}"
        );
        // SKILL.md publish syncs the markdown column.
        let v4 = store
            .publish_skill_file_version(
                company.id,
                skill_id,
                "SKILL.md",
                Some(&json!({ "kind": "skill", "content": "# Demo\nNew body." })),
                None,
                None,
                "user",
                "user-1",
            )
            .await
            .expect("publish SKILL.md");
        assert_eq!(v4["revisionNumber"], json!(4));
        let skill_row = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill row");
        assert_eq!(skill_row["markdown"], json!("# Demo\nNew body."));
        assert_eq!(skill_row["currentVersionId"], v4["id"]);
        // OCC mismatch -> Conflict.
        let stale = store
            .publish_skill_file_version(
                company.id,
                skill_id,
                "scripts/run.sh",
                Some(&json!({ "content": "echo bye" })),
                Some(v1_id),
                None,
                "user",
                "user-1",
            )
            .await
            .expect_err("stale expectedVersionId");
        assert!(matches!(stale, StoreError::Conflict(_)), "{stale:?}");
        // Executable entries refuse at the store boundary.
        let exec = store
            .publish_skill_file_version(
                company.id,
                skill_id,
                "scripts/tool.sh",
                Some(&json!({ "content": "x", "executable": true })),
                None,
                None,
                "user",
                "user-1",
            )
            .await
            .expect_err("executable entry");
        assert!(matches!(exec, StoreError::InvalidData(_, _)), "{exec:?}");
        // Bad snapshot paths refuse.
        for bad_path in ["../escape.md", "/abs.md", "a//b.md", "a\\b.md"] {
            let bad = store
                .publish_skill_file_version(
                    company.id,
                    skill_id,
                    bad_path,
                    Some(&json!({ "content": "x" })),
                    None,
                    None,
                    "user",
                    "user-1",
                )
                .await
                .expect_err("bad path");
            assert!(
                matches!(bad, StoreError::InvalidData(_, _)),
                "{bad_path}: {bad:?}"
            );
        }
        // Delete: present file goes, SKILL.md refuses, absent 404s.
        let v5 = store
            .publish_skill_file_version(
                company.id,
                skill_id,
                "scripts/run.sh",
                None,
                None,
                None,
                "user",
                "user-1",
            )
            .await
            .expect("delete run.sh");
        let inv5 = v5["fileInventory"].as_array().expect("inventory v5");
        assert_eq!(inv5.len(), 1);
        assert_eq!(inv5[0]["path"], json!("SKILL.md"));
        let del_skill = store
            .publish_skill_file_version(
                company.id, skill_id, "SKILL.md", None, None, None, "user", "user-1",
            )
            .await
            .expect_err("delete SKILL.md");
        assert!(
            matches!(del_skill, StoreError::InvalidData(_, _)),
            "{del_skill:?}"
        );
        let del_absent = store
            .publish_skill_file_version(
                company.id, skill_id, "nope.md", None, None, None, "user", "user-1",
            )
            .await
            .expect_err("delete absent");
        assert!(
            matches!(del_absent, StoreError::NotFound(_)),
            "{del_absent:?}"
        );
        // Fork copies the current inventory, not just SKILL.md.
        let forked = store
            .fork_skill_db_only(company.id, skill_id, "Demo Fork", "demo-fork")
            .await
            .expect("fork");
        let fork_id: Uuid = Uuid::parse_str(forked["id"].as_str().expect("id")).expect("uuid");
        let fork_version_id: Uuid =
            Uuid::parse_str(forked["currentVersionId"].as_str().expect("version")).expect("uuid");
        let fork_version = store
            .get_skill_version(company.id, fork_id, fork_version_id)
            .await
            .expect("fork version");
        let fork_inv = fork_version["fileInventory"]
            .as_array()
            .expect("fork inventory");
        assert_eq!(fork_inv.len(), 1);
        assert_eq!(fork_inv[0]["content"], json!("# Demo\nNew body."));
    });
}

// -- S6b decision assign_issue ---------------------------------------------

async fn make_decision(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    issue_id: Uuid,
    run_id: Uuid,
    targets: &[Uuid],
) -> Uuid {
    let decision = store
        .create_decision(
            paperclip_domain::new_id(),
            company_id,
            None,
            agent_id,
            issue_id,
            run_id,
            Some("rule-1"),
            "Choose",
            "body",
            &json!([{ "id": "approve", "label": "Approve", "effects": [] }]),
            None,
            "2999-01-01T00:00:00Z",
            None,
            "decision-spec-v1.deadbeef",
            &json!({}),
            "none",
            &json!({ "source": "test" }),
            targets,
        )
        .await
        .expect("create decision");
    Uuid::parse_str(decision["id"].as_str().expect("id")).expect("uuid")
}

#[test]
fn decision_assign_effect_execute_skip_fail_and_replay() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "DA").await;
        let agent = make_agent(&store, company.id, "Decider").await;
        let assignee = make_agent(&store, company.id, "Assignee").await;
        let origin = make_issue(&store, company.id, "Origin", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(origin.id)).await;
        let decision_id = make_decision(
            &store,
            company.id,
            agent.id,
            origin.id,
            run_id,
            &[target.id],
        )
        .await;
        store
            .claim_decision_decide(
                decision_id,
                "approve",
                &json!({}),
                "user-1",
                Some("decide-1"),
                false,
                None,
                &json!({ "source": "test" }),
            )
            .await
            .expect("claim decide");
        let details = json!({ "originResponsibleUserId": "user-9" });
        // Happy path: agent assignee + comment.
        let executed = store
            .execute_decision_assign_effect(
                decision_id,
                0,
                company.id,
                target.id,
                Some(assignee.id),
                None,
                Some("assigned by decision"),
                "user-1",
                run_id,
                "decision-effect:assign:0",
                None,
                &details,
            )
            .await
            .expect("assign effect");
        assert_eq!(executed["status"], json!("executed"));
        assert_eq!(executed["effectType"], json!("assign_issue"));
        assert_eq!(
            executed["result"]["assigneeAgentId"],
            json!(assignee.id.to_string())
        );
        let updated = store.get_issue(target.id).await.expect("target");
        assert_eq!(updated.assignee_agent_id, Some(assignee.id));
        assert_eq!(updated.assignee_user_id, None);
        let comments = store.list_comments(target.id).await.expect("comments");
        assert_eq!(comments.len(), 1);
        // Replay returns the terminal row without re-executing.
        let replay = store
            .execute_decision_assign_effect(
                decision_id,
                0,
                company.id,
                target.id,
                Some(agent.id),
                None,
                None,
                "user-1",
                run_id,
                "decision-effect:assign:0",
                None,
                &details,
            )
            .await
            .expect("replay");
        assert_eq!(replay["status"], json!("executed"));
        assert_eq!(
            store
                .get_issue(target.id)
                .await
                .expect("target")
                .assignee_agent_id,
            Some(assignee.id)
        );
        // Missing agent assignee -> failed/invalid_effect_reference.
        // Phase 16 X1: idx0 assigned the target away, so reset it
        // to the origin agent first (origin deny precedes the
        // assignee-existence finish); updated_at untouched.
        sqlx::query("UPDATE issues SET assignee_agent_id = ? WHERE id = ?")
            .bind(agent.id.to_string())
            .bind(target.id.to_string())
            .execute(store.pool())
            .await
            .expect("reset target assignee");
        let failed = store
            .execute_decision_assign_effect(
                decision_id,
                1,
                company.id,
                target.id,
                Some(Uuid::now_v7()),
                None,
                None,
                "user-1",
                run_id,
                "decision-effect:assign:1",
                None,
                &details,
            )
            .await
            .expect("missing assignee");
        assert_eq!(failed["status"], json!("failed"));
        assert_eq!(failed["error"], json!("invalid_effect_reference"));
        // User assignee happy path (idx2). Phase 16 X1: reset the
        // target to the origin agent first (idx1 left it there,
        // but keep each sequenced execute self-sufficient).
        sqlx::query("UPDATE issues SET assignee_agent_id = ? WHERE id = ?")
            .bind(agent.id.to_string())
            .bind(target.id.to_string())
            .execute(store.pool())
            .await
            .expect("reset target assignee");
        let user_assigned = store
            .execute_decision_assign_effect(
                decision_id,
                2,
                company.id,
                target.id,
                None,
                Some("user-7"),
                None,
                "user-1",
                run_id,
                "decision-effect:assign:2",
                None,
                &details,
            )
            .await
            .expect("user assign");
        assert_eq!(user_assigned["status"], json!("executed"));
        let updated2 = store.get_issue(target.id).await.expect("target");
        assert_eq!(updated2.assignee_agent_id, None);
        assert_eq!(updated2.assignee_user_id.as_deref(), Some("user-7"));
        // Strict staleness: mismatched expectation skips (idx3).
        // Phase 16 X1: idx2 user-assigned the target away, so
        // reset it to the origin agent first — the origin deny
        // precedes the strict check, and the stale expectation
        // must still skip (updated_at untouched by the reset;
        // the user column clears for the agent-xor-user CHECK).
        sqlx::query(
            "UPDATE issues SET assignee_agent_id = ?, assignee_user_id = NULL WHERE id = ?",
        )
        .bind(agent.id.to_string())
        .bind(target.id.to_string())
        .execute(store.pool())
        .await
        .expect("reset target assignee");
        let skipped = store
            .execute_decision_assign_effect(
                decision_id,
                3,
                company.id,
                target.id,
                None,
                Some("user-8"),
                None,
                "user-1",
                run_id,
                "decision-effect:assign:3",
                Some("2000-01-01T00:00:00.000Z"),
                &details,
            )
            .await
            .expect("stale assign");
        assert_eq!(skipped["status"], json!("skipped"));
        assert_eq!(skipped["error"], json!("target_changed"));
        // Both-set and neither-set assignees refuse InvalidData
        // before any claim row lands.
        let both = store
            .execute_decision_assign_effect(
                decision_id,
                4,
                company.id,
                target.id,
                Some(agent.id),
                Some("user-1"),
                None,
                "user-1",
                run_id,
                "decision-effect:assign:4",
                None,
                &details,
            )
            .await
            .expect_err("both assignees");
        assert!(matches!(both, StoreError::InvalidData(_, _)), "{both:?}");
        let neither = store
            .execute_decision_assign_effect(
                decision_id,
                5,
                company.id,
                target.id,
                None,
                None,
                None,
                "user-1",
                run_id,
                "decision-effect:assign:5",
                None,
                &details,
            )
            .await
            .expect_err("neither assignee");
        assert!(
            matches!(neither, StoreError::InvalidData(_, _)),
            "{neither:?}"
        );
        let executions = store
            .list_decision_effect_executions(decision_id)
            .await
            .expect("executions");
        assert_eq!(executions.len(), 4, "{executions:?}");
    });
}
