//! Setup checklist read (W4-06):
//! `GET /api/agent-setup-progress/{id}` — the creator's board
//! view of a W4-24 handoff checklist. Public projection only
//! (no token hash, creator id, or update counter); every
//! visibility failure answers the same masked 404
//! `Setup progress not found`. Reads never write or sweep.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;

type HandlerResult = Result<Response, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/api/agent-setup-progress/{id}", get(read_setup_progress))
}

fn not_found() -> ApiError {
    ApiError::not_found("Setup progress not found")
}

async fn read_setup_progress(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> HandlerResult {
    actor.require_board()?;
    let id = uuid::Uuid::parse_str(raw_id.trim()).map_err(|_| not_found())?;
    let row = match state.store.get_setup_progress_for_read(id).await {
        Ok(row) => row,
        Err(e) => return Err(ApiError::internal(e.to_string())),
    };
    let Some(row) = row else {
        return Err(not_found());
    };
    if !actor.can_access_company(row.company_id) {
        return Err(not_found());
    }
    let is_owner = row
        .created_by_user_id
        .as_deref()
        .is_some_and(|creator| creator == board_user_id(&actor));
    if !is_owner && actor.require_instance_admin().is_err() {
        return Err(not_found());
    }

    let mut response = Json(row.progress).into_response();
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use paperclip_db::Store;
    use serde_json::{Value, json};

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-setup-read-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn fresh_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
    }

    async fn finish(result: Result<Response, ApiError>) -> (StatusCode, Value, HeaderValue) {
        let response = result.unwrap_or_else(ApiError::into_response);
        let status = response.status();
        let cache_control = response
            .headers()
            .get("cache-control")
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static(""));
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            cache_control,
        )
    }

    fn board(user_id: uuid::Uuid, memberships: Vec<uuid::Uuid>, admin: bool) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: admin,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn local_board() -> Actor {
        Actor::Board {
            user_id: uuid::Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: false,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(company_id: uuid::Uuid) -> Actor {
        Actor::Agent {
            agent_id: uuid::Uuid::new_v4(),
            company_id,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn member_with_role(
        state: &AppState,
        cid: uuid::Uuid,
        role: &str,
        tag: &str,
    ) -> uuid::Uuid {
        let user = state
            .store
            .create_user(
                tag,
                &format!("{}-{}@x.io", tag.to_lowercase(), uuid::Uuid::new_v4()),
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

    async fn seed_company(state: &AppState, prefix: &str) -> uuid::Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    /// Create a handoff row with a sentinel token hash, set one
    /// item, return (row id, creator user id text).
    async fn seed_checklist(state: &AppState, cid: uuid::Uuid, creator: &str) -> uuid::Uuid {
        let row = state
            .store
            .create_agent_setup_progress(
                cid,
                "aws_connection",
                Some("subject-1"),
                "SENTINEL-TOKEN-HASH",
                Some(creator),
                creator,
            )
            .await
            .expect("create");
        let items = json!([
            {"key": "aws-creds", "title": "AWS creds", "status": "pending", "detail": null}
        ])
        .to_string();
        state
            .store
            .set_agent_setup_checklist(row.id, 0, &items, 1)
            .await
            .expect("set")
            .expect("saved");
        row.id
    }

    #[tokio::test]
    async fn setup_progress_read_returns_public_shape() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "W6A1").await;
        let owner_id = member_with_role(&state, cid, "owner", "Owner").await;
        let id = seed_checklist(&state, cid, &owner_id.to_string()).await;

        let (status, body, cache_control) = finish(
            read_setup_progress(
                State(state.clone()),
                board(owner_id, vec![cid], false),
                Path(id.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(cache_control, "no-store");
        assert_eq!(body["id"], id.to_string());
        assert_eq!(body["companyId"], cid.to_string());
        assert_eq!(body["purpose"], "aws_connection");
        assert_eq!(body["subjectId"], "subject-1");
        assert_eq!(body["status"], "in_progress");
        assert_eq!(body["summary"], Value::Null);
        assert_eq!(body["items"][0]["key"], "aws-creds");
        assert_eq!(body["items"][0]["title"], "AWS creds");
        assert_eq!(body["items"][0]["status"], "pending");
        assert_eq!(body["items"][0]["detail"], Value::Null);
        let serialized = body.to_string();
        assert!(!serialized.contains("SENTINEL-TOKEN-HASH"), "{serialized}");
        assert!(!serialized.contains("tokenHash"), "{serialized}");
        assert!(!serialized.contains("createdByUserId"), "{serialized}");
        assert!(!serialized.contains("updateCount"), "{serialized}");
        assert!(
            !serialized.contains(owner_id.to_string().as_str()),
            "{serialized}"
        );
        let obj = body.as_object().expect("object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "companyId",
                "createdAt",
                "expiresAt",
                "id",
                "items",
                "purpose",
                "status",
                "subjectId",
                "summary",
                "updatedAt"
            ]
        );
    }

    #[tokio::test]
    async fn setup_progress_read_hides_other_person_and_company() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "W6B1").await;
        let other_cid = seed_company(&state, "W6B2").await;
        let owner_id = member_with_role(&state, cid, "owner", "Owner").await;
        let id = seed_checklist(&state, cid, &owner_id.to_string()).await;

        // Different person, same company.
        let peer_id = member_with_role(&state, cid, "member", "Peer").await;
        let (status, body, _) = finish(
            read_setup_progress(
                State(state.clone()),
                board(peer_id, vec![cid], false),
                Path(id.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, json!({ "error": "Setup progress not found" }));

        // Different company entirely.
        let foreign_id = member_with_role(&state, other_cid, "owner", "Foreign").await;
        let (status, body, _) = finish(
            read_setup_progress(
                State(state.clone()),
                board(foreign_id, vec![other_cid], false),
                Path(id.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, json!({ "error": "Setup progress not found" }));

        // Malformed and missing ids: identical body.
        for raw in ["nope", &uuid::Uuid::new_v4().to_string()] {
            let (status, body, _) = finish(
                read_setup_progress(
                    State(state.clone()),
                    board(owner_id, vec![cid], false),
                    Path(raw.to_owned()),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{raw}");
            assert_eq!(body, json!({ "error": "Setup progress not found" }));
        }
    }

    #[tokio::test]
    async fn setup_progress_read_reuses_board_authority() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "W6C1").await;
        let owner_id = member_with_role(&state, cid, "viewer", "Owner").await;
        let id = seed_checklist(&state, cid, &owner_id.to_string()).await;

        // Owner viewer reads own row.
        let (status, _, _) = finish(
            read_setup_progress(
                State(state.clone()),
                board(owner_id, vec![cid], false),
                Path(id.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Non-owner company administrator follows the owner rule.
        let admin_id = member_with_role(&state, cid, "admin", "CoAdmin").await;
        let (status, _, _) = finish(
            read_setup_progress(
                State(state.clone()),
                board(admin_id, vec![cid], false),
                Path(id.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Effective instance admin may read within company scope.
        let (status, _, _) = finish(
            read_setup_progress(
                State(state.clone()),
                board(uuid::Uuid::new_v4(), vec![cid], true),
                Path(id.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Local board reads in an accessible company.
        let (status, _, _) = finish(
            read_setup_progress(State(state.clone()), local_board(), Path(id.to_string())).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn setup_progress_read_refuses_agents_and_anonymous() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "W6D1").await;
        let other_cid = seed_company(&state, "W6D2").await;
        let owner_id = member_with_role(&state, cid, "owner", "Owner").await;
        let id = seed_checklist(&state, cid, &owner_id.to_string()).await;

        for actor in [agent_actor(cid), agent_actor(other_cid)] {
            let (status, body, _) = finish(
                read_setup_progress(State(state.clone()), actor, Path(id.to_string())).await,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "board access required");
        }

        let (status, body, _) = finish(
            read_setup_progress(State(state.clone()), Actor::None, Path(id.to_string())).await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "authentication required");
    }

    #[tokio::test]
    async fn setup_progress_get_does_not_write_or_sweep() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "W6E1").await;
        let owner_id = member_with_role(&state, cid, "owner", "Owner").await;
        let id = seed_checklist(&state, cid, &owner_id.to_string()).await;
        sqlx::query("UPDATE agent_setup_progress SET expires_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(id.to_string())
            .execute(state.store.pool())
            .await
            .expect("force expiry");

        let activity_before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM activity_log WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("activity count");

        let mut bodies = Vec::new();
        for _ in 0..2 {
            let (status, body, _) = finish(
                read_setup_progress(
                    State(state.clone()),
                    board(owner_id, vec![cid], false),
                    Path(id.to_string()),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            bodies.push(body);
        }
        assert_eq!(bodies[0], bodies[1]);

        // Row survived (no sweep) and nothing was written.
        assert!(
            state
                .store
                .get_agent_setup_progress(id)
                .await
                .expect("row")
                .is_some()
        );
        let activity_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM activity_log WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("activity count");
        assert_eq!(activity_after, activity_before);
    }
}
