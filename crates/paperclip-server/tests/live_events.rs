//! Live-events WebSocket tests (Phase 3 contract section 11.6).
//!
//! The rejection cases run on `oneshot` with in-memory SQLite (no
//! ports bound): anonymous handshakes answer 401 and cross-company
//! handshakes answer 404 before any upgrade. The round-trip case
//! binds a real listener on `127.0.0.1:0` only and speaks a minimal
//! hand-rolled WebSocket client (no new dev-dependency): HTTP upgrade
//! handshake, masked text frames out, unmasked server frames in.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use paperclip_db::NewIssue;
use paperclip_domain::{AdapterType, AgentRole, AgentStatus, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::app;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;
use uuid::Uuid;

const TEST_SECRET: &str = "test-signing-secret-0123456789";
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

fn config_local() -> Config {
    Config::from_getter(|_| None).expect("local config")
}

fn config_authenticated() -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_DEPLOYMENT_MODE", "authenticated".to_owned());
    vars.insert("PAPERCLIP_SIGNING_SECRET", TEST_SECRET.to_owned());
    Config::from_getter(|key| vars.get(key).cloned()).expect("authenticated config")
}

fn loopback_peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

/// Seed one company with one agent holding `raw_key`; returns
/// `(company_id, agent_id)`.
async fn seed_agent(
    store: &paperclip_db::Store,
    name: &str,
    prefix: &str,
    raw_key: &str,
) -> (Uuid, Uuid) {
    let company = store.create_company(name, prefix).await.expect("company");
    let agent = store
        .create_agent(
            company.id,
            "Worker",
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
            company.id,
            "test",
            &hash_agent_key(raw_key),
            "user-1",
        )
        .await
        .expect("agent key");
    (company.id, agent.id)
}

async fn memory_app(config: Config) -> (paperclip_db::Store, axum::Router) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let router = app(AppState::new(store.clone(), config));
    (store, router)
}

/// A GET request carrying a well-formed WebSocket upgrade header set.
fn ws_get(uri: &str, extra_headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder()
        .method("GET")
        .uri(uri)
        .header("host", "localhost")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13");
    for (name, value) in extra_headers {
        builder = builder.header(*name, *value);
    }
    let mut req = builder.body(Body::empty()).expect("request");
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    req
}

async fn oneshot_status(router: axum::Router, req: Request<Body>) -> StatusCode {
    router.oneshot(req).await.expect("oneshot").status()
}

#[tokio::test]
async fn anonymous_handshake_rejected_401() {
    let (_store, router) = memory_app(config_authenticated()).await;
    let cid = Uuid::new_v4();
    let status = oneshot_status(
        router,
        ws_get(&format!("/api/companies/{cid}/events/ws"), &[]),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cross_company_handshake_rejected_404() {
    let (store, router) = memory_app(config_authenticated()).await;
    let (company_a, _agent_a) = seed_agent(&store, "Alpha", "ALP", "agent-a-key").await;
    let (company_b, _agent_b) = seed_agent(&store, "Beta", "BET", "agent-b-key").await;

    // Authorization header for company A against company B's path.
    let bearer = "Bearer agent-a-key".to_string();
    let status = oneshot_status(
        router.clone(),
        ws_get(
            &format!("/api/companies/{company_b}/events/ws"),
            &[("authorization", &bearer)],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The same key via ?token= (browser handshake shape) is also a
    // pre-upgrade 404, proving the narrow middleware exemption lets
    // the handler's own auth run.
    let status = oneshot_status(
        router.clone(),
        ws_get(
            &format!("/api/companies/{company_b}/events/ws?token=agent-a-key"),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Sanity: company A's own path passes auth (the oneshot transport
    // then refuses the upgrade itself with axum's 426, since there is
    // no upgradable connection). A pre-upgrade 401/404 here would
    // mean the token/company resolution above rejected wrongly.
    let status = oneshot_status(
        router,
        ws_get(
            &format!("/api/companies/{company_a}/events/ws?token=agent-a-key"),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UPGRADE_REQUIRED);
}

#[tokio::test]
async fn plain_get_without_upgrade_headers_rejected() {
    let (_store, router) = memory_app(config_local()).await;
    let cid = Uuid::new_v4();
    let mut req = Request::builder()
        .method("GET")
        .uri(format!("/api/companies/{cid}/events/ws"))
        .header("host", "localhost")
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let status = oneshot_status(router, req).await;
    // axum's upgrade extractor pins this lane: a plain GET without
    // the upgrade header set is a 400 before any socket exists.
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// --- Minimal hand-rolled WebSocket client (port-0 round trip) -----

struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl WsClient {
    async fn connect(addr: SocketAddr, path: &str) -> (Self, String) {
        let mut stream = TcpStream::connect(addr).await.expect("tcp connect");
        let request = format!(
            "GET {path} HTTP/1.1\r\n\
             host: {addr}\r\n\
             connection: Upgrade\r\n\
             upgrade: websocket\r\n\
             sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             sec-websocket-version: 13\r\n\
             \r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write handshake");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = tokio::time::timeout(FRAME_TIMEOUT, stream.read(&mut chunk))
                .await
                .expect("handshake timeout")
                .expect("handshake read");
            assert!(n > 0, "connection closed during handshake");
            buf.extend_from_slice(&chunk[..n]);
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        buf.drain(..header_end);
        (Self { stream, buf }, headers)
    }

    /// Handshake carrying a `pc_session` cookie (session actor shape).
    async fn connect_cookie(addr: SocketAddr, path: &str, cookie: &str) -> (Self, String) {
        let mut stream = TcpStream::connect(addr).await.expect("tcp connect");
        let request = format!(
            "GET {path} HTTP/1.1\r\n\
             host: {addr}\r\n\
             connection: Upgrade\r\n\
             upgrade: websocket\r\n\
             sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             sec-websocket-version: 13\r\n\
             cookie: {cookie}\r\n\
             \r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write handshake");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = tokio::time::timeout(FRAME_TIMEOUT, stream.read(&mut chunk))
                .await
                .expect("handshake timeout")
                .expect("handshake read");
            assert!(n > 0, "connection closed during handshake");
            buf.extend_from_slice(&chunk[..n]);
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        buf.drain(..header_end);
        (Self { stream, buf }, headers)
    }

    async fn read_exact(&mut self, n: usize) -> Vec<u8> {
        while self.buf.len() < n {
            let mut chunk = [0u8; 4096];
            let read = tokio::time::timeout(FRAME_TIMEOUT, self.stream.read(&mut chunk))
                .await
                .expect("frame read timeout")
                .expect("frame read");
            assert!(read > 0, "connection closed mid-frame");
            self.buf.extend_from_slice(&chunk[..read]);
        }
        self.buf.drain(..n).collect()
    }

    /// Read one server frame: `(opcode, payload)`. Server frames are
    /// unmasked and unfragmented at these sizes.
    async fn read_frame(&mut self) -> (u8, Vec<u8>) {
        let head = self.read_exact(2).await;
        let opcode = head[0] & 0x0f;
        let mut len = u64::from(head[1] & 0x7f);
        if len == 126 {
            let ext = self.read_exact(2).await;
            len = u64::from(u16::from_be_bytes([ext[0], ext[1]]));
        } else if len == 127 {
            let ext = self.read_exact(8).await;
            len = u64::from_be_bytes(ext.try_into().expect("8-byte length"));
        }
        assert!(head[1] & 0x80 == 0, "server frames must be unmasked");
        let payload = self.read_exact(len as usize).await;
        (opcode, payload)
    }

    /// Write one masked client frame.
    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
        let mask: [u8; 4] = [0x12, 0x34, 0x56, 0x78];
        let mut frame = vec![0x80 | opcode];
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(i, byte)| byte ^ mask[i % 4]),
        );
        self.stream.write_all(&frame).await.expect("write frame");
    }

    async fn send_text(&mut self, text: &str) {
        self.send_frame(0x1, text.as_bytes()).await;
    }
}

/// Read text frames until one satisfies `accept`; ping/binary frames
/// are skipped (the server pings only after 30 s, past this test).
async fn wait_for_json<F: Fn(&Value) -> bool>(client: &mut WsClient, accept: F) -> Value {
    loop {
        let (opcode, payload) = client.read_frame().await;
        if opcode != 0x1 {
            continue;
        }
        let value: Value = serde_json::from_slice(&payload).expect("text frame is JSON");
        if accept(&value) {
            return value;
        }
    }
}

#[tokio::test]
async fn event_round_trip_over_tcp() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (cid, agent_id) = seed_agent(&store, "Alpha", "ALP", "agent-a-key").await;
    let issue = seed_issue(&store, cid).await.to_string();
    store
        .log_activity(
            cid,
            "agent",
            &agent_id.to_string(),
            "issue.comment_added",
            "issue",
            &issue,
            Some(agent_id),
            None,
            &json!({ "body": "hello" }),
        )
        .await
        .expect("seed activity");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let addr = listener.local_addr().expect("local addr");
    let served = app(AppState::new(store.clone(), config_authenticated()));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            served.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve");
    });

    let path = format!("/api/companies/{cid}/events/ws?token=agent-a-key");
    let (mut client, headers) = WsClient::connect(addr, &path).await;
    assert!(
        headers.contains("101"),
        "expected switching protocols, got: {headers}"
    );

    // First frame: live.hello advertising run-interests.
    let hello = wait_for_json(&mut client, |frame| frame["type"] == "live.hello").await;
    assert_eq!(hello["companyId"], cid.to_string());
    assert_eq!(hello["payload"]["capabilities"], json!(["run-interests"]));

    // The pre-seeded activity is emitted on the first poll tick.
    let activity = wait_for_json(&mut client, |frame| {
        frame["type"] == "activity.logged" && frame["payload"]["action"] == "issue.comment_added"
    })
    .await;
    assert_eq!(activity["payload"]["entityId"], issue);
    assert_eq!(activity["payload"]["agentId"], agent_id.to_string());
    assert!(activity["payload"].get("details").is_none());

    // A later write arrives via polling, without replaying the first.
    store
        .log_activity(
            cid,
            "agent",
            &agent_id.to_string(),
            "issue.updated",
            "issue",
            &issue,
            Some(agent_id),
            None,
            &json!({}),
        )
        .await
        .expect("second activity");
    let second = wait_for_json(&mut client, |frame| {
        frame["type"] == "activity.logged" && frame["payload"]["action"] == "issue.updated"
    })
    .await;
    assert_ne!(
        second["payload"]["id"], activity["payload"]["id"],
        "cursor must not replay the first row"
    );

    // Interests round-trip: subscribed echoes the accepted run ids.
    let run_id = Uuid::new_v4();
    client
        .send_text(
            &json!({
                "type": "live.interests",
                "payload": { "runIds": [run_id.to_string(), "not-a-uuid"] },
            })
            .to_string(),
        )
        .await;
    let subscribed = wait_for_json(&mut client, |frame| frame["type"] == "live.subscribed").await;
    assert_eq!(
        subscribed["payload"]["runIds"],
        json!([run_id.to_string()]),
        "invalid ids are dropped"
    );

    // Clean close: the server answers our close and ends the socket.
    client.send_frame(0x8, &[]).await;
    let (opcode, _) = client.read_frame().await;
    assert_eq!(opcode, 0x8, "server should reply with a close frame");

    server.abort();
}

// --- Mid-connection revalidation -------------------------------------
//
// The handshake credential must be re-proved against current store
// state while the socket is open: revoking the agent key, terminating
// the agent, deleting the session, or removing the membership closes
// the connection server-side (the client never disconnects and never
// misses a pong, so only revalidation can end it). Each scenario
// proves the stream flows first, mutates the store, waits out one
// poll tick so any in-flight tick settles, writes a marker activity,
// and then requires a server close with no marker frame emitted.

async fn serve(store: paperclip_db::Store) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let addr = listener.local_addr().expect("local addr");
    let served = app(AppState::new(store, config_authenticated()));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            served.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve");
    });
    (addr, server)
}

/// Seed one company/agent/key; returns `(company_id, agent_id, key_id)`.
async fn seed_agent_with_key_id(
    store: &paperclip_db::Store,
    name: &str,
    prefix: &str,
    raw_key: &str,
) -> (Uuid, Uuid, Uuid) {
    let company = store.create_company(name, prefix).await.expect("company");
    let agent = store
        .create_agent(
            company.id,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("agent");
    let key_id = store
        .insert_agent_key(
            agent.id,
            company.id,
            "test",
            &hash_agent_key(raw_key),
            "user-1",
        )
        .await
        .expect("agent key");
    (company.id, agent.id, key_id)
}

/// Seed a non-admin session user who is a member of one company;
/// returns `(company_id, user_id, raw_session_token)`.
async fn seed_session_member(store: &paperclip_db::Store) -> (Uuid, Uuid, String) {
    let company = store.create_company("Alpha", "ALP").await.expect("company");
    let user = store
        .create_user("Bob", "bob@example.com", Some("hash:v1"))
        .await
        .expect("user");
    sqlx::query(
        "INSERT INTO company_memberships \
         (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
         VALUES (?, ?, 'user', ?, 'active', 'member', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company.id.to_string())
    .bind(user.id.to_string())
    .execute(store.pool())
    .await
    .expect("membership row");
    let raw_token = "test-session-token";
    store
        .create_session(
            user.id,
            &sha256_hex(raw_token),
            paperclip_domain::now() + time::Duration::days(1),
        )
        .await
        .expect("session");
    (company.id, user.id, raw_token.to_owned())
}

async fn seed_issue(store: &paperclip_db::Store, cid: Uuid) -> Uuid {
    let new = NewIssue {
        project_id: None,
        goal_id: None,
        parent_id: None,
        title: "Task".to_owned(),
        description: None,
        priority: IssuePriority::Medium,
        assignee_agent_id: None,
        assignee_user_id: None,
        blocked_by_issue_ids: vec![],
    };
    store.create_issue(cid, new).await.expect("issue").id
}

async fn log_marker(store: &paperclip_db::Store, cid: Uuid, agent_id: Option<Uuid>, action: &str) {
    store
        .log_activity(
            cid,
            "agent",
            "live-events-test",
            action,
            "company",
            &cid.to_string(),
            agent_id,
            None,
            &json!({}),
        )
        .await
        .expect("log activity");
}

/// Connect and consume `live.hello`, proving the upgrade succeeded.
async fn connect_and_say_hello(addr: SocketAddr, path: &str, cookie: Option<&str>) -> WsClient {
    let (mut client, headers) = match cookie {
        Some(cookie) => WsClient::connect_cookie(addr, path, cookie).await,
        None => WsClient::connect(addr, path).await,
    };
    assert!(
        headers.contains("101"),
        "expected switching protocols, got: {headers}"
    );
    let _hello = wait_for_json(&mut client, |frame| frame["type"] == "live.hello").await;
    client
}

/// Prove the stream flows by requiring the pre-seeded `before` frame.
async fn require_flow(client: &mut WsClient, action: &str) {
    let frame = wait_for_json(client, |frame| {
        frame["type"] == "activity.logged" && frame["payload"]["action"] == action
    })
    .await;
    assert_eq!(frame["payload"]["action"], action);
}

/// Read until the server closes the socket, failing if a frame
/// carrying the post-revocation `forbidden_action` arrives first.
/// Without revalidation this times out inside `read_frame`.
async fn expect_server_close(client: &mut WsClient, forbidden_action: &str) {
    loop {
        let (opcode, payload) = client.read_frame().await;
        match opcode {
            0x8 => return,
            0x1 => {
                let value: Value = serde_json::from_slice(&payload).expect("text frame is JSON");
                assert_ne!(
                    value["payload"]["action"], forbidden_action,
                    "frame emitted after revocation: {value}"
                );
            }
            _ => {}
        }
    }
}

/// Let any tick that revalidated just before the store mutation
/// finish its poll, so the marker written afterwards can only be
/// emitted if revalidation is missing entirely.
async fn settle_polls() {
    tokio::time::sleep(Duration::from_millis(600)).await;
}

#[tokio::test]
async fn revoked_agent_key_closes_live_connection() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (cid, agent_id, key_id) =
        seed_agent_with_key_id(&store, "Alpha", "ALP", "agent-a-key").await;
    log_marker(&store, cid, Some(agent_id), "issue.before_revoke").await;

    let (addr, server) = serve(store.clone()).await;
    let path = format!("/api/companies/{cid}/events/ws?token=agent-a-key");
    let mut client = connect_and_say_hello(addr, &path, None).await;
    require_flow(&mut client, "issue.before_revoke").await;

    store.revoke_agent_key(key_id).await.expect("revoke key");
    settle_polls().await;
    log_marker(&store, cid, Some(agent_id), "issue.after_revoke").await;

    expect_server_close(&mut client, "issue.after_revoke").await;
    server.abort();
}

#[tokio::test]
async fn terminated_agent_closes_live_connection() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (cid, agent_id, _key_id) =
        seed_agent_with_key_id(&store, "Alpha", "ALP", "agent-a-key").await;
    log_marker(&store, cid, Some(agent_id), "issue.before_terminate").await;

    let (addr, server) = serve(store.clone()).await;
    let path = format!("/api/companies/{cid}/events/ws?token=agent-a-key");
    let mut client = connect_and_say_hello(addr, &path, None).await;
    require_flow(&mut client, "issue.before_terminate").await;

    store
        .set_agent_status(agent_id, AgentStatus::Terminated)
        .await
        .expect("terminate agent");
    settle_polls().await;
    log_marker(&store, cid, Some(agent_id), "issue.after_terminate").await;

    expect_server_close(&mut client, "issue.after_terminate").await;
    server.abort();
}

#[tokio::test]
async fn deleted_session_closes_live_connection() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (cid, _user_id, raw_token) = seed_session_member(&store).await;
    log_marker(&store, cid, None, "issue.before_logout").await;

    let (addr, server) = serve(store.clone()).await;
    let path = format!("/api/companies/{cid}/events/ws");
    let cookie = format!("pc_session={raw_token}");
    let mut client = connect_and_say_hello(addr, &path, Some(&cookie)).await;
    require_flow(&mut client, "issue.before_logout").await;

    store
        .delete_session(&sha256_hex(&raw_token))
        .await
        .expect("delete session");
    settle_polls().await;
    log_marker(&store, cid, None, "issue.after_logout").await;

    expect_server_close(&mut client, "issue.after_logout").await;
    server.abort();
}

#[tokio::test]
async fn removed_membership_closes_live_connection() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (cid, user_id, raw_token) = seed_session_member(&store).await;
    log_marker(&store, cid, None, "issue.before_removal").await;

    let (addr, server) = serve(store.clone()).await;
    let path = format!("/api/companies/{cid}/events/ws");
    let cookie = format!("pc_session={raw_token}");
    let mut client = connect_and_say_hello(addr, &path, Some(&cookie)).await;
    require_flow(&mut client, "issue.before_removal").await;

    sqlx::query(
        "UPDATE company_memberships SET status = 'inactive' \
         WHERE principal_type = 'user' AND principal_id = ? AND company_id = ?",
    )
    .bind(user_id.to_string())
    .bind(cid.to_string())
    .execute(store.pool())
    .await
    .expect("deactivate membership");
    settle_polls().await;
    log_marker(&store, cid, None, "issue.after_removal").await;

    expect_server_close(&mut client, "issue.after_removal").await;
    server.abort();
}

#[tokio::test]
async fn suspended_board_key_owner_closes_live_connection() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (cid, user_id, _) = seed_session_member(&store).await;
    let raw_key = "live-board-key";
    store
        .create_board_key(
            user_id,
            Some(cid),
            "live test",
            &sha256_hex(raw_key),
            None,
            None,
            None,
        )
        .await
        .expect("board key");
    log_marker(&store, cid, None, "issue.before_suspension").await;

    let (addr, server) = serve(store.clone()).await;
    let path = format!("/api/companies/{cid}/events/ws?token={raw_key}");
    let mut client = connect_and_say_hello(addr, &path, None).await;
    require_flow(&mut client, "issue.before_suspension").await;

    sqlx::query(
        "UPDATE company_memberships SET status = 'suspended' \
         WHERE principal_type = 'user' AND principal_id = ? AND company_id = ?",
    )
    .bind(user_id.to_string())
    .bind(cid.to_string())
    .execute(store.pool())
    .await
    .expect("suspend membership");
    settle_polls().await;
    log_marker(&store, cid, None, "issue.after_suspension").await;

    expect_server_close(&mut client, "issue.after_suspension").await;
    server.abort();
}

/// What a socket may read is renewed each tick: an administrator who
/// is demoted keeps the connection but stops hearing of private work.
#[tokio::test]
async fn live_frames_follow_the_read_rule() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (cid, user_id, raw_token) = seed_session_member(&store).await;
    let secret = seed_issue(&store, cid).await;
    sqlx::query("UPDATE issues SET visibility = 'private', privacy_root_issue_id = id")
        .execute(store.pool())
        .await
        .expect("private task");
    let agent = store
        .create_agent(
            cid,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("agent");
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
         created_at, updated_at) VALUES (?, ?, ?, 'issue', ?, 'queued', \
         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
    )
    .bind(run.to_string())
    .bind(cid.to_string())
    .bind(agent.id.to_string())
    .bind(secret.to_string())
    .execute(store.pool())
    .await
    .expect("run");
    let set_admin = async |admin: bool| {
        sqlx::query("UPDATE \"user\" SET is_instance_admin = ? WHERE id = ?")
            .bind(i64::from(admin))
            .bind(user_id.to_string())
            .execute(store.pool())
            .await
            .expect("admin flag");
    };
    let log_secret = async |action: &str| {
        store
            .log_activity(
                cid,
                "user",
                "someone",
                action,
                "issue",
                &secret.to_string(),
                None,
                None,
                &json!({}),
            )
            .await
            .expect("activity");
    };
    set_admin(true).await;
    log_secret("issue.while_admin").await;

    let (addr, server) = serve(store.clone()).await;
    let path = format!("/api/companies/{cid}/events/ws");
    let cookie = format!("pc_session={raw_token}");
    let mut client = connect_and_say_hello(addr, &path, Some(&cookie)).await;
    let status = wait_for_json(&mut client, |frame| frame["type"] == "heartbeat.run.status").await;
    assert_eq!(status["payload"]["issueId"], json!(secret));
    require_flow(&mut client, "issue.while_admin").await;

    set_admin(false).await;
    settle_polls().await;
    sqlx::query("UPDATE heartbeat_runs SET status = 'running' WHERE id = ?")
        .bind(run.to_string())
        .execute(store.pool())
        .await
        .expect("run status");
    log_secret("issue.after_demotion").await;
    settle_polls().await;
    log_marker(&store, cid, None, "company.marker").await;
    // Everything up to the marker, which the same reader does get.
    wait_for_json(&mut client, |frame| {
        let text = frame.to_string();
        assert!(!text.contains(&secret.to_string()), "{frame}");
        assert!(!text.contains(&run.to_string()), "{frame}");
        frame["payload"]["action"] == "company.marker"
    })
    .await;
    server.abort();
}
