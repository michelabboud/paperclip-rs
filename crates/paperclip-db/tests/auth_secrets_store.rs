//! Auth/secrets store tests (migrations 0002-0004) against in-memory
//! SQLite. Same `sqlx::test_block_on` driver as `store.rs` — see the
//! runtime note there.

use std::future::Future;

use paperclip_db::{Store, StoreError};
use paperclip_domain::{AdapterType, AgentRole, HeartbeatRunStatus, now};
use serde_json::json;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn make_user(store: &Store, name: &str, email: &str) -> paperclip_db::User {
    store
        .create_user(name, email, Some("hash:v1"))
        .await
        .expect("create user")
}

#[test]
fn user_create_duplicate_email_conflicts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let user = make_user(&store, "Ada", "ada@example.com").await;
        assert!(!user.email_verified);
        assert!(!user.is_instance_admin);
        assert_eq!(user.image, None);

        let by_email = store
            .get_user_by_email("ada@example.com")
            .await
            .expect("lookup by email")
            .expect("user exists");
        assert_eq!(by_email.id, user.id);
        assert_eq!(
            store
                .get_user_password_hash_by_email("ada@example.com")
                .await
                .expect("password hash lookup"),
            Some("hash:v1".to_owned())
        );

        let dup = store
            .create_user("Ada Again", "ada@example.com", None)
            .await;
        assert!(
            matches!(dup, Err(StoreError::Conflict(_))),
            "duplicate email must conflict: {dup:?}"
        );
        assert!(
            store
                .get_user_by_email("nobody@example.com")
                .await
                .expect("missing lookup")
                .is_none()
        );
        let missing = store.get_user(paperclip_domain::new_id()).await;
        assert!(matches!(missing, Err(StoreError::NotFound(_))));

        // Profile update + password rotation round-trip.
        let updated = store
            .update_user_profile(user.id, Some("Ada L."), Some(Some("https://img")))
            .await
            .expect("update profile");
        assert_eq!(updated.name, "Ada L.");
        assert_eq!(updated.image.as_deref(), Some("https://img"));
        store
            .set_user_password_hash(user.id, "hash:v2")
            .await
            .expect("set password hash");
        assert_eq!(
            store
                .get_user_password_hash_by_email("ada@example.com")
                .await
                .expect("hash after rotate"),
            Some("hash:v2".to_owned())
        );
    });
}

#[test]
fn first_admin_claim_succeeds_exactly_once() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let first = make_user(&store, "First", "first@example.com").await;
        let second = make_user(&store, "Second", "second@example.com").await;
        assert_eq!(store.count_instance_admins().await.expect("count"), 0);

        assert!(
            store
                .claim_first_admin(first.id)
                .await
                .expect("first claim"),
            "first claim must win"
        );
        assert!(
            !store
                .claim_first_admin(second.id)
                .await
                .expect("second claim")
        );
        assert!(!store.claim_first_admin(first.id).await.expect("re-claim"));
        assert_eq!(store.count_instance_admins().await.expect("count"), 1);
        assert!(
            store
                .get_user(first.id)
                .await
                .expect("first")
                .is_instance_admin
        );
        assert!(
            !store
                .get_user(second.id)
                .await
                .expect("second")
                .is_instance_admin
        );
    });
}

#[test]
fn session_create_lookup_delete_and_expiry() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let user = make_user(&store, "Sam", "sam@example.com").await;
        let future = now() + time::Duration::days(1);
        let session_id = store
            .create_session(user.id, "tok-hash", future)
            .await
            .expect("create session");

        let (found_id, found_user, expires) = store
            .get_session_user("tok-hash")
            .await
            .expect("session lookup")
            .expect("live session");
        assert_eq!(found_id, session_id);
        assert_eq!(found_user.id, user.id);
        // Stored timestamps are millisecond-canonical (fmt_time), so the
        // round-trip truncates sub-millisecond digits.
        assert_eq!(
            expires.unix_timestamp_nanos() / 1_000_000,
            future.unix_timestamp_nanos() / 1_000_000
        );

        assert!(
            store
                .get_session_user("unknown-hash")
                .await
                .expect("unknown lookup")
                .is_none()
        );

        // Expired sessions read as absent and are swept in bulk.
        store
            .create_session(user.id, "stale-hash", now() - time::Duration::hours(1))
            .await
            .expect("create stale session");
        assert!(
            store
                .get_session_user("stale-hash")
                .await
                .expect("stale lookup")
                .is_none(),
            "expired session must not resolve"
        );
        let swept = store.delete_expired_sessions().await.expect("sweep");
        assert_eq!(swept, 1);

        store
            .delete_session("tok-hash")
            .await
            .expect("delete session");
        assert!(
            store
                .get_session_user("tok-hash")
                .await
                .expect("lookup after delete")
                .is_none()
        );
    });
}

#[test]
fn board_claim_lifecycle_and_board_key_lookup() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let user = make_user(&store, "Bo", "bo@example.com").await;
        let company = store
            .create_company("Claim Co", "CLM")
            .await
            .expect("company");

        let claim_id = store
            .create_board_claim("claim-tok", "code-hash", now() + time::Duration::hours(1))
            .await
            .expect("create claim");
        let claim = store
            .get_board_claim("claim-tok")
            .await
            .expect("claim lookup")
            .expect("claim exists");
        assert_eq!(claim["id"], json!(claim_id.to_string()));
        assert_eq!(claim["codeHash"], json!("code-hash"));
        assert_eq!(claim["usedAt"], serde_json::Value::Null);
        assert!(
            store
                .get_board_claim("nope")
                .await
                .expect("missing")
                .is_none()
        );

        store
            .mark_board_claim_used(claim_id)
            .await
            .expect("mark used");
        let used = store
            .get_board_claim("claim-tok")
            .await
            .expect("claim lookup after use")
            .expect("claim exists");
        assert!(used["usedAt"].is_string(), "usedAt must be stamped: {used}");

        // Board key lookup mirrors the agent-key filter: live key
        // resolves, revoked key does not.
        sqlx::query(
            "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, scopes, created_at) \
             VALUES (?, ?, ?, 'k', 'board-key-hash', '[\"read\"]', '2026-01-01T00:00:00.000Z')",
        )
        .bind(paperclip_domain::new_id().to_string())
        .bind(user.id.to_string())
        .bind(company.id.to_string())
        .execute(store.pool())
        .await
        .expect("insert board key");
        let (key_user, key_company, scopes) = store
            .get_board_key_by_hash("board-key-hash")
            .await
            .expect("board key lookup")
            .expect("live board key");
        assert_eq!(key_user, user.id);
        assert_eq!(key_company, Some(company.id));
        assert_eq!(scopes.as_deref(), Some("[\"read\"]"));

        sqlx::query(
            "UPDATE board_api_keys SET revoked_at = '2026-01-02T00:00:00.000Z' WHERE key_hash = 'board-key-hash'",
        )
        .execute(store.pool())
        .await
        .expect("revoke board key");
        assert!(
            store
                .get_board_key_by_hash("board-key-hash")
                .await
                .expect("revoked lookup")
                .is_none()
        );
    });
}

#[test]
fn secret_create_conflict_rotate_and_delete() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store
            .create_company("Secret Co", "SEC")
            .await
            .expect("company");

        let id = store
            .create_secret(company.id, "API_KEY", "company", "ct:v1", Some("user-1"))
            .await
            .expect("create secret");
        let row = store
            .get_secret(id)
            .await
            .expect("get secret")
            .expect("secret exists");
        assert_eq!(row.version, 1);
        assert_eq!(row.ciphertext, "ct:v1");
        assert_eq!(row.created_by_user_id.as_deref(), Some("user-1"));

        let dup = store
            .create_secret(company.id, "API_KEY", "company", "ct:other", None)
            .await;
        assert!(
            matches!(dup, Err(StoreError::Conflict(_))),
            "duplicate (company,name,scope) must conflict: {dup:?}"
        );

        let by_name = store
            .get_secret_by_name(company.id, "API_KEY", "company")
            .await
            .expect("by name")
            .expect("secret exists");
        assert_eq!(by_name.id, id);
        assert_eq!(store.list_secrets(company.id).await.expect("list").len(), 1);

        // Rotation bumps version 1 -> 2 and swaps the ciphertext.
        let version = store
            .update_secret_ciphertext(id, "ct:v2")
            .await
            .expect("rotate secret");
        assert_eq!(version, 2);
        let rotated = store.get_secret(id).await.expect("get").expect("exists");
        assert_eq!(rotated.version, 2);
        assert_eq!(rotated.ciphertext, "ct:v2");

        store.delete_secret(id).await.expect("delete secret");
        assert!(store.get_secret(id).await.expect("get").is_none());
        let again = store.delete_secret(id).await;
        assert!(matches!(again, Err(StoreError::NotFound(_))));
    });
}

#[test]
fn run_token_set_and_get() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store
            .create_company("Run Co", "RUN")
            .await
            .expect("company");
        let agent = store
            .create_agent(
                company.id,
                "Runner",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        let run_row = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "manual",
                None,
                &json!({}),
                Some("wake-token-1"),
                Some("user"),
                Some("user-1"),
            )
            .await
            .expect("enqueue");

        assert!(
            store
                .get_run_token_row(run_row.id)
                .await
                .expect("token row before set")
                .is_none(),
            "no token bound yet"
        );

        let expires = now() + time::Duration::hours(2);
        store
            .set_run_token(run_row.id, "run-tok-hash", expires)
            .await
            .expect("set run token");
        let (company_id, agent_id, status, hash, expires_raw) = store
            .get_run_token_row(run_row.id)
            .await
            .expect("token row")
            .expect("token bound");
        assert_eq!(company_id, company.id);
        assert_eq!(agent_id, agent.id);
        assert_eq!(status, "queued");
        assert_eq!(hash, "run-tok-hash");
        assert_eq!(
            expires_raw,
            time::OffsetDateTime::parse(
                &expires_raw,
                &time::format_description::well_known::Rfc3339
            )
            .expect("expires parses as RFC3339")
            .format(&time::macros::format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
            ))
            .expect("expires re-formats")
        );

        let missing = store
            .set_run_token(paperclip_domain::new_id(), "h", expires)
            .await;
        assert!(matches!(missing, Err(StoreError::NotFound(_))));
    });
}

#[test]
fn duplicate_normalized_email_rejected() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        make_user(&store, "Ada", "Ada@Example.com").await;

        // Same mailbox, different case: the exact-match pre-check misses
        // it, so the 0005 lower(email) unique index must reject the
        // INSERT with the same Conflict shape as the pre-check path.
        let dup = store
            .create_user("Ada Again", "ada@example.com", None)
            .await;
        assert!(
            matches!(dup, Err(StoreError::Conflict(_))),
            "case-variant duplicate email must conflict: {dup:?}"
        );
        assert_eq!(store.count_users().await.expect("count users"), 1);
    });
}

#[test]
fn second_claim_first_admin_returns_false() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let first = make_user(&store, "First", "first@example.com").await;
        let second = make_user(&store, "Second", "second@example.com").await;

        assert!(
            store
                .claim_first_admin(first.id)
                .await
                .expect("first claim")
        );
        // Phase 12 D12-1 / migration 0035: the 0005 partial unique
        // index is DROPPED (upstream multi-admin parity), so a raw
        // second-admin UPDATE now succeeds…
        let raw = sqlx::query("UPDATE \"user\" SET is_instance_admin = 1 WHERE id = ?")
            .bind(second.id.to_string())
            .execute(store.pool())
            .await
            .expect("second admin allowed post-0035");
        assert_eq!(raw.rows_affected(), 1);
        // …but `claim_first_admin` still refuses via its count
        // guard now that an admin exists.
        assert!(
            !store
                .claim_first_admin(second.id)
                .await
                .expect("second claim"),
            "second claim must lose"
        );
        assert_eq!(store.count_instance_admins().await.expect("count"), 2);
    });
}

#[test]
fn consume_board_claim_is_one_time() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let claim_id = store
            .create_board_claim("live-tok", "code-hash", now() + time::Duration::hours(1))
            .await
            .expect("create claim");

        assert!(
            store
                .consume_board_claim(claim_id)
                .await
                .expect("first consume"),
            "first consume must win"
        );
        assert!(
            !store
                .consume_board_claim(claim_id)
                .await
                .expect("second consume"),
            "second consume must lose"
        );
        let used = store
            .get_board_claim("live-tok")
            .await
            .expect("claim lookup")
            .expect("claim exists");
        assert!(used["usedAt"].is_string(), "usedAt must be stamped: {used}");

        // An expired claim can never be consumed.
        let expired_id = store
            .create_board_claim("stale-tok", "code-hash", now() - time::Duration::minutes(1))
            .await
            .expect("create expired claim");
        assert!(
            !store
                .consume_board_claim(expired_id)
                .await
                .expect("expired consume"),
            "expired claim must not consume"
        );
    });
}

#[test]
fn bump_board_claim_attempts_increments() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let claim_id = store
            .create_board_claim("bump-tok", "code-hash", now() + time::Duration::hours(1))
            .await
            .expect("create claim");

        assert_eq!(
            store
                .bump_board_claim_attempts(claim_id)
                .await
                .expect("bump 1"),
            1
        );
        assert_eq!(
            store
                .bump_board_claim_attempts(claim_id)
                .await
                .expect("bump 2"),
            2
        );
        let claim = store
            .get_board_claim("bump-tok")
            .await
            .expect("claim lookup")
            .expect("claim exists");
        assert_eq!(claim["attempts"], json!(2));

        let missing = store
            .bump_board_claim_attempts(paperclip_domain::new_id())
            .await;
        assert!(
            matches!(missing, Err(sqlx::Error::RowNotFound)),
            "missing claim must not bump: {missing:?}"
        );
    });
}

#[test]
fn settle_clears_run_token() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store
            .create_company("Settle Co", "SET")
            .await
            .expect("company");
        let agent = store
            .create_agent(
                company.id,
                "Runner",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        let run_row = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "manual",
                None,
                &json!({}),
                Some("wake-token-2"),
                Some("user"),
                Some("user-1"),
            )
            .await
            .expect("enqueue");
        store
            .set_run_token(run_row.id, "run-tok-hash", now() + time::Duration::hours(2))
            .await
            .expect("set run token");
        assert!(
            store
                .get_run_token_row(run_row.id)
                .await
                .expect("token row before settle")
                .is_some()
        );

        store
            .settle_run(
                run_row.id,
                HeartbeatRunStatus::Succeeded,
                Some(0),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("settle");

        // Settling clears both token columns, so the extractor row is
        // gone and the raw columns read NULL.
        assert!(
            store
                .get_run_token_row(run_row.id)
                .await
                .expect("token row after settle")
                .is_none(),
            "settled run must carry no token"
        );
        let raw = sqlx::query(
            "SELECT run_token_hash, run_token_expires_at FROM heartbeat_runs WHERE id = ?",
        )
        .bind(run_row.id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("raw token columns");
        let hash: Option<String> = sqlx::Row::try_get(&raw, "run_token_hash").expect("hash col");
        let expires: Option<String> =
            sqlx::Row::try_get(&raw, "run_token_expires_at").expect("expires col");
        assert_eq!(hash, None);
        assert_eq!(expires, None);
    });
}

#[test]
fn count_users_and_list_user_company_ids() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let user = make_user(&store, "Mem", "mem@example.com").await;
        let other = make_user(&store, "Oid", "oid@example.com").await;
        let co_a = store
            .create_company("Co A", "COA")
            .await
            .expect("company A");
        let co_b = store
            .create_company("Co B", "COB")
            .await
            .expect("company B");

        assert_eq!(store.count_users().await.expect("count users"), 2);
        assert!(
            store
                .list_user_company_ids(user.id)
                .await
                .expect("companies before grant")
                .is_empty()
        );

        // Membership rows exactly as the board-claim grant path writes them.
        for (company, status) in [(&co_a, "active"), (&co_b, "active")] {
            sqlx::query(
                "INSERT INTO company_memberships \
                 (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
                 VALUES (?, ?, 'user', ?, ?, 'owner', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            )
            .bind(paperclip_domain::new_id().to_string())
            .bind(company.id.to_string())
            .bind(user.id.to_string())
            .bind(status)
            .execute(store.pool())
            .await
            .expect("insert membership");
        }
        let mut listed = store
            .list_user_company_ids(user.id)
            .await
            .expect("companies after grant");
        listed.sort();
        let mut expected = vec![co_a.id, co_b.id];
        expected.sort();
        assert_eq!(listed, expected);
        assert!(
            store
                .list_user_company_ids(other.id)
                .await
                .expect("other companies")
                .is_empty()
        );
    });
}
