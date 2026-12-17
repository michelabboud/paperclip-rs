//! Instance lifecycle routes (W2-50): the Cloud-pinned primary
//! company status, and unarchiving it behind the instance-admin
//! gate. The target company is derived from trusted startup
//! configuration (`PAPERCLIP_CLOUD_STACK_ID`), never from the
//! request.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::config::Config;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/instance/lifecycle", get(get_instance_lifecycle))
        .route(
            "/api/instance/lifecycle/unarchive-primary",
            post(post_unarchive_primary),
        )
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: serde_json::Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

/// Derive the Cloud-pinned primary company ID (W2-50): SHA-256 of
/// `paperclip-cloud-tenant-company:<stack id>`, first 16 bytes
/// with the UUID version/variant bits forced. Requires a
/// Cloud-managed deployment with a configured stack id.
fn primary_company_id(config: &Config) -> Result<Uuid, ApiError> {
    let stack_id = config
        .cloud_stack_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(stack_id) = stack_id.filter(|_| config.cloud_managed) else {
        return Err(ApiError::not_found("not_cloud_managed"));
    };
    let material = format!("paperclip-cloud-tenant-company:{stack_id}");
    let digest = Sha256::digest(material.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(Uuid::from_bytes(bytes))
}

async fn get_instance_lifecycle(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    actor.require_instance_admin()?;
    let primary_id = primary_company_id(&state.config)?;
    let (status, other_count) = state.store.primary_company_lifecycle(primary_id).await?;
    json_response(
        StatusCode::OK,
        json!({
            "primaryCompanyId": primary_id.to_string(),
            "primaryCompanyStatus": status.unwrap_or_else(|| "missing".to_owned()),
            "otherUnarchivedCompanyCount": other_count,
        }),
    )
}

async fn post_unarchive_primary(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    actor.require_instance_admin()?;
    let primary_id = primary_company_id(&state.config)?;
    let actor_id = crate::routes_issues::board_user_id(&actor);
    let outcome = state
        .store
        .unarchive_primary_company(primary_id, &actor_id)
        .await?;
    let Some((status, changed)) = outcome else {
        return Err(ApiError::not_found("primary_company_not_found"));
    };
    json_response(
        StatusCode::OK,
        json!({ "status": status, "changed": changed }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use paperclip_domain::new_id;
    use tower::ServiceExt;

    use crate::auth::BoardSource;

    const PINNED_ID: &str = "a53a8fef-9924-5602-a47d-6251e486eb49";

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn temp_home(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "paperclip-{tag}-test-{}-{}",
                std::process::id(),
                new_id()
            ))
            .to_string_lossy()
            .into_owned()
    }

    fn lifecycle_config(managed: bool, stack: Option<&str>) -> Config {
        let mut vars: HashMap<String, String> = HashMap::new();
        vars.insert("PAPERCLIP_HOME".to_owned(), temp_home("instance-lifecycle"));
        if managed {
            vars.insert(
                "PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN".to_owned(),
                "test-token".to_owned(),
            );
        }
        if let Some(stack) = stack {
            vars.insert("PAPERCLIP_CLOUD_STACK_ID".to_owned(), stack.to_owned());
        }
        Config::from_getter(move |key| vars.get(key).cloned()).expect("lifecycle config")
    }

    fn app_router(store: &paperclip_db::Store, config: Config) -> Router {
        crate::app(AppState::new(store.clone(), config))
    }

    /// Local-trusted board: loopback ConnectInfo, no credential.
    fn board_request(method: Method, uri: &str, body: Option<serde_json::Value>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    async fn seed_company_row(
        store: &paperclip_db::Store,
        id: Uuid,
        name: &str,
        prefix: &str,
        status: &str,
    ) {
        sqlx::query(
            "INSERT INTO companies (id, name, issue_prefix, status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(prefix)
        .bind(status)
        .execute(store.pool())
        .await
        .expect("seed company");
    }

    async fn company_status(store: &paperclip_db::Store, id: Uuid) -> String {
        sqlx::query_scalar("SELECT status FROM companies WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("company status")
    }

    async fn audit_rows(store: &paperclip_db::Store, company_id: Uuid) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT actor_id, details FROM activity_log \
             WHERE company_id = ? AND action = 'company.reactivated'",
        )
        .bind(company_id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("audit rows")
    }

    fn board_actor(user_id: Uuid, instance_admin: bool, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::BoardKey,
            company_scope: None,
            instance_admin,
            memberships,
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    /// Invoke a handler with a direct `Actor` fixture and flatten
    /// the result to `(status, json)`.
    async fn call_direct(result: HandlerResult) -> (StatusCode, serde_json::Value) {
        let response = match result {
            Ok(response) => response,
            Err(err) => err.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn lifecycle_uses_cloud_pinned_id() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = lifecycle_config(true, Some("fixture-stack"));
        let pinned = primary_company_id(&config).expect("derived id");
        assert_eq!(pinned.to_string(), PINNED_ID);
        seed_company_row(&store, pinned, "Primary", "PRM", "archived").await;
        let active = store
            .create_company("Active", "ACT")
            .await
            .expect("active sibling");
        let paused = store
            .create_company("Paused", "PAU")
            .await
            .expect("paused sibling");
        sqlx::query("UPDATE companies SET status = 'paused' WHERE id = ?")
            .bind(paused.id.to_string())
            .execute(store.pool())
            .await
            .expect("pause sibling");
        let archived = store
            .create_company("Archived", "ARC")
            .await
            .expect("archived sibling");
        sqlx::query("UPDATE companies SET status = 'archived' WHERE id = ?")
            .bind(archived.id.to_string())
            .execute(store.pool())
            .await
            .expect("archive sibling");
        let _ = active.id;

        let router = app_router(&store, lifecycle_config(true, Some("fixture-stack")));
        let (status, body) = send(
            router,
            board_request(Method::GET, "/api/instance/lifecycle", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryCompanyId"], PINNED_ID);
        assert_eq!(body["primaryCompanyStatus"], "archived");
        assert_eq!(body["otherUnarchivedCompanyCount"], 2);
    }

    #[tokio::test]
    async fn lifecycle_reports_missing_primary() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        store
            .create_company("Sibling", "SIB")
            .await
            .expect("sibling");
        let router = app_router(&store, lifecycle_config(true, Some("fixture-stack")));

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/instance/lifecycle", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["primaryCompanyId"], PINNED_ID);
        assert_eq!(body["primaryCompanyStatus"], "missing");
        assert_eq!(body["otherUnarchivedCompanyCount"], 1);

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/instance/lifecycle/unarchive-primary",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "primary_company_not_found");
    }

    #[tokio::test]
    async fn cloud_metadata_is_required() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        for config in [
            lifecycle_config(false, Some("fixture-stack")),
            lifecycle_config(true, Some("   ")),
            lifecycle_config(true, None),
        ] {
            let router = app_router(&store, config);
            for (method, uri) in [
                (Method::GET, "/api/instance/lifecycle"),
                (Method::POST, "/api/instance/lifecycle/unarchive-primary"),
            ] {
                let (status, body) = send(router.clone(), board_request(method, uri, None)).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
                assert_eq!(body["error"], "not_cloud_managed", "{body}");
            }
        }
    }

    #[tokio::test]
    async fn caller_cannot_supply_target() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = lifecycle_config(true, Some("fixture-stack"));
        let pinned = primary_company_id(&config).expect("derived id");
        seed_company_row(&store, pinned, "Primary", "PRM", "archived").await;
        let sibling = store
            .create_company("Sibling", "SBT")
            .await
            .expect("sibling");
        sqlx::query("UPDATE companies SET status = 'archived' WHERE id = ?")
            .bind(sibling.id.to_string())
            .execute(store.pool())
            .await
            .expect("archive sibling");

        let router = app_router(&store, lifecycle_config(true, Some("fixture-stack")));
        let (status, body) = send(
            router,
            board_request(
                Method::POST,
                &format!(
                    "/api/instance/lifecycle/unarchive-primary?companyId={}&primaryCompanyId={}",
                    sibling.id, sibling.id
                ),
                Some(json!({ "companyId": sibling.id.to_string() })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "status": "active", "changed": true }));
        assert_eq!(company_status(&store, pinned).await, "active");
        assert_eq!(company_status(&store, sibling.id).await, "archived");
    }

    #[tokio::test]
    async fn unarchive_is_idempotent_and_attributed() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = lifecycle_config(true, Some("fixture-stack"));
        let pinned = primary_company_id(&config).expect("derived id");
        seed_company_row(&store, pinned, "Primary", "PRM", "archived").await;
        let agent = store
            .create_agent(
                pinned,
                "PausedAgent",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        sqlx::query("UPDATE agents SET pause_reason = 'company_archived' WHERE id = ?")
            .bind(agent.id.to_string())
            .execute(store.pool())
            .await
            .expect("pause agent");
        let other = store
            .create_agent(
                pinned,
                "OtherAgent",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("other agent");
        sqlx::query("UPDATE agents SET pause_reason = 'manual' WHERE id = ?")
            .bind(other.id.to_string())
            .execute(store.pool())
            .await
            .expect("pause other");

        let router = app_router(&store, lifecycle_config(true, Some("fixture-stack")));
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/instance/lifecycle/unarchive-primary",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "status": "active", "changed": true }));

        // Second instance admin (direct actor fixture): idempotent.
        let state = AppState::new(store.clone(), lifecycle_config(true, Some("fixture-stack")));
        let second_admin = board_actor(new_id(), true, Vec::new());
        let (status, body) =
            call_direct(post_unarchive_primary(State(state), second_admin).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "status": "active", "changed": false }));

        let audits = audit_rows(&store, pinned).await;
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].0, "local-board");
        let details: serde_json::Value = serde_json::from_str(&audits[0].1).expect("details json");
        assert_eq!(details["agentsRestored"], 1);

        // Agent rows retain their original data.
        let kept: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT pause_reason FROM agents WHERE company_id = ? ORDER BY name ASC",
        )
        .bind(pinned.to_string())
        .fetch_all(store.pool())
        .await
        .expect("agent rows after");
        assert_eq!(
            kept,
            vec![
                Some("manual".to_owned()),
                Some("company_archived".to_owned())
            ]
        );
    }

    #[tokio::test]
    async fn concurrent_unarchive_audits_once() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = lifecycle_config(true, Some("fixture-stack"));
        let pinned = primary_company_id(&config).expect("derived id");
        seed_company_row(&store, pinned, "Primary", "PRM", "archived").await;
        let router = app_router(&store, lifecycle_config(true, Some("fixture-stack")));

        let first = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/instance/lifecycle/unarchive-primary",
                None,
            ),
        );
        let second = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/instance/lifecycle/unarchive-primary",
                None,
            ),
        );
        let (first, second) = tokio::join!(first, second);
        for (status, body) in [&first, &second] {
            assert_eq!(*status, StatusCode::OK, "{body}");
        }
        let changed: Vec<bool> = [&first, &second]
            .iter()
            .map(|(_, body)| body["changed"].as_bool().expect("changed"))
            .collect();
        assert_eq!(changed.iter().filter(|c| **c).count(), 1, "{changed:?}");
        assert_eq!(audit_rows(&store, pinned).await.len(), 1);
        assert_eq!(company_status(&store, pinned).await, "active");
    }

    #[tokio::test]
    async fn unarchive_preserves_paused_status() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = lifecycle_config(true, Some("fixture-stack"));
        let pinned = primary_company_id(&config).expect("derived id");
        seed_company_row(&store, pinned, "Primary", "PRM", "paused").await;
        let router = app_router(&store, lifecycle_config(true, Some("fixture-stack")));
        let (status, body) = send(
            router,
            board_request(
                Method::POST,
                "/api/instance/lifecycle/unarchive-primary",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "status": "paused", "changed": false }));
        assert_eq!(audit_rows(&store, pinned).await.len(), 0);
        let updated_at: String =
            sqlx::query_scalar("SELECT updated_at FROM companies WHERE id = ?")
                .bind(pinned.to_string())
                .fetch_one(store.pool())
                .await
                .expect("updated_at");
        assert_eq!(updated_at, "2026-01-01T00:00:00.000Z");
    }

    #[tokio::test]
    async fn unarchive_is_atomic() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = lifecycle_config(true, Some("fixture-stack"));
        let pinned = primary_company_id(&config).expect("derived id");
        seed_company_row(&store, pinned, "Primary", "PRM", "archived").await;
        sqlx::query(
            "CREATE TRIGGER fail_reactivated BEFORE INSERT ON activity_log \
             WHEN NEW.action = 'company.reactivated' \
             BEGIN SELECT RAISE(ABORT, 'audit rejected'); END",
        )
        .execute(store.pool())
        .await
        .expect("install trigger");

        let router = app_router(&store, lifecycle_config(true, Some("fixture-stack")));
        let (status, body) = send(
            router,
            board_request(
                Method::POST,
                "/api/instance/lifecycle/unarchive-primary",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["error"], "internal server error");
        assert_eq!(company_status(&store, pinned).await, "archived");
        assert_eq!(audit_rows(&store, pinned).await.len(), 0);
    }

    #[tokio::test]
    async fn instance_admin_gate_precedes_config_lookup() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        // Self-hosted: no cloud token, no stack id. Refused callers
        // must get 401/403, never the 404 config error.
        let config = lifecycle_config(false, None);
        let pinned =
            primary_company_id(&lifecycle_config(true, Some("fixture-stack"))).expect("derived id");
        let state = AppState::new(store.clone(), config);
        let company_id = Uuid::new_v4();

        let (status, body) =
            call_direct(get_instance_lifecycle(State(state.clone()), Actor::None).await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let agent_actor = Actor::Agent {
            agent_id: new_id(),
            company_id,
            responsible_user_id: "user-1".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let (status, body) =
            call_direct(get_instance_lifecycle(State(state.clone()), agent_actor.clone()).await)
                .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");

        for actor in [
            board_actor(new_id(), false, vec![company_id]),
            board_actor(new_id(), false, Vec::new()),
        ] {
            let (status, body) =
                call_direct(get_instance_lifecycle(State(state.clone()), actor.clone()).await)
                    .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"], "Instance admin required");
            let (status, body) =
                call_direct(post_unarchive_primary(State(state.clone()), actor).await).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"], "Instance admin required");
        }
        let _ = pinned;
    }
}
