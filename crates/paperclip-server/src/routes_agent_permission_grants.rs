//! Agent permission grants (W3-03): `PATCH
//! /api/agents/{id}/permission-grants` — a single-key toggle over
//! `principal_permission_grants` (no migration, 0035). Enable
//! upserts one unscoped row (other keys, including scoped rows,
//! preserved); disable deletes that one row. Enable-only guards:
//! agent not pending_approval/terminated and an active agent
//! company membership. Frozen plan:
//! `docs/plans/parity/w3-03-agent-permission-grants.md`.
//!
//! Divergences (plan D1–D7): no board-mutation origin guard; the
//! create path does not yet write agent memberships (directly
//! created agents 409 on enable — run-identity step-1 follow-up);
//! scoped-only permission holders denied by the house gate bundle;
//! agent-actor 403 lacks TS `board_access_required` code/remediation.

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::patch;
use paperclip_db::SetAgentGrantOutcome;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::{PERMISSION_KEYS, permission_held};
use crate::routes_github_oauth::rfc3339_now;

const AGENT_NOT_FOUND: &str = "Agent not found";
const MANAGE_PERMISSION: &str = "users:manage_permissions";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/agents/{id}/permission-grants",
        patch(patch_permission_grant),
    )
}

/// Strict UUID shape (TS `isUuidLike` is v1–5 only): braced/urn/
/// v6/slug forms are rejected even though `Uuid::parse_str`
/// accepts some. v7 is also accepted because the Rust store
/// generates v7 ids for every agent (interactions-clone helper).
fn is_uuid_like_v1_5(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        14 => (b'1'..=b'5').contains(byte) || *byte == b'7',
        _ => byte.is_ascii_hexdigit(),
    })
}

fn parse_path_id(raw: &str) -> Result<Uuid, ApiError> {
    if !is_uuid_like_v1_5(raw) {
        return Err(ApiError::bad_request("Agent ID must be a UUID"));
    }
    Uuid::parse_str(raw).map_err(|_| ApiError::bad_request("Agent ID must be a UUID"))
}

fn masked_company_error(err: ApiError) -> ApiError {
    match err {
        ApiError::NotFound(_) => ApiError::not_found(AGENT_NOT_FOUND),
        other => other,
    }
}

/// Strict toggle body (TS `updateAgentPermissionGrantSchema`,
/// `.strict()`): `{permissionKey: catalog enum, enabled: bool}`,
/// nothing else. Validated BEFORE any auth assert (TS parity).
fn parse_toggle_body(body: Option<&Json<Value>>) -> Result<(String, bool), ApiError> {
    let invalid = || ApiError::bad_request("Validation error");
    let Some(Json(value)) = body else {
        return Err(invalid());
    };
    let object = value.as_object().ok_or_else(invalid)?;
    if object
        .keys()
        .any(|key| key != "permissionKey" && key != "enabled")
    {
        return Err(invalid());
    }
    let key = object
        .get("permissionKey")
        .and_then(Value::as_str)
        .filter(|key| PERMISSION_KEYS.contains(key))
        .ok_or_else(invalid)?
        .to_owned();
    let enabled = object
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    Ok((key, enabled))
}

/// `PATCH /api/agents/{id}/permission-grants` (W3-03). Order:
/// validate → board → UUID → load+fence (masked 404) →
/// `users:manage_permissions` (TS-verbatim 403) → single-key tx.
async fn patch_permission_grant(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let (permission_key, enabled) = parse_toggle_body(body.as_ref())?;
    actor.require_board()?;
    let agent_id = parse_path_id(&raw_id)?;
    let loaded = state
        .store
        .get_agent_interaction_state(agent_id)
        .await?
        .ok_or_else(|| ApiError::not_found(AGENT_NOT_FOUND))?;
    actor
        .require_company(loaded.company_id)
        .map_err(masked_company_error)?;
    if !permission_held(&state, &actor, loaded.company_id, MANAGE_PERMISSION).await? {
        return Err(ApiError::forbidden(
            "Missing permission: users:manage_permissions",
        ));
    }
    let granted_by: Option<String> = match &actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => Some(user_id.to_string()),
        _ => None,
    };
    let actor_stamp = granted_by.clone().unwrap_or_else(|| "board".to_owned());
    let outcome = state
        .store
        .set_agent_permission_grant(
            loaded.company_id,
            agent_id,
            &permission_key,
            enabled,
            granted_by.as_deref(),
            &actor_stamp,
            &rfc3339_now(),
        )
        .await?;
    match outcome {
        SetAgentGrantOutcome::Updated => Ok(Json(json!({
            "agentId": agent_id.to_string(),
            "companyId": loaded.company_id.to_string(),
            "permissionKey": permission_key,
            "enabled": enabled,
        }))
        .into_response()),
        SetAgentGrantOutcome::AgentNotFound => Err(ApiError::not_found(AGENT_NOT_FOUND)),
        SetAgentGrantOutcome::BadAgentStatus => Err(ApiError::conflict(
            "Cannot grant permissions to an unapproved or terminated agent",
        )),
        SetAgentGrantOutcome::MembershipNotActive => {
            Err(ApiError::conflict("Agent company membership is not active"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::Store;
    use paperclip_domain::{AdapterType, AgentRole};

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w303-route-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    async fn member_with_role(state: &AppState, cid: Uuid, role: &str, tag: &str) -> Uuid {
        let user = state
            .store
            .create_user(
                tag,
                &format!("{}-{}@x.io", tag.to_lowercase(), Uuid::new_v4()),
                None,
            )
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
        user.id
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(agent_id: Uuid, cid: Uuid) -> Actor {
        Actor::Agent {
            agent_id,
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn seed_agent(state: &AppState, cid: Uuid, pending: bool, membership: bool) -> Uuid {
        let agent_id = state
            .store
            .create_agent(
                cid,
                "Toggle Agent",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                None,
                pending,
            )
            .await
            .expect("agent")
            .id;
        if membership {
            state
                .store
                .ensure_membership(cid, "agent", &agent_id.to_string(), Some("member"))
                .await
                .expect("agent membership");
        }
        agent_id
    }

    async fn call(
        state: &AppState,
        actor: Actor,
        raw_id: &str,
        body: Value,
    ) -> (axum::http::StatusCode, Value) {
        use axum::response::IntoResponse as _;
        let result = patch_permission_grant(
            State(state.clone()),
            actor,
            Path(raw_id.to_owned()),
            Some(Json(body)),
        )
        .await;
        let response = match result {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn grants_of(state: &AppState, cid: Uuid, agent_id: Uuid) -> Vec<Value> {
        state
            .store
            .list_principal_grants(cid, "agent", &agent_id.to_string())
            .await
            .expect("list grants")
    }

    async fn audit_count(state: &AppState, agent_id: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM activity_log \
             WHERE action = 'agent.permission_grant_updated' AND entity_id = ?",
        )
        .bind(agent_id.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("count activity")
    }

    #[tokio::test]
    async fn toggle_flow_preserves_scoped_and_audits() {
        let state = local_state().await;
        let cid = seed_company(&state, "W303A").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW303").await;
        let agent_id = seed_agent(&state, cid, false, true).await;
        // Pre-existing scoped grant must survive both toggle paths.
        state
            .store
            .set_principal_grants(
                cid,
                "agent",
                &agent_id.to_string(),
                &[("tasks:assign".to_owned(), Some(json!({"keep": true})))],
                Some(&owner.to_string()),
            )
            .await
            .expect("seed scoped grant");

        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            &agent_id.to_string(),
            json!({"permissionKey": "commentary:view", "enabled": true}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({
                "agentId": agent_id.to_string(),
                "companyId": cid.to_string(),
                "permissionKey": "commentary:view",
                "enabled": true,
            })
        );
        let grants = grants_of(&state, cid, agent_id).await;
        assert_eq!(grants.len(), 2, "{grants:?}");
        let scoped = grants
            .iter()
            .find(|g| g["permissionKey"] == "tasks:assign")
            .expect("scoped grant");
        assert_eq!(scoped["scope"], json!({"keep": true}));
        let toggled = grants
            .iter()
            .find(|g| g["permissionKey"] == "commentary:view")
            .expect("toggled grant");
        assert_eq!(toggled["scope"], Value::Null);
        assert_eq!(toggled["grantedByUserId"], owner.to_string());

        // Re-enable same key: still exactly one row for it.
        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            &agent_id.to_string(),
            json!({"permissionKey": "commentary:view", "enabled": true}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(grants_of(&state, cid, agent_id).await.len(), 2);

        // Disable: single row removed, scoped row remains.
        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            &agent_id.to_string(),
            json!({"permissionKey": "commentary:view", "enabled": false}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], false);
        let grants = grants_of(&state, cid, agent_id).await;
        assert_eq!(grants.len(), 1, "{grants:?}");
        assert_eq!(grants[0]["permissionKey"], "tasks:assign");
        assert_eq!(audit_count(&state, agent_id).await, 3);
    }

    #[tokio::test]
    async fn gate_and_validation_matrix() {
        let state = local_state().await;
        let cid = seed_company(&state, "W303B").await;
        let other_cid = seed_company(&state, "W303X").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW303B").await;
        let plain = member_with_role(&state, cid, "member", "PlainW303B").await;
        let viewer = member_with_role(&state, cid, "viewer", "ViewerW303B").await;
        let agent_id = seed_agent(&state, cid, false, true).await;
        let good = json!({"permissionKey": "commentary:view", "enabled": true});

        // Validation first (400 even before auth outcomes).
        for bad in [
            json!({"permissionKey": "nope:nope", "enabled": true}),
            json!({"permissionKey": "commentary:view", "enabled": true, "scope": {"companyId": "foreign"}}),
            json!({"permissionKey": "commentary:view"}),
            json!({"enabled": true}),
            json!({"permissionKey": "commentary:view", "enabled": "yes"}),
        ] {
            let (status, body) = call(
                &state,
                session_board(owner, vec![cid]),
                &agent_id.to_string(),
                bad,
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "Validation error");
        }

        // Auth kinds.
        let (status, _) = call(&state, Actor::None, &agent_id.to_string(), good.clone()).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        let (status, _) = call(
            &state,
            agent_actor(agent_id, cid),
            &agent_id.to_string(),
            good.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);

        // UUID + existence + company fence.
        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            "not-a-uuid",
            good.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Agent ID must be a UUID");
        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            &Uuid::now_v7().to_string(),
            good.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Agent not found");
        let (status, _) = call(
            &state,
            session_board(owner, vec![other_cid]),
            &agent_id.to_string(),
            good.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);

        // Permission gate: plain member and viewer both 403 verbatim.
        for actor_user in [plain, viewer] {
            let (status, body) = call(
                &state,
                session_board(actor_user, vec![cid]),
                &agent_id.to_string(),
                good.clone(),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
            assert_eq!(
                body["error"],
                "Missing permission: users:manage_permissions"
            );
        }
        assert!(grants_of(&state, cid, agent_id).await.is_empty());
    }

    #[tokio::test]
    async fn enable_guards_and_disable_bypass() {
        let state = local_state().await;
        let cid = seed_company(&state, "W303C").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW303C").await;
        let enable = json!({"permissionKey": "commentary:view", "enabled": true});
        let disable = json!({"permissionKey": "commentary:view", "enabled": false});

        // Pending-approval agent: enable 409, disable 200.
        let pending = seed_agent(&state, cid, true, true).await;
        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            &pending.to_string(),
            enable.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Cannot grant permissions to an unapproved or terminated agent"
        );
        let (status, _) = call(
            &state,
            session_board(owner, vec![cid]),
            &pending.to_string(),
            disable.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);

        // No agent membership: enable 409, disable 200.
        let orphan = seed_agent(&state, cid, false, false).await;
        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            &orphan.to_string(),
            enable.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "Agent company membership is not active");
        let (status, _) = call(
            &state,
            session_board(owner, vec![cid]),
            &orphan.to_string(),
            disable.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);

        // Suspended membership: enable 409; terminated agent: enable 409.
        let suspended = seed_agent(&state, cid, false, true).await;
        sqlx::query("UPDATE company_memberships SET status = 'suspended' WHERE principal_id = ?")
            .bind(suspended.to_string())
            .execute(state.store.pool())
            .await
            .expect("suspend membership");
        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            &suspended.to_string(),
            enable.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "Agent company membership is not active");

        let terminated = seed_agent(&state, cid, false, true).await;
        sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
            .bind(terminated.to_string())
            .execute(state.store.pool())
            .await
            .expect("terminate agent");
        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            &terminated.to_string(),
            enable,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Cannot grant permissions to an unapproved or terminated agent"
        );
        let (status, _) = call(
            &state,
            session_board(owner, vec![cid]),
            &terminated.to_string(),
            disable,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
    }
}
