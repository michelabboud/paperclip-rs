//! W3-11 — Machine sign-in (client_credentials), AWS OIDC setup, Railway SSH.
//!
//! Plan: `docs/plans/parity/w3-11-machine-signin.md`. TS parity:
//! `POST /companies/:companyId/tools/machine-sign-in` (create, 201),
//! `GET /tool-connections/:id/machine-sign-in` (status), `POST .../test`,
//! `POST .../rotate`, `POST .../rotate/complete`,
//! `GET /tool-connections/:id/aws-setup`, `POST .../railway/ssh`.
//!
//! OD-1: no dedicated table (TS folds state into `tool_connections.config`
//! jsonb + credential refs + grant refs). OD-2: AWS setup template only;
//! the STS minter is follow-up W3-11b. OD-8crypto: no signing crates exist
//! in the workspace, so keygen/signing shell out to the `openssl` CLI and
//! Railway ed25519 to `/usr/bin/ssh-keygen`; randomness reads `/dev/urandom`.
//! OD-3 narrowed test: pinned check → trial token → live tools/list probe →
//! vault+config save → org grant → activate → catalog insert (skills/plugin
//! load skipped, D3). All secret material stays vault-side; responses and
//! config carry public keys only.

use std::io::Read;
use std::path::PathBuf;
use std::process::Command;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use paperclip_db::{ConnectionGrantRow, NewSecret, ToolConnectionPatch, ToolConnectionRow};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_connections::is_all_from;
use crate::routes_tool_gallery::{
    Membership, ORG_GRANT_REASON, ProbeOutcome, application_projection, board_membership,
    connection_projection, insert_catalog_entries, is_manager_quiet, mcp_probe_tools,
    parse_company, require_active_non_viewer,
};
use crate::services::secrets::global_provider;
use crate::ssrf;

const PRIVATE_KEY_PATH: &str = "oauth.client_private_key";
const PRIVATE_KEY_NEXT_PATH: &str = "oauth.client_private_key_next";
const CLIENT_SECRET_PATH: &str = "oauth.client_secret";
const ACCESS_TOKEN_PATH: &str = "oauth.access_token";
const RAILWAY_SSH_PATH: &str = "railway.ssh_private_key";
const PERSONAL_REFUSAL: &str =
    "Machine sign-in is only for connections your organization shares with every agent.";
const CONFIGURE_DENIAL: &str = "Only the connection creator or a connection manager can configure, reconnect, or delete this connection";

// ---------------------------------------------------------------------------
// S0 crypto helpers (openssl CLI subprocess; DER parsed in-house)
// ---------------------------------------------------------------------------

/// CSPRNG bytes from `/dev/urandom` (std-only).
pub(crate) fn urandom_bytes(n: usize) -> Result<Vec<u8>, ApiError> {
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|_| ApiError::internal("entropy unavailable"))?;
    Ok(buf)
}

fn b64url(bytes: &[u8]) -> String {
    BASE64
        .encode(bytes)
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string()
}

struct TempKeyDir(PathBuf);

impl TempKeyDir {
    fn new(tag: &str) -> Result<Self, ApiError> {
        let base = std::env::temp_dir().join(format!(
            "paperclip-{tag}-{}-{}",
            std::process::id(),
            b64url(&urandom_bytes(6).unwrap_or_default())
        ));
        std::fs::create_dir_all(&base).map_err(|_| ApiError::internal("temp dir unavailable"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self(base))
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempKeyDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_openssl(args: &[&str]) -> Result<Vec<u8>, ApiError> {
    let out = Command::new("openssl")
        .args(args)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .map_err(|_| {
            ApiError::validation(
                "Machine sign-in key generation requires OpenSSL on the Paperclip runtime.",
            )
        })?;
    if !out.status.success() {
        return Err(ApiError::validation(
            "Machine sign-in key operation failed.",
        ));
    }
    Ok(out.stdout)
}

#[derive(Debug, Clone)]
struct GeneratedKey {
    algorithm: String,
    private_pem: String,
    public_pem: String,
    key_id: String,
    jwk: Value,
}

/// RFC7638 thumbprint over the canonical JWK members.
fn jwk_thumbprint(canonical: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    b64url(&hasher.finalize())
}

/// Minimal DER walker: returns (tag, content_range) for the element at pos.
fn der_read(buf: &[u8], mut pos: usize) -> Result<(u8, usize, usize), ()> {
    if pos >= buf.len() {
        return Err(());
    }
    let tag = buf[pos];
    pos += 1;
    if pos >= buf.len() {
        return Err(());
    }
    let first = buf[pos];
    pos += 1;
    let len = if first & 0x80 == 0 {
        first as usize
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 || pos + n > buf.len() {
            return Err(());
        }
        let mut v = 0usize;
        for b in &buf[pos..pos + n] {
            v = (v << 8) | *b as usize;
        }
        pos += n;
        v
    };
    if pos + len > buf.len() {
        return Err(());
    }
    Ok((tag, pos, pos + len))
}

fn der_children(buf: &[u8], start: usize, end: usize) -> Result<Vec<(u8, usize, usize)>, ()> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos < end {
        let (tag, cs, ce) = der_read(buf, pos)?;
        out.push((tag, cs, ce));
        pos = ce;
    }
    if pos != end {
        return Err(());
    }
    Ok(out)
}

/// Parse an SPKI PEM into its JWK public members + RFC7638 thumbprint.
/// RSA: SEQUENCE{algId, BITSTRING{SEQUENCE{n,e}}} — EC: BITSTRING point 0x04||x||y.
fn spki_jwk(public_pem: &str, algorithm: &str) -> Result<(Value, String), ApiError> {
    let b64: String = public_pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .concat();
    let der = BASE64
        .decode(b64.trim())
        .map_err(|_| ApiError::internal("bad key material"))?;
    let parse = |der: &[u8]| -> Result<(Value, String), ()> {
        let (tag, cs, ce) = der_read(der, 0)?;
        if tag != 0x30 {
            return Err(());
        }
        let parts = der_children(der, cs, ce)?;
        if parts.len() != 2 || parts[1].0 != 0x03 {
            return Err(());
        }
        // Skip the BITSTRING unused-bits byte.
        let (bs, be) = (parts[1].1 + 1, parts[1].2);
        if algorithm == "RS256" {
            let (t2, c2, e2) = der_read(der, bs)?;
            if t2 != 0x30 {
                return Err(());
            }
            let ints = der_children(der, c2, e2)?;
            if ints.len() != 2 {
                return Err(());
            }
            let trim = |s: usize, e: usize| {
                let mut b = &der[s..e];
                while b.len() > 1 && b[0] == 0 {
                    b = &b[1..];
                }
                b
            };
            let n = b64url(trim(ints[0].1, ints[0].2));
            let e = b64url(trim(ints[1].1, ints[1].2));
            let canonical = format!("{{\"e\":\"{e}\",\"kty\":\"RSA\",\"n\":\"{n}\"}}");
            let kid = jwk_thumbprint(&canonical);
            Ok((json!({"e": e, "kty": "RSA", "n": n}), kid))
        } else {
            let point = &der[bs..be];
            if point.len() != 65 || point[0] != 0x04 {
                return Err(());
            }
            let x = b64url(&point[1..33]);
            let y = b64url(&point[33..65]);
            let canonical =
                format!("{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{x}\",\"y\":\"{y}\"}}");
            let kid = jwk_thumbprint(&canonical);
            Ok((json!({"crv": "P-256", "kty": "EC", "x": x, "y": y}), kid))
        }
    };
    parse(&der).map_err(|_| ApiError::internal("bad public key"))
}

/// Generate a client key pair via openssl (RSA-2048 or EC P-256).
fn generate_client_key(algorithm: &str) -> Result<GeneratedKey, ApiError> {
    let dir = TempKeyDir::new("msi-key")?;
    let key_path = dir.path("key.pem");
    let key_s = key_path.to_string_lossy().into_owned();
    if algorithm == "RS256" {
        run_openssl(&[
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
            "-out",
            &key_s,
        ])?;
    } else {
        run_openssl(&[
            "genpkey",
            "-algorithm",
            "EC",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-out",
            &key_s,
        ])?;
    }
    let private_pem = std::fs::read_to_string(&key_path)
        .map_err(|_| ApiError::validation("Machine sign-in key generation failed."))?;
    let public_pem = String::from_utf8(run_openssl(&["pkey", "-in", &key_s, "-pubout"])?)
        .map_err(|_| ApiError::internal("bad key output"))?;
    let (jwk, key_id) = spki_jwk(&public_pem, algorithm)?;
    Ok(GeneratedKey {
        algorithm: algorithm.to_string(),
        private_pem,
        public_pem: public_pem.trim().to_string(),
        key_id,
        jwk,
    })
}

/// Derive the public half + JWK from a stored private PEM; returns (key_id, public_pem, jwk).
fn public_for_private(
    private_pem: &str,
    algorithm: &str,
) -> Result<(String, String, Value), ApiError> {
    let dir = TempKeyDir::new("msi-pub")?;
    let key_path = dir.path("key.pem");
    std::fs::write(&key_path, private_pem).map_err(|_| ApiError::internal("temp write failed"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
    }
    let key_s = key_path.to_string_lossy().into_owned();
    let public_pem = String::from_utf8(run_openssl(&["pkey", "-in", &key_s, "-pubout"])?)
        .map_err(|_| ApiError::internal("bad key output"))?;
    let (jwk, key_id) = spki_jwk(&public_pem, algorithm)?;
    Ok((key_id, public_pem.trim().to_string(), jwk))
}

/// ES256 DER signature → raw r||s (64 bytes), left-padded.
fn es256_der_to_raw(der: &[u8]) -> Result<Vec<u8>, ApiError> {
    let (tag, cs, ce) = der_read(der, 0).map_err(|_| ApiError::internal("bad signature"))?;
    if tag != 0x30 {
        return Err(ApiError::internal("bad signature"));
    }
    let ints = der_children(der, cs, ce).map_err(|_| ApiError::internal("bad signature"))?;
    if ints.len() != 2 {
        return Err(ApiError::internal("bad signature"));
    }
    let mut out = Vec::with_capacity(64);
    for (_, s, e) in &ints {
        let mut b = &der[*s..*e];
        while b.len() > 1 && b[0] == 0 {
            b = &b[1..];
        }
        if b.len() > 32 {
            return Err(ApiError::internal("bad signature"));
        }
        out.extend(std::iter::repeat_n(0u8, 32 - b.len()));
        out.extend_from_slice(b);
    }
    Ok(out)
}

/// Sign a JWT signing input with the stored private PEM via openssl dgst.
fn sign_with_private_key(
    private_pem: &str,
    algorithm: &str,
    signing_input: &str,
) -> Result<String, ApiError> {
    let dir = TempKeyDir::new("msi-sign")?;
    let key_path = dir.path("key.pem");
    let msg_path = dir.path("msg.txt");
    std::fs::write(&key_path, private_pem).map_err(|_| ApiError::internal("temp write failed"))?;
    std::fs::write(&msg_path, signing_input)
        .map_err(|_| ApiError::internal("temp write failed"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
    }
    let key_s = key_path.to_string_lossy().into_owned();
    let msg_s = msg_path.to_string_lossy().into_owned();
    let sig = run_openssl(&["dgst", "-sha256", "-sign", &key_s, &msg_s])?;
    let raw = if algorithm == "ES256" {
        es256_der_to_raw(&sig)?
    } else {
        sig
    };
    Ok(b64url(&raw))
}

/// RFC7523 client assertion: iss=sub=clientId, aud=tokenUrl, 60s life.
fn build_client_assertion(
    private_pem: &str,
    algorithm: &str,
    key_id: &str,
    client_id: &str,
    token_url: &str,
    now_unix: i64,
) -> Result<String, ApiError> {
    let header = json!({"alg": algorithm, "typ": "JWT", "kid": key_id});
    let claims = json!({
        "iss": client_id,
        "sub": client_id,
        "aud": token_url,
        "iat": now_unix,
        "exp": now_unix + 60,
        "jti": Uuid::now_v7().to_string(),
    });
    let input = format!(
        "{}.{}",
        b64url(
            serde_json::to_string(&header)
                .unwrap_or_default()
                .as_bytes()
        ),
        b64url(
            serde_json::to_string(&claims)
                .unwrap_or_default()
                .as_bytes()
        )
    );
    let sig = sign_with_private_key(private_pem, algorithm, &input)?;
    Ok(format!("{input}.{sig}"))
}

// ---------------------------------------------------------------------------
// Settings parse + status projection (TS clientCredentialsSettings)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct MachineSettings {
    method: String,      // paperclip_key | client_secret
    auth_method: String, // private_key_jwt | client_secret_basic | client_secret_post
    client_id: Option<String>,
    token_url: String,
    issuer: Option<String>,
    scopes: Vec<String>,
    resource: Option<String>,
    key: Option<Value>,
    pending_key: Option<Value>,
}

fn json_object(text: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn parse_settings(config: &Value) -> Option<MachineSettings> {
    let oauth = config.get("oauth")?;
    if oauth.get("grantType").and_then(Value::as_str) != Some("client_credentials") {
        return None;
    }
    let client_auth = oauth.get("clientAuth")?;
    let auth_method = client_auth.get("method").and_then(Value::as_str)?;
    if !matches!(
        auth_method,
        "private_key_jwt" | "client_secret_basic" | "client_secret_post"
    ) {
        return None;
    }
    let token_url = oauth.get("tokenUrl").and_then(Value::as_str)?.to_owned();
    let scopes = oauth
        .get("scopes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(MachineSettings {
        method: if auth_method == "private_key_jwt" {
            "paperclip_key".into()
        } else {
            "client_secret".into()
        },
        auth_method: auth_method.to_string(),
        client_id: oauth
            .get("clientId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        token_url,
        issuer: oauth
            .get("issuer")
            .and_then(Value::as_str)
            .map(str::to_owned),
        scopes,
        resource: oauth
            .get("resource")
            .and_then(Value::as_str)
            .map(str::to_owned),
        key: client_auth.get("key").cloned(),
        pending_key: client_auth.get("pendingKey").cloned(),
    })
}

fn public_key_view(key: &Option<Value>) -> Value {
    match key {
        Some(k) => json!({
            "keyId": k.get("keyId"),
            "algorithm": k.get("algorithm"),
            "pem": k.get("publicKeyPem"),
            "jwk": k.get("publicJwk"),
            "createdAt": k.get("createdAt"),
        }),
        None => Value::Null,
    }
}

fn refs_of(row: &ToolConnectionRow) -> Vec<Value> {
    serde_json::from_str::<Value>(&row.credential_secret_refs)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn ref_secret_id<'a>(refs: &'a [Value], config_path: &str) -> Option<&'a str> {
    refs.iter()
        .find(|r| r.get("configPath").and_then(Value::as_str) == Some(config_path))
        .and_then(|r| r.get("secretId").and_then(Value::as_str))
}

fn status_view(row: &ToolConnectionRow, settings: &MachineSettings) -> Value {
    let config = json_object(&row.config);
    let oauth = config.get("oauth").cloned().unwrap_or(Value::Null);
    let refs = refs_of(row);
    json!({
        "connectionId": row.id.to_string(),
        "method": settings.method,
        "clientId": settings.client_id,
        "issuer": settings.issuer,
        "tokenUrl": settings.token_url,
        "scopes": settings.scopes,
        "publicKey": public_key_view(&settings.key),
        "pendingPublicKey": public_key_view(&settings.pending_key),
        "hasClientSecret": ref_secret_id(&refs, CLIENT_SECRET_PATH).is_some(),
        "lastTokenAt": oauth.get("refreshedAt").cloned().filter(|v| !v.is_null())
            .or_else(|| oauth.get("connectedAt").cloned()).unwrap_or(Value::Null),
    })
}

/// TS machineSignInConnection preconditions (422s verbatim messages).
fn machine_settings_or_err(row: &ToolConnectionRow) -> Result<MachineSettings, ApiError> {
    if matches!(row.status.as_str(), "removed" | "cancelled") {
        return Err(ApiError::validation(
            "This connection was removed and can no longer be used.",
        ));
    }
    if row.credential_policy != "shared" {
        return Err(ApiError::validation(PERSONAL_REFUSAL));
    }
    parse_settings(&Value::Object(json_object(&row.config)))
        .ok_or_else(|| ApiError::validation("This connection doesn't use machine sign-in"))
}

// ---------------------------------------------------------------------------
// Vault helpers (house create_secret_wide / rotate_secret equivalence, OD-6)
// ---------------------------------------------------------------------------

fn secret_name(connection_id: Uuid, config_path: &str) -> String {
    format!("{connection_id}:{config_path}")
}

pub(crate) async fn vault_write(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
    config_path: &str,
    plaintext: &str,
    user_id: &str,
) -> Result<Uuid, ApiError> {
    let provider = global_provider(&state.config).map_err(|e| ApiError::internal(e.to_string()))?;
    let ciphertext = provider
        .encrypt(&company_id.to_string(), plaintext)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let name = secret_name(connection_id, config_path);
    let value_sha = sha256_hex(plaintext);
    let fp_sha = sha256_hex(&ciphertext);
    match state
        .store
        .get_secret_by_name(company_id, &name, "company")
        .await
        .map_err(ApiError::from)?
    {
        Some(existing) => {
            state
                .store
                .rotate_secret(
                    existing.id,
                    &ciphertext,
                    &value_sha,
                    &fp_sha,
                    Some(user_id),
                    None,
                )
                .await
                .map_err(ApiError::from)?;
            Ok(existing.id)
        }
        None => {
            let row = state
                .store
                .create_secret_wide(NewSecret {
                    company_id,
                    name,
                    key: None,
                    scope: "company".to_string(),
                    ciphertext,
                    created_by_user_id: Some(user_id.to_string()),
                    provider: None,
                    description: None,
                    external_ref: None,
                    provider_config_id: None,
                    owner_user_id: None,
                    user_secret_definition_id: None,
                    owner_agent_id: None,
                    owner_plugin_id: None,
                    owner_project_id: None,
                    value_sha256: value_sha,
                    fingerprint_sha256: fp_sha,
                })
                .await
                .map_err(ApiError::from)?;
            Ok(row.id)
        }
    }
}

async fn vault_read(
    state: &AppState,
    company_id: Uuid,
    secret_id: Uuid,
) -> Result<Option<String>, ApiError> {
    let Some(row) = state
        .store
        .get_secret(secret_id)
        .await
        .map_err(ApiError::from)?
    else {
        return Ok(None);
    };
    if row.company_id != company_id || row.deleted_at.is_some() {
        return Ok(None);
    }
    let provider = global_provider(&state.config).map_err(|e| ApiError::internal(e.to_string()))?;
    let plain = provider
        .decrypt(&company_id.to_string(), &row.ciphertext)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Some(plain))
}

async fn vault_read_by_path(
    state: &AppState,
    company_id: Uuid,
    row: &ToolConnectionRow,
    config_path: &str,
) -> Result<Option<String>, ApiError> {
    let Some(sid) = ref_secret_id(&refs_of(row), config_path).and_then(|s| Uuid::parse_str(s).ok())
    else {
        return Ok(None);
    };
    vault_read(state, company_id, sid).await
}

pub(crate) fn make_ref(
    secret_id: Uuid,
    config_path: &str,
    required: bool,
    label: Option<&str>,
) -> Value {
    let mut r = json!({
        "secretId": secret_id.to_string(),
        "versionSelector": "latest",
        "configPath": config_path,
        "required": required,
    });
    if let Some(label) = label {
        r["label"] = json!(label);
    }
    r
}

pub(crate) fn upsert_ref(refs: &mut Vec<Value>, new_ref: Value) {
    let path = new_ref
        .get("configPath")
        .and_then(Value::as_str)
        .map(str::to_owned);
    refs.retain(|r| r.get("configPath").and_then(Value::as_str) != path.as_deref());
    refs.push(new_ref);
}

pub(crate) fn drop_refs(refs: &mut Vec<Value>, paths: &[&str]) {
    refs.retain(|r| {
        !paths.contains(
            &r.get("configPath")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    });
}

// ---------------------------------------------------------------------------
// saveConnection equivalent: signInState optimistic check + revision bump
// ---------------------------------------------------------------------------

fn sign_in_state(config: &Value, refs: &[Value]) -> String {
    let oauth = config.get("oauth").cloned().unwrap_or(Value::Null);
    let state = json!({
        "clientAuth": oauth.get("clientAuth"),
        "clientId": oauth.get("clientId"),
        "credentialRevision": oauth.get("credentialRevision"),
        "refs": refs,
    });
    state.to_string()
}

struct SaveOutcome {
    row: ToolConnectionRow,
}

/// Apply config+refs with the signInState check; bumps credentialRevision.
async fn save_machine_connection(
    state: &AppState,
    company_id: Uuid,
    row: &ToolConnectionRow,
    mutate: impl FnOnce(&mut Map<String, Value>, &mut Vec<Value>),
) -> Result<SaveOutcome, ApiError> {
    let mut config = json_object(&row.config);
    let mut refs = refs_of(row);
    let before = sign_in_state(&Value::Object(config.clone()), &refs);
    mutate(&mut config, &mut refs);
    // Recompute expected-before from the fresh row to catch races (D1 approx).
    let fresh = load_connection_in_company(state, company_id, row.id).await?;
    let fresh_config: Value = json_object(&fresh.config).into();
    let fresh_refs = refs_of(&fresh);
    if sign_in_state(&fresh_config, &fresh_refs) != before {
        return Err(ApiError::conflict(
            "This connection's machine sign-in changed or was removed. Refresh and try again.",
        ));
    }
    // Bump credentialRevision inside oauth.
    {
        let oauth = config
            .entry("oauth".to_string())
            .or_insert_with(|| json!({}));
        if let Some(obj) = oauth.as_object_mut() {
            let rev = obj
                .get("credentialRevision")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            obj.insert("credentialRevision".into(), json!(rev + 1));
        }
    }
    let config_json = Value::Object(config.clone()).to_string();
    let refs_json = Value::Array(refs).to_string();
    let patched = state
        .store
        .update_tool_connection(
            company_id,
            row.id,
            &ToolConnectionPatch {
                auth_kind: None,
                name: None,
                status: None,
                enabled: None,
                agent_instructions: None,
                config: Some(config_json.clone()),
                transport_config: Some(config_json),
                credential_refs: None,
                credential_secret_refs: Some(refs_json),
                credential_policy: None,
            },
        )
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    Ok(SaveOutcome { row: patched })
}

// ---------------------------------------------------------------------------
// Guards + loading (OD-4 house bundles)
// ---------------------------------------------------------------------------

async fn load_connection_in_company(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
) -> Result<ToolConnectionRow, ApiError> {
    state
        .store
        .get_tool_connection_in_company(company_id, connection_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))
}

async fn board_actor_for(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<Membership, ApiError> {
    let membership = board_membership(state, actor, company_id).await?;
    require_active_non_viewer(&membership, actor)?;
    Ok(membership)
}

pub(crate) async fn assert_configure_access(
    state: &AppState,
    actor: &Actor,
    membership: &Membership,
    row: &ToolConnectionRow,
) -> Result<(), ApiError> {
    let creator = row.created_by_user_id.as_deref() == Some(membership.user_id.as_str());
    if creator || is_manager_quiet(state, actor, row.company_id, membership).await? {
        return Ok(());
    }
    Err(ApiError::forbidden(CONFIGURE_DENIAL))
}

fn activity_details(settings: &MachineSettings) -> Value {
    json!({
        "method": settings.method,
        "issuer": settings.issuer,
        "keyId": settings.key.as_ref().and_then(|k| k.get("keyId")).cloned().unwrap_or(Value::Null),
        "pendingKeyId": settings.pending_key.as_ref().and_then(|k| k.get("keyId")).cloned().unwrap_or(Value::Null),
        "scopeCount": settings.scopes.len(),
    })
}

async fn log_machine_activity(
    state: &AppState,
    company_id: Uuid,
    user_id: &str,
    action: &str,
    connection_id: Uuid,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            company_id,
            "user",
            user_id,
            action,
            "connection",
            &connection_id.to_string(),
            None,
            None,
            &details,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Discovery (TS signInServiceMetadata / discoverSignInService, simplified pin)
// ---------------------------------------------------------------------------

struct DiscoveredService {
    token_url: String,
    issuer: Option<String>,
    auth_methods: Vec<String>,
    signing_algs: Vec<String>,
}

fn origin_of(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    let mut origin = format!("{}://{}", url.scheme(), url.host_str()?);
    if let Some(port) = url.port() {
        origin.push_str(&format!(":{port}"));
    }
    Some(origin)
}

fn same_issuer(a: &str, b: &str) -> bool {
    // TS sameOAuthIssuer: scheme/host/port/path equality (trailing slash tolerant).
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

fn well_known_urls(issuer_base: &str) -> Vec<String> {
    let Ok(url) = reqwest::Url::parse(issuer_base) else {
        return Vec::new();
    };
    let origin = origin_of(issuer_base).unwrap_or_default();
    let path = url.path().trim_end_matches('/');
    let mut urls = Vec::new();
    for suffix in ["oauth-authorization-server", "openid-configuration"] {
        urls.push(format!("{origin}/.well-known/{suffix}{path}"));
        if !path.is_empty() {
            urls.push(format!("{origin}{path}/.well-known/{suffix}"));
        }
    }
    urls
}

fn typed_headers(
    pairs: &[(String, String)],
) -> Result<Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>, ApiError> {
    let mut out = Vec::new();
    for (n, v) in pairs {
        out.push((
            reqwest::header::HeaderName::from_bytes(n.as_bytes())
                .map_err(|_| ApiError::internal("bad header"))?,
            reqwest::header::HeaderValue::from_str(v)
                .map_err(|_| ApiError::internal("bad header"))?,
        ));
    }
    Ok(out)
}

async fn fetch_json_pinned(
    raw_url: &str,
    allow_private: bool,
    cap: usize,
) -> Result<Value, ApiError> {
    let endpoint = ssrf::guard_remote_endpoint(raw_url, allow_private).await?;
    let client = ssrf::pinned_client(&endpoint)?;
    let url = endpoint.url.clone();
    let (_, _, body) =
        ssrf::guarded_request(&client, reqwest::Method::GET, &url, &[], None, cap).await?;
    serde_json::from_slice::<Value>(&body)
        .map_err(|_| ApiError::validation("Discovery returned invalid JSON"))
}

fn metadata_service(meta: &Value, expected_issuer: Option<&str>) -> Option<DiscoveredService> {
    let token_url = meta
        .get("token_endpoint")
        .and_then(Value::as_str)?
        .to_string();
    let issuer = meta
        .get("issuer")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(expected) = expected_issuer {
        let iss = issuer.as_deref()?;
        if !same_issuer(iss, expected) {
            return None;
        }
    }
    // grant_types_supported gate (TS signInServiceMetadata).
    if let Some(grants) = meta.get("grant_types_supported").and_then(Value::as_array)
        && !grants.is_empty()
        && !grants
            .iter()
            .any(|g| g.as_str() == Some("client_credentials"))
    {
        return None;
    }
    Some(DiscoveredService {
        token_url,
        issuer,
        auth_methods: meta
            .get("token_endpoint_auth_methods_supported")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        signing_algs: meta
            .get("token_endpoint_auth_signing_alg_values_supported")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    })
}

async fn metadata_for_issuer(issuer_base: &str, allow_private: bool) -> Option<DiscoveredService> {
    for url in well_known_urls(issuer_base) {
        if let Ok(meta) = fetch_json_pinned(&url, allow_private, 256 * 1024).await
            && let Some(svc) = metadata_service(&meta, Some(issuer_base))
        {
            return Some(svc);
        }
    }
    None
}

/// POST server/discover challenge → advertised authorization_servers (D3 simplified:
/// PRM fetch only, no MCP body parse beyond the challenge status).
async fn advertised_issuers(server_url: &str, allow_private: bool) -> Vec<String> {
    let Some(origin) = origin_of(server_url) else {
        return Vec::new();
    };
    let prm_urls = {
        let Ok(u) = reqwest::Url::parse(server_url) else {
            return Vec::new();
        };
        let path = u.path().trim_end_matches('/');
        vec![
            format!("{origin}/.well-known/oauth-protected-resource{path}"),
            format!("{origin}{path}/.well-known/oauth-protected-resource"),
        ]
    };
    for url in prm_urls {
        if let Ok(meta) = fetch_json_pinned(&url, allow_private, 256 * 1024).await
            && let Some(list) = meta.get("authorization_servers").and_then(Value::as_array)
        {
            return list
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
    }
    Vec::new()
}

async fn discover_sign_in_service(
    server_url: &str,
    explicit_as: Option<&str>,
    allow_private: bool,
) -> Result<DiscoveredService, ApiError> {
    // 1) Explicit authorizationServer: metadata if resolvable, else verbatim tokenUrl.
    if let Some(explicit) = explicit_as {
        if let Some(svc) = metadata_for_issuer(explicit, allow_private).await {
            return Ok(svc);
        }
        return Ok(DiscoveredService {
            token_url: explicit.to_string(),
            issuer: None,
            auth_methods: Vec::new(),
            signing_algs: Vec::new(),
        });
    }
    // 2) Advertised via protected-resource metadata.
    for issuer in advertised_issuers(server_url, allow_private).await {
        if let Some(svc) = metadata_for_issuer(&issuer, allow_private).await {
            return Ok(svc);
        }
    }
    // 3) Self origin metadata.
    if let Some(origin) = origin_of(server_url)
        && let Some(svc) = metadata_for_issuer(&origin, allow_private).await
    {
        return Ok(svc);
    }
    Err(ApiError::validation(
        "No OAuth authorization server metadata was found for this server address.",
    ))
}

/// Simplified pin (D3): when the server advertises issuers and the pinned
/// issuer is set but absent from the list → issuer_changed; never proceed.
async fn assert_pinned(
    server_url: &str,
    pinned_issuer: Option<&str>,
    allow_private: bool,
) -> Result<(), ApiError> {
    let Some(pinned) = pinned_issuer else {
        return Ok(());
    };
    let advertised = advertised_issuers(server_url, allow_private).await;
    if !advertised.is_empty() && !advertised.iter().any(|i| same_issuer(i, pinned)) {
        return Err(ApiError::validation(
            "The server now points to a different authorization server. Machine sign-in was not attempted.",
        ));
    }
    Ok(())
}

fn choose_algorithm(signing_algs: &[String]) -> String {
    if signing_algs.is_empty() || signing_algs.iter().any(|a| a == "RS256") {
        "RS256".to_string()
    } else {
        "ES256".to_string()
    }
}

// ---------------------------------------------------------------------------
// Token request (client_credentials; 3 auth methods; SSRF-pinned)
// ---------------------------------------------------------------------------

struct TokenOutcome {
    access_token: String,
    expires_in: Option<i64>,
    scope: Option<String>,
    token_type: Option<String>,
}

fn form_encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

struct TokenRequest {
    auth_method: String,
    client_id: Option<String>,
    client_secret: Option<String>,
    private_key_pem: Option<String>,
    key_algorithm: Option<String>,
    key_id: Option<String>,
    scopes: Vec<String>,
    resource: Option<String>,
}

async fn request_token(
    token_url: &str,
    req: &TokenRequest,
    allow_private: bool,
) -> Result<TokenOutcome, ApiError> {
    let client_id = req.client_id.clone().unwrap_or_default();
    let key_side = req.auth_method == "private_key_jwt";
    if client_id.is_empty() {
        return Err(ApiError::validation(
            "Add the client ID before testing machine sign-in.",
        ));
    }
    let mut pairs: Vec<(String, String)> = vec![("grant_type".into(), "client_credentials".into())];
    if !req.scopes.is_empty() {
        pairs.push(("scope".into(), req.scopes.join(" ")));
    }
    if let Some(resource) = &req.resource {
        pairs.push(("resource".into(), resource.clone()));
    }
    let mut headers: Vec<(String, String)> = vec![("accept".into(), "application/json".into())];
    match req.auth_method.as_str() {
        "private_key_jwt" => {
            let pem = req.private_key_pem.as_deref().ok_or_else(|| {
                ApiError::validation(if key_side {
                    "The machine sign-in key is missing. Rotate the key and try again."
                } else {
                    "The machine sign-in key is missing."
                })
            })?;
            let alg = req.key_algorithm.as_deref().unwrap_or("RS256");
            let kid = req
                .key_id
                .clone()
                .ok_or_else(|| ApiError::validation("The machine sign-in key is missing."))?;
            let now_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let assertion =
                build_client_assertion(pem, alg, &kid, &client_id, token_url, now_unix)?;
            pairs.push((
                "client_assertion_type".into(),
                "urn:ietf:params:oauth:client-assertion-type:jwt-bearer".into(),
            ));
            pairs.push(("client_assertion".into(), assertion));
        }
        "client_secret_basic" => {
            let secret = req
                .client_secret
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ApiError::validation("Add the client secret before testing machine sign-in.")
                })?;
            let basic = BASE64.encode(format!(
                "{}:{}",
                form_encode(&client_id),
                form_encode(secret)
            ));
            headers.push(("authorization".into(), format!("Basic {basic}")));
        }
        _ => {
            // client_secret_post (and unknown → post shape)
            let secret = req
                .client_secret
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ApiError::validation("Add the client secret before testing machine sign-in.")
                })?;
            pairs.push(("client_id".into(), client_id.clone()));
            pairs.push(("client_secret".into(), secret.to_string()));
        }
    }
    let body = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    headers.push((
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let endpoint = ssrf::guard_remote_endpoint(token_url, allow_private).await?;
    let client = ssrf::pinned_client(&endpoint)?;
    let url = endpoint.url.clone();
    let typed = typed_headers(&headers)?;
    let (status, _, raw) = ssrf::guarded_request(
        &client,
        reqwest::Method::POST,
        &url,
        &typed,
        Some(body),
        512 * 1024,
    )
    .await?;
    let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let code = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Err(match code {
            "invalid_client" | "unauthorized_client" => ApiError::validation(if key_side {
                "The authorization server rejected the machine sign-in key."
            } else {
                "The authorization server rejected the client ID or secret."
            }),
            "invalid_scope" => ApiError::validation(
                "The authorization server rejected one or more requested scopes.",
            ),
            _ => ApiError::validation("The authorization server did not return an access token."),
        });
    }
    let access_token = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if access_token.is_empty() {
        return Err(ApiError::validation(
            "The authorization server did not return an access token.",
        ));
    }
    Ok(TokenOutcome {
        access_token,
        expires_in: parsed.get("expires_in").and_then(Value::as_i64),
        scope: parsed
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_owned),
        token_type: parsed
            .get("token_type")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Live tools/list probe with a Bearer token (OD-3 probe step).
pub(crate) async fn probe_with_token(
    server_url: &str,
    access_token: &str,
    allow_private: bool,
) -> Result<Vec<Value>, ApiError> {
    let endpoint = ssrf::guard_remote_endpoint(server_url, allow_private).await?;
    let headers = vec![(
        "Authorization".to_string(),
        format!("Bearer {access_token}"),
    )];
    match mcp_probe_tools(&endpoint, &headers).await? {
        ProbeOutcome::Tools { tools, .. } => Ok(tools),
        ProbeOutcome::AuthChallenge { .. } => Err(ApiError::validation(
            "The server rejected the access token.",
        )),
    }
}

fn resource_indicator(server_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(server_url).ok()?;
    let mut s = format!("{}://{}", url.scheme(), url.host_str()?);
    if let Some(port) = url.port() {
        s.push_str(&format!(":{port}"));
    }
    let path = url.path().trim_end_matches('/');
    if !path.is_empty() {
        s.push_str(path);
    }
    Some(s)
}

fn url_has_embedded_secret(raw: &str) -> bool {
    reqwest::Url::parse(raw)
        .map(|u| !u.username().is_empty() || u.password().is_some())
        .unwrap_or(false)
}

fn validate_scopes(raw: Option<&str>) -> Result<Vec<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.len() > 2048 || raw.chars().any(|c| c.is_control() || c == '"' || c == '\\') {
        return Err(ApiError::bad_request("Validation error"));
    }
    Ok(raw
        .split_whitespace()
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
        .collect())
}

// ---------------------------------------------------------------------------
// Handlers: create + status + test
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateBody {
    link: String,
    name: Option<String>,
    authorization_server: Option<String>,
    method: String,
    client_id: Option<String>,
    client_secret: Option<String>,
    scopes: Option<String>,
    application_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TestBody {
    client_id: Option<String>,
    client_secret: Option<String>,
    scopes: Option<String>,
}

async fn ensure_default_org_grant(
    state: &AppState,
    company_id: Uuid,
    row: &ToolConnectionRow,
    user_id: &str,
) -> Result<ConnectionGrantRow, ApiError> {
    let grants = state
        .store
        .list_tool_connection_grants(company_id, row.id)
        .await
        .map_err(ApiError::from)?;
    if let Some(existing) = grants
        .into_iter()
        .find(|g| g.kind == "organization" && g.is_default && g.status == "active")
    {
        return Ok(existing);
    }
    state
        .store
        .insert_connection_grant(
            company_id,
            row.id,
            "organization",
            None,
            None,
            "{}",
            &row.credential_secret_refs,
            true,
            Some(user_id),
            None,
            &rfc3339_now(),
        )
        .await
        .map_err(ApiError::from)
}

async fn create_machine_sign_in(
    State(state): State<AppState>,
    Path(company_raw): Path<String>,
    actor: Actor,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let company_id = parse_company(&company_raw)?;
    let membership = board_actor_for(&state, &actor, company_id).await?;
    if !is_manager_quiet(&state, &actor, company_id, &membership).await? {
        return Err(ApiError::forbidden(ORG_GRANT_REASON));
    }
    let parsed: CreateBody =
        serde_json::from_value(body).map_err(|_| ApiError::bad_request("Validation error"))?;
    if parsed.link.is_empty() || parsed.link.len() > 4096 {
        return Err(ApiError::bad_request("Validation error"));
    }
    if !matches!(parsed.method.as_str(), "paperclip_key" | "client_secret") {
        return Err(ApiError::bad_request("Validation error"));
    }
    if parsed.client_secret.as_deref().map(str::len).unwrap_or(0) > 16384
        || parsed.client_id.as_deref().map(str::len).unwrap_or(0) > 4096
    {
        return Err(ApiError::bad_request("Validation error"));
    }
    let scopes = validate_scopes(parsed.scopes.as_deref())?;
    if url_has_embedded_secret(&parsed.link) {
        return Err(ApiError::bad_request(
            "Remove the key from the server address and paste it into the secret field instead.",
        ));
    }
    // Existing application check (TS: app missing -> 400).
    let mut existing_app_id: Option<Uuid> = None;
    if let Some(raw_app) = &parsed.application_id {
        let app_uuid =
            Uuid::parse_str(raw_app).map_err(|_| ApiError::bad_request("Validation error"))?;
        let app = state
            .store
            .get_tool_application(company_id, app_uuid)
            .await
            .map_err(ApiError::from)?;
        match app {
            Some(_) => existing_app_id = Some(app_uuid),
            None => return Err(ApiError::bad_request("That app was not found.")),
        }
    }
    let allow_private = ssrf::allow_private_for(&state.config);
    let svc = discover_sign_in_service(
        &parsed.link,
        parsed.authorization_server.as_deref(),
        allow_private,
    )
    .await?;
    let connection_id = Uuid::now_v7();
    let mut refs: Vec<Value> = Vec::new();
    let mut written_secret_ids: Vec<Uuid> = Vec::new();
    let (auth_method, key_json) = if parsed.method == "paperclip_key" {
        let methods = &svc.auth_methods;
        if !methods.is_empty() && !methods.iter().any(|m| m == "private_key_jwt") {
            return Err(ApiError::validation(
                "This authorization server does not accept a Paperclip signing key.",
            ));
        }
        let generated = generate_client_key(&choose_algorithm(&svc.signing_algs))?;
        let sid = vault_write(
            &state,
            company_id,
            connection_id,
            PRIVATE_KEY_PATH,
            &generated.private_pem,
            &membership.user_id,
        )
        .await?;
        written_secret_ids.push(sid);
        refs.push(make_ref(
            sid,
            PRIVATE_KEY_PATH,
            false,
            Some("Machine sign-in key"),
        ));
        let key_obj = json!({
            "keyId": generated.key_id,
            "algorithm": generated.algorithm,
            "publicKeyPem": generated.public_pem,
            "publicJwk": generated.jwk,
            "createdAt": rfc3339_now(),
        });
        ("private_key_jwt".to_string(), Some(key_obj))
    } else {
        let methods = &svc.auth_methods;
        let chosen = if methods.iter().any(|m| m == "client_secret_post") {
            "client_secret_post"
        } else if methods.is_empty() || methods.iter().any(|m| m == "client_secret_basic") {
            "client_secret_basic"
        } else {
            return Err(ApiError::validation(
                "This authorization server does not accept a client secret.",
            ));
        };
        if let Some(secret) = &parsed.client_secret {
            let sid = vault_write(
                &state,
                company_id,
                connection_id,
                CLIENT_SECRET_PATH,
                secret,
                &membership.user_id,
            )
            .await?;
            written_secret_ids.push(sid);
            refs.push(make_ref(
                sid,
                CLIENT_SECRET_PATH,
                false,
                Some("Machine sign-in client secret"),
            ));
        }
        (chosen.to_string(), None)
    };
    let mut client_auth = json!({
        "method": auth_method,
        "configuredAt": rfc3339_now(),
    });
    if let Some(key_obj) = key_json {
        client_auth["key"] = key_obj;
    }
    let oauth = json!({
        "provider": "client_credentials",
        "grantType": "client_credentials",
        "tokenUrl": svc.token_url,
        "issuer": svc.issuer,
        "resource": resource_indicator(&parsed.link),
        "scopes": scopes,
        "clientId": parsed.client_id,
        "tokenEndpointAuthMethodsSupported": svc.auth_methods,
        "tokenEndpointAuthSigningAlgValuesSupported": svc.signing_algs,
        "credentialRevision": 0,
        "clientAuth": client_auth,
    });
    let config_json = json!({
        "url": parsed.link,
        "quarantineNewEntries": false,
        "unverifiedServer": true,
        "oauth": oauth,
    })
    .to_string();
    let name = parsed
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .or_else(|| origin_of(&parsed.link))
        .unwrap_or_else(|| "Machine sign-in".to_string());
    let app_to_create = match existing_app_id {
        Some(_id) => None,
        None => Some(paperclip_db::NewToolApplication {
            id: Uuid::now_v7(),
            application_key: Some(format!("app-gallery:link:{}", Uuid::now_v7())),
            name: name.clone(),
            type_: "mcp_http".to_string(),
        }),
    };
    let application_id = existing_app_id.unwrap_or_else(|| app_to_create.as_ref().unwrap().id);
    let new_conn = paperclip_db::NewToolConnection {
        id: connection_id,
        application_id,
        application_to_create: app_to_create,
        name: name.clone(),
        uid: format!("machine-sign-in-{connection_id}"),
        connection_kind: "managed".to_string(),
        connection_purpose: "tool".to_string(),
        ownership: "customer".to_string(),
        transport: "mcp_remote".to_string(),
        auth_kind: "oauth".to_string(),
        credential_policy: "shared".to_string(),
        status: "draft".to_string(),
        enabled: false,
        agent_instructions: None,
        config: config_json.clone(),
        transport_config: config_json,
        credential_refs: "[]".to_string(),
        credential_secret_refs: Value::Array(refs).to_string(),
        created_by_agent_id: None,
        created_by_user_id: Some(membership.user_id.clone()),
    };
    let created = match state
        .store
        .create_tool_connection(company_id, &new_conn)
        .await
    {
        Ok(row) => row,
        Err(e) => {
            for sid in &written_secret_ids {
                let _ = state.store.delete_secret(*sid).await;
            }
            return Err(ApiError::from(e));
        }
    };
    let settings = parse_settings(&Value::Object(json_object(&created.config)))
        .ok_or_else(|| ApiError::internal("settings parse failed"))?;
    log_machine_activity(
        &state,
        company_id,
        &membership.user_id,
        "tool_connection.machine_sign_in_created",
        created.id,
        activity_details(&settings),
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "connectionId": created.id.to_string(),
            "connection": connection_projection(&created),
            "machineSignIn": status_view(&created, &settings),
        })),
    )
        .into_response())
}

async fn get_machine_sign_in(
    State(state): State<AppState>,
    Path(connection_raw): Path<String>,
    actor: Actor,
) -> Result<Response, ApiError> {
    let connection_id = Uuid::parse_str(&connection_raw)
        .map_err(|_| ApiError::not_found("Tool connection not found"))?;
    // Company resolved from the row fence (cross-company → 404).
    actor.require_board()?;
    let row = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    let membership = board_actor_for(&state, &actor, row.company_id).await?;
    assert_configure_access(&state, &actor, &membership, &row).await?;
    let settings = machine_settings_or_err(&row)?;
    Ok(Json(status_view(&row, &settings)).into_response())
}

async fn test_machine_sign_in(
    State(state): State<AppState>,
    Path(connection_raw): Path<String>,
    actor: Actor,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let connection_id = Uuid::parse_str(&connection_raw)
        .map_err(|_| ApiError::not_found("Tool connection not found"))?;
    actor.require_board()?;
    let row = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    let membership = board_actor_for(&state, &actor, row.company_id).await?;
    assert_configure_access(&state, &actor, &membership, &row).await?;
    let parsed: TestBody = serde_json::from_value(body).unwrap_or(TestBody {
        client_id: None,
        client_secret: None,
        scopes: None,
    });
    let settings = machine_settings_or_err(&row)?;
    let allow_private = ssrf::allow_private_for(&state.config);
    let config_obj = json_object(&row.config);
    let server_url = config_obj
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    may_sign_in(&state, &row, &actor, &membership.user_id).await?;
    assert_pinned(&server_url, settings.issuer.as_deref(), allow_private).await?;
    // Resolve trial credentials (overrides win; stored otherwise).
    let client_id = parsed.client_id.clone().or(settings.client_id.clone());
    let scopes = match validate_scopes(parsed.scopes.as_deref()) {
        Ok(v) if !v.is_empty() => v,
        _ => settings.scopes.clone(),
    };
    let (private_pem, key_alg, key_id, client_secret) = if settings.auth_method == "private_key_jwt"
    {
        let pem = vault_read_by_path(&state, row.company_id, &row, PRIVATE_KEY_PATH)
            .await?
            .ok_or_else(|| {
                ApiError::validation(
                    "The machine sign-in key is missing. Rotate the key and try again.",
                )
            })?;
        let alg = settings
            .key
            .as_ref()
            .and_then(|k| k.get("algorithm"))
            .and_then(Value::as_str)
            .unwrap_or("RS256")
            .to_string();
        let (derived_kid, _, _) = public_for_private(&pem, &alg)?;
        (Some(pem), Some(alg), Some(derived_kid), None)
    } else {
        let secret = match &parsed.client_secret {
            Some(s) if !s.is_empty() => Some(s.clone()),
            _ => vault_read_by_path(&state, row.company_id, &row, CLIENT_SECRET_PATH).await?,
        };
        (None, None, None, secret)
    };
    let token = request_token(
        &settings.token_url,
        &TokenRequest {
            auth_method: settings.auth_method.clone(),
            client_id: client_id.clone(),
            client_secret,
            private_key_pem: private_pem,
            key_algorithm: key_alg,
            key_id,
            scopes: scopes.clone(),
            resource: settings.resource.clone(),
        },
        allow_private,
    )
    .await?;
    // Probe BEFORE any save (failed test leaves draft untouched).
    let tools = probe_with_token(&server_url, &token.access_token, allow_private).await?;
    // Save: access token vault + oauth stamps (+ optional secret replacement).
    let access_sid = vault_write(
        &state,
        row.company_id,
        row.id,
        ACCESS_TOKEN_PATH,
        &token.access_token,
        &membership.user_id,
    )
    .await?;
    let replaced_secret = parsed.client_secret.clone().filter(|s| !s.is_empty());
    let new_secret_sid = match (&replaced_secret, settings.auth_method.as_str()) {
        (Some(secret), m) if m != "private_key_jwt" => Some(
            vault_write(
                &state,
                row.company_id,
                row.id,
                CLIENT_SECRET_PATH,
                secret,
                &membership.user_id,
            )
            .await?,
        ),
        _ => None,
    };
    let now = rfc3339_now();
    let expires_at = token.expires_in.map(|secs| {
        let base = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        chrono_rfc3339(base + secs)
    });
    let _saved = save_machine_connection(&state, row.company_id, &row, |config, refs| {
        upsert_ref(
            refs,
            make_ref(
                access_sid,
                ACCESS_TOKEN_PATH,
                true,
                Some("OAuth access token"),
            ),
        );
        if let Some(sid) = new_secret_sid {
            upsert_ref(
                refs,
                make_ref(
                    sid,
                    CLIENT_SECRET_PATH,
                    false,
                    Some("Machine sign-in client secret"),
                ),
            );
        }
        let oauth = config
            .entry("oauth".to_string())
            .or_insert_with(|| json!({}));
        if let Some(obj) = oauth.as_object_mut() {
            if let Some(cid) = &client_id {
                obj.insert("clientId".into(), json!(cid));
            }
            obj.insert("scopes".into(), json!(scopes));
            if let Some(exp) = &expires_at {
                obj.insert("expiresAt".into(), json!(exp));
            }
            if let Some(scope) = &token.scope {
                obj.insert("scope".into(), json!(scope));
            }
            if let Some(tt) = &token.token_type {
                obj.insert("tokenType".into(), json!(tt));
            }
            if !obj.contains_key("connectedAt") {
                obj.insert("connectedAt".into(), json!(now));
            }
            obj.insert("refreshedAt".into(), json!(now));
        }
    })
    .await?;
    // credentialRefs update (Bearer header) rides a second patch via save helper
    // fields — applied directly here for simplicity.
    let header_refs = json!([{
        "name": "headers.Authorization",
        "secretId": access_sid.to_string(),
        "placement": "header",
        "key": "Authorization",
        "prefix": "Bearer ",
    }])
    .to_string();
    let _ = state
        .store
        .update_tool_connection(
            row.company_id,
            row.id,
            &ToolConnectionPatch {
                auth_kind: None,
                name: None,
                status: None,
                enabled: None,
                agent_instructions: None,
                config: None,
                transport_config: None,
                credential_refs: Some(header_refs),
                credential_secret_refs: None,
                credential_policy: None,
            },
        )
        .await
        .map_err(ApiError::from)?;
    let saved_row = load_connection_in_company(&state, row.company_id, row.id).await?;
    // Org grant stamps (providerTenant.oauth; clear expired refreshLease).
    let grant =
        ensure_default_org_grant(&state, row.company_id, &saved_row, &membership.user_id).await?;
    {
        let mut tenant = json_object(&grant.provider_tenant);
        let entry = tenant
            .entry("oauth".to_string())
            .or_insert_with(|| json!({}));
        if let Some(obj) = entry.as_object_mut() {
            if let Some(exp) = &expires_at {
                obj.insert("accessTokenExpiresAt".into(), json!(exp));
            }
            if let Some(tt) = &token.token_type {
                obj.insert("tokenType".into(), json!(tt));
            }
            obj.insert("refreshedAt".into(), json!(now));
            if obj.get("refreshLease").is_some() {
                obj.remove("refreshLease");
            }
        }
        let _ = state
            .store
            .set_connection_grant_provider_tenant(
                row.company_id,
                &grant.id,
                &Value::Object(tenant).to_string(),
                &now,
            )
            .await;
    }
    // Activate connection + application (removed → 409).
    let fresh = load_connection_in_company(&state, row.company_id, row.id).await?;
    if matches!(fresh.status.as_str(), "removed" | "cancelled") {
        return Err(ApiError::conflict(
            "This connection's machine sign-in changed or was removed. Refresh and try again.",
        ));
    }
    let active = state
        .store
        .update_tool_connection(
            row.company_id,
            row.id,
            &ToolConnectionPatch {
                auth_kind: None,
                name: None,
                status: Some("active".to_string()),
                enabled: Some(true),
                agent_instructions: None,
                config: None,
                transport_config: None,
                credential_refs: None,
                credential_secret_refs: None,
                credential_policy: None,
            },
        )
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    let application = state
        .store
        .get_tool_application(row.company_id, active.application_id)
        .await
        .map_err(ApiError::from)?;
    if let Some(app) = &application {
        let _ = state
            .store
            .update_tool_application(
                row.company_id,
                app.id,
                &paperclip_db::ToolApplicationPatch {
                    name: None,
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    status: Some("active".to_string()),
                    metadata: None,
                },
            )
            .await;
    }
    // Catalog insert from probe tools (OD-3/OD-7).
    let catalog = insert_catalog_entries(&state, &active, tools)
        .await
        .unwrap_or_default();
    let mut details = activity_details(&settings);
    details["clientSecretReplaced"] = json!(replaced_secret.is_some());
    details["catalogEntryCount"] = json!(catalog.len());
    log_machine_activity(
        &state,
        row.company_id,
        &membership.user_id,
        "tool_connection.machine_sign_in_tested",
        row.id,
        details,
    )
    .await?;
    Ok(Json(json!({
        "connectionId": active.id.to_string(),
        "application": application.as_ref().map(application_projection).unwrap_or(Value::Null),
        "connection": connection_projection(&active),
        "catalog": catalog,
        "actions": {"readOnly": false, "canMakeChanges": true},
        "suggestedDefaults": {"access": "all_agents", "askFirstRiskLevels": []},
        "auth": null,
    }))
    .into_response())
}

fn chrono_rfc3339(unix_secs: i64) -> String {
    // Minimal UTC formatting without chrono (days-from-civil algorithm).
    let days = unix_secs.div_euclid(86400);
    let secs = unix_secs.rem_euclid(86400);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.000Z")
}

// ---------------------------------------------------------------------------
// Rotate + complete
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(tag = "method", rename_all = "camelCase")]
enum RotateBody {
    #[serde(rename = "paperclip_key")]
    PaperclipKey {},
    #[serde(rename = "client_secret")]
    ClientSecret {
        #[serde(rename = "clientSecret")]
        client_secret: String,
    },
}

/// Whoever made a connection chose where it signs in, and where its token goes. If
/// they do not manage connections, only what is their own may go there.
async fn may_sign_in(
    state: &AppState,
    row: &ToolConnectionRow,
    actor: &Actor,
    person: &str,
) -> Result<(), ApiError> {
    let by_right = crate::services::tool_servers::is_led_by_right(state, row, None).await;
    let is_own = row.created_by_user_id.as_deref() == Some(person);
    match by_right.map_err(ApiError::from)?
        || (is_own && is_all_from(state, actor, &refs_of(row)).await?)
    {
        true => Ok(()),
        false => Err(ApiError::forbidden(
            "Somebody who manages connections has to set where this connection signs in",
        )),
    }
}

async fn load_machine_row(
    state: &AppState,
    actor: &Actor,
    connection_raw: &str,
) -> Result<(ToolConnectionRow, Membership), ApiError> {
    let connection_id = Uuid::parse_str(connection_raw)
        .map_err(|_| ApiError::not_found("Tool connection not found"))?;
    actor.require_board()?;
    let row = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    let membership = board_actor_for(state, actor, row.company_id).await?;
    assert_configure_access(state, actor, &membership, &row).await?;
    Ok((row, membership))
}

fn setup_result(row: &ToolConnectionRow, completed: Option<bool>) -> Result<Value, ApiError> {
    let settings = machine_settings_or_err(row)?;
    let mut out = json!({
        "connectionId": row.id.to_string(),
        "connection": connection_projection(row),
        "machineSignIn": status_view(row, &settings),
    });
    if let Some(done) = completed {
        out["completed"] = json!(done);
    }
    Ok(out)
}

async fn rotate_machine_sign_in(
    State(state): State<AppState>,
    Path(connection_raw): Path<String>,
    actor: Actor,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let parsed: RotateBody =
        serde_json::from_value(body).map_err(|_| ApiError::bad_request("Validation error"))?;
    let (row, membership) = load_machine_row(&state, &actor, &connection_raw).await?;
    let settings = machine_settings_or_err(&row)?;
    let allow_private = ssrf::allow_private_for(&state.config);
    let config_obj = json_object(&row.config);
    let server_url = config_obj
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    match parsed {
        RotateBody::ClientSecret { client_secret } => {
            if client_secret.is_empty() || client_secret.len() > 16384 {
                return Err(ApiError::bad_request("Validation error"));
            }
            may_sign_in(&state, &row, &actor, &membership.user_id).await?;
            assert_pinned(&server_url, settings.issuer.as_deref(), allow_private).await?;
            // Trial token with the NEW secret before any save.
            let auth_method = if settings.auth_method == "private_key_jwt" {
                "client_secret_basic"
            } else {
                settings.auth_method.as_str()
            };
            let _trial = request_token(
                &settings.token_url,
                &TokenRequest {
                    auth_method: auth_method.to_string(),
                    client_id: settings.client_id.clone(),
                    client_secret: Some(client_secret.clone()),
                    private_key_pem: None,
                    key_algorithm: None,
                    key_id: None,
                    scopes: settings.scopes.clone(),
                    resource: settings.resource.clone(),
                },
                allow_private,
            )
            .await?;
            let sid = vault_write(
                &state,
                row.company_id,
                row.id,
                CLIENT_SECRET_PATH,
                &client_secret,
                &membership.user_id,
            )
            .await?;
            let retired: Vec<Uuid> = refs_of(&row)
                .iter()
                .filter(|r| {
                    matches!(
                        r.get("configPath").and_then(Value::as_str),
                        Some(PRIVATE_KEY_PATH) | Some(PRIVATE_KEY_NEXT_PATH)
                    )
                })
                .filter_map(|r| r.get("secretId").and_then(Value::as_str))
                .filter_map(|s| Uuid::parse_str(s).ok())
                .filter(|id| *id != sid)
                .collect();
            let auth_method_owned = auth_method.to_string();
            let saved = save_machine_connection(&state, row.company_id, &row, |config, refs| {
                drop_refs(refs, &[PRIVATE_KEY_PATH, PRIVATE_KEY_NEXT_PATH]);
                upsert_ref(
                    refs,
                    make_ref(
                        sid,
                        CLIENT_SECRET_PATH,
                        false,
                        Some("Machine sign-in client secret"),
                    ),
                );
                if let Some(obj) = config.get_mut("oauth").and_then(Value::as_object_mut) {
                    obj.insert(
                        "clientAuth".into(),
                        json!({"method": auth_method_owned, "configuredAt": rfc3339_now()}),
                    );
                }
            })
            .await?;
            for id in retired {
                let _ = state.store.delete_secret(id).await;
            }
            let fresh_settings = machine_settings_or_err(&saved.row)?;
            log_machine_activity(
                &state,
                row.company_id,
                &membership.user_id,
                "tool_connection.machine_sign_in_rotated",
                row.id,
                activity_details(&fresh_settings),
            )
            .await?;
            Ok(Json(setup_result(&saved.row, Some(true))?).into_response())
        }
        RotateBody::PaperclipKey {} => {
            let alg = settings
                .key
                .as_ref()
                .and_then(|k| k.get("algorithm"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| choose_algorithm(&[]));
            let generated = generate_client_key(&alg)?;
            let sid = vault_write(
                &state,
                row.company_id,
                row.id,
                PRIVATE_KEY_NEXT_PATH,
                &generated.private_pem,
                &membership.user_id,
            )
            .await?;
            let key_obj = json!({
                "keyId": generated.key_id,
                "algorithm": generated.algorithm,
                "publicKeyPem": generated.public_pem,
                "publicJwk": generated.jwk,
                "createdAt": rfc3339_now(),
            });
            let saved = save_machine_connection(&state, row.company_id, &row, |config, refs| {
                upsert_ref(
                    refs,
                    make_ref(
                        sid,
                        PRIVATE_KEY_NEXT_PATH,
                        false,
                        Some("Machine sign-in replacement key"),
                    ),
                );
                if let Some(obj) = config.get_mut("oauth").and_then(Value::as_object_mut)
                    && let Some(auth) = obj.get_mut("clientAuth").and_then(Value::as_object_mut)
                {
                    auth.insert("pendingKey".into(), key_obj.clone());
                }
            })
            .await?;
            let fresh_settings = machine_settings_or_err(&saved.row)?;
            log_machine_activity(
                &state,
                row.company_id,
                &membership.user_id,
                "tool_connection.machine_sign_in_rotation_started",
                row.id,
                activity_details(&fresh_settings),
            )
            .await?;
            Ok(Json(setup_result(&saved.row, Some(false))?).into_response())
        }
    }
}

async fn complete_machine_sign_in(
    State(state): State<AppState>,
    Path(connection_raw): Path<String>,
    actor: Actor,
) -> Result<Response, ApiError> {
    let (row, membership) = load_machine_row(&state, &actor, &connection_raw).await?;
    let settings = machine_settings_or_err(&row)?;
    let Some(pending) = settings.pending_key.clone() else {
        return Err(ApiError::validation(
            "There's no new key waiting. Start a key rotation first.",
        ));
    };
    let allow_private = ssrf::allow_private_for(&state.config);
    let config_obj = json_object(&row.config);
    let server_url = config_obj
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    may_sign_in(&state, &row, &actor, &membership.user_id).await?;
    assert_pinned(&server_url, settings.issuer.as_deref(), allow_private).await?;
    let staged_pem = vault_read_by_path(&state, row.company_id, &row, PRIVATE_KEY_NEXT_PATH)
        .await?
        .ok_or_else(|| {
            ApiError::validation(
                "The machine sign-in key is missing. Rotate the key and try again.",
            )
        })?;
    let pending_kid = pending
        .get("keyId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let pending_alg = pending
        .get("algorithm")
        .and_then(Value::as_str)
        .unwrap_or("RS256")
        .to_string();
    let (derived_kid, promoted_pem, promoted_jwk) = public_for_private(&staged_pem, &pending_alg)?;
    if derived_kid != pending_kid {
        return Err(ApiError::conflict(
            "This connection's machine sign-in changed or was removed. Refresh and try again.",
        ));
    }
    // Trial token with exactly the staged key before promoting.
    let _trial = request_token(
        &settings.token_url,
        &TokenRequest {
            auth_method: "private_key_jwt".to_string(),
            client_id: settings.client_id.clone(),
            client_secret: None,
            private_key_pem: Some(staged_pem.clone()),
            key_algorithm: Some(pending_alg.clone()),
            key_id: Some(derived_kid.clone()),
            scopes: settings.scopes.clone(),
            resource: settings.resource.clone(),
        },
        allow_private,
    )
    .await?;
    // Promote: rotate staged value onto the current key secret (same id).
    let promoted_sid = vault_write(
        &state,
        row.company_id,
        row.id,
        PRIVATE_KEY_PATH,
        &staged_pem,
        &membership.user_id,
    )
    .await?;
    let promoted_key = json!({
        "keyId": derived_kid,
        "algorithm": pending_alg,
        "publicKeyPem": promoted_pem,
        "publicJwk": promoted_jwk,
        "createdAt": pending.get("createdAt").cloned().unwrap_or_else(|| json!(rfc3339_now())),
    });
    let retired: Vec<Uuid> = refs_of(&row)
        .iter()
        .filter(|r| {
            matches!(
                r.get("configPath").and_then(Value::as_str),
                Some(PRIVATE_KEY_NEXT_PATH) | Some(CLIENT_SECRET_PATH)
            )
        })
        .filter_map(|r| r.get("secretId").and_then(Value::as_str))
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    let saved = save_machine_connection(&state, row.company_id, &row, |config, refs| {
        drop_refs(refs, &[PRIVATE_KEY_NEXT_PATH, CLIENT_SECRET_PATH]);
        upsert_ref(refs, make_ref(promoted_sid, PRIVATE_KEY_PATH, false, Some("Machine sign-in key")));
        if let Some(obj) = config.get_mut("oauth").and_then(Value::as_object_mut) {
            obj.insert(
                "clientAuth".into(),
                json!({"method": "private_key_jwt", "key": promoted_key, "configuredAt": rfc3339_now()}),
            );
        }
    })
    .await?;
    for id in retired {
        let _ = state.store.delete_secret(id).await;
    }
    let fresh_settings = machine_settings_or_err(&saved.row)?;
    log_machine_activity(
        &state,
        row.company_id,
        &membership.user_id,
        "tool_connection.machine_sign_in_rotated",
        row.id,
        activity_details(&fresh_settings),
    )
    .await?;
    Ok(Json(setup_result(&saved.row, None)?).into_response())
}

// ---------------------------------------------------------------------------
// AWS setup (read-only template; OD-2)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct AwsQuery {
    #[serde(rename = "accessLevel")]
    access_level: Option<String>,
}

fn workload_identity_origin(raw: Option<&str>) -> Result<String, String> {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return Err("no_public_url".into());
    };
    let Ok(url) = reqwest::Url::parse(raw) else {
        return Err("no_public_url".into());
    };
    if url.scheme() != "https" {
        return Err("not_https".into());
    }
    if url.port().is_some() {
        return Err("has_port".into());
    }
    let host = url.host_str().unwrap_or_default().to_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host == "::1"
        || host.starts_with("[::1]")
        || host.starts_with("127.")
    {
        return Err("loopback".into());
    }
    Ok(format!(
        "{}://{}",
        url.scheme(),
        url.host_str().unwrap_or_default()
    ))
}

fn aws_role_name(connection_id: Uuid) -> String {
    let raw = format!("paperclip-{connection_id}");
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "+=,.@_-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    cleaned.chars().take(64).collect()
}

async fn get_aws_setup(
    State(state): State<AppState>,
    Path(connection_raw): Path<String>,
    Query(query): Query<AwsQuery>,
    actor: Actor,
) -> Result<Response, ApiError> {
    let (row, _membership) = load_machine_row(&state, &actor, &connection_raw).await?;
    let config = json_object(&row.config);
    let is_aws = config.get("credentialMinter").and_then(Value::as_str) == Some("aws_mcp")
        || config
            .get("methodConfig")
            .and_then(|m| m.get("credentialMinter"))
            .and_then(Value::as_str)
            == Some("aws_mcp")
        || config.get("connectionMethodKey").and_then(Value::as_str) == Some("aws-role");
    if !is_aws || config.get("connectionMethodKey").and_then(Value::as_str) != Some("aws-role") {
        return Err(ApiError::validation(
            "This connection does not use an AWS role.",
        ));
    }
    let access_level = match query.access_level.as_deref() {
        Some("full") => "full",
        _ => {
            if config
                .get("methodConfig")
                .and_then(|m| m.get("accessLevel"))
                .and_then(Value::as_str)
                == Some("full")
            {
                "full"
            } else {
                "read_only"
            }
        }
    };
    let origin_env = std::env::var("PAPERCLIP_PUBLIC_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("PAPERCLIP_AUTH_PUBLIC_BASE_URL").ok());
    let origin = match workload_identity_origin(origin_env.as_deref()) {
        Ok(o) => o,
        Err(reason) => {
            return Ok(Json(json!({"available": false, "reason": reason})).into_response());
        }
    };
    let issuer = format!("{origin}/oidc/companies/{}", row.company_id);
    let recorded = config
        .get("workloadIdentityIssuer")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if row.status == "draft"
        && recorded.is_some()
        && recorded.as_deref().map(origin_of) != Some(Some(origin.clone()))
    {
        return Ok(Json(json!({"available": false, "reason": "address_changed"})).into_response());
    }
    let subject = format!("connection:{}", row.id);
    let provider_host = issuer
        .strip_prefix("https://")
        .unwrap_or(&issuer)
        .to_string();
    let role_name = aws_role_name(row.id);
    let trust_policy = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": {"Federated": format!("arn:aws:iam::ACCOUNT_ID:oidc-provider/{provider_host}")},
            "Action": "sts:AssumeRoleWithWebIdentity",
            "Condition": {"StringEquals": {
                format!("{provider_host}:aud"): "sts.amazonaws.com",
                format!("{provider_host}:sub"): subject,
            }},
        }],
    });
    let managed_policy = if access_level == "full" {
        json!({"Fn::Sub": "arn:${AWS::Partition}:iam::aws:policy/AmazonS3ReadOnlyAccess"})
    } else {
        json!("arn:aws:iam::aws:policy/ReadOnlyAccess")
    };
    let template = json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Description": "Paperclip AWS MCP role (W3-11 setup template)",
        "Parameters": {
            "CreateProvider": {"Type": "String", "Default": "true", "AllowedValues": ["true", "false"]},
        },
        "Conditions": {"CreateProviderCond": {"Fn::Equals": [{"Ref": "CreateProvider"}, "true"]}},
        "Resources": {
            "OidcProvider": {
                "Type": "AWS::IAM::OIDCProvider",
                "Condition": "CreateProviderCond",
                "Properties": {
                    "Url": issuer,
                    "ClientIdList": ["sts.amazonaws.com"],
                    "ThumbprintList": [],
                },
                "DeletionPolicy": "Retain",
                "UpdateReplacePolicy": "Retain",
            },
            "Role": {
                "Type": "AWS::IAM::Role",
                "Properties": {
                    "RoleName": role_name,
                    "MaxSessionDuration": 3600,
                    "AssumeRolePolicyDocument": trust_policy,
                    "ManagedPolicyArns": [managed_policy],
                },
            },
        },
        "Outputs": {"RoleArn": {"Value": {"Fn::GetAtt": ["Role", "Arn"]}}},
    });
    let saved_role_arn = {
        let candidate = config
            .get("methodConfig")
            .and_then(|m| m.get("roleArn"))
            .and_then(Value::as_str)
            .filter(|_| row.status != "draft");
        candidate.and_then(|arn| {
            let suffix = arn.rsplit(":role/").next()?;
            if suffix == role_name && arn.starts_with("arn:") {
                Some(arn.to_string())
            } else {
                None
            }
        })
    };
    Ok(Json(json!({
        "available": true,
        "issuer": issuer,
        "audience": "sts.amazonaws.com",
        "subject": subject,
        "providerHost": provider_host,
        "roleName": role_name,
        "savedRoleArn": saved_role_arn,
        "accessLevel": access_level,
        "trustPolicy": trust_policy,
        "cloudFormationTemplate": template.to_string(),
        "cloudFormationConsoleUrl": "https://console.aws.amazon.com/cloudformation/home#/stacks/create",
        // D7: no house key-set read op; conservative false.
        "issuerPublished": false,
    }))
    .into_response())
}

// ---------------------------------------------------------------------------
// Railway SSH (ssh-keygen BEFORE tx; OD-8)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum RailwayBody {
    #[serde(rename = "prepare")]
    Prepare {
        #[serde(rename = "grantId")]
        grant_id: String,
    },
    #[serde(rename = "enable")]
    Enable {
        #[serde(rename = "grantId")]
        grant_id: String,
        #[serde(rename = "knownHosts")]
        known_hosts: String,
    },
    #[serde(rename = "remove")]
    Remove {
        #[serde(rename = "grantId")]
        grant_id: String,
    },
}

fn is_railway_connection(row: &ToolConnectionRow) -> bool {
    let config = json_object(&row.config);
    row.transport == "mcp_remote"
        && row.auth_kind == "oauth"
        && config.get("sourceTemplateKey").and_then(Value::as_str) == Some("railway")
        && config.get("connectionMethodKey").and_then(Value::as_str) == Some("mcp-oauth")
        && matches!(
            config.get("url").and_then(Value::as_str),
            Some("https://mcp.railway.com") | Some("https://mcp.railway.com/")
        )
}

fn validate_known_hosts(raw: &str) -> Result<String, ApiError> {
    if raw.len() > 8192 {
        return Err(ApiError::bad_request("The Railway host key is too long."));
    }
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() > 5 {
        return Err(ApiError::bad_request(
            "Paste verified known_hosts lines for ssh.railway.com only, without aliases, wildcards or comments.",
        ));
    }
    for line in &lines {
        let mut parts = line.split_whitespace();
        let host = parts.next().unwrap_or_default();
        let kind = parts.next().unwrap_or_default();
        let key = parts.next().unwrap_or_default();
        let extra = parts.next();
        let ok = host == "ssh.railway.com"
            && matches!(kind, "ssh-ed25519" | "ssh-rsa" | "ecdsa-sha2-nistp256")
            && !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
            && extra.is_none();
        if !ok {
            return Err(ApiError::bad_request(
                "Paste verified known_hosts lines for ssh.railway.com only, without aliases, wildcards or comments.",
            ));
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

fn generate_railway_ssh_key() -> Result<(String, String), ApiError> {
    let dir = TempKeyDir::new("railway-ssh")?;
    let key_path = dir.path("id_ed25519");
    let key_s = key_path.to_string_lossy().into_owned();
    let spawned = Command::new("/usr/bin/ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "paperclip-railway",
            "-f",
            &key_s,
        ])
        .env("PATH", "/usr/bin:/bin")
        .output();
    let out = match spawned {
        Ok(o) if o.status.success() => o,
        _ => {
            return Err(ApiError::validation(
                "Generating a Railway key requires system OpenSSH (ssh-keygen) on the Paperclip runtime.",
            ));
        }
    };
    let _ = out;
    let private_key = std::fs::read_to_string(&key_path)
        .map_err(|_| ApiError::validation("Generating a Railway key requires system OpenSSH (ssh-keygen) on the Paperclip runtime."))?;
    let public_key = std::fs::read_to_string(format!("{key_s}.pub"))
        .map_err(|_| ApiError::internal("ssh-keygen output unreadable"))?;
    Ok((public_key.trim().to_string(), private_key))
}

async fn configure_railway_ssh(
    State(state): State<AppState>,
    Path(connection_raw): Path<String>,
    actor: Actor,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let parsed: RailwayBody =
        serde_json::from_value(body).map_err(|_| ApiError::bad_request("Validation error"))?;
    let (row, membership) = load_machine_row(&state, &actor, &connection_raw).await?;
    let (action, grant_id_raw, enable_hosts) = match &parsed {
        RailwayBody::Prepare { grant_id } => ("prepare", grant_id.clone(), None),
        RailwayBody::Enable {
            grant_id,
            known_hosts,
        } => (
            "enable",
            grant_id.clone(),
            Some(validate_known_hosts(known_hosts)?),
        ),
        RailwayBody::Remove { grant_id } => ("remove", grant_id.clone(), None),
    };
    if !is_railway_connection(&row) || (row.status != "active" && action != "remove") {
        return Err(ApiError::validation(
            "Connect Railway before configuring container access.",
        ));
    }
    let grants = state
        .store
        .list_tool_connection_grants(row.company_id, row.id)
        .await
        .map_err(ApiError::from)?;
    let grant = grants
        .into_iter()
        .find(|g| g.id == grant_id_raw)
        .ok_or_else(|| ApiError::validation("Select an active Railway authorization."))?;
    if grant.status != "active" && action != "remove" {
        return Err(ApiError::validation(
            "Select an active Railway authorization.",
        ));
    }
    if grant.kind == "user"
        && let Some(subject) = &grant.subject_user_id
        && subject != &membership.user_id
    {
        return Err(ApiError::forbidden(
            "Only this authorization's owner can configure its SSH key.",
        ));
    }
    let config_obj = json_object(&row.config);
    let existing_setup = config_obj
        .get("railwaySsh")
        .cloned()
        .filter(|v| !v.is_null());
    let mut grant_refs: Vec<Value> = serde_json::from_str::<Value>(&grant.credential_secret_refs)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let current_ref_id = grant_refs
        .iter()
        .find(|r| r.get("configPath").and_then(Value::as_str) == Some(RAILWAY_SSH_PATH))
        .and_then(|r| r.get("secretId").and_then(Value::as_str))
        .and_then(|s| Uuid::parse_str(s).ok());
    if let Some(existing) = &existing_setup
        && existing.get("grantId").and_then(Value::as_str) != Some(grant.id.as_str())
        && action != "remove"
    {
        return Err(ApiError::conflict(
            "Remove the existing container key before choosing another authorization.",
        ));
    }
    // Prepare: keygen BEFORE any write (OD-8 divergence from TS in-tx).
    let mut prepared: Option<(String, String)> = None;
    if action == "prepare" {
        let existing_pub = existing_setup
            .as_ref()
            .and_then(|s| s.get("publicKey"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if !(current_ref_id.is_some() && existing_pub.is_some()) {
            prepared = Some(generate_railway_ssh_key()?);
        }
    }
    let next_setup: Option<Value> = match action {
        "prepare" => {
            if let (Some(existing), Some(_)) = (&existing_setup, current_ref_id) {
                Some(existing.clone())
            } else {
                let (public_key, private_key) = prepared.expect("generated above");
                // Vault write onto the GRANT refs (TS parity): secret name
                // keyed by grant id + path.
                let provider = global_provider(&state.config)
                    .map_err(|e| ApiError::internal(e.to_string()))?;
                let ciphertext = provider
                    .encrypt(&row.company_id.to_string(), &private_key)
                    .map_err(|e| ApiError::internal(e.to_string()))?;
                let name = format!("{}:{RAILWAY_SSH_PATH}", grant.id);
                let sid = match state
                    .store
                    .get_secret_by_name(row.company_id, &name, "company")
                    .await
                    .map_err(ApiError::from)?
                {
                    Some(existing_row) => {
                        state
                            .store
                            .rotate_secret(
                                existing_row.id,
                                &ciphertext,
                                &sha256_hex(&private_key),
                                &sha256_hex(&ciphertext),
                                Some(&membership.user_id),
                                None,
                            )
                            .await
                            .map_err(ApiError::from)?;
                        existing_row.id
                    }
                    None => {
                        state
                            .store
                            .create_secret_wide(paperclip_db::NewSecret {
                                company_id: row.company_id,
                                name,
                                key: None,
                                scope: "company".to_string(),
                                ciphertext: ciphertext.clone(),
                                created_by_user_id: Some(membership.user_id.clone()),
                                provider: None,
                                description: None,
                                external_ref: None,
                                provider_config_id: None,
                                owner_user_id: None,
                                user_secret_definition_id: None,
                                owner_agent_id: None,
                                owner_plugin_id: None,
                                owner_project_id: None,
                                value_sha256: sha256_hex(&private_key),
                                fingerprint_sha256: sha256_hex(&ciphertext),
                            })
                            .await
                            .map_err(ApiError::from)?
                            .id
                    }
                };
                upsert_ref(
                    &mut grant_refs,
                    make_ref(
                        sid,
                        RAILWAY_SSH_PATH,
                        false,
                        Some("Railway container SSH key"),
                    ),
                );
                Some(json!({
                    "grantId": grant.id,
                    "publicKey": public_key,
                    "knownHosts": "",
                    "enabled": false,
                }))
            }
        }
        "enable" => {
            let Some(existing) = &existing_setup else {
                return Err(ApiError::validation(
                    "Generate and register a container key first.",
                ));
            };
            if current_ref_id.is_none() {
                return Err(ApiError::validation(
                    "Generate and register a container key first.",
                ));
            }
            let public_key = existing
                .get("publicKey")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Some(json!({
                "grantId": grant.id,
                "publicKey": public_key,
                "knownHosts": enable_hosts.unwrap_or_default(),
                "enabled": true,
            }))
        }
        _ => {
            if let Some(sid) = current_ref_id {
                let _ = state.store.delete_secret(sid).await;
            }
            grant_refs
                .retain(|r| r.get("configPath").and_then(Value::as_str) != Some(RAILWAY_SSH_PATH));
            None
        }
    };
    // Persist grant refs (prepare upserted / remove filtered above).
    let _ = state
        .store
        .set_connection_grant_credential_refs(
            row.company_id,
            &grant.id,
            &Value::Array(grant_refs).to_string(),
            &rfc3339_now(),
        )
        .await;
    let mut new_config = config_obj.clone();
    if let Some(setup) = &next_setup {
        new_config.insert("railwaySsh".into(), setup.clone());
    } else {
        new_config.insert("railwaySsh".into(), Value::Null);
    }
    let config_json = Value::Object(new_config).to_string();
    state
        .store
        .update_tool_connection(
            row.company_id,
            row.id,
            &ToolConnectionPatch {
                auth_kind: None,
                name: None,
                status: None,
                enabled: None,
                agent_instructions: None,
                config: Some(config_json.clone()),
                transport_config: Some(config_json),
                credential_refs: None,
                credential_secret_refs: None,
                credential_policy: None,
            },
        )
        .await
        .map_err(ApiError::from)?;
    log_machine_activity(
        &state,
        row.company_id,
        &membership.user_id,
        "tool_connection.railway_ssh_updated",
        row.id,
        json!({
            "action": action,
            "grantId": grant.id,
            "enabled": next_setup.as_ref().and_then(|s| s.get("enabled")).cloned().unwrap_or(json!(false)),
        }),
    )
    .await?;
    if action == "remove" {
        Ok(Json(Value::Null).into_response())
    } else {
        Ok(Json(next_setup.unwrap_or(Value::Null)).into_response())
    }
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{companyId}/tools/machine-sign-in",
            post(create_machine_sign_in),
        )
        .route(
            "/api/tool-connections/{connectionId}/machine-sign-in",
            get(get_machine_sign_in),
        )
        .route(
            "/api/tool-connections/{connectionId}/machine-sign-in/test",
            post(test_machine_sign_in),
        )
        .route(
            "/api/tool-connections/{connectionId}/machine-sign-in/rotate",
            post(rotate_machine_sign_in),
        )
        .route(
            "/api/tool-connections/{connectionId}/machine-sign-in/rotate/complete",
            post(complete_machine_sign_in),
        )
        .route(
            "/api/tool-connections/{connectionId}/aws-setup",
            get(get_aws_setup),
        )
        .route(
            "/api/tool-connections/{connectionId}/railway/ssh",
            post(configure_railway_ssh),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::{NewToolApplicationFull, NewToolConnection, Store};
    use std::sync::{Arc, Mutex};

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w311-route-test-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    async fn member_with_role(state: &AppState, cid: Uuid, role: &str, tag: &str) -> Uuid {
        let user = state
            .store
            .create_user(
                tag,
                &format!("{}-{}@x.io", tag.to_lowercase(), Uuid::now_v7()),
                None,
            )
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
        user.id
    }

    fn owner_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: crate::auth::BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn respond<F: std::future::Future<Output = Result<Response, ApiError>>>(
        fut: F,
    ) -> (StatusCode, Value) {
        let response = match fut.await {
            Ok(r) => r,
            Err(e) => e.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[derive(Default)]
    struct StubState {
        last_token_body: Mutex<String>,
        last_token_auth: Mutex<String>,
    }

    async fn spawn_stub(state: Arc<StubState>, base_for_issuer: Arc<Mutex<String>>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let state = state.clone();
                let base_for_issuer = base_for_issuer.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = vec![0u8; 65536];
                    let mut received: Vec<u8> = Vec::new();
                    loop {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            stream.read(&mut buf),
                        )
                        .await
                        {
                            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                            Ok(Ok(n)) => {
                                received.extend_from_slice(&buf[..n]);
                                let text = String::from_utf8_lossy(&received);
                                if let Some(idx) = text.find("\r\n\r\n") {
                                    let head = &text[..idx];
                                    let body_len: usize = head
                                        .lines()
                                        .find_map(|line| {
                                            line.to_lowercase()
                                                .strip_prefix("content-length:")
                                                .and_then(|value| value.trim().parse().ok())
                                        })
                                        .unwrap_or(0);
                                    if received.len() >= idx + 4 + body_len {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&received).into_owned();
                    let first_line = text.lines().next().unwrap_or_default().to_string();
                    let base = base_for_issuer.lock().expect("lock").clone();
                    let (status, payload): (u16, String) = if first_line
                        .contains("/.well-known/oauth-authorization-server")
                        || first_line.contains("/.well-known/openid-configuration")
                    {
                        (
                            200,
                            json!({
                                "issuer": base,
                                "token_endpoint": format!("{base}/token"),
                                "grant_types_supported": ["client_credentials"],
                                "token_endpoint_auth_methods_supported": ["private_key_jwt", "client_secret_basic", "client_secret_post"],
                                "token_endpoint_auth_signing_alg_values_supported": ["RS256", "ES256"]
                            })
                            .to_string(),
                        )
                    } else if first_line.contains("/token") {
                        let split = text.find("\r\n\r\n").unwrap_or(text.len());
                        let body = &text[split + 4..];
                        *state.last_token_body.lock().expect("lock") = body.to_string();
                        let auth = text
                            .lines()
                            .find(|l| l.to_lowercase().starts_with("authorization:"))
                            .unwrap_or_default()
                            .to_string();
                        *state.last_token_auth.lock().expect("lock") = auth.clone();
                        let basic_ok = auth.contains(&BASE64.encode("my-client:s3cr3t"));
                        let jwt_ok =
                            body.contains("client_assertion=") && !body.contains("client_secret=");
                        if basic_ok || jwt_ok || body.contains("client_secret=s3cr3t") {
                            (
                                200,
                                json!({"access_token": "tok-1", "expires_in": 3600, "token_type": "Bearer", "scope": "read"})
                                    .to_string(),
                            )
                        } else {
                            (400, json!({"error": "invalid_client"}).to_string())
                        }
                    } else if first_line.contains("/mcp") {
                        if text.contains("server/discover") {
                            (
                                200,
                                json!({"jsonrpc": "2.0", "id": "paperclip-discover", "result": {"supportedVersions": ["2026-07-28"]}})
                                    .to_string(),
                            )
                        } else if text.contains("tools/list") {
                            (
                                200,
                                json!({"jsonrpc": "2.0", "id": "paperclip-catalog-refresh", "result": {"tools": [
                                    {"name": "echo", "description": "Echo tool", "inputSchema": {"type": "object"}}
                                ]}})
                                .to_string(),
                            )
                        } else {
                            (
                                200,
                                json!({"jsonrpc": "2.0", "id": "paperclip-mcp-probe-init", "result": {"protocolVersion": "2026-07-28", "capabilities": {}, "serverInfo": {"name": "stub-mcp", "version": "1"}}})
                                    .to_string(),
                            )
                        }
                    } else {
                        (404, "{}".to_string())
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        port
    }

    async fn seed_connection(
        state: &AppState,
        cid: Uuid,
        creator: Option<Uuid>,
        policy: &str,
        status: &str,
        config: Value,
    ) -> (Uuid, Uuid) {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-w311-{}", Uuid::now_v7())),
                    name: format!("App {}", Uuid::now_v7()),
                    type_: "mcp_http".to_owned(),
                    status: "draft".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("app");
        let conn_id = Uuid::now_v7();
        let config_s = config.to_string();
        state
            .store
            .create_tool_connection(
                cid,
                &NewToolConnection {
                    id: conn_id,
                    application_id: app.id,
                    application_to_create: None,
                    name: format!("Conn {}", Uuid::now_v7()),
                    uid: format!("conn-w311-{}", Uuid::now_v7()),
                    connection_kind: "managed".to_string(),
                    connection_purpose: "tool".to_string(),
                    ownership: "customer".to_string(),
                    transport: "mcp_remote".to_string(),
                    auth_kind: "oauth".to_string(),
                    credential_policy: policy.to_string(),
                    status: status.to_string(),
                    enabled: status == "active",
                    agent_instructions: None,
                    config: config_s.clone(),
                    transport_config: config_s,
                    credential_refs: "[]".to_string(),
                    credential_secret_refs: "[]".to_string(),
                    created_by_agent_id: None,
                    created_by_user_id: creator.map(|u| u.to_string()),
                },
            )
            .await
            .expect("conn");
        (app.id, conn_id)
    }

    // -- S0 crypto units ----------------------------------------------------

    #[test]
    fn crypto_rsa_keygen_thumbprint_and_sign() {
        let key = generate_client_key("RS256").expect("rsa keygen");
        assert_eq!(key.jwk.get("kty").and_then(Value::as_str), Some("RSA"));
        assert!(!key.key_id.is_empty());
        let (kid2, _, _) = public_for_private(&key.private_pem, "RS256").expect("derive");
        assert_eq!(kid2, key.key_id);
        let sig = sign_with_private_key(&key.private_pem, "RS256", "abc.def").expect("sign");
        assert!(!sig.is_empty());
    }

    #[test]
    fn crypto_ec_keygen_and_es256_raw_signature() {
        let key = generate_client_key("ES256").expect("ec keygen");
        assert_eq!(key.jwk.get("kty").and_then(Value::as_str), Some("EC"));
        let sig_b64 = sign_with_private_key(&key.private_pem, "ES256", "abc.def").expect("sign");
        let raw = {
            let mut s = sig_b64.clone();
            while !s.len().is_multiple_of(4) {
                s.push('=');
            }
            BASE64
                .decode(s.replace('-', "+").replace('_', "/"))
                .expect("decode")
        };
        assert_eq!(raw.len(), 64);
    }

    #[test]
    fn settings_parse_gates() {
        let good = json!({"oauth": {"grantType": "client_credentials", "tokenUrl": "https://x/token", "clientAuth": {"method": "client_secret_basic"}}});
        assert!(parse_settings(&good).is_some());
        let bad = json!({"oauth": {"grantType": "authorization_code", "tokenUrl": "https://x/token", "clientAuth": {"method": "client_secret_basic"}}});
        assert!(parse_settings(&bad).is_none());
        let no_token = json!({"oauth": {"grantType": "client_credentials", "clientAuth": {"method": "client_secret_basic"}}});
        assert!(parse_settings(&no_token).is_none());
    }

    #[test]
    fn known_hosts_validation() {
        assert!(validate_known_hosts("ssh.railway.com ssh-ed25519 AAAAC3\n").is_ok());
        assert!(validate_known_hosts("evil.com ssh-ed25519 AAAA\n").is_err());
        assert!(validate_known_hosts("ssh.railway.com ssh-dss AAAA\n").is_err());
    }

    // -- Route flows ----------------------------------------------------------

    #[tokio::test]
    async fn create_key_flow_and_rotation() {
        let state = Arc::new(StubState::default());
        let base_slot = Arc::new(Mutex::new(String::new()));
        let port = spawn_stub(state.clone(), base_slot.clone()).await;
        let base = format!("http://127.0.0.1:{port}");
        *base_slot.lock().expect("lock") = base.clone();
        let app_state = local_state().await;
        let cid = seed_company(&app_state, "w311a").await;
        let owner = member_with_role(&app_state, cid, "owner", "OwnerA").await;
        let actor = owner_board(owner, vec![cid]);

        let (status, body) = respond(create_machine_sign_in(
            State(app_state.clone()),
            Path(cid.to_string()),
            actor.clone(),
            Json(json!({
                "link": format!("{base}/mcp"),
                "method": "paperclip_key",
                "clientId": "my-client",
                "name": "KeyConn"
            })),
        ))
        .await;
        assert_eq!(status, StatusCode::CREATED, "body: {body}");
        let conn_id = body
            .get("connectionId")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        let created_key_id = body
            .pointer("/machineSignIn/publicKey/keyId")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        assert!(!body.to_string().contains("PRIVATE KEY"));

        // GET status
        let (status, body) = respond(get_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body.get("hasClientSecret"), Some(&json!(false)));

        // TEST with jwt assertion → stub accepts, activation happens.
        let (status, body) = respond(test_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
            Json(json!({})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            body.pointer("/connection/status").and_then(Value::as_str),
            Some("active")
        );
        let token_body = state.last_token_body.lock().expect("lock").clone();
        assert!(token_body.contains("client_assertion_type=urn%3Aietf%3Aparams%3Aoauth%3Aclient-assertion-type%3Ajwt-bearer"), "token body: {token_body}");
        assert!(!token_body.contains("client_secret="));

        // ROTATE key (stage) then COMPLETE.
        let (status, body) = respond(rotate_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
            Json(json!({"method": "paperclip_key"})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body.get("completed"), Some(&json!(false)));
        let pending_kid = body
            .pointer("/machineSignIn/pendingPublicKey/keyId")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        assert_ne!(pending_kid, created_key_id);

        let (status, body) = respond(complete_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            body.pointer("/machineSignIn/publicKey/keyId")
                .and_then(Value::as_str),
            Some(pending_kid.as_str())
        );
        assert!(body.get("completed").is_none());

        // Complete again → 422 no pending.
        let (status, body) = respond(complete_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
        ))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
        assert!(body.to_string().contains("no new key waiting"));
    }

    #[tokio::test]
    async fn create_secret_flow_test_and_rotate() {
        let state = Arc::new(StubState::default());
        let base_slot = Arc::new(Mutex::new(String::new()));
        let port = spawn_stub(state.clone(), base_slot.clone()).await;
        let base = format!("http://127.0.0.1:{port}");
        *base_slot.lock().expect("lock") = base.clone();
        let app_state = local_state().await;
        let cid = seed_company(&app_state, "w311b").await;
        let owner = member_with_role(&app_state, cid, "owner", "OwnerB").await;
        let actor = owner_board(owner, vec![cid]);

        let (status, body) = respond(create_machine_sign_in(
            State(app_state.clone()),
            Path(cid.to_string()),
            actor.clone(),
            Json(json!({
                "link": format!("{base}/mcp"),
                "method": "client_secret",
                "clientId": "my-client",
                "clientSecret": "s3cr3t",
                "name": "SecretConn"
            })),
        ))
        .await;
        assert_eq!(status, StatusCode::CREATED, "body: {body}");
        let conn_id = body
            .get("connectionId")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        assert_eq!(
            body.pointer("/machineSignIn/hasClientSecret"),
            Some(&json!(true))
        );
        assert!(!body.to_string().contains("s3cr3t"));

        // Wrong secret override → 422, draft untouched.
        let (status, body) = respond(test_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
            Json(json!({"clientSecret": "wrong"})),
        ))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
        let row = app_state
            .store
            .get_tool_connection_by_id(Uuid::parse_str(&conn_id).unwrap())
            .await
            .expect("row")
            .expect("row exists");
        assert_eq!(row.status, "draft");

        // Correct (stored secret) → active + catalog.
        let (status, body) = respond(test_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
            Json(json!({})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            body.pointer("/connection/status").and_then(Value::as_str),
            Some("active")
        );
        assert_eq!(
            body.get("catalog").and_then(Value::as_array).map(Vec::len),
            Some(1)
        );

        // Rotate secret wrong → 422; old secret still works after.
        let (status, _) = respond(rotate_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
            Json(json!({"method": "client_secret", "clientSecret": "nope"})),
        ))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, body) = respond(test_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
            Json(json!({})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");

        // Rotate secret correct → completed true.
        let (status, body) = respond(rotate_machine_sign_in(
            State(app_state.clone()),
            Path(conn_id.clone()),
            actor.clone(),
            Json(json!({"method": "client_secret", "clientSecret": "s3cr3t"})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body.get("completed"), Some(&json!(true)));
    }

    #[tokio::test]
    async fn preconditions_personal_and_url_secret() {
        let app_state = local_state().await;
        let cid = seed_company(&app_state, "w311c").await;
        let owner = member_with_role(&app_state, cid, "owner", "OwnerC").await;
        let actor = owner_board(owner, vec![cid]);
        let config = json!({
            "url": "https://mcp.example.com/mcp",
            "oauth": {
                "grantType": "client_credentials",
                "tokenUrl": "https://idp.example.com/token",
                "clientAuth": {"method": "client_secret_basic"}
            }
        });
        let (_app, conn) =
            seed_connection(&app_state, cid, Some(owner), "per_user", "draft", config).await;
        let (status, body) = respond(get_machine_sign_in(
            State(app_state.clone()),
            Path(conn.to_string()),
            actor.clone(),
        ))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {body}");
        assert!(
            body.to_string()
                .contains("Machine sign-in is only for connections")
        );

        // URL-embedded secret on create → 400.
        let (status, body) = respond(create_machine_sign_in(
            State(app_state.clone()),
            Path(cid.to_string()),
            actor,
            Json(json!({
                "link": "https://user:pass@mcp.example.com/mcp",
                "method": "client_secret",
                "clientId": "x"
            })),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(
            body.to_string()
                .contains("Remove the key from the server address")
        );
    }

    #[tokio::test]
    async fn aws_setup_template_and_railway_ssh() {
        let app_state = local_state().await;
        let cid = seed_company(&app_state, "w311d").await;
        let owner = member_with_role(&app_state, cid, "owner", "OwnerD").await;
        let actor = owner_board(owner, vec![cid]);

        // AWS: no public URL env → available:false no_public_url.
        let (_a, aws_conn) = seed_connection(
            &app_state,
            cid,
            Some(owner),
            "shared",
            "draft",
            json!({
                "url": "https://mcp.aws.example.com/mcp",
                "connectionMethodKey": "aws-role",
                "credentialMinter": "aws_mcp",
                "methodConfig": {}
            }),
        )
        .await;
        let saved_env = std::env::var("PAPERCLIP_PUBLIC_URL").ok();
        // SAFETY: test-only env mutation; restored below.
        unsafe {
            std::env::remove_var("PAPERCLIP_PUBLIC_URL");
            std::env::remove_var("PAPERCLIP_AUTH_PUBLIC_BASE_URL");
        }
        let (status, body) = respond(get_aws_setup(
            State(app_state.clone()),
            Path(aws_conn.to_string()),
            Query(AwsQuery { access_level: None }),
            actor.clone(),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body.get("available"), Some(&json!(false)));
        assert_eq!(body.get("reason"), Some(&json!("no_public_url")));

        // SAFETY: test-only env mutation; restored below.
        unsafe { std::env::set_var("PAPERCLIP_PUBLIC_URL", "https://paperclip.example.com") };
        let (status, body) = respond(get_aws_setup(
            State(app_state.clone()),
            Path(aws_conn.to_string()),
            Query(AwsQuery {
                access_level: Some("full".to_string()),
            }),
            actor.clone(),
        ))
        .await;
        match saved_env {
            // SAFETY: test-only env restore.
            Some(v) => unsafe { std::env::set_var("PAPERCLIP_PUBLIC_URL", v) },
            None => unsafe { std::env::remove_var("PAPERCLIP_PUBLIC_URL") },
        }
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body.get("available"), Some(&json!(true)), "body: {body}");
        assert_eq!(body.get("accessLevel"), Some(&json!("full")));
        assert!(
            body.get("cloudFormationTemplate")
                .and_then(Value::as_str)
                .unwrap()
                .contains("AWS::IAM::OIDCProvider")
        );
        assert_eq!(body.get("savedRoleArn"), Some(&Value::Null));

        // Railway SSH lifecycle.
        let (_a2, rail_conn) = seed_connection(
            &app_state,
            cid,
            Some(owner),
            "shared",
            "active",
            json!({
                "url": "https://mcp.railway.com",
                "sourceTemplateKey": "railway",
                "connectionMethodKey": "mcp-oauth"
            }),
        )
        .await;
        let app_state2 = app_state.clone();
        let grant = app_state2
            .store
            .insert_connection_grant(
                cid,
                rail_conn,
                "organization",
                None,
                None,
                "{}",
                "[]",
                true,
                Some(&owner.to_string()),
                None,
                &rfc3339_now(),
            )
            .await
            .expect("grant");
        let (status, body) = respond(configure_railway_ssh(
            State(app_state.clone()),
            Path(rail_conn.to_string()),
            actor.clone(),
            Json(json!({"action": "prepare", "grantId": grant.id})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(
            body.get("publicKey")
                .and_then(Value::as_str)
                .unwrap()
                .starts_with("ssh-ed25519"),
            "body: {body}"
        );
        let grants = app_state
            .store
            .list_tool_connection_grants(cid, rail_conn)
            .await
            .expect("grants");
        assert!(
            grants[0]
                .credential_secret_refs
                .contains("railway.ssh_private_key")
        );

        let (status, body) = respond(configure_railway_ssh(
            State(app_state.clone()),
            Path(rail_conn.to_string()),
            actor.clone(),
            Json(json!({"action": "enable", "grantId": grant.id, "knownHosts": "evil.com ssh-ed25519 AAAA\n"})),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");

        let (status, body) = respond(configure_railway_ssh(
            State(app_state.clone()),
            Path(rail_conn.to_string()),
            actor.clone(),
            Json(json!({"action": "enable", "grantId": grant.id, "knownHosts": "ssh.railway.com ssh-ed25519 AAAAC3\n"})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body.get("enabled"), Some(&json!(true)));

        let (status, body) = respond(configure_railway_ssh(
            State(app_state.clone()),
            Path(rail_conn.to_string()),
            actor,
            Json(json!({"action": "remove", "grantId": grant.id})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body, Value::Null);
        let row = app_state
            .store
            .get_tool_connection_by_id(rail_conn)
            .await
            .expect("row")
            .expect("row exists");
        let cfg = json_object(&row.config);
        assert_eq!(cfg.get("railwaySsh"), Some(&Value::Null));
    }
}
