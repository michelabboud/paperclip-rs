//! Company skill-policy store/evaluate routes (Phase 11 contract
//! S6.2): GET/PUT/DELETE `/api/companies/{cid}/skill-policy` +
//! `POST .../skill-policy/evaluate` over migration 0032.
//!
//! Pins: GET/evaluate use `require_company`; PUT/DELETE and
//! evaluate-other-agent require the admin pin — Board AND
//! (`instance_admin` OR local-implicit source), else 403 (upstream
//! also allows `users:manage_permissions` grants; no Rust
//! substrate, recorded stricter in the contract). Agent principal
//! resolution reads the agent row's role; cross-company agent →
//! 403. Validation is strict-body 422 (validator-first, mirroring
//! upstream route order). Policy is store+evaluate ONLY: no gate
//! wiring into any skill mutation (decision D7); the evaluator's
//! legacy-grant fallback is omitted (no grants table — see
//! `services/skill_policy`).
//!
//! Wiring (`pub mod`, `app()` merge, ROUTE_CATALOG rows) is INT's.

use crate::services::skill_policy::{SkillPolicyPrincipal, validate_evaluate, validate_replace};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::services::skill_policy as policy;

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/skill-policy",
            axum::routing::get(get_skill_policy)
                .put(put_skill_policy)
                .delete(delete_skill_policy),
        )
        .route(
            "/api/companies/{cid}/skill-policy/evaluate",
            axum::routing::post(post_evaluate_skill_policy),
        )
}

fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

/// Admin pin: board AND (instance admin OR local-implicit source).
fn assert_can_administer(actor: &Actor) -> Result<(), ApiError> {
    match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
        | Actor::Board {
            instance_admin: true,
            ..
        } => Ok(()),
        Actor::Board { .. } => Err(ApiError::forbidden(
            "Skill policy administration authority required",
        )),
        Actor::Agent { .. } => Err(ApiError::forbidden(
            "Skill policy administration authority required",
        )),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// Effective-policy response shape (upstream `EffectiveSkillPolicy`):
/// store extras (`companyId`, timestamps) are projected away.
fn effective_json(store_value: &Value) -> Value {
    json!({
        "schemaVersion": store_value.get("schemaVersion").cloned().unwrap_or_else(|| json!(1)),
        "revision": store_value.get("revision").cloned().unwrap_or_else(|| json!(0)),
        "defaultEffect": store_value.get("defaultEffect").cloned().unwrap_or_else(|| json!("allow")),
        "rules": store_value.get("rules").cloned().unwrap_or_else(|| json!([])),
        "materialized": store_value.get("materialized").cloned().unwrap_or(Value::Bool(false)),
    })
}

async fn resolve_agent_principal(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
) -> Result<SkillPolicyPrincipal, ApiError> {
    let agent = state
        .store
        .get_agent(agent_id)
        .await
        .map_err(|_| ApiError::not_found("Agent not found"))?;
    if agent.company_id != company_id {
        return Err(ApiError::forbidden(
            "Agent cannot be evaluated for another company",
        ));
    }
    Ok(SkillPolicyPrincipal::agent(
        agent.id.to_string(),
        Some(agent.role.as_str().to_owned()),
    ))
}

async fn get_skill_policy(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let stored = state.store.get_skill_policy(company_id).await?;
    ok(effective_json(&stored))
}

async fn put_skill_policy(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let (document, expected_revision) = validate_replace(&body).map_err(ApiError::validation)?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    assert_can_administer(&actor)?;
    let stored = state
        .store
        .replace_skill_policy(company_id, expected_revision, &document)
        .await?;
    ok(effective_json(&stored))
}

async fn delete_skill_policy(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    assert_can_administer(&actor)?;
    state.store.reset_skill_policy(company_id).await?;
    let stored = state.store.get_skill_policy(company_id).await?;
    ok(effective_json(&stored))
}

async fn post_evaluate_skill_policy(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let input = validate_evaluate(&body).map_err(ApiError::validation)?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let principal = match input.principal_agent_id {
        Some(agent_id) => {
            assert_can_administer(&actor)?;
            resolve_agent_principal(&state, company_id, agent_id).await?
        }
        None => match &actor {
            Actor::Agent { agent_id, .. } => {
                resolve_agent_principal(&state, company_id, *agent_id).await?
            }
            Actor::Board { user_id, .. } => SkillPolicyPrincipal::board(user_id.to_string()),
            Actor::None => {
                return Err(ApiError::forbidden("Authenticated company actor required"));
            }
        },
    };
    let stored = state.store.get_skill_policy(company_id).await?;
    ok(policy::evaluate(
        &stored,
        &principal,
        &input.action,
        &input.resource,
    ))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::{ConnectInfo, Path, State};
    use axum::http::{Method, Request, StatusCode};
    use paperclip_domain::{AdapterType, AgentRole};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::hash_agent_key;
    use crate::config::Config;

    async fn setup() -> (axum::Router, paperclip_db::Store, AppState) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        (routes().with_state(state.clone()), store, state)
    }

    fn request(method: Method, uri: &str, bearer: Option<&str>, body: Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json");
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let mut req = builder.body(Body::from(body.to_string())).expect("request");
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::from([127, 0, 0, 1]),
            49152,
        )));
        req
    }

    async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn seed_agent(
        store: &paperclip_db::Store,
        company_id: Uuid,
        name: &str,
        raw_key: &str,
    ) -> Uuid {
        let agent = store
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
            .expect("agent");
        store
            .insert_agent_key(
                agent.id,
                company_id,
                "test",
                &hash_agent_key(raw_key),
                "user-1",
            )
            .await
            .expect("agent key");
        agent.id
    }

    fn deny_policy(expected: i64) -> Value {
        json!({
            "schemaVersion": 1,
            "defaultEffect": "allow",
            "rules": [{
                "id": "deny-create",
                "priority": 0,
                "effect": "deny",
                "subject": {"type": "all_agents"},
                "actions": ["skills.create"],
            }],
            "expectedRevision": expected,
        })
    }

    #[tokio::test]
    async fn policy_lifecycle_occ_reset_and_projection() {
        let (router, store, _state) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let uri = format!("/api/companies/{}/skill-policy", company.id);

        // No-row open default, projected (no store extras).
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &uri, None, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["materialized"], json!(false));
        assert_eq!(body["revision"], json!(0));
        assert_eq!(body["defaultEffect"], json!("allow"));
        assert!(body.get("companyId").is_none(), "{body}");
        assert!(body.get("createdAt").is_none(), "{body}");

        // Board PUT (local-implicit admin) materializes revision 1.
        let (status, body) = send(
            router.clone(),
            request(Method::PUT, &uri, None, deny_policy(0)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], json!(1));
        assert_eq!(body["materialized"], json!(true));

        // Stale expectedRevision -> 409 Conflict.
        let (status, body) = send(
            router.clone(),
            request(Method::PUT, &uri, None, deny_policy(0)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Fresh expectedRevision advances to 2.
        let (status, body) = send(
            router.clone(),
            request(Method::PUT, &uri, None, deny_policy(1)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], json!(2));

        // DELETE reset returns the open default at revision 0.
        let (status, body) = send(
            router.clone(),
            request(Method::DELETE, &uri, None, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], json!(0));
        assert_eq!(body["materialized"], json!(false));
        assert_eq!(body["rules"], json!([]));
    }

    #[tokio::test]
    async fn policy_admin_pin_and_strict_body() {
        let (router, store, state) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let _agent_id = seed_agent(&store, company.id, "Worker", "agent-key").await;
        let uri = format!("/api/companies/{}/skill-policy", company.id);

        // Agent PUT -> 403 (admin pin), policy stays unmaterialized.
        let (status, body) = send(
            router.clone(),
            request(Method::PUT, &uri, Some("agent-key"), deny_policy(0)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            store.get_skill_policy(company.id).await.expect("policy")["materialized"],
            json!(false)
        );

        // Board non-admin (session, member, not instance admin) -> 403,
        // exercised by direct handler call with a constructed Actor.
        let non_admin = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company.id],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let err = put_skill_policy(
            State(state.clone()),
            non_admin,
            Path(company.id.to_string()),
            Json(deny_policy(0)),
        )
        .await
        .expect_err("non-admin board must be refused");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        // Strict-body 422s (board): unknown key, bad action.
        for bad in [
            json!({"schemaVersion": 1, "defaultEffect": "allow", "rules": [], "expectedRevision": 0, "bogus": 1}),
            json!({"schemaVersion": 1, "defaultEffect": "allow", "rules": [{
                "id": "x", "priority": 0, "effect": "deny",
                "subject": {"type": "all_agents"}, "actions": ["skills.fly"],
            }], "expectedRevision": 0}),
        ] {
            let (status, body) = send(router.clone(), request(Method::PUT, &uri, None, bad)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        // Agent DELETE -> 403 as well.
        let (status, body) = send(
            router.clone(),
            request(Method::DELETE, &uri, Some("agent-key"), json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn policy_evaluate_routes() {
        let (router, store, _state) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let other_company = store
            .create_company("Beta", "BET")
            .await
            .expect("other company");
        let agent_id = seed_agent(&store, company.id, "Worker", "agent-key").await;
        let peer_id = seed_agent(&store, company.id, "Peer", "peer-key").await;
        let foreign_id = seed_agent(&store, other_company.id, "Foreign", "foreign-key").await;
        let uri = format!("/api/companies/{}/skill-policy", company.id);
        let eval_uri = format!("{uri}/evaluate");

        let (status, body) = send(
            router.clone(),
            request(Method::PUT, &uri, None, deny_policy(0)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Agent evaluates itself (no principal): explicit deny.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &eval_uri,
                Some("agent-key"),
                json!({"action": "skills.create"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allowed"], json!(false));
        assert_eq!(body["reason"], json!("explicit_rule"));
        assert_eq!(body["matchedRuleId"], json!("deny-create"));

        // Agent evaluating ANOTHER agent -> 403 (admin pin).
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &eval_uri,
                Some("agent-key"),
                json!({
                    "action": "skills.create",
                    "principal": {"agentId": peer_id.to_string()},
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Board (admin) evaluates a named agent.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &eval_uri,
                None,
                json!({
                    "action": "skills.create",
                    "principal": {"agentId": agent_id.to_string()},
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allowed"], json!(false));

        // Cross-company principal -> 403; unknown principal -> 404.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &eval_uri,
                None,
                json!({
                    "action": "skills.create",
                    "principal": {"agentId": foreign_id.to_string()},
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &eval_uri,
                None,
                json!({
                    "action": "skills.create",
                    "principal": {"agentId": Uuid::new_v4().to_string()},
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
}
