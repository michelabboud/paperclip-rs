//! Agent configuration and icon reference texts (W2-54):
//! static `text/plain` documents for board users and for agents
//! holding explicit hiring permission. Only the caller's own
//! permissions are read from the store; adapter names select
//! entries in the compiled catalog.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::StoreError;
use serde_json::Value;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_adapters::{CONCRETE_TYPES, config_fields};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/llms/agent-configuration.txt",
            get(get_agent_configuration_index),
        )
        .route(
            "/api/llms/agent-configuration/{file}",
            get(get_agent_configuration_doc),
        )
        .route("/api/llms/agent-icons.txt", get(get_agent_icons_doc))
}

type HandlerResult = Result<Response, ApiError>;

const PERMISSION_ERROR: &str = "Missing permission to read agent configuration reflection";

/// Admission (W2-54): board actors pass; agents pass only with
/// their own stored boolean `canCreateAgents: true` in their own
/// company. Runs before any adapter type is resolved.
async fn require_llms_reader(state: &AppState, actor: &Actor) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
        Actor::Agent {
            agent_id,
            company_id,
            ..
        } => {
            let refused = || ApiError::forbidden(PERMISSION_ERROR);
            let agent = state
                .store
                .get_agent(*agent_id)
                .await
                .map_err(|err| match err {
                    StoreError::NotFound(_) => refused(),
                    other => ApiError::from(other),
                })?;
            if agent.company_id != *company_id {
                return Err(refused());
            }
            let permissions =
                state
                    .store
                    .get_agent_permissions(*agent_id)
                    .await
                    .map_err(|err| match err {
                        StoreError::NotFound(_) => refused(),
                        other => ApiError::from(other),
                    })?;
            if permissions.get("canCreateAgents").and_then(Value::as_bool) == Some(true) {
                Ok(())
            } else {
                Err(refused())
            }
        }
    }
}

fn text_response(status: StatusCode, body: String) -> HandlerResult {
    let mut response = (status, Body::from(body)).into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    Ok(response)
}

async fn get_agent_configuration_index(
    State(state): State<AppState>,
    actor: Actor,
) -> HandlerResult {
    require_llms_reader(&state, &actor).await?;
    let mut lines: Vec<String> = vec![
        "# Paperclip Agent Configuration Index".to_owned(),
        String::new(),
        "Installed adapters:".to_owned(),
    ];
    for adapter_type in CONCRETE_TYPES {
        lines.push(format!(
            "- {adapter_type}: /api/llms/agent-configuration/{adapter_type}.txt"
        ));
    }
    lines.extend(
        [
            "",
            "Related API endpoints:",
            "- GET /api/adapters/{type}/config-schema",
            "- GET /api/agents/{id}",
            "- POST /api/companies/{cid}/agent-hires",
            "",
            "Agent identity references:",
            "- GET /api/llms/agent-icons.txt",
            "",
            "Notes:",
            "- Use the paperclip-create-agent skill for end-to-end hiring, including adapter reflection, instruction source selection, icon choice, desiredSkills, sourceIssueId/sourceIssueIds and approval follow-up.",
            "- Timer heartbeats are opt-in for new hires. Leave runtimeConfig.heartbeat.enabled false unless the role truly needs scheduled work or the user explicitly asked for it.",
            "",
        ]
        .iter()
        .map(|line| (*line).to_owned()),
    );
    text_response(StatusCode::OK, lines.join("\n"))
}

async fn get_agent_configuration_doc(
    State(state): State<AppState>,
    actor: Actor,
    Path(file): Path<String>,
) -> HandlerResult {
    require_llms_reader(&state, &actor).await?;
    let Some(adapter_type) = file.strip_suffix(".txt") else {
        return Err(ApiError::not_found("resource not found"));
    };
    if adapter_type.is_empty()
        || !adapter_type
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ApiError::not_found("resource not found"));
    }
    let Some(fields) = config_fields(adapter_type) else {
        return text_response(
            StatusCode::NOT_FOUND,
            format!("Unknown adapter type: {adapter_type}"),
        );
    };
    let serialized = serde_json::to_string(&serde_json::json!({ "fields": fields }))
        .map_err(|_| ApiError::internal("failed to serialize adapter configuration"))?;
    text_response(
        StatusCode::OK,
        format!(
            "# {adapter_type} agent configuration\n\nAdapter: {adapter_type}\n\n`adapterConfig` field descriptors:\n\n```json\n{serialized}\n```\n"
        ),
    )
}

const AGENT_ICON_NAMES: [&str; 41] = [
    "bot",
    "cpu",
    "brain",
    "zap",
    "rocket",
    "code",
    "terminal",
    "shield",
    "eye",
    "search",
    "wrench",
    "hammer",
    "lightbulb",
    "sparkles",
    "star",
    "heart",
    "flame",
    "bug",
    "cog",
    "database",
    "globe",
    "lock",
    "mail",
    "message-square",
    "file-code",
    "git-branch",
    "package",
    "puzzle",
    "target",
    "wand",
    "atom",
    "circuit-board",
    "radar",
    "swords",
    "telescope",
    "microscope",
    "crown",
    "gem",
    "hexagon",
    "pentagon",
    "fingerprint",
];

async fn get_agent_icons_doc(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    require_llms_reader(&state, &actor).await?;
    let mut lines: Vec<String> = vec![
        "# Paperclip Agent Icon Names".to_owned(),
        String::new(),
        "Set the `icon` field on hire/create payloads to one of:".to_owned(),
    ];
    lines.extend(AGENT_ICON_NAMES.iter().map(|name| format!("- {name}")));
    lines.extend(
        [
            "",
            "Example:",
            "{ \"name\": \"SearchOps\", \"role\": \"researcher\", \"icon\": \"search\" }",
            "",
        ]
        .iter()
        .map(|line| (*line).to_owned()),
    );
    text_response(StatusCode::OK, lines.join("\n"))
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
    use paperclip_domain::{AdapterType, AgentRole, new_id};
    use serde_json::json;
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::auth::sha256_hex;
    use crate::config::Config;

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

    fn llms_config(authenticated: bool) -> Config {
        let mut vars: HashMap<String, String> = HashMap::new();
        vars.insert("PAPERCLIP_HOME".to_owned(), temp_home("llms"));
        if authenticated {
            vars.insert(
                "PAPERCLIP_DEPLOYMENT_MODE".to_owned(),
                "authenticated".to_owned(),
            );
            vars.insert(
                "PAPERCLIP_SIGNING_SECRET".to_owned(),
                "llms-test-signing-secret-0123456789".to_owned(),
            );
            vars.insert(
                "PAPERCLIP_AUTH_DISABLE_SIGN_UP".to_owned(),
                "false".to_owned(),
            );
        }
        Config::from_getter(move |key| vars.get(key).cloned()).expect("llms config")
    }

    fn app_router(store: &paperclip_db::Store, authenticated: bool) -> Router {
        crate::app(AppState::new(store.clone(), llms_config(authenticated)))
    }

    fn board_request(uri: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    fn key_request(uri: &str, key: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(44)));
        req
    }

    fn anonymous_request(uri: &str) -> Request<Body> {
        Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send_text(
        router: Router,
        req: Request<Body>,
    ) -> (StatusCode, String, axum::http::HeaderMap) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            String::from_utf8_lossy(&bytes).into_owned(),
            headers,
        )
    }

    async fn seed_agent(
        store: &paperclip_db::Store,
        cid: Uuid,
        raw_key: &str,
        permissions: Value,
    ) -> String {
        let agent = store
            .create_agent(
                cid,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("seed agent");
        sqlx::query("UPDATE agents SET permissions = ? WHERE id = ?")
            .bind(permissions.to_string())
            .bind(agent.id.to_string())
            .execute(store.pool())
            .await
            .expect("set permissions");
        store
            .insert_agent_key(
                agent.id,
                cid,
                "llms-test",
                &crate::auth::hash_agent_key(raw_key),
                "user-1",
            )
            .await
            .expect("seed agent key");
        raw_key.to_owned()
    }

    async fn seed_board_user(
        store: &paperclip_db::Store,
        name: &str,
        email: &str,
    ) -> (Uuid, String) {
        let user = store
            .create_user(name, email, None)
            .await
            .expect("seed user");
        let raw_key = format!("llms-test-key-{email}");
        sqlx::query(
            "INSERT INTO board_api_keys \
                 (id, user_id, company_id, name, key_hash, created_at) \
             VALUES (?, ?, NULL, 'llms-test', ?, '2026-01-01T00:00:00.000Z')",
        )
        .bind(new_id().to_string())
        .bind(user.id.to_string())
        .bind(sha256_hex(&raw_key))
        .execute(store.pool())
        .await
        .expect("seed board key");
        (user.id, raw_key)
    }

    const INDEX_URI: &str = "/api/llms/agent-configuration.txt";
    const ICONS_URI: &str = "/api/llms/agent-icons.txt";

    #[tokio::test]
    async fn llms_static_documents_are_plain_text() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = app_router(&store, false);

        let (status, index, headers) = send_text(router.clone(), board_request(INDEX_URI)).await;
        assert_eq!(status, StatusCode::OK, "{index}");
        assert_eq!(
            headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );
        assert!(
            index.starts_with("# Paperclip Agent Configuration Index\n"),
            "{index}"
        );
        assert!(
            index.ends_with('\n') && !index.ends_with("\n\n"),
            "{index:?}"
        );

        let (status, icons, headers) = send_text(router.clone(), board_request(ICONS_URI)).await;
        assert_eq!(status, StatusCode::OK, "{icons}");
        assert_eq!(
            headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );
        assert!(
            icons.starts_with("# Paperclip Agent Icon Names\n"),
            "{icons}"
        );
        assert!(icons.contains("- bot\n"), "{icons}");
        assert!(icons.contains("- fingerprint\n"), "{icons}");
        assert!(
            icons.contains(
                "{ \"name\": \"SearchOps\", \"role\": \"researcher\", \"icon\": \"search\" }\n"
            ),
            "{icons}"
        );
        assert!(
            icons.ends_with('\n') && !icons.ends_with("\n\n"),
            "{icons:?}"
        );

        let (status, doc, _) = send_text(
            router.clone(),
            board_request("/api/llms/agent-configuration/codex_local.txt"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{doc}");
        assert!(
            doc.starts_with("# codex_local agent configuration\n\nAdapter: codex_local\n"),
            "{doc}"
        );
        let json_line = doc
            .lines()
            .find(|line| line.starts_with("{\"fields\":"))
            .expect("json line");
        let parsed: Value = serde_json::from_str(json_line).expect("json line parses");
        assert_eq!(
            parsed,
            json!({ "fields": config_fields("codex_local").expect("fields") })
        );
        assert!(doc.ends_with("```\n"), "{doc:?}");
    }

    #[tokio::test]
    async fn index_links_resolve_for_every_concrete_adapter() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = app_router(&store, false);
        let (status, index, _) = send_text(router.clone(), board_request(INDEX_URI)).await;
        assert_eq!(status, StatusCode::OK, "{index}");
        assert!(!index.contains("acpx_local"), "{index}");
        let linked: Vec<String> = index
            .lines()
            .filter_map(|line| {
                let rest = line.strip_prefix("- ")?;
                let (adapter_type, link) = rest.split_once(": ")?;
                link.strip_prefix("/api/llms/agent-configuration/")
                    .map(|tail| {
                        assert_eq!(tail, format!("{adapter_type}.txt"));
                        adapter_type.to_owned()
                    })
            })
            .collect();
        let expected: Vec<String> = CONCRETE_TYPES.iter().map(|t| (*t).to_owned()).collect();
        assert_eq!(linked, expected);
        assert!(linked.iter().any(|t| t == "hermes_gateway"));
        for adapter_type in &linked {
            let (status, body, _) = send_text(
                router.clone(),
                board_request(&format!("/api/llms/agent-configuration/{adapter_type}.txt")),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{adapter_type}: {body}");
        }
    }

    #[tokio::test]
    async fn llms_auth_uses_own_boolean_permission() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = app_router(&store, true);
        let company_a = store
            .create_company("Alpha", "LLA")
            .await
            .expect("company a")
            .id;
        let company_b = store
            .create_company("Beta", "LLB")
            .await
            .expect("company b")
            .id;

        let (status, body, _) = send_text(router.clone(), anonymous_request(INDEX_URI)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body, "{\"error\":\"authentication required\"}");

        let cases: Vec<(Value, StatusCode)> = vec![
            (json!({ "canCreateAgents": true }), StatusCode::OK),
            (json!({ "canCreateAgents": false }), StatusCode::FORBIDDEN),
            (json!({}), StatusCode::FORBIDDEN),
            (json!({ "canCreateAgents": "true" }), StatusCode::FORBIDDEN),
            (json!({ "canCreateAgents": 1 }), StatusCode::FORBIDDEN),
        ];
        for (index, (permissions, want)) in cases.into_iter().enumerate() {
            let key = seed_agent(
                &store,
                company_a,
                &format!("llms-agent-a-{index}"),
                permissions,
            )
            .await;
            let (status, body, _) = send_text(router.clone(), key_request(INDEX_URI, &key)).await;
            assert_eq!(status, want, "{body}");
            if want == StatusCode::FORBIDDEN {
                assert_eq!(
                    body,
                    "{\"error\":\"Missing permission to read agent configuration reflection\"}"
                );
            }
        }

        // Another company's agent uses its own permissions.
        let key_b = seed_agent(
            &store,
            company_b,
            "llms-agent-b",
            json!({ "canCreateAgents": true }),
        )
        .await;
        let (status, body, _) = send_text(router.clone(), key_request(INDEX_URI, &key_b)).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Board viewer passes without any agent permission.
        let (viewer_id, viewer_key) =
            seed_board_user(&store, "Viewer", "llviewer@example.com").await;
        store
            .ensure_membership(company_a, "user", &viewer_id.to_string(), Some("viewer"))
            .await
            .expect("viewer membership");
        let (status, body, _) =
            send_text(router.clone(), key_request(INDEX_URI, &viewer_key)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn another_person_gets_same_static_docs() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let auth = app_router(&store, true);
        let local = app_router(&store, false);
        let (viewer_id, viewer_key) =
            seed_board_user(&store, "Viewer", "llviewer2@example.com").await;
        let company = store
            .create_company("Alpha", "LLC")
            .await
            .expect("company")
            .id;
        store
            .ensure_membership(company, "user", &viewer_id.to_string(), Some("viewer"))
            .await
            .expect("membership");
        let activities_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM activity_log")
            .fetch_one(store.pool())
            .await
            .expect("activities before");

        let (status_a, by_viewer, _) =
            send_text(auth.clone(), key_request(INDEX_URI, &viewer_key)).await;
        let (status_b, by_local, _) = send_text(local.clone(), board_request(INDEX_URI)).await;
        assert_eq!(status_a, StatusCode::OK, "{by_viewer}");
        assert_eq!(status_b, StatusCode::OK, "{by_local}");
        assert_eq!(by_viewer, by_local);

        let (status, repeat, _) =
            send_text(auth.clone(), key_request(INDEX_URI, &viewer_key)).await;
        assert_eq!(status, StatusCode::OK, "{repeat}");
        assert_eq!(repeat, by_viewer);

        let activities_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM activity_log")
            .fetch_one(store.pool())
            .await
            .expect("activities after");
        assert_eq!(activities_before, activities_after);
    }

    #[tokio::test]
    async fn adapter_input_is_checked_after_auth() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let local = app_router(&store, false);
        let auth = app_router(&store, true);
        let company = store
            .create_company("Alpha", "LLD")
            .await
            .expect("company")
            .id;
        let denied_key = seed_agent(
            &store,
            company,
            "llms-denied",
            json!({ "canCreateAgents": false }),
        )
        .await;

        // Unknown but well-formed adapter: plain-text miss.
        let (status, body, headers) = send_text(
            local.clone(),
            board_request("/api/llms/agent-configuration/nope.txt"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, "Unknown adapter type: nope");
        assert_eq!(
            headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );

        // Missing suffix / bad basename: JSON concealed miss.
        for uri in [
            "/api/llms/agent-configuration/codex_local",
            "/api/llms/agent-configuration/Codex_Local.txt",
            "/api/llms/agent-configuration/codex%2Flocal.txt",
            "/api/llms/agent-configuration/.txt",
        ] {
            let (status, body, _) = send_text(local.clone(), board_request(uri)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, "{\"error\":\"resource not found\"}", "{uri}");
        }

        // Unpermitted agent: 403 before any type resolution.
        for uri in [
            "/api/llms/agent-configuration/nope.txt",
            "/api/llms/agent-configuration/codex_local",
        ] {
            let (status, body, _) = send_text(auth.clone(), key_request(uri, &denied_key)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
            assert_eq!(
                body,
                "{\"error\":\"Missing permission to read agent configuration reflection\"}"
            );
        }
    }
}
