//! Tool applications list (W3-07):
//! `GET /api/companies/{cid}/tools/applications` returns the
//! company-visible application descriptors for the Connectors
//! page, newest first (`updatedAt DESC, id DESC`, archived
//! rows included). Shares its path with the W3-06 POST route;
//! both handlers register without duplicating.
//!
//! Gates mirror the Rust connection list (documented
//! divergence): malformed company UUID 404 `company not found`,
//! `require_company` then `require_board`, company existence
//! verified — unreachable companies answer 404
//! `resource not found`.
//!
//! Plugin-backed descriptors are hidden (plugin_id set,
//! `paperclip_plugin` type, or first nonempty
//! `metadata.sourceTemplateKey`/`galleryKey` starting with
//! `plugin-`): upstream admits ready plugin connectors via
//! its plugin catalog, substrate this port does not have.
//! Metadata projects allowlisted keys only
//! (`sourceTemplateKey`, `galleryKey`, `purpose`), redacted.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{StoreError, ToolApplicationRow};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/companies/{cid}/tools/applications",
        get(list_applications),
    )
}

type HandlerResult = Result<Response, ApiError>;

fn plugin_hidden(row: &ToolApplicationRow) -> bool {
    if row.plugin_id.is_some() || row.type_ == "paperclip_plugin" {
        return true;
    }
    if let Ok(Value::Object(metadata)) = serde_json::from_str::<Value>(&row.metadata) {
        for key in ["sourceTemplateKey", "galleryKey"] {
            if let Some(text) = metadata.get(key).and_then(Value::as_str)
                && !text.is_empty()
            {
                return text.starts_with("plugin-");
            }
        }
    }
    false
}

fn valid_source_key(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= 300
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
}

/// List metadata projection: malformed/non-object → null;
/// object → allowlisted keys only, redacted.
fn list_metadata(row: &ToolApplicationRow) -> Value {
    let Ok(Value::Object(metadata)) = serde_json::from_str::<Value>(&row.metadata) else {
        return Value::Null;
    };
    let mut out = Map::new();
    for key in ["sourceTemplateKey", "galleryKey"] {
        if let Some(text) = metadata.get(key).and_then(Value::as_str)
            && valid_source_key(text)
        {
            out.insert(key.to_owned(), Value::String(text.to_owned()));
        }
    }
    if let Some(purpose) = metadata.get("purpose").and_then(Value::as_str)
        && matches!(purpose, "tool" | "channel" | "ai")
    {
        out.insert("purpose".to_owned(), Value::String(purpose.to_owned()));
    }
    paperclip_domain::redaction::redact_value(&Value::Object(out))
}

fn application_list_json(row: &ToolApplicationRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "applicationKey": row.application_key,
        "name": row.name,
        "description": row.description,
        "type": row.type_,
        "status": row.status,
        "pluginId": row.plugin_id,
        "ownerAgentId": row.owner_agent_id.map(|id| id.to_string()),
        "ownerUserId": row.owner_user_id,
        "metadata": list_metadata(row),
        "archivedAt": row.archived_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

async fn list_applications(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_cid): Path<String>,
) -> HandlerResult {
    let cid = Uuid::parse_str(&raw_cid).map_err(|_| ApiError::not_found("company not found"))?;
    actor.require_company(cid)?;
    actor.require_board()?;
    state
        .store
        .get_company(cid)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::resource_not_found(),
            _ => ApiError::internal("internal server error"),
        })?;
    let rows = state
        .store
        .list_tool_applications(cid)
        .await
        .map_err(|_| ApiError::internal("internal server error"))?;
    let applications: Vec<Value> = rows
        .iter()
        .filter(|row| !plugin_hidden(row))
        .map(application_list_json)
        .collect();
    Ok((
        StatusCode::OK,
        Json(json!({ "applications": applications })),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-tool-applications-list-route-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

    fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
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

    fn agent_request(method: Method, uri: &str, key: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .expect("request")
    }

    fn anonymous_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn create_company(router: &Router, prefix: &str) -> Uuid {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        Uuid::parse_str(company["id"].as_str().expect("company id")).expect("uuid")
    }

    async fn agent_key(router: &Router, cid: Uuid) -> String {
        let (status, agent) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": "Worker" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        let agent_id = agent["id"].as_str().expect("agent id");
        let (status, key_body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/agents/{agent_id}/keys"),
                Some(json!({ "name": "k1", "responsibleUserId": "user-1" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{key_body}");
        key_body["key"].as_str().expect("plaintext key").to_owned()
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/tools/applications")
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_app(
        state: &AppState,
        cid: Uuid,
        id: Uuid,
        name: &str,
        type_: &str,
        status: &str,
        application_key: Option<&str>,
        description: Option<&str>,
        plugin_id: Option<&str>,
        owner_user_id: Option<&str>,
        metadata: &str,
        archived_at: Option<&str>,
        created_at: &str,
        updated_at: &str,
    ) {
        sqlx::query(
            "INSERT INTO tool_applications (id, company_id, application_key, name, \
             description, type, status, plugin_id, owner_agent_id, owner_user_id, \
             metadata, archived_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(application_key)
        .bind(name)
        .bind(description)
        .bind(type_)
        .bind(status)
        .bind(plugin_id)
        .bind(owner_user_id)
        .bind(metadata)
        .bind(archived_at)
        .bind(created_at)
        .bind(updated_at)
        .execute(state.store.pool())
        .await
        .expect("seed application");
    }

    async fn activity_total(state: &AppState) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM activity_log")
            .fetch_one(state.store.pool())
            .await
            .expect("activity total")
    }

    async fn body_of(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call_direct(state: &AppState, actor: Actor, cid_raw: &str) -> (StatusCode, Value) {
        match list_applications(State(state.clone()), actor, Path(cid_raw.to_owned())).await {
            Ok(response) => body_of(response).await,
            Err(err) => body_of(err.into_response()).await,
        }
    }

    #[tokio::test]
    async fn applications_list_empty_and_repeatable() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LA").await;
        let before = activity_total(&state).await;
        for _ in 0..2 {
            let (status, body) =
                send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body, json!({ "applications": [] }));
        }
        assert_eq!(activity_total(&state).await, before);
    }

    #[tokio::test]
    async fn applications_list_exact_projection_and_order() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LB").await;
        let legacy = Uuid::new_v4();
        let tie_low = Uuid::parse_str("00000000-0000-7000-8000-000000000001").expect("uuid");
        let tie_high = Uuid::parse_str("00000000-0000-7000-8000-000000000002").expect("uuid");
        let archived = Uuid::new_v4();

        seed_app(
            &state,
            cid,
            legacy,
            "Legacy",
            "mcp_http",
            "active",
            None,
            None,
            None,
            None,
            "{}",
            None,
            "2026-06-01T10:00:00.000Z",
            "2026-06-01T10:00:00.000Z",
        )
        .await;
        seed_app(
            &state,
            cid,
            tie_low,
            "Tie Low",
            "rest_api",
            "active",
            Some("tie-low"),
            None,
            None,
            None,
            "{}",
            None,
            "2026-06-02T10:00:00.000Z",
            "2026-06-02T10:00:00.000Z",
        )
        .await;
        seed_app(
            &state,
            cid,
            tie_high,
            "Tie High",
            "rest_api",
            "disabled",
            Some("tie-high"),
            None,
            None,
            None,
            "{}",
            None,
            "2026-06-02T10:00:00.000Z",
            "2026-06-02T10:00:00.000Z",
        )
        .await;
        seed_app(
            &state,
            cid,
            archived,
            "Archived App",
            "chat",
            "archived",
            Some("old-app"),
            Some("Old desc"),
            None,
            Some("user-7"),
            "{\"sourceTemplateKey\":\"tpl-1\",\"purpose\":\"tool\"}",
            Some("2026-06-03T09:00:00.000Z"),
            "2026-06-01T11:00:00.000Z",
            "2026-06-03T10:00:00.000Z",
        )
        .await;

        let (status, body) = send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let apps = body["applications"].as_array().expect("applications");
        let ids: Vec<&str> = apps.iter().filter_map(|row| row["id"].as_str()).collect();
        assert_eq!(
            ids,
            vec![
                archived.to_string().as_str(),
                tie_high.to_string().as_str(),
                tie_low.to_string().as_str(),
                legacy.to_string().as_str(),
            ]
        );

        let legacy_row = apps
            .iter()
            .find(|row| row["id"] == legacy.to_string())
            .expect("legacy row");
        assert_eq!(legacy_row.as_object().expect("object").len(), 14);
        assert_eq!(legacy_row["applicationKey"], Value::Null);
        assert_eq!(legacy_row["description"], Value::Null);
        assert_eq!(legacy_row["pluginId"], Value::Null);
        assert_eq!(legacy_row["ownerAgentId"], Value::Null);
        assert_eq!(legacy_row["ownerUserId"], Value::Null);
        assert_eq!(legacy_row["metadata"], json!({}));
        assert_eq!(legacy_row["archivedAt"], Value::Null);

        let archived_row = &apps[0];
        assert_eq!(archived_row["description"], "Old desc");
        assert_eq!(archived_row["ownerUserId"], "user-7");
        assert_eq!(archived_row["archivedAt"], "2026-06-03T09:00:00.000Z");
        assert_eq!(
            archived_row["metadata"],
            json!({ "sourceTemplateKey": "tpl-1", "purpose": "tool" })
        );
    }

    #[tokio::test]
    async fn applications_list_preserves_company_boundary() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LC").await;
        let foreign_cid = create_company(&router, "LD").await;
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Mine",
            "rest_api",
            "active",
            None,
            None,
            None,
            None,
            "{}",
            None,
            "2026-06-01T10:00:00.000Z",
            "2026-06-01T10:00:00.000Z",
        )
        .await;
        seed_app(
            &state,
            foreign_cid,
            Uuid::new_v4(),
            "Foreign",
            "rest_api",
            "active",
            None,
            None,
            None,
            None,
            "{}",
            None,
            "2026-06-01T10:00:00.000Z",
            "2026-06-01T10:00:00.000Z",
        )
        .await;

        let (status, body) =
            send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let apps = body["applications"].as_array().expect("applications");
        assert_eq!(apps.len(), 1, "{body}");
        assert_eq!(apps[0]["name"], "Mine");

        let (status, body) = call_direct(
            &state,
            session_board(Uuid::new_v4(), vec![foreign_cid]),
            &cid.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        let (status, body) = send(
            router,
            board_request(Method::GET, &uri(Uuid::new_v4()), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn applications_list_uses_board_admission() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LE").await;
        let foreign_cid = create_company(&router, "LF").await;

        let (status, body) = send(router.clone(), anonymous_request(Method::GET, &uri(cid))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let own_key = agent_key(&router, cid).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(cid), &own_key),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");

        let foreign_key = agent_key(&router, foreign_cid).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(cid), &foreign_key),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        for actor in [
            session_board(Uuid::new_v4(), vec![cid]),
            Actor::Board {
                user_id: Uuid::new_v4(),
                source: BoardSource::Session,
                company_scope: None,
                instance_admin: true,
                memberships: Vec::new(),
                read_only_companies: Vec::new(),
                read_only: false,
                restricted_key: false,
            },
        ] {
            let (status, body) = call_direct(&state, actor, &cid.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }

        let (status, body) = send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn applications_are_shared_company_metadata() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LG").await;
        let owner = Uuid::new_v4();
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Shared App",
            "rest_api",
            "active",
            Some("shared"),
            Some("Shared desc"),
            None,
            Some(&owner.to_string()),
            "{}",
            None,
            "2026-06-01T10:00:00.000Z",
            "2026-06-01T10:00:00.000Z",
        )
        .await;

        let mut bodies = Vec::new();
        for user in [owner, Uuid::new_v4()] {
            let (status, body) =
                call_direct(&state, session_board(user, vec![cid]), &cid.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            bodies.push(body);
        }
        assert_eq!(bodies[0], bodies[1]);
        let descriptor = &bodies[0]["applications"][0];
        assert_eq!(descriptor.as_object().expect("object").len(), 14);
        let rendered = bodies[0].to_string();
        assert!(!rendered.contains("credential"), "{rendered}");
        assert!(!rendered.contains("secret"), "{rendered}");
    }

    #[tokio::test]
    async fn applications_hide_unavailable_plugin_sources() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LH").await;
        let stamp = "2026-06-01T10:00:00.000Z";
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Ordinary",
            "rest_api",
            "active",
            None,
            None,
            None,
            None,
            "{}",
            None,
            stamp,
            stamp,
        )
        .await;
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Plugin Fk",
            "rest_api",
            "active",
            None,
            None,
            Some("00000000-0000-7000-8000-000000009999"),
            None,
            "{}",
            None,
            stamp,
            stamp,
        )
        .await;
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Plugin Type",
            "paperclip_plugin",
            "active",
            None,
            None,
            None,
            None,
            "{}",
            None,
            stamp,
            stamp,
        )
        .await;
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Plugin Template",
            "rest_api",
            "active",
            None,
            None,
            None,
            None,
            "{\"sourceTemplateKey\":\"plugin-foo\"}",
            None,
            stamp,
            stamp,
        )
        .await;
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Builtin Template",
            "rest_api",
            "active",
            None,
            None,
            None,
            None,
            "{\"sourceTemplateKey\":\"tpl-ok\",\"galleryKey\":\"plugin-bar\"}",
            None,
            stamp,
            stamp,
        )
        .await;
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Plugin Gallery",
            "rest_api",
            "active",
            None,
            None,
            None,
            None,
            "{\"galleryKey\":\"plugin-baz\"}",
            None,
            stamp,
            stamp,
        )
        .await;

        let (status, body) = send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let names: Vec<&str> = body["applications"]
            .as_array()
            .expect("applications")
            .iter()
            .filter_map(|row| row["name"].as_str())
            .collect();
        assert_eq!(names.len(), 2, "{body}");
        assert!(names.contains(&"Ordinary"), "{body}");
        assert!(names.contains(&"Builtin Template"), "{body}");
    }

    #[tokio::test]
    async fn applications_refuse_bad_id_and_filter_metadata() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LI").await;

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                "/api/companies/not-a-uuid/tools/applications",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "company not found");

        let stamp = "2026-06-01T10:00:00.000Z";
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Malformed Meta",
            "rest_api",
            "active",
            None,
            None,
            None,
            None,
            "not json",
            None,
            stamp,
            stamp,
        )
        .await;
        seed_app(
            &state,
            cid,
            Uuid::new_v4(),
            "Rich Meta",
            "rest_api",
            "active",
            None,
            None,
            None,
            None,
            "{\"sourceTemplateKey\":\"good-key\",\"galleryKey\":\"bad key!\",\
             \"purpose\":\"bogus\",\"extra\":\"drop\",\"secret\":\"hide\"}",
            None,
            stamp,
            stamp,
        )
        .await;

        let (status, body) = send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let apps = body["applications"].as_array().expect("applications");
        let malformed = apps
            .iter()
            .find(|row| row["name"] == "Malformed Meta")
            .expect("malformed row");
        assert_eq!(malformed["metadata"], Value::Null);
        let rich = apps
            .iter()
            .find(|row| row["name"] == "Rich Meta")
            .expect("rich row");
        assert_eq!(rich["metadata"], json!({ "sourceTemplateKey": "good-key" }));
    }
}
