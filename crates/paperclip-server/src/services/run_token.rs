//! Hand-rolled HS256 run tokens (no `jsonwebtoken` dependency).
//!
//! A run token is a short-lived JWT minted per heartbeat run and handed
//! to the agent process via the `PAPERCLIP_RUN_TOKEN` environment
//! variable. Signing uses a per-company derived key:
//! `HMAC(master, "jwt:{instance_id}:{company_id}")`, so a token minted
//! for one company or instance never verifies under another. Only the
//! SHA-256 hash of the token is stored (see `token_hash`); the plaintext
//! exists solely in the child process environment.
//!
//! Verification order is deliberate: parse the payload only to learn
//! `company_id` (needed to derive the key), verify the signature in
//! constant time, and only then trust any claim (`instance_id`, `iss`,
//! `aud`, `exp`).

use base64::Engine;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// Fixed issuer claim for every run token.
pub const ISSUER: &str = "paperclip-rs";
/// Fixed audience claim for every run token.
pub const AUDIENCE: &str = "paperclip-agent";
/// Run-token lifetime: 48 hours, in seconds.
pub const TOKEN_TTL_SECS: i64 = 48 * 60 * 60;

/// Claims carried by a run token. `sub` is the agent id; `company_id`
/// and `run_id` are the owning company and the heartbeat run;
/// `responsible_user_id` names the human accountable for the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunClaims {
    pub sub: String,
    pub company_id: String,
    pub run_id: String,
    pub responsible_user_id: String,
    pub iss: String,
    pub aud: String,
    pub instance_id: String,
    pub exp: i64,
    pub iat: i64,
}

/// Raw HS256 signature: `HMAC-SHA256(key, msg)`.
pub(crate) fn hs256_sign(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(msg);
    mac.finalize().into_bytes().to_vec()
}

/// Derive the per-company signing key from the master secret:
/// `HMAC-SHA256(master, "jwt:{instance_id}:{company_id}")`.
pub fn derive_key(master: &[u8], instance_id: &str, company_id: &Uuid) -> [u8; 32] {
    let sig = hs256_sign(master, format!("jwt:{instance_id}:{company_id}").as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&sig);
    out
}

fn b64_encode(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Decode base64url, tolerating missing padding.
fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut padded = input.to_owned();
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    URL_SAFE
        .decode(padded.as_bytes())
        .map_err(|_| "invalid base64url".to_owned())
}

/// Sign already-built claims. Internal seam so tests can mint expired
/// or otherwise crafted tokens through the exact production path.
fn mint_claims(master: &[u8], claims: &RunClaims) -> String {
    let header = serde_json::json!({ "alg": "HS256", "typ": "JWT" });
    let header_b64 = b64_encode(header.to_string().as_bytes());
    let payload_b64 = b64_encode(
        serde_json::to_string(claims)
            .expect("RunClaims always serializes")
            .as_bytes(),
    );
    let signing_input = format!("{header_b64}.{payload_b64}");
    let company_id =
        Uuid::parse_str(&claims.company_id).expect("mint_claims requires a valid company_id UUID");
    let key = derive_key(master, &claims.instance_id, &company_id);
    let signature = hs256_sign(&key, signing_input.as_bytes());
    format!("{signing_input}.{}", b64_encode(&signature))
}

/// Mint a run token for one heartbeat run, expiring 48 hours from now.
pub fn mint_run_token(
    master: &[u8],
    instance_id: &str,
    agent_id: Uuid,
    company_id: Uuid,
    run_id: Uuid,
    responsible_user_id: &str,
) -> String {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let claims = RunClaims {
        sub: agent_id.to_string(),
        company_id: company_id.to_string(),
        run_id: run_id.to_string(),
        responsible_user_id: responsible_user_id.to_owned(),
        iss: ISSUER.to_owned(),
        aud: AUDIENCE.to_owned(),
        instance_id: instance_id.to_owned(),
        exp: now + TOKEN_TTL_SECS,
        iat: now,
    };
    mint_claims(master, &claims)
}

/// Verify a run token against `master` and the expected `instance_id`.
///
/// The payload is parsed before signature verification only to obtain
/// `company_id` for key derivation; no claim is trusted until the
/// constant-time signature check passes. `alg` must be exactly
/// `HS256` (`none` and every other algorithm are rejected), and after
/// the signature check `instance_id`, `iss` and `aud` must match
/// exactly and `exp` must be in the future.
pub fn verify_run_token(
    token: &str,
    master: &[u8],
    instance_id: &str,
) -> Result<RunClaims, String> {
    let mut parts = token.split('.');
    let (header_b64, payload_b64, signature_b64) =
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(h), Some(p), Some(s), None)
                if !h.is_empty() && !p.is_empty() && !s.is_empty() =>
            {
                (h, p, s)
            }
            _ => return Err("malformed token".to_owned()),
        };

    let header_bytes = b64_decode(header_b64)?;
    let header: serde_json::Value =
        serde_json::from_slice(&header_bytes).map_err(|_| "invalid header".to_owned())?;
    if header.get("alg").and_then(serde_json::Value::as_str) != Some("HS256") {
        return Err("unsupported alg".to_owned());
    }

    let payload_bytes = b64_decode(payload_b64)?;
    let claims: RunClaims =
        serde_json::from_slice(&payload_bytes).map_err(|_| "invalid payload".to_owned())?;
    let company_id =
        Uuid::parse_str(&claims.company_id).map_err(|_| "invalid company_id claim".to_owned())?;

    // Derive with the *expected* instance id (trusted, server-side)
    // and the payload's company id (untrusted until the signature
    // check below passes). A token minted for another instance was
    // signed under a different key and fails here.
    let key = derive_key(master, instance_id, &company_id);
    let expected_sig = hs256_sign(&key, format!("{header_b64}.{payload_b64}").as_bytes());
    let provided_sig = b64_decode(signature_b64)?;
    if provided_sig.len() != expected_sig.len() || !bool::from(provided_sig.ct_eq(&expected_sig)) {
        return Err("invalid signature".to_owned());
    }

    // Signature is valid from here on; claims may be trusted.
    if claims.instance_id != instance_id {
        return Err("instance mismatch".to_owned());
    }
    if claims.iss != ISSUER {
        return Err("invalid issuer".to_owned());
    }
    if claims.aud != AUDIENCE {
        return Err("invalid audience".to_owned());
    }
    let now = OffsetDateTime::now_utc().unix_timestamp();
    if claims.exp <= now {
        return Err("token expired".to_owned());
    }
    Ok(claims)
}

/// The `company_id` claim, decoded WITHOUT any verification.
///
/// Routing hint only (for example, picking a connection before auth);
/// never make an authorization decision from this value.
pub fn peek_company_id(token: &str) -> Option<Uuid> {
    let payload_b64 = token.split('.').nth(1)?;
    let payload_bytes = b64_decode(payload_b64).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;
    value
        .get("company_id")?
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// The `run_id` claim, decoded WITHOUT any verification. Lookup hint
/// only (see [`peek_company_id`]): callers must re-bind the located
/// run row to the presented token hash and the actor identity before
/// trusting it.
pub fn peek_run_id(token: &str) -> Option<Uuid> {
    let payload_b64 = token.split('.').nth(1)?;
    let payload_bytes = b64_decode(payload_b64).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;
    value
        .get("run_id")?
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// Hex-encoded SHA-256 of the whole token string: the only form in
/// which a run token may be persisted.
pub fn token_hash(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &[u8] = b"test-master-key-0123456789abcdef";

    fn sample_claims(exp_offset: i64) -> (RunClaims, Uuid, Uuid, Uuid) {
        let agent_id = Uuid::new_v4();
        let company_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let claims = RunClaims {
            sub: agent_id.to_string(),
            company_id: company_id.to_string(),
            run_id: run_id.to_string(),
            responsible_user_id: "user-42".to_owned(),
            iss: ISSUER.to_owned(),
            aud: AUDIENCE.to_owned(),
            instance_id: "default".to_owned(),
            exp: now + exp_offset,
            iat: now,
        };
        (claims, agent_id, company_id, run_id)
    }

    #[test]
    fn rfc7515_appendix_a1_hs256_vector() {
        // RFC 7515 Appendix A.1: 64-octet HMAC key and signing input.
        let key = b64_decode(
            "AyM1SysPpbyDfgZld3umj1qzKObwVMkoqQ-EstJQLr_T-1qS0gZH75aKtMN3Yj0iPS4hcgUuTwjAzZr1Z9CAow",
        )
        .unwrap();
        assert_eq!(key.len(), 64);
        let signing_input = "eyJ0eXAiOiJKV1QiLA0KICJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";
        let signature = hs256_sign(&key, signing_input.as_bytes());
        assert_eq!(
            b64_encode(&signature),
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
        );
    }

    #[test]
    fn mint_then_verify_roundtrip() {
        let agent_id = Uuid::new_v4();
        let company_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let token = mint_run_token(MASTER, "default", agent_id, company_id, run_id, "user-42");
        assert_eq!(token.split('.').count(), 3);
        let claims = verify_run_token(&token, MASTER, "default").unwrap();
        assert_eq!(claims.sub, agent_id.to_string());
        assert_eq!(claims.company_id, company_id.to_string());
        assert_eq!(claims.run_id, run_id.to_string());
        assert_eq!(claims.responsible_user_id, "user-42");
        assert_eq!(claims.iss, ISSUER);
        assert_eq!(claims.aud, AUDIENCE);
        assert_eq!(claims.instance_id, "default");
        assert_eq!(claims.exp - claims.iat, TOKEN_TTL_SECS);
        assert_eq!(peek_company_id(&token), Some(company_id));
        assert_eq!(peek_run_id(&token), Some(run_id));
        let hash = token_hash(&token);
        assert_eq!(hash.len(), 64);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn tampered_payload_is_rejected() {
        let (mut claims, _agent, _company, _run) = sample_claims(TOKEN_TTL_SECS);
        let token = mint_claims(MASTER, &claims);
        claims.run_id = Uuid::new_v4().to_string();
        let forged_payload = b64_encode(serde_json::to_string(&claims).unwrap().as_bytes());
        let mut parts: Vec<&str> = token.split('.').collect();
        parts[1] = &forged_payload;
        let forged = parts.join(".");
        assert!(verify_run_token(&forged, MASTER, "default").is_err());
    }

    #[test]
    fn wrong_master_is_rejected() {
        let (_claims, agent_id, company_id, run_id) = sample_claims(TOKEN_TTL_SECS);
        let token = mint_run_token(MASTER, "default", agent_id, company_id, run_id, "user-42");
        assert!(verify_run_token(&token, b"another-master-key-0000000000", "default").is_err());
    }

    #[test]
    fn wrong_instance_is_rejected() {
        let (_claims, agent_id, company_id, run_id) = sample_claims(TOKEN_TTL_SECS);
        let token = mint_run_token(
            MASTER,
            "instance-a",
            agent_id,
            company_id,
            run_id,
            "user-42",
        );
        assert!(verify_run_token(&token, MASTER, "instance-b").is_err());
        assert!(verify_run_token(&token, MASTER, "instance-a").is_ok());
    }

    #[test]
    fn expired_token_is_rejected() {
        let (claims, _agent, _company, _run) = sample_claims(-60);
        let token = mint_claims(MASTER, &claims);
        assert_eq!(
            verify_run_token(&token, MASTER, "default"),
            Err("token expired".to_owned())
        );
    }

    #[test]
    fn none_alg_is_rejected() {
        let (claims, _agent, _company, _run) = sample_claims(TOKEN_TTL_SECS);
        let payload_b64 = b64_encode(serde_json::to_string(&claims).unwrap().as_bytes());
        let header_b64 = b64_encode(br#"{"alg":"none","typ":"JWT"}"#);
        let token = format!("{header_b64}.{payload_b64}.AAAA");
        assert!(verify_run_token(&token, MASTER, "default").is_err());
    }

    #[test]
    fn malformed_and_garbage_peek() {
        assert!(verify_run_token("not-a-token", MASTER, "default").is_err());
        assert!(verify_run_token("a.b", MASTER, "default").is_err());
        assert!(verify_run_token("a.b.c.d", MASTER, "default").is_err());
        assert_eq!(peek_company_id("garbage"), None);
        assert_eq!(peek_company_id("a.@@@.c"), None);
    }

    #[test]
    fn derive_key_is_company_and_instance_bound() {
        let company_a = Uuid::new_v4();
        let company_b = Uuid::new_v4();
        let key = derive_key(MASTER, "default", &company_a);
        assert_eq!(key, derive_key(MASTER, "default", &company_a));
        assert_ne!(key, derive_key(MASTER, "default", &company_b));
        assert_ne!(key, derive_key(MASTER, "other", &company_a));
        assert_ne!(key, derive_key(b"other-master", "default", &company_a));
    }
}
