//! Company live-events WebSocket (Phase 3 contract section 11).
//!
//! `GET /api/companies/{cid}/events/ws` upgrades only after the same
//! actor extraction HTTP uses (Authorization bearer / session cookie /
//! loopback implicit board, plus `?token=` for browser WS clients that
//! cannot set headers) and a `require_company(cid)` check, so anonymous
//! handshakes answer 401 and cross-tenant handshakes answer 404 before
//! any upgrade. After the upgrade a per-connection task polls the
//! existing store APIs (`list_runs`, `get_run`, `list_run_events`,
//! `list_activity`) every 500 ms and emits upstream-shaped envelopes:
//! `live.hello`, `live.subscribed`, `heartbeat.run.event`,
//! `heartbeat.run.status`, `activity.logged`, and `live.resync` on
//! outbound overflow. No broadcast bus and no `AppState` change: each
//! connection owns its cursors and a bounded outbound queue, and the
//! socket closes cleanly on send failure or disconnect. Every poll
//! tick first re-proves the handshake credential against current
//! store state (see [`LiveCredential::still_valid`]): a revoked or
//! expired key, a terminated agent, a removed membership, or a dead
//! session closes the socket instead of streaming until the client
//! disconnects.

use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRef, FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, header};
use axum::response::Response;
use axum::routing::get;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::mpsc;
use tokio::time::{Instant, interval};
use uuid::Uuid;

use paperclip_domain::HeartbeatRun;

use crate::AppState;
use crate::auth::{
    Actor, BoardSource, board_key_actor, session_board_actor, session_token_from_headers,
    sha256_hex,
};
use crate::error::ApiError;
use crate::services::run_token::peek_run_id;

/// Poll cadence for run/activity fetches (contract section 11.5).
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Server-initiated ping cadence (contract section 11.5).
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// Close when no pong has arrived for this long (section 11.5).
const PONG_DEADLINE: Duration = Duration::from_secs(60);
/// Bounded outbound queue per connection (section 11.5).
const OUTBOUND_QUEUE: usize = 256;
/// Inbound message/frame size cap, 64 KiB (section 11.5).
const MAX_INBOUND: usize = 64 * 1024;
/// Activity rows fetched per tick (section 11.5).
const ACTIVITY_LIMIT: i64 = 200;
/// Run-event rows emitted per run per tick (section 11.5).
const RUN_EVENTS_PER_TICK: usize = 500;
/// Auto-discovery fetch bound (section 11.5).
const DISCOVERY_LIMIT: i64 = 100;
/// Subscribed runs kept from one interests frame (section 11.5).
const MAX_SUBSCRIBED: usize = 100;
/// Grace for the writer task to flush queued frames after disconnect.
const WRITER_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/companies/{cid}/events/ws", get(company_events_ws))
}

/// Actor for the upgrade request: the HTTP extractor semantics, plus a
/// `?token=` fallback. Browsers cannot set `Authorization` on a
/// WebSocket handshake, so when no Authorization header is present the
/// query token is presented as a bearer credential and resolved by the
/// exact HTTP path (agent key, board key, or run-token JWT). Session
/// cookies and the loopback implicit board work unchanged when no
/// token is supplied. Anonymous requests are rejected here, before
/// the upgrade extractor runs.
pub struct LiveActor {
    pub actor: Actor,
    credential: LiveCredential,
}

impl<S> FromRequestParts<S> for LiveActor
where
    S: Send + Sync,
    AppState: FromRef<S>,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        if !parts.headers.contains_key(header::AUTHORIZATION)
            && let Some(token) = query_token(parts.uri.query())
            && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}"))
        {
            parts.headers.insert(header::AUTHORIZATION, value);
        }
        let actor = match <Actor as FromRequestParts<S>>::from_request_parts(parts, state).await? {
            Actor::None => return Err(ApiError::unauthorized("authentication required")),
            actor => actor,
        };
        // Company authorization runs here, inside extraction, so a
        // cross-tenant handshake answers 404 before the upgrade
        // extractor (and any transport without an upgradable
        // connection) can mask it. The handler rechecks as well.
        if let Some(cid) = company_id_from_path(parts.uri.path()) {
            actor.require_company(cid)?;
        }
        let credential = credential_for(parts, &actor);
        Ok(Self { actor, credential })
    }
}

/// Hash-form credential retained for the life of one upgraded socket
/// so each poll tick can re-prove the handshake-time authorization
/// against current store state (key revocation/expiry, agent
/// termination, membership removal, session deletion/expiry, run-token
/// finish/expiry) instead of streaming until the client disconnects.
/// Raw credentials are never retained past extraction. `Invalid`
/// (defensive: an admitted actor that cannot be classified) and any
/// store error fail closed.
#[derive(Debug, Clone)]
enum LiveCredential {
    AgentKey {
        key_hash: String,
        agent_id: Uuid,
        company_id: Uuid,
    },
    BoardKey {
        key_hash: String,
        user_id: Uuid,
    },
    Session {
        token_hash: String,
        user_id: Uuid,
    },
    RunToken {
        token_hash: String,
        run_id: Uuid,
        agent_id: Uuid,
        company_id: Uuid,
        /// The person the actor carried at the handshake: the
        /// fallback when the run row names none (the extractor's
        /// row-then-claim order).
        responsible_user_id: String,
    },
    /// Loopback implicit board: no DB credential exists to revoke.
    LocalImplicit,
    Invalid,
}

impl LiveCredential {
    /// Whether the handshake authorization still holds for
    /// `company_id`. Every arm re-resolves against the store and
    /// re-binds the result to the actor identity captured at
    /// extraction; session memberships/admin flag are rebuilt fresh
    /// so removal or demotion closes the socket at the next tick.
    async fn still_valid(&self, store: &paperclip_db::Store, company_id: Uuid) -> bool {
        match self {
            Self::LocalImplicit => true,
            Self::Invalid => false,
            Self::AgentKey {
                key_hash,
                agent_id,
                company_id: own,
            } => {
                let Ok(Some((key_agent, key_company, responsible_user))) =
                    store.agent_by_key_hash(key_hash).await
                else {
                    return false;
                };
                *own == company_id
                    && key_agent == *agent_id
                    && key_company == *own
                    && crate::auth::require_agent_key_delegation(
                        store,
                        company_id,
                        &responsible_user,
                        &Method::GET,
                    )
                    .await
                    .is_ok()
                    && agent_still_readable(store, *agent_id, company_id).await
            }
            Self::BoardKey { key_hash, user_id } => {
                let Ok(Some(actor @ Actor::Board { user_id: uid, .. })) =
                    board_key_actor(store, key_hash, &Method::GET).await
                else {
                    return false;
                };
                uid == *user_id && actor.can_access_company(company_id)
            }
            Self::Session {
                token_hash,
                user_id,
            } => {
                let Ok(Some((_session_id, user, _expires_at))) =
                    store.get_session_user(token_hash).await
                else {
                    return false;
                };
                user.id == *user_id
                    && session_board_actor(store, &user, &Method::GET)
                        .await
                        .is_ok_and(|actor| actor.can_access_company(company_id))
            }
            Self::RunToken {
                token_hash,
                run_id,
                agent_id,
                company_id: own,
                responsible_user_id: carried,
            } => {
                let Ok(Some(row)) = store.get_run_token_row(*run_id).await else {
                    return false;
                };
                if row.company_id != *own || row.agent_id != *agent_id || *own != company_id {
                    return false;
                }
                if !matches!(
                    row.status.as_str(),
                    "queued" | "running" | "scheduled_retry"
                ) {
                    return false;
                }
                if !bool::from(token_hash.as_bytes().ct_eq(row.token_hash.as_bytes())) {
                    return false;
                }
                let Ok(expires) = time::OffsetDateTime::parse(
                    &row.expires_at,
                    &time::format_description::well_known::Rfc3339,
                ) else {
                    return false;
                };
                if expires <= paperclip_domain::now() {
                    return false;
                }
                let responsible_user_id = row.responsible_user_id.as_deref().unwrap_or(carried);
                if crate::auth::require_agent_key_delegation(
                    store,
                    company_id,
                    responsible_user_id,
                    &Method::GET,
                )
                .await
                .is_err()
                {
                    return false;
                }
                agent_still_readable(store, *agent_id, company_id).await
            }
        }
    }
}

/// Read-side agent gate mirroring `agent_actor` for GET: pending and
/// terminated agents lose access immediately; paused/error agents may
/// still read. A missing agent or a store error fails closed.
async fn agent_still_readable(
    store: &paperclip_db::Store,
    agent_id: Uuid,
    company_id: Uuid,
) -> bool {
    match store.get_agent(agent_id).await {
        Ok(agent) => {
            agent.company_id == company_id
                && !matches!(
                    agent.status,
                    paperclip_domain::AgentStatus::PendingApproval
                        | paperclip_domain::AgentStatus::Terminated
                )
        }
        Err(_) => false,
    }
}

/// Classify the admitted handshake's presented credential for later
/// revalidation. Precedence mirrors the extractor (Authorization,
/// then session cookie, then loopback implicit) and the resolved
/// `Actor` variant says which store lookup succeeded, so no second
/// authorization decision is made here. For run tokens the looked-up
/// run id is only a hint: `still_valid` re-binds the run row to the
/// token hash and actor identity before trusting it.
fn credential_for(parts: &Parts, actor: &Actor) -> LiveCredential {
    if let Some(raw) = bearer_raw(parts) {
        let key_hash = sha256_hex(raw);
        if raw.matches('.').count() == 2 {
            return match actor {
                Actor::Agent {
                    agent_id,
                    company_id,
                    responsible_user_id,
                    ..
                } => peek_run_id(raw).map_or(LiveCredential::Invalid, |run_id| {
                    LiveCredential::RunToken {
                        token_hash: key_hash,
                        run_id,
                        agent_id: *agent_id,
                        company_id: *company_id,
                        responsible_user_id: responsible_user_id.clone(),
                    }
                }),
                _ => LiveCredential::Invalid,
            };
        }
        return match actor {
            Actor::Agent {
                agent_id,
                company_id,
                ..
            } => LiveCredential::AgentKey {
                key_hash,
                agent_id: *agent_id,
                company_id: *company_id,
            },
            Actor::Board {
                user_id,
                source: BoardSource::BoardKey,
                ..
            } => LiveCredential::BoardKey {
                key_hash,
                user_id: *user_id,
            },
            _ => LiveCredential::Invalid,
        };
    }
    if let Some(token) = session_token_from_headers(&parts.headers) {
        return match actor {
            Actor::Board {
                user_id,
                source: BoardSource::Session,
                ..
            } => LiveCredential::Session {
                token_hash: sha256_hex(&token),
                user_id: *user_id,
            },
            _ => LiveCredential::Invalid,
        };
    }
    match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => LiveCredential::LocalImplicit,
        _ => LiveCredential::Invalid,
    }
}

/// Raw bearer key from the Authorization header, mirroring the
/// `Actor` extractor's strip/trim/filter.
fn bearer_raw(parts: &Parts) -> Option<&str> {
    let header = parts.headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|key| !key.is_empty())
}

/// Extract and percent-decode the `token` query parameter, if present.
fn query_token(query: Option<&str>) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=')
            && key == "token"
        {
            let decoded = percent_decode(value);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The company segment of `/api/companies/{cid}/events/ws`, when the
/// path has exactly that shape and the segment is a UUID.
fn company_id_from_path(path: &str) -> Option<Uuid> {
    let rest = path.strip_prefix("/api/companies/")?;
    let cid = rest.strip_suffix("/events/ws")?;
    if cid.is_empty() || cid.contains('/') {
        return None;
    }
    Uuid::parse_str(cid).ok()
}

/// `GET /api/companies/{cid}/events/ws`: authenticate and authorize
/// against `cid` before upgrading. `LiveActor` extraction (declared
/// before `WebSocketUpgrade`) rejects anonymous handshakes with 401
/// and cross-tenant handshakes with 404; the `require_company` here
/// rechecks the path company as defense in depth. All failures
/// answer as plain HTTP before any upgrade.
async fn company_events_ws(
    State(state): State<AppState>,
    Path(cid): Path<Uuid>,
    LiveActor { actor, credential }: LiveActor,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    actor.require_company(cid)?;
    let store = state.store.clone();
    Ok(ws
        .max_message_size(MAX_INBOUND)
        .max_frame_size(MAX_INBOUND)
        .on_upgrade(move |socket| async move {
            run_connection(socket, store, cid, credential).await;
        }))
}

/// One outbound item for the writer task: a text frame or a ping.
enum Outbound {
    Text(String),
    Ping,
}

/// Per-connection polling state. Cursors advance only to the last
/// emitted row, so a dropped frame is re-fetched next tick (activity)
/// or skipped to live with `live.resync` (run events, section 11.5).
struct LiveConnection {
    store: paperclip_db::Store,
    company_id: Uuid,
    credential: LiveCredential,
    tx: mpsc::Sender<Outbound>,
    next_id: u64,
    activity_cursor: Option<(String, String)>,
    run_cursors: HashMap<Uuid, i64>,
    last_status: HashMap<Uuid, String>,
    /// `None` until the client sends interests: auto-discover active
    /// runs. `Some(ids)` replaces the subscription set wholesale.
    interests: Option<Vec<Uuid>>,
}

impl LiveConnection {
    fn new(
        store: paperclip_db::Store,
        company_id: Uuid,
        credential: LiveCredential,
        tx: mpsc::Sender<Outbound>,
    ) -> Self {
        Self {
            store,
            company_id,
            credential,
            tx,
            next_id: 0,
            activity_cursor: None,
            run_cursors: HashMap::new(),
            last_status: HashMap::new(),
            interests: None,
        }
    }

    /// Build one upstream-shaped envelope with the next per-connection
    /// monotonic id (section 11.3; ids are per-connection here).
    fn envelope(&mut self, ty: &str, payload: Value) -> Value {
        self.next_id += 1;
        envelope(
            self.next_id,
            self.company_id,
            ty,
            &rfc3339(paperclip_domain::now()),
            payload,
        )
    }

    /// Queue one frame without blocking; `false` when the bounded
    /// outbound queue is full (the caller applies section 11.5 policy).
    fn send_frame(&mut self, ty: &str, payload: Value) -> bool {
        let frame = self.envelope(ty, payload);
        let text = serde_json::to_string(&frame).unwrap_or_default();
        self.tx.try_send(Outbound::Text(text)).is_ok()
    }

    /// Handle one client text message. Only `live.interests` has an
    /// effect (section 11.3); anything else is ignored.
    fn handle_text(&mut self, text: &str) {
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if value["type"] != "live.interests" {
            return;
        }
        let Some(ids) = parse_interests(&value) else {
            return;
        };
        self.run_cursors.retain(|id, _| ids.contains(id));
        self.last_status.retain(|id, _| ids.contains(id));
        self.interests = Some(ids.clone());
        let _ = self.send_frame(
            "live.subscribed",
            json!({ "runIds": ids.iter().map(|id| id.to_string()).collect::<Vec<_>>() }),
        );
    }

    /// One poll tick, in contract order: discover runs, emit new run
    /// events and status changes, then emit new activity rows.
    async fn poll_once(&mut self) {
        let run_ids = match &self.interests {
            Some(ids) => ids.clone(),
            None => match self.store.list_runs(self.company_id, DISCOVERY_LIMIT).await {
                Ok(runs) => runs
                    .iter()
                    .filter(|run| run.is_active())
                    .map(|run| run.id)
                    .collect(),
                Err(_) => Vec::new(),
            },
        };
        for run_id in run_ids {
            self.poll_run(run_id).await;
        }
        self.poll_activity().await;
    }

    async fn poll_run(&mut self, run_id: Uuid) {
        // Never emit another company's run on this socket: the fetch
        // is verified against the path company before anything sends.
        let run = match self.store.get_run(run_id).await {
            Ok(run) if run.company_id == self.company_id => run,
            _ => return,
        };
        self.poll_run_events(&run).await;
        self.poll_run_status(&run);
    }

    async fn poll_run_events(&mut self, run: &HeartbeatRun) {
        let cursor = self.run_cursors.get(&run.id).copied().unwrap_or(-1);
        let Ok(rows) = self.store.list_run_events(run.id).await else {
            return;
        };
        let fresh: Vec<&Value> = rows
            .iter()
            .filter(|row| row["seq"].as_i64().unwrap_or(-1) > cursor)
            .take(RUN_EVENTS_PER_TICK)
            .collect();
        let newest_seq = fresh.last().and_then(|row| row["seq"].as_i64());
        for row in &fresh {
            let seq = row["seq"].as_i64().unwrap_or(cursor);
            if self.send_frame("heartbeat.run.event", run_event_payload(run, row)) {
                self.run_cursors.insert(run.id, seq);
            } else {
                // Drop-to-live (section 11.5): skip the cursor to the
                // newest fetched seq and signal a resync.
                if let Some(newest) = newest_seq {
                    self.run_cursors.insert(run.id, newest);
                }
                let _ = self.send_frame("live.resync", json!({ "reason": "overflow" }));
                break;
            }
        }
    }

    fn poll_run_status(&mut self, run: &HeartbeatRun) {
        let status = run.status.as_str().to_owned();
        if self.last_status.get(&run.id) == Some(&status) {
            return;
        }
        let payload = run_status_payload(run);
        if self.send_frame("heartbeat.run.status", payload) {
            self.last_status.insert(run.id, status);
        }
    }

    async fn poll_activity(&mut self) {
        // First tick: snapshot from the newest-first list API,
        // filtered/ordered in memory, cursor advancing oldest-first
        // and only to the last emitted row. Later ticks page forward
        // with the store since-cursor, so a burst larger than the
        // snapshot window between ticks can no longer skip rows.
        if self.activity_cursor.is_none() {
            let Ok(rows) = self
                .store
                .list_activity(self.company_id, ACTIVITY_LIMIT)
                .await
            else {
                return;
            };
            for row in fresh_activity(&rows, &self.activity_cursor) {
                let key = activity_key(&row);
                if self.send_frame("activity.logged", activity_payload(&row)) {
                    self.activity_cursor = Some(key);
                } else {
                    // Activity frames drop first on overflow (section
                    // 11.5): unqueued rows keep their cursor position
                    // and are retried next tick.
                    break;
                }
            }
            return;
        }
        let cursor = self.activity_cursor.clone().expect("checked above");
        let Ok(rows) = self
            .store
            .list_activity_since(self.company_id, Some(&cursor), ACTIVITY_LIMIT)
            .await
        else {
            return;
        };
        for row in rows {
            let key = activity_key(&row);
            if self.send_frame("activity.logged", activity_payload(&row)) {
                self.activity_cursor = Some(key);
            } else {
                break;
            }
        }
    }
}

/// Drive one upgraded socket: a writer task owns the sink half and
/// drains the bounded queue; this task owns the stream half, the
/// poll timer, and the ping/pong deadline. Send failure in the
/// writer drops the sink (the reader then ends); disconnect or a
/// missed pong deadline breaks the loop and the writer flushes what
/// it can before the close frame.
async fn run_connection(
    socket: WebSocket,
    store: paperclip_db::Store,
    company_id: Uuid,
    credential: LiveCredential,
) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<Outbound>(OUTBOUND_QUEUE);
    let mut writer = tokio::spawn(async move {
        while let Some(outbound) = rx.recv().await {
            let message = match outbound {
                Outbound::Text(text) => Message::Text(text.into()),
                Outbound::Ping => Message::Ping(Vec::new().into()),
            };
            if sink.send(message).await.is_err() {
                break;
            }
        }
        let _ = sink.send(Message::Close(None)).await;
        let _ = sink.flush().await;
    });

    let mut conn = LiveConnection::new(store, company_id, credential, tx);
    let _ = conn.send_frame("live.hello", json!({ "capabilities": ["run-interests"] }));

    let mut tick = interval(POLL_INTERVAL);
    let mut ping = interval(PING_INTERVAL);
    // Consume the immediate first ping tick so pings start after one
    // full interval; the poll timer keeps its immediate first tick.
    let _ = ping.tick().await;
    let mut last_pong = Instant::now();
    loop {
        tokio::select! {
            message = stream.next() => match message {
                Some(Ok(Message::Text(text))) => conn.handle_text(text.as_str()),
                Some(Ok(Message::Pong(_))) => last_pong = Instant::now(),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            _ = tick.tick() => {
                if last_pong.elapsed() > PONG_DEADLINE {
                    break;
                }
                // Re-prove the handshake credential against current
                // store state before emitting anything this tick: a
                // revoked/expired key, terminated agent, removed
                // membership, or dead session closes the socket here
                // (the writer flushes already-queued frames, then
                // Close) instead of streaming until disconnect.
                if !conn.credential.still_valid(&conn.store, company_id).await {
                    break;
                }
                conn.poll_once().await;
            }
            _ = ping.tick() => {
                let _ = conn.tx.try_send(Outbound::Ping);
            }
        }
    }

    drop(conn);
    if tokio::time::timeout(WRITER_CLOSE_TIMEOUT, &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
    let _ = writer.await;
}

/// Pure envelope constructor (section 11.3), split out for tests.
fn envelope(id: u64, company_id: Uuid, ty: &str, created_at: &str, payload: Value) -> Value {
    json!({
        "id": id,
        "companyId": company_id.to_string(),
        "type": ty,
        "createdAt": created_at,
        "payload": payload,
    })
}

/// `heartbeat.run.event` payload: the store row verbatim, with
/// `runId`/`agentId`/`issueId` from the run row (section 11.3).
fn run_event_payload(run: &HeartbeatRun, row: &Value) -> Value {
    json!({
        "runId": run.id.to_string(),
        "agentId": run.agent_id.to_string(),
        "issueId": run.issue_id.map(|id| id.to_string()),
        "seq": row["seq"],
        "eventType": row["eventType"],
        "stream": row["stream"],
        "level": row["level"],
        "message": row["message"],
        "payload": row["payload"],
    })
}

/// `heartbeat.run.status` payload subset (section 11.3): `null` where
/// the store has no value; there is no stored error code.
fn run_status_payload(run: &HeartbeatRun) -> Value {
    json!({
        "runId": run.id.to_string(),
        "agentId": run.agent_id.to_string(),
        "issueId": run.issue_id.map(|id| id.to_string()),
        "status": run.status.as_str(),
        "startedAt": run.started_at.map(rfc3339),
        "finishedAt": run.finished_at.map(rfc3339),
        "error": run.error,
        "errorCode": Value::Null,
    })
}

/// `activity.logged` payload from a `list_activity` row (section
/// 11.3). `details` is excluded; `runId` passes through from the
/// store projection (Phase 8 contract section 9, S7 WS runId) and
/// is `null` only when the activity row carries no run.
fn activity_payload(row: &Value) -> Value {
    json!({
        "id": row["id"],
        "actorType": row["actorType"],
        "actorId": row["actorId"],
        "action": row["action"],
        "entityType": row["entityType"],
        "entityId": row["entityId"],
        "agentId": row["agentId"],
        "runId": row["runId"],
        "createdAt": row["createdAt"],
    })
}

/// Activity ordering key: `(createdAt, id)` tuple comparison matches
/// the store's `ORDER BY created_at DESC, id DESC` ordering.
fn activity_key(row: &Value) -> (String, String) {
    (
        row["createdAt"].as_str().unwrap_or_default().to_owned(),
        row["id"].as_str().unwrap_or_default().to_owned(),
    )
}

/// Rows strictly after the cursor, oldest first. A `None` cursor
/// (connection start) passes every fetched row.
fn fresh_activity(rows: &[Value], cursor: &Option<(String, String)>) -> Vec<Value> {
    let mut fresh: Vec<Value> = rows
        .iter()
        .filter(|row| match cursor {
            None => true,
            Some(after) => activity_key(row) > *after,
        })
        .cloned()
        .collect();
    fresh.sort_by_key(activity_key);
    fresh
}

/// Parse a `live.interests` frame payload: UUID entries only, first
/// `MAX_SUBSCRIBED` kept (section 11.3/11.5).
fn parse_interests(frame: &Value) -> Option<Vec<Uuid>> {
    let ids = frame["payload"]["runIds"].as_array()?;
    Some(
        ids.iter()
            .filter_map(|value| value.as_str())
            .filter_map(|text| Uuid::parse_str(text).ok())
            .take(MAX_SUBSCRIBED)
            .collect(),
    )
}

fn rfc3339(at: time::OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn activity_row(id: &str, created_at: &str) -> Value {
        json!({
            "id": id,
            "actorType": "agent",
            "actorId": "agent-1",
            "action": "issue.comment_added",
            "entityType": "issue",
            "entityId": "issue-1",
            "agentId": Value::Null,
            "createdAt": created_at,
        })
    }

    #[test]
    fn envelope_shape() {
        let cid = Uuid::new_v4();
        let frame = envelope(
            7,
            cid,
            "live.hello",
            "2026-12-09T00:00:00Z",
            json!({ "ok": true }),
        );
        assert_eq!(frame["id"], 7);
        assert_eq!(frame["companyId"], cid.to_string());
        assert_eq!(frame["type"], "live.hello");
        assert_eq!(frame["createdAt"], "2026-12-09T00:00:00Z");
        assert_eq!(frame["payload"]["ok"], true);
    }

    #[test]
    fn fresh_activity_orders_ascending_and_honors_cursor() {
        // Store order is newest-first (DESC).
        let rows = vec![
            activity_row("c", "2026-12-09T00:00:02Z"),
            activity_row("b", "2026-12-09T00:00:01Z"),
            activity_row("a", "2026-12-09T00:00:01Z"),
        ];
        let all = fresh_activity(&rows, &None);
        let ids: Vec<&str> = all.iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["a", "b", "c"]);

        let cursor = Some(("2026-12-09T00:00:01Z".to_owned(), "b".to_owned()));
        let fresh = fresh_activity(&rows, &cursor);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0]["id"], "c");
    }

    #[test]
    fn activity_payload_excludes_details_and_passes_run_id() {
        // Row without a run: runId stays null, details stay out.
        let row = activity_row("a", "2026-12-09T00:00:01Z");
        let payload = activity_payload(&row);
        assert_eq!(payload["action"], "issue.comment_added");
        assert_eq!(payload["runId"], Value::Null);
        assert!(payload.get("details").is_none());

        // Row with a run (S7 WS runId): the payload carries it
        // verbatim instead of the old hardcoded null.
        let run_id = Uuid::new_v4().to_string();
        let mut row = activity_row("b", "2026-12-09T00:00:02Z");
        row["runId"] = Value::String(run_id.clone());
        row["details"] = json!({ "secret": "do-not-leak" });
        let payload = activity_payload(&row);
        assert_eq!(payload["runId"], run_id);
        assert!(payload.get("details").is_none());
    }

    #[test]
    fn parse_interests_drops_invalid_and_caps() {
        let keep = Uuid::new_v4();
        let frame = json!({
            "type": "live.interests",
            "payload": { "runIds": ["not-a-uuid", keep.to_string(), 42] },
        });
        assert_eq!(parse_interests(&frame), Some(vec![keep]));

        let many: Vec<Value> = (0..105)
            .map(|_| json!(Uuid::new_v4().to_string()))
            .collect();
        let frame = json!({ "payload": { "runIds": many } });
        assert_eq!(parse_interests(&frame).unwrap().len(), MAX_SUBSCRIBED);

        assert_eq!(parse_interests(&json!({ "payload": {} })), None);
    }

    #[test]
    fn company_id_from_path_shape() {
        let cid = Uuid::new_v4();
        assert_eq!(
            company_id_from_path(&format!("/api/companies/{cid}/events/ws")),
            Some(cid)
        );
        assert_eq!(company_id_from_path("/api/companies/nope/events/ws"), None);
        assert_eq!(
            company_id_from_path(&format!("/api/companies/{cid}/extra/events/ws")),
            None
        );
        assert_eq!(company_id_from_path("/api/companies//events/ws"), None);
        assert_eq!(company_id_from_path("/api/adapters"), None);
    }

    fn parts_with(headers: &[(&str, &str)]) -> Parts {
        let mut builder = axum::http::Request::builder().uri("/api/companies/x/events/ws");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(()).expect("request").into_parts().0
    }

    #[tokio::test]
    async fn board_key_revalidation_reloads_owner_membership() {
        let store = paperclip_db::Store::connect_memory().await.unwrap();
        let company = store.create_company("Alpha", "ALP").await.unwrap();
        let user = store
            .create_user("Ada", "ada@example.com", None)
            .await
            .unwrap();
        let key_hash = sha256_hex("board-key");
        store
            .ensure_membership(company.id, "user", &user.id.to_string(), Some("operator"))
            .await
            .unwrap();
        store
            .create_board_key(
                user.id,
                Some(company.id),
                "live",
                &key_hash,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let credential = LiveCredential::BoardKey {
            key_hash,
            user_id: user.id,
        };
        assert!(credential.still_valid(&store, company.id).await);
        sqlx::query(
            "UPDATE company_memberships SET status = 'suspended' \
             WHERE company_id = ? AND principal_type = 'user' AND principal_id = ?",
        )
        .bind(company.id.to_string())
        .bind(user.id.to_string())
        .execute(store.pool())
        .await
        .unwrap();
        assert!(!credential.still_valid(&store, company.id).await);
    }

    #[tokio::test]
    async fn run_token_revalidation_reloads_responsible_user_membership() {
        let store = paperclip_db::Store::connect_memory().await.unwrap();
        let company = store.create_company("Runs", "RUNS").await.unwrap();
        let user = store
            .create_user("Owner", "owner@example.test", None)
            .await
            .unwrap();
        let membership = store
            .ensure_membership(company.id, "user", &user.id.to_string(), Some("owner"))
            .await
            .unwrap();
        let agent = store
            .create_agent(
                company.id,
                "Runner",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").unwrap(),
                &json!({}),
                None,
                false,
            )
            .await
            .unwrap();
        let run_id = Uuid::new_v4();
        sqlx::query("INSERT INTO heartbeat_runs (id, company_id, agent_id, status, responsible_user_id, created_at, updated_at)
                     VALUES (?, ?, ?, 'running', ?, ?, ?)")
            .bind(run_id.to_string()).bind(company.id.to_string()).bind(agent.id.to_string()).bind(user.id.to_string())
            .bind("2026-01-01T00:00:00Z").bind("2026-01-01T00:00:00Z").execute(store.pool()).await.unwrap();
        let token_hash = sha256_hex("fixture-run-token");
        store
            .set_run_token(
                run_id,
                &token_hash,
                paperclip_domain::now() + time::Duration::hours(1),
            )
            .await
            .unwrap();
        let credential = LiveCredential::RunToken {
            token_hash,
            run_id,
            agent_id: agent.id,
            company_id: company.id,
            responsible_user_id: "unknown".to_owned(),
        };
        assert!(credential.still_valid(&store, company.id).await);
        let membership_id = membership["id"].as_str().unwrap().parse().unwrap();
        store
            .archive_member_tx(company.id, membership_id)
            .await
            .unwrap();
        assert!(!credential.still_valid(&store, company.id).await);
        sqlx::query("UPDATE heartbeat_runs SET responsible_user_id = NULL WHERE id = ?")
            .bind(run_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        assert!(credential.still_valid(&store, company.id).await);
    }

    #[tokio::test]
    async fn run_token_revalidation_checks_viewers_foreigners_and_the_carried_person() {
        let store = paperclip_db::Store::connect_memory().await.unwrap();
        let company = store.create_company("Runs", "RUNS").await.unwrap();
        let elsewhere = store.create_company("Other", "OTHR").await.unwrap();
        let viewer = store
            .create_user("Viewer", "viewer@example.test", None)
            .await
            .unwrap();
        store
            .ensure_membership(company.id, "user", &viewer.id.to_string(), Some("viewer"))
            .await
            .unwrap();
        let outsider = store
            .create_user("Outsider", "outsider@example.test", None)
            .await
            .unwrap();
        store
            .ensure_membership(
                elsewhere.id,
                "user",
                &outsider.id.to_string(),
                Some("owner"),
            )
            .await
            .unwrap();
        let agent = store
            .create_agent(
                company.id,
                "Runner",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").unwrap(),
                &json!({}),
                None,
                false,
            )
            .await
            .unwrap();
        let credential_for_run = |row_person: Option<Uuid>, carried: String| {
            let store = store.clone();
            async move {
                let run_id = Uuid::new_v4();
                sqlx::query("INSERT INTO heartbeat_runs (id, company_id, agent_id, status, responsible_user_id, created_at, updated_at)
                             VALUES (?, ?, ?, 'running', ?, ?, ?)")
                    .bind(run_id.to_string()).bind(company.id.to_string()).bind(agent.id.to_string())
                    .bind(row_person.map(|id| id.to_string()))
                    .bind("2026-01-01T00:00:00Z").bind("2026-01-01T00:00:00Z").execute(store.pool()).await.unwrap();
                let token_hash = sha256_hex(&format!("fixture-run-token-{run_id}"));
                store
                    .set_run_token(
                        run_id,
                        &token_hash,
                        paperclip_domain::now() + time::Duration::hours(1),
                    )
                    .await
                    .unwrap();
                LiveCredential::RunToken {
                    token_hash,
                    run_id,
                    agent_id: agent.id,
                    company_id: company.id,
                    responsible_user_id: carried,
                }
            }
        };
        // The live stream is a read: a viewer's run keeps it.
        let viewer_run = credential_for_run(Some(viewer.id), viewer.id.to_string()).await;
        assert!(viewer_run.still_valid(&store, company.id).await);
        let foreign_run = credential_for_run(Some(outsider.id), outsider.id.to_string()).await;
        assert!(!foreign_run.still_valid(&store, company.id).await);
        // A row without a person falls back to the person the actor
        // carried at the handshake, as the extractor does.
        let carried = credential_for_run(None, outsider.id.to_string()).await;
        assert!(!carried.still_valid(&store, company.id).await);
        let unknown = credential_for_run(None, "unknown".to_owned()).await;
        assert!(unknown.still_valid(&store, company.id).await);
    }

    #[test]
    fn credential_classification_mirrors_extractor_precedence() {
        let agent_id = Uuid::new_v4();
        let cid = Uuid::new_v4();
        let agent_actor = Actor::Agent {
            agent_id,
            company_id: cid,
            responsible_user_id: "user-1".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };

        // Agent bearer key: retained only as its SHA-256 hash.
        let parts = parts_with(&[("authorization", "Bearer agent-key")]);
        assert!(matches!(
            credential_for(&parts, &agent_actor),
            LiveCredential::AgentKey { ref key_hash, agent_id: aid, company_id: own }
                if *key_hash == sha256_hex("agent-key") && aid == agent_id && own == cid
        ));

        // Run-token shaped bearer with no run_id claim: fail closed.
        let parts = parts_with(&[("authorization", "Bearer a.b.c")]);
        assert!(matches!(
            credential_for(&parts, &agent_actor),
            LiveCredential::Invalid
        ));

        // Minted run token: classified with its run binding.
        let run_id = Uuid::new_v4();
        let token = crate::services::run_token::mint_run_token(
            b"test-master-key-0123456789abcdef",
            "instance-1",
            agent_id,
            cid,
            run_id,
            "user-1",
        );
        let parts = parts_with(&[("authorization", &format!("Bearer {token}"))]);
        assert!(matches!(
            credential_for(&parts, &agent_actor),
            LiveCredential::RunToken { ref token_hash, run_id: rid, agent_id: aid, company_id: own, .. }
                if *token_hash == sha256_hex(&token) && rid == run_id && aid == agent_id && own == cid
        ));

        // Session cookie: retained as the session token hash.
        let user_id = Uuid::new_v4();
        let session_actor = Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let parts = parts_with(&[("cookie", "pc_session=tok123")]);
        assert!(matches!(
            credential_for(&parts, &session_actor),
            LiveCredential::Session { ref token_hash, user_id: uid }
                if *token_hash == sha256_hex("tok123") && uid == user_id
        ));

        // Loopback implicit board carries no DB credential.
        let local_actor = Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let parts = parts_with(&[]);
        assert!(matches!(
            credential_for(&parts, &local_actor),
            LiveCredential::LocalImplicit
        ));
    }

    #[test]
    fn query_token_parsing_and_decoding() {
        assert_eq!(query_token(Some("x=1&token=abc")), Some("abc".to_owned()));
        assert_eq!(query_token(Some("token=%41%42")), Some("AB".to_owned()));
        assert_eq!(query_token(Some("token=")), None);
        assert_eq!(query_token(Some("other=abc")), None);
        assert_eq!(query_token(None), None);
    }
}
