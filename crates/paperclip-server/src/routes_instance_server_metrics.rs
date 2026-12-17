//! Instance server metrics (W2-52): an opt-in, instance-admin
//! only snapshot of the serving process. Authorization runs
//! before any sampling; the response is allowlisted counts and
//! timings with no configuration or request data.

use std::time::Instant;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/instance/server-metrics",
        get(get_instance_server_metrics),
    )
}

type HandlerResult = Result<Response, ApiError>;

/// Metrics identity created once per app state (W2-52): the
/// monotonic start supplies uptime; the opaque process ID lasts
/// for the app instance.
#[derive(Clone)]
pub(crate) struct ServerMetrics {
    pub(crate) started_at: Instant,
    pub(crate) process_id: String,
}

impl ServerMetrics {
    pub(crate) fn new() -> Self {
        let simple = Uuid::new_v4().simple().to_string();
        Self {
            started_at: Instant::now(),
            process_id: simple[..16].to_owned(),
        }
    }
}

/// Parse the `VmRSS:` line of `/proc/self/status` (W2-52):
/// exactly an unsigned integer in `kB`, converted with checked
/// arithmetic. Anything else is `None`.
fn parse_resident_memory_bytes(status: &str) -> Option<u64> {
    for line in status.lines() {
        let Some(rest) = line.strip_prefix("VmRSS:") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let value = parts.next()?;
        let unit = parts.next()?;
        if parts.next().is_some() || unit != "kB" {
            return None;
        }
        let kibibytes: u64 = value.parse().ok()?;
        return kibibytes.checked_mul(1024);
    }
    None
}

/// Resident memory of this process on Linux (W2-52); `None` on
/// other platforms or when the probe is unavailable/malformed.
async fn resident_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = tokio::fs::read_to_string("/proc/self/status").await.ok()?;
        parse_resident_memory_bytes(&status)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

async fn get_instance_server_metrics(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    actor.require_instance_admin()?;
    let Some(metrics) = &state.server_metrics else {
        return Err(ApiError::not_found("resource not found"));
    };
    let sampled_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| ApiError::internal("failed to format sample timestamp"))?;
    let pool_size = state.store.pool().size();
    let pool_idle = state.store.pool().num_idle();
    let sqlite_table_count = state.store.sqlite_user_table_count().await?;
    let resident_memory = resident_memory_bytes().await;
    let mut response = (
        StatusCode::OK,
        Json(json!({
            "schema": "paperclip.server-metrics.v1",
            "processId": metrics.process_id,
            "buildRevision": Value::Null,
            "uptimeSec": metrics.started_at.elapsed().as_secs(),
            "sampledAt": sampled_at,
            "windowMs": Value::Null,
            "mainThreadCpu": Value::Null,
            "processCpu": Value::Null,
            "eventLoopUtilization": Value::Null,
            "eventLoopDelayP99Ms": Value::Null,
            "statementsPerSecond": Value::Null,
            "runEventLatenessP99Ms": Value::Null,
            "runEventLatenessSamples": Value::Null,
            "agentApiPreHandlerP99Ms": Value::Null,
            "agentApiPreHandlerSamples": Value::Null,
            "leaseRenewalsMissed": Value::Null,
            "dedicatedConnections": Value::Null,
            "residentMemoryBytes": resident_memory,
            "databasePool": { "size": pool_size, "idle": pool_idle },
            "sqliteTableCount": sqlite_table_count,
        })),
    )
        .into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    Ok(response)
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
    use tower::ServiceExt;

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

    fn metrics_config(authenticated: bool, metrics_value: Option<&str>) -> Config {
        let mut vars: HashMap<String, String> = HashMap::new();
        vars.insert("PAPERCLIP_HOME".to_owned(), temp_home("server-metrics"));
        if authenticated {
            vars.insert(
                "PAPERCLIP_DEPLOYMENT_MODE".to_owned(),
                "authenticated".to_owned(),
            );
            vars.insert(
                "PAPERCLIP_SIGNING_SECRET".to_owned(),
                "metrics-test-signing-secret-0123456789".to_owned(),
            );
            vars.insert(
                "PAPERCLIP_AUTH_DISABLE_SIGN_UP".to_owned(),
                "false".to_owned(),
            );
        }
        if let Some(value) = metrics_value {
            vars.insert("PAPERCLIP_SERVER_METRICS".to_owned(), value.to_owned());
        }
        Config::from_getter(move |key| vars.get(key).cloned()).expect("metrics config")
    }

    fn app_router(store: &paperclip_db::Store, config: Config) -> Router {
        crate::app(AppState::new(store.clone(), config))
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

    fn key_request(method: Method, uri: &str, key: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(44)));
        req
    }

    /// No ConnectInfo, no credential: the actor resolves to None.
    fn anonymous_request(uri: &str) -> Request<Body> {
        Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send(
        router: Router,
        req: Request<Body>,
    ) -> (StatusCode, Value, axum::http::HeaderMap) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value, headers)
    }

    async fn seed_board_user(
        store: &paperclip_db::Store,
        name: &str,
        email: &str,
        instance_admin: bool,
        scoped_company: Option<Uuid>,
    ) -> (Uuid, String) {
        let user = store
            .create_user(name, email, None)
            .await
            .expect("seed user");
        if instance_admin {
            store
                .set_user_instance_admin(user.id, true)
                .await
                .expect("set instance admin");
        }
        let raw_key = format!("metrics-test-key-{email}");
        sqlx::query(
            "INSERT INTO board_api_keys \
                 (id, user_id, company_id, name, key_hash, created_at) \
             VALUES (?, ?, ?, 'metrics-test', ?, '2026-01-01T00:00:00.000Z')",
        )
        .bind(new_id().to_string())
        .bind(user.id.to_string())
        .bind(scoped_company.map(|cid| cid.to_string()))
        .bind(sha256_hex(&raw_key))
        .execute(store.pool())
        .await
        .expect("seed board key");
        (user.id, raw_key)
    }

    async fn seed_agent_key(store: &paperclip_db::Store, cid: Uuid, raw_key: &str) -> String {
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
        store
            .insert_agent_key(
                agent.id,
                cid,
                "metrics-test",
                &crate::auth::hash_agent_key(raw_key),
                "user-1",
            )
            .await
            .expect("seed agent key");
        raw_key.to_owned()
    }

    const METRICS_URI: &str = "/api/instance/server-metrics";

    #[tokio::test]
    async fn server_metrics_is_opt_in() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        for value in [None, Some("false"), Some(""), Some("0")] {
            let router = app_router(&store, metrics_config(false, value));
            let (status, body, _) =
                send(router, board_request(Method::GET, METRICS_URI, None)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert_eq!(body["error"], "resource not found");
        }
    }

    #[tokio::test]
    async fn only_instance_admins_read_server_metrics() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = app_router(&store, metrics_config(true, Some("true")));
        let company_a = store
            .create_company("Alpha", "SMA")
            .await
            .expect("company a")
            .id;
        let company_b = store
            .create_company("Beta", "SMB")
            .await
            .expect("company b")
            .id;

        let (status, body, _) = send(router.clone(), anonymous_request(METRICS_URI)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        for (cid, raw) in [
            (company_a, "metrics-agent-a"),
            (company_b, "metrics-agent-b"),
        ] {
            let key = seed_agent_key(&store, cid, raw).await;
            let (status, body, _) =
                send(router.clone(), key_request(Method::GET, METRICS_URI, &key)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"], "board access required");
        }

        let refuse = |body: &Value| {
            assert_eq!(body["error"], "Instance admin required", "{body}");
        };
        for (role, email) in [
            ("viewer", "smviewer@example.com"),
            ("member", "smmember@example.com"),
            ("admin", "smcadmin@example.com"),
        ] {
            let (user_id, key) = seed_board_user(&store, role, email, false, None).await;
            store
                .ensure_membership(company_a, "user", &user_id.to_string(), Some(role))
                .await
                .expect("membership");
            let (status, body, _) =
                send(router.clone(), key_request(Method::GET, METRICS_URI, &key)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            refuse(&body);
        }

        // Scoped board key of an instance admin: authority stripped.
        let (_scoped_user, scoped_key) = seed_board_user(
            &store,
            "Scoped",
            "smscoped@example.com",
            true,
            Some(company_a),
        )
        .await;
        let (status, body, _) = send(
            router.clone(),
            key_request(Method::GET, METRICS_URI, &scoped_key),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        refuse(&body);

        // Effective instance administrator: allowed.
        let (_admin_user, admin_key) =
            seed_board_user(&store, "Root", "smroot@example.com", true, None).await;
        let (status, body, _) = send(
            router.clone(),
            key_request(Method::GET, METRICS_URI, &admin_key),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["schema"], "paperclip.server-metrics.v1");

        // Local board on the loopback path: allowed.
        let local_router = app_router(&store, metrics_config(false, Some("true")));
        let (status, body, _) =
            send(local_router, board_request(Method::GET, METRICS_URI, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn metrics_are_uncached_and_have_fixed_keys() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = app_router(&store, metrics_config(false, Some("true")));
        let (status1, first, headers1) = send(
            router.clone(),
            board_request(Method::GET, METRICS_URI, None),
        )
        .await;
        assert_eq!(status1, StatusCode::OK, "{first}");
        assert_eq!(
            headers1
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let (status2, second, _) = send(
            router.clone(),
            board_request(Method::GET, METRICS_URI, None),
        )
        .await;
        assert_eq!(status2, StatusCode::OK, "{second}");

        let expected_keys = [
            "schema",
            "processId",
            "buildRevision",
            "uptimeSec",
            "sampledAt",
            "windowMs",
            "mainThreadCpu",
            "processCpu",
            "eventLoopUtilization",
            "eventLoopDelayP99Ms",
            "statementsPerSecond",
            "runEventLatenessP99Ms",
            "runEventLatenessSamples",
            "agentApiPreHandlerP99Ms",
            "agentApiPreHandlerSamples",
            "leaseRenewalsMissed",
            "dedicatedConnections",
            "residentMemoryBytes",
            "databasePool",
            "sqliteTableCount",
        ];
        let object = first.as_object().expect("metrics object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected = expected_keys.to_vec();
        expected.sort_unstable();
        assert_eq!(keys, expected);
        for key in [
            "buildRevision",
            "windowMs",
            "mainThreadCpu",
            "processCpu",
            "eventLoopUtilization",
            "eventLoopDelayP99Ms",
            "statementsPerSecond",
            "runEventLatenessP99Ms",
            "runEventLatenessSamples",
            "agentApiPreHandlerP99Ms",
            "agentApiPreHandlerSamples",
            "leaseRenewalsMissed",
            "dedicatedConnections",
        ] {
            assert!(first[key].is_null(), "{key} must be null: {first}");
        }
        assert_eq!(first["schema"], "paperclip.server-metrics.v1");
        let process_id = first["processId"].as_str().expect("processId");
        assert_eq!(process_id.len(), 16);
        assert!(
            process_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(second["processId"], first["processId"]);
        assert!(
            second["uptimeSec"].as_u64().expect("uptime")
                >= first["uptimeSec"].as_u64().expect("uptime")
        );
        let sampled_at = first["sampledAt"].as_str().expect("sampledAt");
        assert!(
            OffsetDateTime::parse(sampled_at, &Rfc3339).is_ok(),
            "sampledAt must be RFC 3339: {sampled_at}"
        );
        let pool = &first["databasePool"];
        let size = pool["size"].as_u64().expect("pool size");
        let idle = pool["idle"].as_u64().expect("pool idle");
        assert!(size >= 1 && idle <= size, "{pool}");
        let direct_count = store
            .sqlite_user_table_count()
            .await
            .expect("direct count")
            .expect("sqlite count");
        assert_eq!(first["sqliteTableCount"], direct_count);
        assert!(first["residentMemoryBytes"].is_number() || first["residentMemoryBytes"].is_null());
    }

    #[tokio::test]
    async fn metrics_ignores_request_inputs() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = app_router(&store, metrics_config(false, Some("true")));
        let (status, body, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{METRICS_URI}?probe=secret-query-value&other=1"),
                Some(json!({ "echo": "secret-body-value" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rendered = body.to_string();
        assert!(!rendered.contains("secret-query-value"), "{rendered}");
        assert!(!rendered.contains("secret-body-value"), "{rendered}");
        assert!(!rendered.contains("PAPERCLIP_HOME"), "{rendered}");
        assert_eq!(body.as_object().expect("object").len(), 20);

        let (status, plain, _) = send(
            router.clone(),
            board_request(Method::GET, METRICS_URI, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{plain}");
        assert_eq!(plain["processId"], body["processId"]);
        assert_eq!(plain["schema"], body["schema"]);
    }

    #[tokio::test]
    async fn resident_memory_parser_is_bounded() {
        assert_eq!(
            parse_resident_memory_bytes("Name:\tpaperclip\nVmRSS:\t   12345 kB\nThreads:\t3\n"),
            Some(12345 * 1024)
        );
        assert_eq!(parse_resident_memory_bytes("Name:\tpaperclip\n"), None);
        assert_eq!(parse_resident_memory_bytes("VmRSS:\t12345 MB\n"), None);
        assert_eq!(
            parse_resident_memory_bytes("VmRSS:\t18446744073709551615 kB\n"),
            None
        );
        assert_eq!(
            parse_resident_memory_bytes("VmRSS:\t12345 kB extra\n"),
            None
        );
        assert_eq!(parse_resident_memory_bytes("VmRSS:\t-5 kB\n"), None);
        assert_eq!(parse_resident_memory_bytes("VmRSS:\tabc kB\n"), None);
    }

    #[tokio::test]
    async fn sqlite_count_excludes_internal_tables() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let before = store
            .sqlite_user_table_count()
            .await
            .expect("count before")
            .expect("sqlite count");
        sqlx::query(
            "CREATE TABLE disposable_metrics_probe \
                 (id INTEGER PRIMARY KEY AUTOINCREMENT, note TEXT)",
        )
        .execute(store.pool())
        .await
        .expect("create disposable table");
        sqlx::query("INSERT INTO disposable_metrics_probe (note) VALUES ('x')")
            .execute(store.pool())
            .await
            .expect("insert disposable row");
        let after = store
            .sqlite_user_table_count()
            .await
            .expect("count after")
            .expect("sqlite count");
        // AUTOINCREMENT creates the internal sqlite_sequence table;
        // the user count must still increase by exactly one.
        assert_eq!(after, before + 1);

        let mut cloned = store.clone();
        cloned.sqlite = false;
        assert_eq!(
            cloned
                .sqlite_user_table_count()
                .await
                .expect("non-sqlite count"),
            None
        );
    }
}
