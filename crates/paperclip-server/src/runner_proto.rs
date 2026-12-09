//! Phase 10 S9 runner spike — pure protocol module (contract S9.2).
//!
//! Transcribed from the upstream Rust runner core
//! (`packages/paperclip-runner/runner/crates/runner-core/src/durable/transport.rs`)
//! and TS control plane
//! (`packages/paperclip-runner/src/control-plane/durable-prp-control-plane.ts`):
//! protocol/version constants, domain-separated credential digests,
//! canonical JSON, challenge signing bytes, HMAC proofs, and the
//! AES-256-GCM `SecureChannel` (nonce `P3S1||BE64(counter)` server /
//! `P3C1` client, AAD `{schema}\0{sessionId}\0{direction}\0{counter}`,
//! hex `ct||tag`). Server side uses only existing deps (`aes-gcm`,
//! `hmac`, `sha2`, `subtle` — contract S9.1); the spike test's fake
//! WS client is the hand-rolled `live_events.rs` pattern, so this
//! lane adds ZERO dependencies (the S9.1 dev-promotion fallback).
//!
//! Honesty limit (contract S9.3): PASS proves Rust-fake <->
//! Rust-server byte self-consistency transcribed from upstream
//! source text. Interop vs the real TS control plane or a real
//! runnerd binary is NOT proven by this spike.

use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

pub const PROTOCOL: &str = "paperclip.runner";
pub const PROTOCOL_MIN: u64 = 1;
pub const PROTOCOL_MAX: u64 = 3;
pub const SECURE_FRAME_SCHEMA: &str = "paperclip.runner.secure-frame.v1";
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
pub const CHALLENGE_TTL: Duration = Duration::from_secs(5);

const CREDENTIAL_ID_DOMAIN: &str = "paperclip-runner-credential-id-v1";
const AUTH_KEY_DOMAIN: &str = "paperclip-runner-auth-key-v1";
const SERVER_PROOF_DOMAIN: &str = "paperclip-runner-server-proof-v1";
const CLIENT_PROOF_DOMAIN: &str = "paperclip-runner-client-proof-v1";
const SESSION_BINDING_DOMAIN: &str = "paperclip-runner-session-binding-v1";
const CLIENT_TO_CORE_DOMAIN: &str = "paperclip-runner-client-to-core-key-v1";
const CORE_TO_CLIENT_DOMAIN: &str = "paperclip-runner-core-to-client-key-v1";

const MAX_CANONICAL_DEPTH: usize = 64;
const MAX_CANONICAL_NODES: usize = 10_000;

/// Domain-separated SHA-256 (transport.rs `digest_domain`):
/// `domain || 0x00 || len64be(part) || part ...`.
pub fn digest_domain(domain: &str, parts: &[&[u8]]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(domain.as_bytes());
    digest.update([0]);
    for part in parts {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    digest.finalize().into()
}

/// Domain-separated HMAC-SHA256 (transport.rs `hmac_domain`).
pub fn hmac_domain(key: &[u8], domain: &str, parts: &[&[u8]]) -> [u8; 32] {
    let mut mac =
        <HmacSha256 as KeyInit>::new_from_slice(key).expect("HMAC accepts keys of every length");
    mac.update(domain.as_bytes());
    mac.update(&[0]);
    for part in parts {
        mac.update(&(part.len() as u64).to_be_bytes());
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

pub fn hex_encode(input: &[u8]) -> String {
    input.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn hex_decode(input: &str) -> Result<Vec<u8>, String> {
    if !input.len().is_multiple_of(2) {
        return Err("odd-length hex".to_owned());
    }
    let mut out = Vec::with_capacity(input.len() / 2);
    let bytes = input.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let hi = hex_value(bytes[index])?;
        let lo = hex_value(bytes[index + 1])?;
        out.push((hi << 4) | lo);
        index += 2;
    }
    Ok(out)
}

fn hex_value(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err("invalid hex digit".to_owned()),
    }
}

/// Credential material derived from a bootstrap/lease token
/// (transport.rs `CredentialMaterial::from_token`).
#[derive(Clone)]
pub struct CredentialMaterial {
    pub credential_id: String,
    pub auth_key: [u8; 32],
}

pub fn credential_material(token: &str) -> CredentialMaterial {
    CredentialMaterial {
        credential_id: format!(
            "sha256:{}",
            hex_encode(&digest_domain(CREDENTIAL_ID_DOMAIN, &[token.as_bytes()]))
        ),
        auth_key: digest_domain(AUTH_KEY_DOMAIN, &[token.as_bytes()]),
    }
}

/// Canonical JSON with recursively sorted keys (transport.rs
/// `canonical_json`); depth/node caps fail loud instead of
/// recursing unbounded on hostile frames.
pub fn canonical_json(value: &Value) -> Result<String, String> {
    let mut nodes = 0usize;
    canonical_json_inner(value, 0, &mut nodes)
}

fn canonical_json_inner(value: &Value, depth: usize, nodes: &mut usize) -> Result<String, String> {
    *nodes += 1;
    if *nodes > MAX_CANONICAL_NODES {
        return Err("canonical JSON node cap exceeded".to_owned());
    }
    if depth > MAX_CANONICAL_DEPTH {
        return Err("canonical JSON depth cap exceeded".to_owned());
    }
    match value {
        Value::Null => Ok("null".to_owned()),
        Value::Bool(flag) => Ok(flag.to_string()),
        Value::Number(number) => Ok(number.to_string()),
        Value::String(text) => serde_json::to_string(text).map_err(|error| error.to_string()),
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(canonical_json_inner(item, depth + 1, nodes)?);
            }
            Ok(format!("[{}]", parts.join(",")))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut parts = Vec::with_capacity(keys.len());
            for key in keys {
                let encoded_key = serde_json::to_string(key).map_err(|error| error.to_string())?;
                parts.push(format!(
                    "{encoded_key}:{}",
                    canonical_json_inner(&map[key], depth + 1, nodes)?
                ));
            }
            Ok(format!("{{{}}}", parts.join(",")))
        }
    }
}

/// Challenge signing bytes (transport.rs `challenge_signing_bytes`):
/// canonical JSON of the challenge payload WITHOUT `serverProof`.
/// Both sides reconstruct from the received payload object, so key
/// order on the wire never matters.
pub fn challenge_signing_bytes(challenge_payload: &Value) -> Result<Vec<u8>, String> {
    let mut body = challenge_payload.clone();
    if let Some(object) = body.as_object_mut() {
        object.remove("serverProof");
    }
    Ok(canonical_json(&body)?.into_bytes())
}

pub fn server_proof_hex(auth_key: &[u8], signing_bytes: &[u8]) -> String {
    hex_encode(&hmac_domain(
        auth_key,
        SERVER_PROOF_DOMAIN,
        &[signing_bytes],
    ))
}

pub fn client_proof_hex(auth_key: &[u8], signing_bytes: &[u8], server_proof: &str) -> String {
    hex_encode(&hmac_domain(
        auth_key,
        CLIENT_PROOF_DOMAIN,
        &[signing_bytes, server_proof.as_bytes()],
    ))
}

/// Constant-time hex proof comparison (length-checked first, as
/// `subtle` equality already is; malformed hex never matches).
pub fn proof_matches(expected_hex: &str, actual: &str) -> bool {
    let Ok(expected) = hex_decode(expected_hex) else {
        return false;
    };
    let Ok(actual) = hex_decode(actual) else {
        return false;
    };
    expected.len() == actual.len() && expected.ct_eq(&actual).into()
}

fn nonce(direction: &[u8; 4], counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(direction);
    nonce[4..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

/// AES-256-GCM secure channel (transport.rs `SecureChannel`).
/// `server_direction=true` builds the core (server) endpoint:
/// sends core->client (`P3S1`), receives client->core (`P3C1`).
/// Counters are strictly sequential in both directions; any
/// replay/reorder fails loud so the caller closes the socket.
pub struct SecureChannel {
    send_cipher: Aes256Gcm,
    receive_cipher: Aes256Gcm,
    send_counter: u64,
    receive_counter: u64,
    session_id: String,
}

impl SecureChannel {
    pub fn new(
        auth_key: &[u8],
        challenge_signing_bytes: &[u8],
        server_proof: &[u8],
        client_proof: &[u8],
        server_direction: bool,
    ) -> Result<Self, String> {
        let session_binding = digest_domain(
            SESSION_BINDING_DOMAIN,
            &[challenge_signing_bytes, server_proof, client_proof],
        );
        let client_to_server = hmac_domain(auth_key, CLIENT_TO_CORE_DOMAIN, &[&session_binding]);
        let server_to_client = hmac_domain(auth_key, CORE_TO_CLIENT_DOMAIN, &[&session_binding]);
        let (send_key, receive_key) = if server_direction {
            (server_to_client, client_to_server)
        } else {
            (client_to_server, server_to_client)
        };
        Ok(Self {
            send_cipher: Aes256Gcm::new_from_slice(&send_key)
                .map_err(|_| "failed to initialize encryption".to_owned())?,
            receive_cipher: Aes256Gcm::new_from_slice(&receive_key)
                .map_err(|_| "failed to initialize decryption".to_owned())?,
            send_counter: 0,
            receive_counter: 0,
            session_id: format!("sha256:{}", hex_encode(&session_binding)),
        })
    }

    pub fn server(
        auth_key: &[u8],
        challenge_signing_bytes: &[u8],
        server_proof: &[u8],
        client_proof: &[u8],
    ) -> Result<Self, String> {
        Self::new(
            auth_key,
            challenge_signing_bytes,
            server_proof,
            client_proof,
            true,
        )
    }

    pub fn client(
        auth_key: &[u8],
        challenge_signing_bytes: &[u8],
        server_proof: &[u8],
        client_proof: &[u8],
    ) -> Result<Self, String> {
        Self::new(
            auth_key,
            challenge_signing_bytes,
            server_proof,
            client_proof,
            false,
        )
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn aad(&self, direction: &str, counter: u64) -> Vec<u8> {
        format!(
            "{SECURE_FRAME_SCHEMA}\0{}\0{direction}\0{counter}",
            self.session_id
        )
        .into_bytes()
    }

    /// Encrypt one JSON value into a secure frame object
    /// `{schema, counter, ciphertext}` (hex ct||tag; the aes-gcm
    /// crate appends the tag to its ciphertext output).
    pub fn encrypt_json(&mut self, value: &Value, server_direction: bool) -> Result<Value, String> {
        let plaintext = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        if plaintext.len() > MAX_FRAME_BYTES {
            return Err("secure frame plaintext exceeds MAX_FRAME_BYTES".to_owned());
        }
        let counter = self.send_counter;
        let (direction_bytes, label): (&[u8; 4], &str) = if server_direction {
            (b"P3S1", "core_to_client")
        } else {
            (b"P3C1", "client_to_core")
        };
        let nonce = nonce(direction_bytes, counter);
        let aad = self.aad(label, counter);
        let nonce = Nonce::try_from(nonce.as_slice()).expect("12-byte nonce");
        let ciphertext = self
            .send_cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| "secure transport encryption failed".to_owned())?;
        self.send_counter = counter
            .checked_add(1)
            .ok_or_else(|| "secure send counter exhausted".to_owned())?;
        Ok(serde_json::json!({
            "schema": SECURE_FRAME_SCHEMA,
            "counter": counter,
            "ciphertext": hex_encode(&ciphertext),
        }))
    }

    /// Decrypt one secure frame; plaintext (non-secure-schema)
    /// frames, replayed/reordered counters, and tag failures all
    /// error so the caller closes loudly.
    pub fn decrypt_json(&mut self, frame: &Value, server_direction: bool) -> Result<Value, String> {
        if frame.get("schema").and_then(Value::as_str) != Some(SECURE_FRAME_SCHEMA) {
            return Err("unauthenticated plaintext control frame was rejected".to_owned());
        }
        let counter = frame
            .get("counter")
            .and_then(Value::as_u64)
            .ok_or_else(|| "secure frame counter is required".to_owned())?;
        if counter != self.receive_counter {
            return Err("secure frame counter was replayed or arrived out of order".to_owned());
        }
        let ciphertext_hex = frame
            .get("ciphertext")
            .and_then(Value::as_str)
            .ok_or_else(|| "secure frame ciphertext is required".to_owned())?;
        let ciphertext = hex_decode(ciphertext_hex)?;
        let (direction_bytes, label): (&[u8; 4], &str) = if server_direction {
            (b"P3C1", "client_to_core")
        } else {
            (b"P3S1", "core_to_client")
        };
        let nonce = nonce(direction_bytes, counter);
        let aad = self.aad(label, counter);
        let nonce = Nonce::try_from(nonce.as_slice()).expect("12-byte nonce");
        let plaintext = self
            .receive_cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| "secure frame authentication failed".to_owned())?;
        self.receive_counter = counter
            .checked_add(1)
            .ok_or_else(|| "secure receive counter exhausted".to_owned())?;
        serde_json::from_slice(&plaintext)
            .map_err(|error| format!("secure JSON is malformed: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn credential_material_is_domain_separated() {
        let material = credential_material("bootstrap_test-token");
        assert!(material.credential_id.starts_with("sha256:"));
        assert_eq!(material.credential_id.len(), "sha256:".len() + 64);
        let other = credential_material("bootstrap_other-token");
        assert_ne!(material.credential_id, other.credential_id);
        assert_ne!(material.auth_key, other.auth_key);
        // Deterministic for the same token (both sides derive it).
        assert_eq!(
            credential_material("bootstrap_test-token").credential_id,
            material.credential_id
        );
    }

    #[test]
    fn canonical_json_sorts_keys_and_caps_depth() {
        let value = serde_json::json!({"b": 1, "a": {"d": [true, null], "c": "x"}});
        assert_eq!(
            canonical_json(&value).expect("canonical"),
            "{\"a\":{\"c\":\"x\",\"d\":[true,null]},\"b\":1}"
        );
        let mut deep = serde_json::json!(1);
        for _ in 0..(MAX_CANONICAL_DEPTH + 2) {
            deep = serde_json::json!([deep]);
        }
        assert!(canonical_json(&deep).is_err());
    }

    #[test]
    fn secure_channel_round_trip_and_replay_rejection() {
        let material = credential_material("bootstrap_roundtrip");
        let signing = b"{\"challenge\":1}".to_vec();
        let server_proof = server_proof_hex(&material.auth_key, &signing);
        let client_proof = client_proof_hex(&material.auth_key, &signing, &server_proof);
        let mut server = SecureChannel::server(
            &material.auth_key,
            &signing,
            server_proof.as_bytes(),
            client_proof.as_bytes(),
        )
        .expect("server channel");
        let mut client = SecureChannel::client(
            &material.auth_key,
            &signing,
            server_proof.as_bytes(),
            client_proof.as_bytes(),
        )
        .expect("client channel");
        assert_eq!(server.session_id(), client.session_id());

        let welcome = serde_json::json!({"kind": "welcome", "payload": {"n": 1}});
        let frame = server
            .encrypt_json(&welcome, true)
            .expect("encrypt welcome");
        assert_eq!(frame["schema"], json!(SECURE_FRAME_SCHEMA));
        assert_eq!(frame["counter"], json!(0));
        let opened = client
            .decrypt_json(&frame, false)
            .expect("client opens welcome");
        assert_eq!(opened, welcome);

        let event = serde_json::json!({"kind": "event", "payload": {"sourceSeq": 1}});
        let frame = client.encrypt_json(&event, false).expect("encrypt event");
        let opened = server
            .decrypt_json(&frame, true)
            .expect("server opens event");
        assert_eq!(opened, event);

        // Replay of the same wire frame: counter already consumed.
        assert!(server.decrypt_json(&frame, true).is_err());
        // Plaintext after secure establishment is rejected.
        assert!(server.decrypt_json(&welcome, true).is_err());

        // Proof matching is exact and length-safe.
        assert!(proof_matches(&client_proof, &client_proof));
        assert!(!proof_matches(&client_proof, &server_proof));
        assert!(!proof_matches(&client_proof, "zz"));
    }
}
