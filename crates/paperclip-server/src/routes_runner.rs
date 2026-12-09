//! Phase 10 S9 runner SPIKE lane (contract S9.2): in-memory fake
//! control plane proving the WS handshake on `127.0.0.1:0` with ONE
//! fake provider (`driverKind` fixed label `codex`; no Codex
//! process, no real runnerd binary, no downloads, no DB). The
//! production coordinator stays NO-GO after this phase (S9.4);
//! even a PASS here unlocks only Phase 11 candidacy.
//!
//! Sequence: WS GET -> plaintext `auth_hello` -> plaintext
//! `auth_challenge{serverProof}` -> plaintext
//! `auth_response{clientProof}` -> ticket consumed + lease minted
//! -> ENCRYPTED `welcome{pendingCommands}` -> encrypted
//! `command_result` / `event`+`ack` -> `run.result.proposed`
//! stored -> `run.terminal` commit (in-memory only). Plaintext
//! frames after the secure channel, counter replays, unknown
//! kinds, and terminal-without-proposed all close loudly.
//!
//! Wiring: INT adds `AppState.runner`, the `app()` merge, the
//! shape-exact auth exemption for
//! `GET /api/runner/v1/connect/{uuid}`, and the ROUTE_CATALOG row
//! (contract S9.2 item 4). The adapter `paperclip_runner` loud arm
//! and catalog exclusion stay unchanged.

use std::collections::HashMap;
use std::sync::Mutex as StdMutex;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path, State, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::error::ApiError;
use crate::runner_proto::{
    CHALLENGE_TTL, MAX_FRAME_BYTES, PROTOCOL, PROTOCOL_MAX, PROTOCOL_MIN, SecureChannel,
    canonical_json, challenge_signing_bytes, client_proof_hex, credential_material, hex_encode,
    proof_matches, server_proof_hex,
};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/api/runner/v1/connect/{runId}", get(runner_connect))
}

const LEASE_TTL_MS: u64 = 60 * 60 * 1000;
const SPIKE_COMMAND_TYPES: &[&str] = &["run.prepare", "session.open", "turn.start"];

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn ms_to_rfc3339(ms: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp((ms / 1000) as i64)
        .map(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

fn valid_runner_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

/// Fixed-digest identity bound to one prepared run session
/// (mirrors the upstream ticket identity fields, spike subset).
#[derive(Debug, Clone)]
pub struct RunnerIdentity {
    pub runner_instance_id: String,
    pub environment_lease_id: String,
    pub run_id: Uuid,
    pub normalized_session_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub runner_version: String,
    pub runner_digest: String,
}

#[derive(Debug, Clone)]
pub struct PreparedSession {
    pub run_id: Uuid,
    pub ticket_token: String,
    pub credential_id: String,
    pub connect_path: String,
    pub expires_at_unix_ms: u64,
}

#[derive(Debug, Clone)]
pub struct WireCommand {
    pub command_id: String,
    pub controller_seq: u64,
    pub command_type: String,
    pub payload: Value,
}

impl WireCommand {
    pub fn to_wire(&self) -> Value {
        json!({
            "commandId": self.command_id,
            "controllerSeq": self.controller_seq,
            "type": self.command_type,
            "payload": self.payload,
        })
    }
}

struct Ticket {
    credential_id: String,
    auth_key: [u8; 32],
    expires_at_unix_ms: u64,
    used: bool,
}

struct Lease {
    lease_id: String,
    credential_id: String,
    auth_key: [u8; 32],
    expires_at_unix_ms: u64,
    revocation_epoch: u64,
    revoked: bool,
}

struct RunnerSession {
    identity: RunnerIdentity,
    contract_revision: String,
    contract_sha: String,
    ticket: Option<Ticket>,
    lease: Option<Lease>,
    commands: Vec<WireCommand>,
    command_results: HashMap<String, Value>,
    committed_events: Vec<Value>,
    acked_source_seq: u64,
    proposed_result: Option<Value>,
    completed: Option<Value>,
    terminal_commit_count: u64,
    connection_count: u64,
    notify: std::sync::Arc<tokio::sync::Notify>,
}

/// In-memory spike registry (no persistence — contract S9).
pub struct RunnerRegistry {
    sessions: StdMutex<HashMap<Uuid, RunnerSession>>,
}

impl Default for RunnerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl RunnerRegistry {
    pub fn new() -> Self {
        Self {
            sessions: StdMutex::new(HashMap::new()),
        }
    }

    /// Prepare one fake session and issue its one-use bootstrap
    /// ticket (Rust-API only; HTTP issuance is deferred — S9.4).
    /// TTL clamps to 1s..60s, default 30s (upstream coordinator).
    pub fn prepare_session(
        &self,
        identity: RunnerIdentity,
        contract_revision: &str,
        contract_sha: &str,
        bootstrap_ttl_ms: Option<u64>,
    ) -> Result<PreparedSession, String> {
        if identity.runner_instance_id.is_empty()
            || identity.environment_lease_id.is_empty()
            || identity.normalized_session_id.is_empty()
            || identity.turn_id.is_empty()
            || identity.item_id.is_empty()
            || identity.runner_version.is_empty()
        {
            return Err("runner identity fields must be non-empty".to_owned());
        }
        if !valid_runner_digest(&identity.runner_digest) {
            return Err("runnerDigest must match sha256:<64 hex>".to_owned());
        }
        let ttl_ms = bootstrap_ttl_ms.unwrap_or(30_000).clamp(1_000, 60_000);
        let expires_at_unix_ms = now_ms() + ttl_ms;
        let ticket_token = format!("bootstrap_{}", Uuid::new_v4());
        let material = credential_material(&ticket_token);
        let run_id = identity.run_id;
        let prepared = PreparedSession {
            run_id,
            credential_id: material.credential_id.clone(),
            ticket_token: ticket_token.clone(),
            connect_path: format!("/api/runner/v1/connect/{run_id}"),
            expires_at_unix_ms,
        };
        self.sessions
            .lock()
            .map_err(|_| "registry poisoned".to_owned())?
            .insert(
                run_id,
                RunnerSession {
                    identity,
                    contract_revision: contract_revision.to_owned(),
                    contract_sha: contract_sha.to_owned(),
                    ticket: Some(Ticket {
                        credential_id: material.credential_id,
                        auth_key: material.auth_key,
                        expires_at_unix_ms,
                        used: false,
                    }),
                    lease: None,
                    commands: Vec::new(),
                    command_results: HashMap::new(),
                    committed_events: Vec::new(),
                    acked_source_seq: 0,
                    proposed_result: None,
                    completed: None,
                    terminal_commit_count: 0,
                    connection_count: 0,
                    notify: std::sync::Arc::new(tokio::sync::Notify::new()),
                },
            );
        Ok(prepared)
    }

    /// Queue one spike command (`run.prepare` / `session.open` /
    /// `turn.start` only); controllerSeq is max+1 per session.
    pub fn queue_command(
        &self,
        run_id: Uuid,
        command_type: &str,
        payload: Value,
    ) -> Result<WireCommand, String> {
        if !SPIKE_COMMAND_TYPES.contains(&command_type) {
            return Err(format!(
                "command type \"{command_type}\" is not part of the spike"
            ));
        }
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| "registry poisoned".to_owned())?;
        let session = sessions
            .get_mut(&run_id)
            .ok_or_else(|| "runner session not found".to_owned())?;
        let controller_seq = session
            .commands
            .iter()
            .map(|command| command.controller_seq)
            .max()
            .unwrap_or(0)
            + 1;
        let wire = WireCommand {
            command_id: Uuid::new_v4().to_string(),
            controller_seq,
            command_type: command_type.to_owned(),
            payload,
        };
        session.commands.push(wire.clone());
        Ok(wire)
    }

    /// Terminal-commit snapshot for tests/introspection.
    pub fn completed_snapshot(&self, run_id: Uuid) -> Option<Value> {
        let sessions = self.sessions.lock().ok()?;
        sessions.get(&run_id).and_then(|s| s.completed.clone())
    }

    /// Session counters for tests/introspection.
    pub fn session_snapshot(&self, run_id: Uuid) -> Option<Value> {
        let sessions = self.sessions.lock().ok()?;
        sessions.get(&run_id).map(|s| {
            json!({
                "runId": run_id.to_string(),
                "ackedSourceSeq": s.acked_source_seq,
                "committedEvents": s.committed_events.len(),
                "terminalCommitCount": s.terminal_commit_count,
                "commandResults": s.command_results.len(),
                "hasProposed": s.proposed_result.is_some(),
                "completed": s.completed.is_some(),
            })
        })
    }

    /// Wait (eventually) for the terminal commit; polls the
    /// in-memory snapshot on the Notify so a missed wakeup cannot
    /// hang the waiter past the next commit.
    pub async fn wait_completed(&self, run_id: Uuid) -> Option<Value> {
        loop {
            let notify = {
                let sessions = self.sessions.lock().ok()?;
                let session = sessions.get(&run_id)?;
                if let Some(completed) = &session.completed {
                    return Some(completed.clone());
                }
                session.notify.clone()
            };
            notify.notified().await;
        }
    }
}

// -- WS upgrade + handshake ---------------------------------------------------

struct PendingAuth {
    kind: &'static str,
    credential_id: String,
    auth_key: [u8; 32],
    expires_at_unix_ms: u64,
    lease_id: Option<String>,
    revocation_epoch: u64,
}

struct PendingChallenge {
    auth: PendingAuth,
    signing_bytes: Vec<u8>,
    server_proof: String,
    client_nonce: String,
    server_nonce: String,
    deadline_unix_ms: u64,
}

/// Authorize one `auth_hello` payload against the session ticket /
/// lease (upstream `#authorizeHello` spike subset: no warm
/// transitions, no recovery cursor — both deferred loud).
fn authorize_hello(
    registry: &RunnerRegistry,
    run_id: Uuid,
    payload: &Value,
) -> Option<(PendingAuth, u64)> {
    let credential_id = payload.get("credentialId").and_then(Value::as_str)?;
    let sessions = registry.sessions.lock().ok()?;
    let session = sessions.get(&run_id)?;
    let identity = &session.identity;
    // Exact identity + pinned version/digest (upstream :3960-3978).
    let matches = payload.get("runnerInstanceId").and_then(Value::as_str)
        == Some(identity.runner_instance_id.as_str())
        && payload.get("environmentLeaseId").and_then(Value::as_str)
            == Some(identity.environment_lease_id.as_str())
        && payload.get("runId").and_then(Value::as_str) == Some(run_id.to_string().as_str())
        && payload.get("normalizedSessionId").and_then(Value::as_str)
            == Some(identity.normalized_session_id.as_str())
        && payload.get("turnId").and_then(Value::as_str) == Some(identity.turn_id.as_str())
        && payload.get("itemId").and_then(Value::as_str) == Some(identity.item_id.as_str())
        && payload.get("runnerVersion").and_then(Value::as_str)
            == Some(identity.runner_version.as_str())
        && payload.get("runnerDigest").and_then(Value::as_str)
            == Some(identity.runner_digest.as_str());
    if !matches {
        return None;
    }
    let protocol_min = payload.get("protocolMin").and_then(Value::as_u64)?;
    let protocol_max = payload.get("protocolMax").and_then(Value::as_u64)?;
    if protocol_min > PROTOCOL_MAX || protocol_max < PROTOCOL_MIN || protocol_min > protocol_max {
        return None;
    }
    let now = now_ms();
    if let Some(ticket) = &session.ticket
        && ticket.credential_id == credential_id
        && !ticket.used
        && ticket.expires_at_unix_ms > now
    {
        return Some((
            PendingAuth {
                kind: "bootstrap",
                credential_id: ticket.credential_id.clone(),
                auth_key: ticket.auth_key,
                expires_at_unix_ms: ticket.expires_at_unix_ms,
                lease_id: None,
                revocation_epoch: 0,
            },
            std::cmp::min(PROTOCOL_MAX, protocol_max),
        ));
    }
    if let Some(lease) = &session.lease
        && lease.credential_id == credential_id
        && !lease.revoked
        && lease.expires_at_unix_ms > now
    {
        return Some((
            PendingAuth {
                kind: "lease",
                credential_id: lease.credential_id.clone(),
                auth_key: lease.auth_key,
                expires_at_unix_ms: lease.expires_at_unix_ms,
                lease_id: Some(lease.lease_id.clone()),
                revocation_epoch: lease.revocation_epoch,
            },
            std::cmp::min(PROTOCOL_MAX, protocol_max),
        ));
    }
    None
}

fn challenge_payload(
    identity: &RunnerIdentity,
    auth: &PendingAuth,
    client_nonce: &str,
    server_nonce: &str,
    selected_version: u64,
) -> Value {
    json!({
        "credentialId": auth.credential_id,
        "credentialKind": auth.kind,
        "clientNonce": client_nonce,
        "serverNonce": server_nonce,
        "runnerInstanceId": identity.runner_instance_id,
        "environmentLeaseId": identity.environment_lease_id,
        "runId": identity.run_id.to_string(),
        "normalizedSessionId": identity.normalized_session_id,
        "turnId": identity.turn_id,
        "itemId": identity.item_id,
        "runnerVersion": identity.runner_version,
        "runnerDigest": identity.runner_digest,
        "selectedVersion": selected_version,
        "credentialLeaseId": auth.lease_id,
        "credentialExpiresAt": ms_to_rfc3339(auth.expires_at_unix_ms),
        "credentialExpiresAtUnixMs": auth.expires_at_unix_ms,
        "revocationEpoch": auth.revocation_epoch,
    })
}

fn identity_envelope_fields(identity: &RunnerIdentity) -> Value {
    json!({
        "runnerInstanceId": identity.runner_instance_id,
        "environmentLeaseId": identity.environment_lease_id,
        "runId": identity.run_id.to_string(),
        "normalizedSessionId": identity.normalized_session_id,
        "turnId": identity.turn_id,
        "itemId": identity.item_id,
    })
}

async fn runner_connect(
    State(state): State<AppState>,
    Path(run_id_raw): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Response {
    // Pinned upgrade rejections (contract S9.2, upstream
    // `runner-prp-ws.ts:90-98`): non-UUID 400, unknown run 404.
    // `ApiError` has no 400 variant, so the 400 answers directly.
    let run_id = match Uuid::parse_str(&run_id_raw) {
        Ok(run_id) => run_id,
        Err(_) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({ "error": "runId must be a UUID" })),
            )
                .into_response();
        }
    };
    let exists = {
        let sessions = state.runner.sessions.lock();
        match sessions {
            Ok(sessions) => sessions.contains_key(&run_id),
            Err(_) => {
                return ApiError::internal("runner registry poisoned").into_response();
            }
        }
    };
    if !exists {
        return ApiError::not_found("runner session not found").into_response();
    }
    let registry = state.runner.clone();
    upgrade
        .on_upgrade(move |socket| handle_socket(registry, run_id, socket))
        .into_response()
}

async fn send_json(socket: &mut WebSocket, value: &Value) -> bool {
    match serde_json::to_string(value) {
        Ok(text) if text.len() <= MAX_FRAME_BYTES => {
            socket.send(Message::Text(text.into())).await.is_ok()
        }
        _ => false,
    }
}

async fn next_json(socket: &mut WebSocket) -> Option<Value> {
    loop {
        match socket.next().await? {
            Ok(Message::Text(text)) => {
                if text.len() > MAX_FRAME_BYTES {
                    return None;
                }
                return serde_json::from_str(text.as_str()).ok();
            }
            Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
            Ok(_) => return None,
            Err(_) => return None,
        }
    }
}

fn envelope_matches_identity(envelope: &Value, identity: &RunnerIdentity) -> bool {
    envelope.get("runnerInstanceId").and_then(Value::as_str)
        == Some(identity.runner_instance_id.as_str())
        && envelope.get("environmentLeaseId").and_then(Value::as_str)
            == Some(identity.environment_lease_id.as_str())
        && envelope.get("runId").and_then(Value::as_str)
            == Some(identity.run_id.to_string().as_str())
        && envelope.get("normalizedSessionId").and_then(Value::as_str)
            == Some(identity.normalized_session_id.as_str())
        && envelope.get("turnId").and_then(Value::as_str) == Some(identity.turn_id.as_str())
        && envelope.get("itemId").and_then(Value::as_str) == Some(identity.item_id.as_str())
}

/// Structural PrpEvent validation (spike subset of
/// `validatePrpEvent`; full JSON-schema validation deferred loud).
fn validate_prp_event(payload: &Value, identity: &RunnerIdentity) -> bool {
    let Some(priority) = payload.get("priority").and_then(Value::as_i64) else {
        return false;
    };
    (0..=2).contains(&priority)
        && payload.get("sourceSeq").and_then(Value::as_u64).is_some()
        && payload
            .get("sourceEventId")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())
        && payload
            .get("eventType")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())
        && payload.get("sourceInstanceId").and_then(Value::as_str)
            == Some(identity.runner_instance_id.as_str())
        && payload.get("runId").and_then(Value::as_str)
            == Some(identity.run_id.to_string().as_str())
        && payload.get("normalizedSessionId").and_then(Value::as_str)
            == Some(identity.normalized_session_id.as_str())
        && payload.get("turnId").and_then(Value::as_str) == Some(identity.turn_id.as_str())
        && payload.get("itemId").and_then(Value::as_str) == Some(identity.item_id.as_str())
        && payload.get("payload").is_some_and(Value::is_object)
}

async fn secure_send(
    channel: &mut SecureChannel,
    socket: &mut WebSocket,
    envelope: &Value,
) -> bool {
    let Ok(frame) = channel.encrypt_json(envelope, true) else {
        return false;
    };
    send_json(socket, &frame).await
}

fn control_envelope(
    identity: &RunnerIdentity,
    version: u64,
    envelope_id: &str,
    kind: &str,
    connection_id: &str,
    lease_id: &str,
    payload: Value,
) -> Value {
    let mut envelope = json!({
        "protocol": PROTOCOL,
        "version": version,
        "envelopeId": envelope_id,
        "kind": kind,
        "connectionId": connection_id,
        "connectionLeaseId": lease_id,
        "sentAt": ms_to_rfc3339(now_ms()),
        "payload": payload,
    });
    if let (Some(out), Value::Object(fields)) =
        (envelope.as_object_mut(), identity_envelope_fields(identity))
    {
        for (key, value) in fields {
            out.insert(key, value);
        }
    }
    envelope
}

async fn handle_socket(
    registry: std::sync::Arc<RunnerRegistry>,
    run_id: Uuid,
    mut socket: WebSocket,
) {
    // -- plaintext auth_hello -> auth_challenge -> auth_response --
    let Some(hello) = next_json(&mut socket).await else {
        return;
    };
    if hello.get("protocol").and_then(Value::as_str) != Some(PROTOCOL)
        || hello.get("kind").and_then(Value::as_str) != Some("auth_hello")
    {
        return;
    }
    let Some(payload) = hello.get("payload").cloned() else {
        return;
    };
    let Some(client_nonce) = payload
        .get("clientNonce")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let Some((auth, selected_version)) = authorize_hello(&registry, run_id, &payload) else {
        return;
    };
    let identity = {
        let sessions = registry.sessions.lock();
        match sessions {
            Ok(sessions) => match sessions.get(&run_id) {
                Some(session) => session.identity.clone(),
                None => return,
            },
            Err(_) => return,
        }
    };
    let server_nonce = Uuid::new_v4().to_string();
    let mut challenge = challenge_payload(
        &identity,
        &auth,
        &client_nonce,
        &server_nonce,
        selected_version,
    );
    let signing_bytes = match challenge_signing_bytes(&challenge) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };
    let server_proof = server_proof_hex(&auth.auth_key, &signing_bytes);
    if let Some(object) = challenge.as_object_mut() {
        object.insert("serverProof".to_owned(), json!(server_proof));
    }
    let pending = PendingChallenge {
        deadline_unix_ms: std::cmp::min(
            auth.expires_at_unix_ms,
            now_ms() + CHALLENGE_TTL.as_millis() as u64,
        ),
        auth,
        signing_bytes,
        server_proof,
        client_nonce,
        server_nonce,
    };
    let challenge_frame = json!({
        "protocol": PROTOCOL,
        "version": selected_version,
        "kind": "auth_challenge",
        "payload": challenge,
    });
    if !send_json(&mut socket, &challenge_frame).await {
        return;
    }

    let Some(response) = next_json(&mut socket).await else {
        return;
    };
    if response.get("kind").and_then(Value::as_str) != Some("auth_response") {
        return;
    }
    let Some(rpayload) = response.get("payload") else {
        return;
    };
    if rpayload.get("credentialId").and_then(Value::as_str)
        != Some(pending.auth.credential_id.as_str())
        || rpayload.get("clientNonce").and_then(Value::as_str)
            != Some(pending.client_nonce.as_str())
        || rpayload.get("serverNonce").and_then(Value::as_str)
            != Some(pending.server_nonce.as_str())
        || now_ms() >= pending.deadline_unix_ms
    {
        return;
    }
    let expected_client_proof = client_proof_hex(
        &pending.auth.auth_key,
        &pending.signing_bytes,
        &pending.server_proof,
    );
    let Some(actual_proof) = rpayload.get("clientProof").and_then(Value::as_str) else {
        return;
    };
    if !proof_matches(&expected_client_proof, actual_proof) {
        return;
    }

    // Consume the ticket / revalidate the lease, mint the lease.
    let (
        connection_id,
        lease_id,
        lease_token,
        lease_expires_at,
        lease_epoch,
        pending_commands,
        acked,
    ) = {
        let Ok(mut sessions) = registry.sessions.lock() else {
            return;
        };
        let Some(session) = sessions.get_mut(&run_id) else {
            return;
        };
        let now = now_ms();
        match pending.auth.kind {
            "bootstrap" => {
                let Some(ticket) = &mut session.ticket else {
                    return;
                };
                if ticket.used
                    || ticket.expires_at_unix_ms <= now
                    || now >= pending.deadline_unix_ms
                {
                    return;
                }
                ticket.used = true;
            }
            _ => {
                let valid = session
                    .lease
                    .as_ref()
                    .is_some_and(|lease| !lease.revoked && lease.expires_at_unix_ms > now);
                if !valid {
                    return;
                }
            }
        }
        session.connection_count += 1;
        let lease_token = format!("lease_{}", Uuid::new_v4());
        let lease_material = credential_material(&lease_token);
        let lease_id = format!("lease-{}", Uuid::new_v4());
        let lease_expires_at = now + LEASE_TTL_MS;
        let lease_epoch = 0u64;
        session.lease = Some(Lease {
            lease_id: lease_id.clone(),
            credential_id: lease_material.credential_id,
            auth_key: lease_material.auth_key,
            expires_at_unix_ms: lease_expires_at,
            revocation_epoch: lease_epoch,
            revoked: false,
        });
        let pending_commands: Vec<Value> =
            session.commands.iter().map(WireCommand::to_wire).collect();
        (
            Uuid::new_v4().to_string(),
            lease_id,
            lease_token,
            lease_expires_at,
            lease_epoch,
            pending_commands,
            session.acked_source_seq,
        )
    };

    let Ok(mut channel) = SecureChannel::server(
        &pending.auth.auth_key,
        &pending.signing_bytes,
        pending.server_proof.as_bytes(),
        expected_client_proof.as_bytes(),
    ) else {
        return;
    };
    let welcome = control_envelope(
        &identity,
        selected_version,
        "welcome_1",
        "welcome",
        &connection_id,
        &lease_id,
        json!({
            "selectedVersion": selected_version,
            "heartbeatIntervalMs": 250,
            "connectionLeaseRenewalVersion": 1,
            "connectionLeaseId": lease_id,
            "connectionLeaseToken": lease_token,
            "connectionLeaseExpiresAt": ms_to_rfc3339(lease_expires_at),
            "connectionLeaseExpiresAtUnixMs": lease_expires_at,
            "connectionLeaseRevocationEpoch": lease_epoch,
            "leaseBinding": {
                "runnerInstanceId": identity.runner_instance_id,
                "environmentLeaseId": identity.environment_lease_id,
                "runId": identity.run_id.to_string(),
                "normalizedSessionId": identity.normalized_session_id,
                "protocolVersion": selected_version,
            },
            "maxFrameBytes": MAX_FRAME_BYTES,
            "maxBatchEvents": 100,
            "ackedSourceSeq": acked,
            "pendingCommands": pending_commands,
        }),
    );
    if !secure_send(&mut channel, &mut socket, &welcome).await {
        return;
    }

    // -- encrypted runtime ----------------------------------------------------
    loop {
        let Some(frame) = next_json(&mut socket).await else {
            return;
        };
        let Ok(envelope) = channel.decrypt_json(&frame, true) else {
            return;
        };
        let kind = envelope
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        match kind.as_str() {
            "command_result" => {
                let Some(payload) = envelope.get("payload").cloned() else {
                    return;
                };
                let Some(command_id) = payload
                    .get("commandId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    return;
                };
                let recorded = {
                    let Ok(mut sessions) = registry.sessions.lock() else {
                        return;
                    };
                    let Some(session) = sessions.get_mut(&run_id) else {
                        return;
                    };
                    if session
                        .commands
                        .iter()
                        .all(|command| command.command_id != command_id)
                    {
                        false
                    } else {
                        session.command_results.insert(command_id, payload);
                        true
                    }
                };
                if !recorded {
                    return;
                }
            }
            "event" => {
                if !handle_event(&registry, run_id, &identity, &envelope) {
                    return;
                }
                let acked_seq = {
                    let Ok(sessions) = registry.sessions.lock() else {
                        return;
                    };
                    match sessions.get(&run_id) {
                        Some(session) => session.acked_source_seq,
                        None => return,
                    }
                };
                let ack = control_envelope(
                    &identity,
                    selected_version,
                    &format!("ack_{acked_seq}"),
                    "ack",
                    &connection_id,
                    &lease_id,
                    json!({ "ackedSourceSeq": acked_seq }),
                );
                if !secure_send(&mut channel, &mut socket, &ack).await {
                    return;
                }
            }
            "lease_renew" => {
                let previous_expiry = {
                    let Ok(mut sessions) = registry.sessions.lock() else {
                        return;
                    };
                    let Some(session) = sessions.get_mut(&run_id) else {
                        return;
                    };
                    let Some(lease) = &mut session.lease else {
                        return;
                    };
                    if lease.revoked {
                        return;
                    }
                    let previous = lease.expires_at_unix_ms;
                    lease.expires_at_unix_ms = now_ms() + LEASE_TTL_MS;
                    previous
                };
                let renewed_expiry = {
                    let Ok(sessions) = registry.sessions.lock() else {
                        return;
                    };
                    match sessions.get(&run_id).and_then(|s| s.lease.as_ref()) {
                        Some(lease) => lease.expires_at_unix_ms,
                        None => return,
                    }
                };
                let renewed = control_envelope(
                    &identity,
                    selected_version,
                    &format!("lease_renewed_{renewed_expiry}"),
                    "lease_renewed",
                    &connection_id,
                    &lease_id,
                    json!({
                        "previousExpiresAtUnixMs": previous_expiry,
                        "connectionLeaseExpiresAtUnixMs": renewed_expiry,
                        "connectionLeaseRevocationEpoch": lease_epoch,
                    }),
                );
                if !secure_send(&mut channel, &mut socket, &renewed).await {
                    return;
                }
            }
            "pong" => {}
            _ => return,
        }
    }
}

/// Commit one encrypted event; false means close loudly. Duplicate
/// sourceEventId with a byte-identical envelope re-acks without a
/// second commit (idempotent terminal resend).
fn handle_event(
    registry: &RunnerRegistry,
    run_id: Uuid,
    identity: &RunnerIdentity,
    envelope: &Value,
) -> bool {
    if !envelope_matches_identity(envelope, identity) {
        return false;
    }
    let Some(payload) = envelope.get("payload") else {
        return false;
    };
    if !validate_prp_event(payload, identity) {
        return false;
    }
    let source_seq = payload
        .get("sourceSeq")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let source_event_id = payload
        .get("sourceEventId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let event_type = payload
        .get("eventType")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let Ok(mut sessions) = registry.sessions.lock() else {
        return false;
    };
    let Some(session) = sessions.get_mut(&run_id) else {
        return false;
    };
    // Idempotent replay: same event id + same envelope -> re-ack.
    let existing = session
        .committed_events
        .iter()
        .find(|event| {
            event
                .get("payload")
                .and_then(|p| p.get("sourceEventId"))
                .and_then(Value::as_str)
                == Some(source_event_id.as_str())
        })
        .cloned();
    if let Some(existing) = existing {
        let same = canonical_json(&existing).ok() == canonical_json(envelope).ok();
        return same;
    }
    if source_seq != session.acked_source_seq + 1 {
        return false;
    }
    session.committed_events.push(envelope.clone());
    session.acked_source_seq = source_seq;
    match event_type.as_str() {
        "run.result.proposed" => {
            session.proposed_result = Some(payload.clone());
        }
        "run.terminal" => {
            let Some(proposed) = session.proposed_result.clone() else {
                // Terminal REQUIRES a prior proposed result.
                session.committed_events.pop();
                session.acked_source_seq = source_seq.saturating_sub(1);
                return false;
            };
            if session.completed.is_some() {
                // Unreachable via the replay check unless a second,
                // distinct terminal event arrives: refuse loudly.
                session.committed_events.pop();
                session.acked_source_seq = source_seq.saturating_sub(1);
                return false;
            }
            session.terminal_commit_count += 1;
            let proposed_inner = proposed.get("payload").cloned().unwrap_or(Value::Null);
            let terminal_inner = payload.get("payload").cloned().unwrap_or(Value::Null);
            let succeeded = proposed_inner
                .get("succeeded")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    terminal_inner.get("disposition").and_then(Value::as_str) == Some("succeeded")
                });
            let disposition = terminal_inner
                .get("disposition")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if succeeded {
                        "succeeded".to_owned()
                    } else {
                        "failed".to_owned()
                    }
                });
            let summary = proposed_inner
                .get("summary")
                .and_then(Value::as_str)
                .or_else(|| terminal_inner.get("summary").and_then(Value::as_str))
                .unwrap_or_default()
                .to_owned();
            let canonical = canonical_json(&terminal_inner).unwrap_or_default();
            let canonical_sha256 = format!(
                "sha256:{}",
                hex_encode(&Sha256::digest(canonical.as_bytes()))
            );
            let fingerprint_source = format!("{}{}", canonical_sha256, session.contract_sha);
            let server_fingerprint = format!(
                "sha256:{}",
                hex_encode(&Sha256::digest(fingerprint_source.as_bytes()))
            );
            session.completed = Some(json!({
                "runId": run_id.to_string(),
                "disposition": disposition,
                "summary": summary,
                "succeeded": succeeded,
                "outcome": if succeeded { "done" } else { "failed" },
                "contractRevision": session.contract_revision,
                "contractSha256": session.contract_sha,
                "canonicalSha256": canonical_sha256,
                "serverFingerprint": server_fingerprint,
                "committedEventCount": session.committed_events.len(),
                "terminalCommitCount": session.terminal_commit_count,
            }));
            session.notify.notify_waiters();
        }
        _ => {}
    }
    true
}
