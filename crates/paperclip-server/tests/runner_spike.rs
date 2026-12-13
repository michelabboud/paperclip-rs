//! Phase 10 S9 runner spike tests (contract S9.2/S9.3): fake
//! runnerd over real loopback WS on `127.0.0.1:0` only, speaking
//! the transcribed PRP handshake against the in-memory spike
//! registry. No real runnerd binary, no provider CLI, no DB
//! persistence, no downloads. The fake client is hand-rolled
//! (the `live_events.rs` pattern) — zero new dependencies.
//!
//! PASS here proves Rust-fake <-> Rust-server byte
//! self-consistency only; interop with the real TS control plane
//! or runnerd is explicitly NOT proven (contract S9.3).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use paperclip_server::AppState;
use paperclip_server::app;
use paperclip_server::config::Config;
use paperclip_server::routes_runner::{RunnerIdentity, RunnerRegistry};
use paperclip_server::runner_proto::{
    CredentialMaterial, SecureChannel, challenge_signing_bytes, client_proof_hex,
    credential_material, server_proof_hex,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

// --- hand-rolled WS client (live_events.rs pattern) -------------------------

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

    async fn read_exact(&mut self, n: usize) -> Option<Vec<u8>> {
        while self.buf.len() < n {
            let mut chunk = [0u8; 4096];
            match tokio::time::timeout(FRAME_TIMEOUT, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
                Ok(Ok(read)) => self.buf.extend_from_slice(&chunk[..read]),
            }
        }
        Some(self.buf.drain(..n).collect())
    }

    /// One server frame `(opcode, payload)`; `None` on EOF/timeout.
    async fn read_frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let head = self.read_exact(2).await?;
        let opcode = head[0] & 0x0f;
        let mut len = u64::from(head[1] & 0x7f);
        if len == 126 {
            let ext = self.read_exact(2).await?;
            len = u64::from(u16::from_be_bytes([ext[0], ext[1]]));
        } else if len == 127 {
            let ext = self.read_exact(8).await?;
            len = u64::from_be_bytes(ext.try_into().ok()?);
        }
        let payload = self.read_exact(len as usize).await?;
        Some((opcode, payload))
    }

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

    /// Next text frame as JSON; `None` when the server closed
    /// (EOF or WS close frame) — the loud-close signal.
    async fn read_json(&mut self) -> Option<Value> {
        loop {
            let (opcode, payload) = self.read_frame().await?;
            match opcode {
                0x1 => return serde_json::from_slice(&payload).ok(),
                0x8 => return None,
                _ => continue,
            }
        }
    }
}

// --- fake runnerd -------------------------------------------------------------

struct FakeRunner {
    identity: RunnerIdentity,
    credential: CredentialMaterial,
    channel: Option<SecureChannel>,
    connection_id: String,
    lease_id: String,
}

impl FakeRunner {
    fn new(identity: RunnerIdentity, ticket_token: &str) -> Self {
        Self {
            identity,
            credential: credential_material(ticket_token),
            channel: None,
            connection_id: String::new(),
            lease_id: String::new(),
        }
    }

    fn envelope(&self, kind: &str, payload: Value) -> Value {
        json!({
            "protocol": "paperclip.runner",
            "version": 3,
            "envelopeId": format!("{kind}_test"),
            "kind": kind,
            "runnerInstanceId": self.identity.runner_instance_id,
            "environmentLeaseId": self.identity.environment_lease_id,
            "runId": self.identity.run_id.to_string(),
            "normalizedSessionId": self.identity.normalized_session_id,
            "turnId": self.identity.turn_id,
            "itemId": self.identity.item_id,
            "connectionId": self.connection_id,
            "connectionLeaseId": self.lease_id,
            "sentAt": "2026-01-01T00:00:00Z",
            "payload": payload,
        })
    }

    fn event_envelope(&self, seq: u64, event_id: &str, event_type: &str, inner: Value) -> Value {
        self.envelope(
            "event",
            json!({
                "sourceSeq": seq,
                "sourceEventId": event_id,
                "eventType": event_type,
                "priority": 1,
                "sourceInstanceId": self.identity.runner_instance_id,
                "runId": self.identity.run_id.to_string(),
                "normalizedSessionId": self.identity.normalized_session_id,
                "turnId": self.identity.turn_id,
                "itemId": self.identity.item_id,
                "payload": inner,
            }),
        )
    }

    /// Full plaintext handshake; `Err` describes the loud close.
    /// Verifies the server proof per-step before answering.
    async fn handshake(
        &mut self,
        client: &mut WsClient,
        protocol_max: u64,
        corrupt_proof: bool,
    ) -> Result<Value, String> {
        let client_nonce = "ab".repeat(32);
        let hello = json!({
            "protocol": "paperclip.runner",
            "version": 3,
            "kind": "auth_hello",
            "payload": {
                "credentialId": self.credential.credential_id,
                "credentialKind": "bootstrap",
                "clientNonce": client_nonce,
                "protocolMin": 1,
                "protocolMax": protocol_max,
                "runnerInstanceId": self.identity.runner_instance_id,
                "environmentLeaseId": self.identity.environment_lease_id,
                "runId": self.identity.run_id.to_string(),
                "normalizedSessionId": self.identity.normalized_session_id,
                "turnId": self.identity.turn_id,
                "itemId": self.identity.item_id,
                "runnerVersion": self.identity.runner_version,
                "runnerDigest": self.identity.runner_digest,
                "resume": {
                    "lastControllerCommandSeq": 0,
                    "nextSourceEventSeq": 1,
                    "ackedSourceSeq": 0
                }
            },
        });
        client.send_text(&hello.to_string()).await;
        let challenge = client
            .read_json()
            .await
            .ok_or_else(|| "closed at auth_hello (no challenge)".to_owned())?;
        if challenge.get("kind").and_then(Value::as_str) != Some("auth_challenge") {
            return Err(format!("expected auth_challenge, got {challenge}"));
        }
        let payload = challenge
            .get("payload")
            .cloned()
            .ok_or_else(|| "challenge without payload".to_owned())?;
        let server_proof = payload
            .get("serverProof")
            .and_then(Value::as_str)
            .ok_or_else(|| "challenge without serverProof".to_owned())?
            .to_owned();
        let signing =
            challenge_signing_bytes(&payload).map_err(|error| format!("signing bytes: {error}"))?;
        let expected_server_proof = server_proof_hex(&self.credential.auth_key, &signing);
        if expected_server_proof != server_proof {
            return Err("serverProof mismatch".to_owned());
        }
        let mut client_proof = client_proof_hex(&self.credential.auth_key, &signing, &server_proof);
        if corrupt_proof {
            client_proof = "00".repeat(32);
        }
        let response = json!({
            "protocol": "paperclip.runner",
            "version": payload.get("selectedVersion").cloned().unwrap_or(json!(3)),
            "kind": "auth_response",
            "payload": {
                "credentialId": self.credential.credential_id,
                "clientNonce": payload.get("clientNonce").cloned().unwrap_or(Value::Null),
                "serverNonce": payload.get("serverNonce").cloned().unwrap_or(Value::Null),
                "clientProof": client_proof,
            },
        });
        client.send_text(&response.to_string()).await;
        let mut channel = SecureChannel::client(
            &self.credential.auth_key,
            &signing,
            server_proof.as_bytes(),
            client_proof.as_bytes(),
        )
        .map_err(|error| format!("client channel: {error}"))?;
        let frame = client
            .read_json()
            .await
            .ok_or_else(|| "closed at auth_response (no welcome)".to_owned())?;
        let welcome = channel
            .decrypt_json(&frame, false)
            .map_err(|error| format!("welcome decrypt: {error}"))?;
        if welcome.get("kind").and_then(Value::as_str) != Some("welcome") {
            return Err(format!("expected encrypted welcome, got {welcome}"));
        }
        self.connection_id = welcome
            .get("connectionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.lease_id = welcome
            .get("payload")
            .and_then(|p| p.get("connectionLeaseId"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.channel = Some(channel);
        Ok(welcome)
    }

    /// Encrypt + send one envelope; returns the wire text so a
    /// test can replay the identical frame (counter replay).
    async fn send_encrypted(&mut self, client: &mut WsClient, envelope: &Value) -> String {
        let frame = self
            .channel
            .as_mut()
            .expect("channel")
            .encrypt_json(envelope, false)
            .expect("encrypt");
        let text = frame.to_string();
        client.send_text(&text).await;
        text
    }

    async fn read_encrypted(&mut self, client: &mut WsClient) -> Option<Value> {
        let frame = client.read_json().await?;
        self.channel
            .as_mut()
            .expect("channel")
            .decrypt_json(&frame, false)
            .ok()
    }
}

// --- harness ------------------------------------------------------------------

fn fixture_identity() -> RunnerIdentity {
    RunnerIdentity {
        runner_instance_id: Uuid::new_v4().to_string(),
        environment_lease_id: Uuid::new_v4().to_string(),
        run_id: Uuid::new_v4(),
        normalized_session_id: Uuid::new_v4().to_string(),
        turn_id: Uuid::new_v4().to_string(),
        item_id: Uuid::new_v4().to_string(),
        runner_version: "paperclip-runner-v1".to_owned(),
        runner_digest: format!("sha256:{}", "a".repeat(64)),
    }
}

async fn start_server() -> (SocketAddr, Arc<RunnerRegistry>, tokio::task::JoinHandle<()>) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local config");
    let state = AppState::new(store, config);
    let registry = state.runner.clone();
    let served = app(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            served.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve");
    });
    (addr, registry, handle)
}

fn prepare_and_queue(registry: &RunnerRegistry, identity: &RunnerIdentity) -> String {
    let prepared = registry
        .prepare_session(
            identity.clone(),
            "rev-1",
            &format!("sha256:{}", "b".repeat(64)),
            None,
        )
        .expect("prepare");
    for command_type in ["run.prepare", "session.open", "turn.start"] {
        registry
            .queue_command(
                identity.run_id,
                command_type,
                json!({ "fixture": command_type }),
            )
            .expect("queue");
    }
    prepared.ticket_token.clone()
}

async fn connect_runner(addr: SocketAddr, identity: &RunnerIdentity) -> WsClient {
    let (client, headers) =
        WsClient::connect(addr, &format!("/api/runner/v1/connect/{}", identity.run_id)).await;
    assert!(headers.contains("101"), "expected upgrade, got: {headers}");
    client
}

/// Drive one event and assert its ack; returns the ack envelope.
async fn send_event_and_expect_ack(
    runner: &mut FakeRunner,
    client: &mut WsClient,
    seq: u64,
    event_id: &str,
    event_type: &str,
    inner: Value,
) -> Value {
    let envelope = runner.event_envelope(seq, event_id, event_type, inner);
    runner.send_encrypted(client, &envelope).await;
    let ack = runner
        .read_encrypted(client)
        .await
        .expect("ack after event");
    assert_eq!(ack["kind"], json!("ack"), "{ack}");
    assert_eq!(ack["payload"]["ackedSourceSeq"], json!(seq), "{ack}");
    ack
}

// --- spike verdict tests ------------------------------------------------------

#[tokio::test]
async fn happy_path_handshake_commands_events_and_terminal_commit() {
    let (addr, registry, _server) = start_server().await;
    let identity = fixture_identity();
    let ticket = prepare_and_queue(&registry, &identity);
    let mut runner = FakeRunner::new(identity.clone(), &ticket);
    let mut client = connect_runner(addr, &identity).await;

    let welcome = runner
        .handshake(&mut client, 3, false)
        .await
        .expect("handshake");
    assert_eq!(welcome["kind"], json!("welcome"));
    assert_eq!(welcome["payload"]["selectedVersion"], json!(3));
    assert_eq!(welcome["payload"]["ackedSourceSeq"], json!(0));
    assert!(
        welcome["payload"]["connectionLeaseToken"]
            .as_str()
            .is_some_and(|token| token.starts_with("lease_")),
        "{welcome}"
    );
    let pending = welcome["payload"]["pendingCommands"]
        .as_array()
        .expect("pendingCommands");
    assert_eq!(pending.len(), 3, "{welcome}");
    let types: Vec<&str> = pending
        .iter()
        .map(|command| command["type"].as_str().expect("type"))
        .collect();
    assert_eq!(types, ["run.prepare", "session.open", "turn.start"]);
    let seqs: Vec<u64> = pending
        .iter()
        .map(|command| command["controllerSeq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, [1, 2, 3]);

    // command_result x3 over the secure channel.
    for command in pending.clone() {
        let command_id = command["commandId"].as_str().expect("commandId").to_owned();
        let envelope = runner.envelope(
            "command_result",
            json!({ "commandId": command_id, "status": "completed", "result": { "ok": true } }),
        );
        runner.send_encrypted(&mut client, &envelope).await;
    }

    send_event_and_expect_ack(
        &mut runner,
        &mut client,
        1,
        "evt-1",
        "session.started",
        json!({}),
    )
    .await;
    send_event_and_expect_ack(
        &mut runner,
        &mut client,
        2,
        "evt-2",
        "turn.started",
        json!({}),
    )
    .await;
    send_event_and_expect_ack(
        &mut runner,
        &mut client,
        3,
        "evt-3",
        "run.result.proposed",
        json!({
            "summary": "Fake provider finished the turn.",
            "succeeded": true,
            "outcome": "done"
        }),
    )
    .await;
    send_event_and_expect_ack(
        &mut runner,
        &mut client,
        4,
        "evt-4",
        "run.terminal",
        json!({ "disposition": "succeeded" }),
    )
    .await;

    let completed = tokio::time::timeout(
        Duration::from_secs(2),
        registry.wait_completed(identity.run_id),
    )
    .await
    .expect("wait_completed timeout")
    .expect("completed snapshot");
    assert_eq!(completed["runId"], json!(identity.run_id.to_string()));
    assert_eq!(completed["disposition"], json!("succeeded"), "{completed}");
    assert_eq!(
        completed["summary"],
        json!("Fake provider finished the turn."),
        "{completed}"
    );
    assert_eq!(completed["succeeded"], json!(true));
    assert_eq!(completed["outcome"], json!("done"));
    assert_eq!(completed["contractRevision"], json!("rev-1"), "{completed}");
    assert_eq!(completed["terminalCommitCount"], json!(1));

    let snapshot = registry
        .session_snapshot(identity.run_id)
        .expect("snapshot");
    assert_eq!(snapshot["ackedSourceSeq"], json!(4), "{snapshot}");
    assert_eq!(snapshot["committedEvents"], json!(4), "{snapshot}");
    assert_eq!(snapshot["commandResults"], json!(3), "{snapshot}");
    assert_eq!(snapshot["completed"], json!(true), "{snapshot}");
}

#[tokio::test]
async fn wrong_client_proof_closes_without_welcome() {
    let (addr, registry, _server) = start_server().await;
    let identity = fixture_identity();
    let ticket = prepare_and_queue(&registry, &identity);
    let mut runner = FakeRunner::new(identity.clone(), &ticket);
    let mut client = connect_runner(addr, &identity).await;
    let error = runner
        .handshake(&mut client, 3, true)
        .await
        .expect_err("corrupt proof must fail");
    assert!(error.contains("no welcome"), "{error}");
    assert!(registry.completed_snapshot(identity.run_id).is_none());
}

#[tokio::test]
async fn expired_ticket_closes_at_hello() {
    let (addr, registry, _server) = start_server().await;
    let identity = fixture_identity();
    let prepared = registry
        .prepare_session(
            identity.clone(),
            "rev-1",
            &format!("sha256:{}", "b".repeat(64)),
            Some(1_000),
        )
        .expect("prepare");
    let mut runner = FakeRunner::new(identity.clone(), &prepared.ticket_token);
    // Expiry uses wall-clock time. Some hosts (WSL) step it back by about
    // a second while correcting drift, so leave room for one step.
    tokio::time::sleep(Duration::from_millis(3_000)).await;
    let mut client = connect_runner(addr, &identity).await;
    let error = runner
        .handshake(&mut client, 3, false)
        .await
        .expect_err("expired ticket must fail");
    assert!(error.contains("no challenge"), "{error}");
}

#[tokio::test]
async fn protocol_max_zero_closes_at_hello() {
    let (addr, registry, _server) = start_server().await;
    let identity = fixture_identity();
    let ticket = prepare_and_queue(&registry, &identity);
    let mut runner = FakeRunner::new(identity.clone(), &ticket);
    let mut client = connect_runner(addr, &identity).await;
    let error = runner
        .handshake(&mut client, 0, false)
        .await
        .expect_err("protocolMax=0 must fail");
    assert!(error.contains("no challenge"), "{error}");
}

#[tokio::test]
async fn replayed_secure_counter_closes() {
    let (addr, registry, _server) = start_server().await;
    let identity = fixture_identity();
    let ticket = prepare_and_queue(&registry, &identity);
    let mut runner = FakeRunner::new(identity.clone(), &ticket);
    let mut client = connect_runner(addr, &identity).await;
    runner
        .handshake(&mut client, 3, false)
        .await
        .expect("handshake");

    let envelope = runner.event_envelope(1, "evt-1", "session.started", json!({}));
    let wire = runner.send_encrypted(&mut client, &envelope).await;
    let ack = runner.read_encrypted(&mut client).await.expect("first ack");
    assert_eq!(ack["payload"]["ackedSourceSeq"], json!(1));

    // Replay the identical wire frame: counter already consumed.
    client.send_text(&wire).await;
    let after = runner.read_encrypted(&mut client).await;
    assert!(
        after.is_none(),
        "server must close on counter replay, got {after:?}"
    );
}

#[tokio::test]
async fn duplicate_terminal_resend_does_not_double_commit() {
    let (addr, registry, _server) = start_server().await;
    let identity = fixture_identity();
    let ticket = prepare_and_queue(&registry, &identity);
    let mut runner = FakeRunner::new(identity.clone(), &ticket);
    let mut client = connect_runner(addr, &identity).await;
    runner
        .handshake(&mut client, 3, false)
        .await
        .expect("handshake");

    send_event_and_expect_ack(
        &mut runner,
        &mut client,
        1,
        "evt-proposed",
        "run.result.proposed",
        json!({ "summary": "done once", "succeeded": true }),
    )
    .await;
    let terminal = runner.event_envelope(
        2,
        "evt-terminal",
        "run.terminal",
        json!({ "disposition": "succeeded" }),
    );
    runner.send_encrypted(&mut client, &terminal).await;
    runner
        .read_encrypted(&mut client)
        .await
        .expect("terminal ack");

    // Resend the same terminal envelope (fresh encryption counter,
    // identical plaintext): re-acked, no second commit.
    runner.send_encrypted(&mut client, &terminal).await;
    let ack = runner
        .read_encrypted(&mut client)
        .await
        .expect("duplicate ack");
    assert_eq!(ack["payload"]["ackedSourceSeq"], json!(2), "{ack}");

    let snapshot = registry
        .session_snapshot(identity.run_id)
        .expect("snapshot");
    assert_eq!(snapshot["terminalCommitCount"], json!(1), "{snapshot}");
    assert_eq!(snapshot["committedEvents"], json!(2), "{snapshot}");
    let completed = registry
        .completed_snapshot(identity.run_id)
        .expect("completed");
    assert_eq!(completed["summary"], json!("done once"), "{completed}");
}

#[tokio::test]
async fn terminal_without_proposed_closes_no_commit() {
    let (addr, registry, _server) = start_server().await;
    let identity = fixture_identity();
    let ticket = prepare_and_queue(&registry, &identity);
    let mut runner = FakeRunner::new(identity.clone(), &ticket);
    let mut client = connect_runner(addr, &identity).await;
    runner
        .handshake(&mut client, 3, false)
        .await
        .expect("handshake");

    let envelope = runner.event_envelope(
        1,
        "evt-1",
        "run.terminal",
        json!({ "disposition": "succeeded" }),
    );
    runner.send_encrypted(&mut client, &envelope).await;
    let after = runner.read_encrypted(&mut client).await;
    assert!(
        after.is_none(),
        "terminal without proposed must close, got {after:?}"
    );

    let snapshot = registry
        .session_snapshot(identity.run_id)
        .expect("snapshot");
    assert_eq!(snapshot["completed"], json!(false), "{snapshot}");
    assert_eq!(snapshot["terminalCommitCount"], json!(0), "{snapshot}");
    assert_eq!(snapshot["committedEvents"], json!(0), "{snapshot}");
    assert!(registry.completed_snapshot(identity.run_id).is_none());
}

#[tokio::test]
async fn connect_unknown_run_404_and_non_uuid_400() {
    let (addr, _registry, _server) = start_server().await;
    let unknown = Uuid::new_v4();
    let (_client, headers) =
        WsClient::connect(addr, &format!("/api/runner/v1/connect/{unknown}")).await;
    assert!(headers.contains("404"), "unknown run: {headers}");
    assert!(
        !headers.contains("101"),
        "unknown run must not upgrade: {headers}"
    );

    let (_client, headers) = WsClient::connect(addr, "/api/runner/v1/connect/not-a-uuid").await;
    assert!(headers.contains("400"), "non-uuid run: {headers}");
    assert!(
        !headers.contains("101"),
        "non-uuid must not upgrade: {headers}"
    );
}
