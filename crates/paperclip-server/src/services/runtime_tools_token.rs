//! Hand-rolled HS256 runtime-tools capability tokens (W3-27;
//! TS `server/src/runtime-tools-token.ts` port). No iss/aud/jti
//! claims; signing uses a per-company derived key
//! `HMAC(master, "runtime-tools:{instance_id}:{company_id}")`.
//! Verify failures collapse to `None` indistinguishably, then
//! the route layer DB-revalidates the bound run per request.

use base64::Engine;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;

use super::run_token::hs256_sign;

pub const CONNECTION_INTENTS_SCOPE: &str = "connection_intents";
pub const GITHUB_CREDENTIALS_SCOPE: &str = "github_credentials";
const TOKEN_TTL_SECS: i64 = 3600;
const GITHUB_TOKEN_TTL_SECS: i64 = 30 * 24 * 3600;

/// Verified runtime-tools claims (TS RuntimeToolsClaims).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeToolsClaims {
    pub sub: String,
    pub company_id: String,
    pub run_id: String,
    pub responsible_user_id: String,
    pub scope: String,
    pub iat: i64,
    pub exp: i64,
    pub instance_id: String,
}

/// TS `secret()` chain: PAPERCLIP_AGENT_JWT_SECRET trimmed →
/// BETTER_AUTH_SECRET trimmed → configured signing secret
/// (Rust-native fallback, D3). Empty counts as unset.
pub fn resolve_master_secret(
    agent_jwt_secret: Option<String>,
    better_auth_secret: Option<String>,
    config_signing_secret: Option<&str>,
) -> Option<String> {
    let pick = |value: Option<String>| value.filter(|text| !text.trim().is_empty());
    pick(agent_jwt_secret)
        .or_else(|| pick(better_auth_secret))
        .or_else(|| {
            config_signing_secret
                .map(str::to_owned)
                .filter(|text| !text.trim().is_empty())
                .map(|text| text.trim().to_owned())
        })
}

fn b64_encode(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut padded = input.to_owned();
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    URL_SAFE
        .decode(padded.as_bytes())
        .map_err(|_| "invalid base64url".to_owned())
}

fn sign_input(
    master: &str,
    instance_id: &str,
    company_id: &str,
    signing_input: &str,
) -> Option<String> {
    let derived = hs256_sign(
        master.as_bytes(),
        format!("runtime-tools:{instance_id}:{company_id}").as_bytes(),
    );
    let signature = hs256_sign(&derived, signing_input.as_bytes());
    Some(b64_encode(&signature))
}

fn now_unix() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// Mint a runtime-tools token. Returns `(token, expires_at_unix)`
/// or `None` when no master secret is configured (TS returns null).
pub fn create_runtime_tools_token(
    master_secret: Option<&str>,
    instance_id: &str,
    agent_id: &str,
    company_id: &str,
    run_id: &str,
    responsible_user_id: &str,
    scope: Option<&str>,
) -> Option<(String, i64)> {
    let master = master_secret?;
    let scope = scope.unwrap_or(CONNECTION_INTENTS_SCOPE);
    let now = now_unix();
    let ttl = if scope == GITHUB_CREDENTIALS_SCOPE {
        GITHUB_TOKEN_TTL_SECS
    } else {
        TOKEN_TTL_SECS
    };
    let exp = now + ttl;
    let header = b64_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = b64_encode(
        json!({
            "sub": agent_id,
            "company_id": company_id,
            "run_id": run_id,
            "responsible_user_id": responsible_user_id,
            "scope": scope,
            "iat": now,
            "exp": exp,
            "instance_id": instance_id,
        })
        .to_string()
        .as_bytes(),
    );
    let signing_input = format!("{header}.{payload}");
    let signature = sign_input(master, instance_id, company_id, &signing_input)?;
    Some((format!("{signing_input}.{signature}"), exp))
}

/// Verify a runtime-tools token for one expected scope.
/// Every failure mode returns `None` (TS parity).
pub fn verify_runtime_tools_token(
    token: &str,
    master_secret: Option<&str>,
    instance_id: &str,
    expected_scope: &str,
) -> Option<RuntimeToolsClaims> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let header: Value = serde_json::from_slice(&b64_decode(parts[0]).ok()?).ok()?;
    if header.get("alg").and_then(Value::as_str) != Some("HS256") {
        return None;
    }
    let payload: Value = serde_json::from_slice(&b64_decode(parts[1]).ok()?).ok()?;
    let company_id = payload.get("company_id").and_then(Value::as_str)?;
    if company_id.is_empty() {
        return None;
    }
    let token_instance = payload.get("instance_id").and_then(Value::as_str)?;
    if token_instance != instance_id {
        return None;
    }
    let master = master_secret?;
    let expected_sig = sign_input(
        master,
        instance_id,
        company_id,
        &format!("{}.{}", parts[0], parts[1]),
    )?;
    let provided = b64_decode(parts[2]).ok()?;
    let expected = b64_decode(&expected_sig).ok()?;
    if provided.len() != expected.len() || provided.ct_eq(&expected).unwrap_u8() != 1 {
        return None;
    }
    let text_claim = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_owned);
    let sub = text_claim("sub")?;
    let run_id = text_claim("run_id")?;
    let responsible_user_id = text_claim("responsible_user_id")?;
    let scope = text_claim("scope")?;
    if scope != expected_scope {
        return None;
    }
    let number_claim = |key: &str| -> Option<f64> {
        let value = payload.get(key)?.as_f64()?;
        value.is_finite().then_some(value)
    };
    let iat = number_claim("iat")?;
    let exp = number_claim("exp")?;
    if exp <= now_unix() as f64 {
        return None;
    }
    Some(RuntimeToolsClaims {
        sub,
        company_id: company_id.to_owned(),
        run_id,
        responsible_user_id,
        scope,
        iat: iat as i64,
        exp: exp as i64,
        instance_id: token_instance.to_owned(),
    })
}

#[cfg(test)]
mod runtime_tools_token_tests {
    use super::*;

    const SECRET: &str = "test-master-secret";
    const INSTANCE: &str = "default";

    fn mint(scope: Option<&str>) -> (String, i64) {
        create_runtime_tools_token(
            Some(SECRET),
            INSTANCE,
            "agent-1",
            "company-1",
            "run-1",
            "user-1",
            scope,
        )
        .expect("mint")
    }

    #[test]
    fn mint_verify_roundtrip_binds_all_claims() {
        let (token, exp) = mint(None);
        assert!(exp > now_unix());
        let claims =
            verify_runtime_tools_token(&token, Some(SECRET), INSTANCE, CONNECTION_INTENTS_SCOPE)
                .expect("verify");
        assert_eq!(claims.sub, "agent-1");
        assert_eq!(claims.company_id, "company-1");
        assert_eq!(claims.run_id, "run-1");
        assert_eq!(claims.responsible_user_id, "user-1");
        assert_eq!(claims.scope, CONNECTION_INTENTS_SCOPE);
        assert_eq!(claims.instance_id, INSTANCE);
        assert_eq!(claims.exp, exp);
        // Wrong scope / wrong secret / wrong instance all reject.
        assert!(
            verify_runtime_tools_token(&token, Some(SECRET), INSTANCE, GITHUB_CREDENTIALS_SCOPE)
                .is_none()
        );
        assert!(
            verify_runtime_tools_token(&token, Some("other"), INSTANCE, CONNECTION_INTENTS_SCOPE)
                .is_none()
        );
        assert!(
            verify_runtime_tools_token(
                &token,
                Some(SECRET),
                "other-instance",
                CONNECTION_INTENTS_SCOPE
            )
            .is_none()
        );
        assert!(
            verify_runtime_tools_token(&token, None, INSTANCE, CONNECTION_INTENTS_SCOPE).is_none()
        );
        // Github scope mints with the long TTL and verifies there.
        let (gh_token, gh_exp) = mint(Some(GITHUB_CREDENTIALS_SCOPE));
        assert!(gh_exp - exp > 3600);
        assert!(
            verify_runtime_tools_token(&gh_token, Some(SECRET), INSTANCE, GITHUB_CREDENTIALS_SCOPE)
                .is_some()
        );
    }

    #[test]
    fn tamper_and_shape_failures_reject() {
        let (token, _) = mint(None);
        let mut parts: Vec<String> = token.split('.').map(str::to_owned).collect();
        // Flip a payload character: signature no longer matches.
        let mut payload = parts[1].clone();
        let first = payload.remove(0);
        payload.insert(0, if first == 'A' { 'B' } else { 'A' });
        parts[1] = payload;
        let tampered = parts.join(".");
        assert!(
            verify_runtime_tools_token(&tampered, Some(SECRET), INSTANCE, CONNECTION_INTENTS_SCOPE)
                .is_none()
        );
        // Two-part and empty tokens reject.
        assert!(
            verify_runtime_tools_token(
                "only.two",
                Some(SECRET),
                INSTANCE,
                CONNECTION_INTENTS_SCOPE
            )
            .is_none()
        );
        assert!(
            verify_runtime_tools_token("", Some(SECRET), INSTANCE, CONNECTION_INTENTS_SCOPE)
                .is_none()
        );
        // No secret configured: mint and verify both fail closed.
        assert!(create_runtime_tools_token(None, INSTANCE, "a", "c", "r", "u", None).is_none());
    }
}
