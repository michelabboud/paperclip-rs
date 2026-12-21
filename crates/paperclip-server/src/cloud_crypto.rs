//! W3-12 crypto substrate (plan OD-7): pure-Rust AES-256-GCM + HKDF-SHA256
//! for the Paperclip Cloud sealed-credential envelope, and openssl-CLI
//! plumbing for Ed25519 signing / X25519 ECDH (no signing crates exist in
//! the workspace; same stance as W3-11 machine_crypto).
//!
//! Envelope (TS `paperclip-cloud-connector.ts` decryptEnvelope):
//! `{v:1, alg:"X25519-HKDF-SHA256-A256GCM", purpose, provider, profile,
//! epk, iv, ct}` — all binary fields base64url. Key = HKDF-SHA256(
//! shared=ECDH(ephPriv, recipientPub), salt=epkRaw||recipientRaw,
//! info=AAD or sha256(AAD) for google/workspace.all, 32). AAD =
//! `[1, alg, purpose, instanceId, environment, provider, profile,
//! sortedScopes.join(" ")].join("\n")`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha2::{Digest, Sha256};

use crate::error::ApiError;

// ---------------------------------------------------------------------------
// base64url helpers
// ---------------------------------------------------------------------------

pub fn b64url_encode(bytes: &[u8]) -> String {
    BASE64
        .encode(bytes)
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string()
}

pub fn b64url_decode(text: &str) -> Result<Vec<u8>, ApiError> {
    let mut s = text.replace('-', "+").replace('_', "/");
    while !s.len().is_multiple_of(4) {
        s.push('=');
    }
    BASE64
        .decode(s)
        .map_err(|_| ApiError::internal("bad base64url"))
}

// ---------------------------------------------------------------------------
// HKDF-SHA256 (RFC 5869)
// ---------------------------------------------------------------------------

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        block[..32].copy_from_slice(&hashed);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = block[i] ^ 0x36;
        opad[i] = block[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

pub fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], out_len: usize) -> Vec<u8> {
    let salt = if salt.is_empty() {
        [0u8; 32].to_vec()
    } else {
        salt.to_vec()
    };
    let prk = hmac_sha256(&salt, ikm);
    let mut okm = Vec::with_capacity(out_len);
    let mut t: Vec<u8> = Vec::new();
    let mut counter = 1u8;
    while okm.len() < out_len {
        let mut data = t.clone();
        data.extend_from_slice(info);
        data.push(counter);
        t = hmac_sha256(&prk, &data).to_vec();
        okm.extend_from_slice(&t);
        counter += 1;
    }
    okm.truncate(out_len);
    okm
}

// ---------------------------------------------------------------------------
// AES-256 block cipher (FIPS-197; S-box generated algorithmically)
// ---------------------------------------------------------------------------

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if b & 1 == 1 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    p
}

fn gf_inv(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    // a^254 by square-and-multiply.
    let mut result = 1u8;
    let mut base = a;
    let mut exp = 254u16;
    while exp > 0 {
        if exp & 1 == 1 {
            result = gf_mul(result, base);
        }
        base = gf_mul(base, base);
        exp >>= 1;
    }
    result
}

fn build_sboxes() -> ([u8; 256], [u8; 256]) {
    let mut sbox = [0u8; 256];
    let mut inv = [0u8; 256];
    for (i, slot) in sbox.iter_mut().enumerate() {
        let x = gf_inv(i as u8);
        let s =
            x ^ x.rotate_left(1) ^ x.rotate_left(2) ^ x.rotate_left(3) ^ x.rotate_left(4) ^ 0x63;
        *slot = s;
        inv[s as usize] = i as u8;
    }
    (sbox, inv)
}

const RCON: [u8; 7] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40];

struct Aes256 {
    round_keys: [[u8; 16]; 15],
}

impl Aes256 {
    fn new(key: &[u8; 32]) -> Self {
        let (sbox, _) = build_sboxes();
        let mut w = [[0u8; 4]; 60];
        for i in 0..8 {
            w[i] = [key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]];
        }
        for i in 8..60 {
            let mut temp = w[i - 1];
            if i % 8 == 0 {
                temp = [
                    sbox[temp[1] as usize] ^ RCON[i / 8 - 1],
                    sbox[temp[2] as usize],
                    sbox[temp[3] as usize],
                    sbox[temp[0] as usize],
                ];
            } else if i % 8 == 4 {
                temp = [
                    sbox[temp[0] as usize],
                    sbox[temp[1] as usize],
                    sbox[temp[2] as usize],
                    sbox[temp[3] as usize],
                ];
            }
            for j in 0..4 {
                w[i][j] = w[i - 8][j] ^ temp[j];
            }
        }
        let mut round_keys = [[0u8; 16]; 15];
        for round in 0..15 {
            for col in 0..4 {
                for row in 0..4 {
                    round_keys[round][col * 4 + row] = w[round * 4 + col][row];
                }
            }
        }
        Self { round_keys }
    }

    fn encrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let (sbox, _) = build_sboxes();
        let mut state = *input;
        let add_round_key = |state: &mut [u8; 16], rk: &[u8; 16]| {
            for i in 0..16 {
                state[i] ^= rk[i];
            }
        };
        add_round_key(&mut state, &self.round_keys[0]);
        for round in 1..15 {
            // SubBytes
            for b in state.iter_mut() {
                *b = sbox[*b as usize];
            }
            // ShiftRows (state index = col*4+row)
            let old = state;
            for row in 0..4 {
                for col in 0..4 {
                    state[col * 4 + row] = old[((col + row) % 4) * 4 + row];
                }
            }
            // MixColumns (skip in final round)
            if round < 14 {
                for col in 0..4 {
                    let i = col * 4;
                    let (a0, a1, a2, a3) = (state[i], state[i + 1], state[i + 2], state[i + 3]);
                    state[i] = gf_mul(a0, 2) ^ gf_mul(a1, 3) ^ a2 ^ a3;
                    state[i + 1] = a0 ^ gf_mul(a1, 2) ^ gf_mul(a2, 3) ^ a3;
                    state[i + 2] = a0 ^ a1 ^ gf_mul(a2, 2) ^ gf_mul(a3, 3);
                    state[i + 3] = gf_mul(a0, 3) ^ a1 ^ a2 ^ gf_mul(a3, 2);
                }
            }
            add_round_key(&mut state, &self.round_keys[round]);
        }
        state
    }
}

// ---------------------------------------------------------------------------
// AES-256-GCM (SP 800-38D; 12-byte IV only, as the envelope requires)
// ---------------------------------------------------------------------------

fn ghash_mul(x: u128, h: u128) -> u128 {
    // Bit-reflected multiplication per SP 800-38D Algorithm 1.
    let mut z = 0u128;
    let mut v = h;
    for i in 0..128 {
        let bit = (x >> (127 - i)) & 1;
        if bit == 1 {
            z ^= v;
        }
        if v & 1 == 1 {
            v = (v >> 1) ^ 0xe1000000000000000000000000000000u128;
        } else {
            v >>= 1;
        }
    }
    z
}

fn ghash(h: u128, aad: &[u8], ciphertext: &[u8]) -> u128 {
    let mut y = 0u128;
    let process = |data: &[u8], y: &mut u128| {
        for chunk in data.chunks(16) {
            let mut block = [0u8; 16];
            block[..chunk.len()].copy_from_slice(chunk);
            *y = ghash_mul(*y ^ u128::from_be_bytes(block), h);
        }
    };
    process(aad, &mut y);
    process(ciphertext, &mut y);
    let len_block = ((aad.len() as u128) * 8) << 64 | ((ciphertext.len() as u128) * 8);
    y = ghash_mul(y ^ len_block, h);
    y
}

fn inc32(counter: &mut [u8; 16]) {
    let n =
        u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]).wrapping_add(1);
    counter[12..16].copy_from_slice(&n.to_be_bytes());
}

fn gcm_crypt(key: &[u8; 32], iv: &[u8; 12], input: &[u8]) -> Vec<u8> {
    let cipher = Aes256::new(key);
    let mut counter = [0u8; 16];
    counter[..12].copy_from_slice(iv);
    counter[15] = 1; // J0 = IV || 0^31 || 1; first block uses inc32(J0).
    inc32(&mut counter);
    let mut out = Vec::with_capacity(input.len());
    for chunk in input.chunks(16) {
        let keystream = cipher.encrypt_block(&counter);
        for (i, b) in chunk.iter().enumerate() {
            out.push(b ^ keystream[i]);
        }
        inc32(&mut counter);
    }
    out
}

fn gcm_tag(key: &[u8; 32], iv: &[u8; 12], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let cipher = Aes256::new(key);
    let h = u128::from_be_bytes(cipher.encrypt_block(&[0u8; 16]));
    let s = ghash(h, aad, ciphertext);
    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(iv);
    j0[15] = 1;
    let ej0 = cipher.encrypt_block(&j0);
    let tag = s ^ u128::from_be_bytes(ej0);
    tag.to_be_bytes()
}

/// AES-256-GCM seal → ciphertext||tag(16).
pub fn aes_gcm_seal(key: &[u8; 32], iv: &[u8; 12], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let mut out = gcm_crypt(key, iv, plaintext);
    out.extend_from_slice(&gcm_tag(key, iv, aad, &out.clone()));
    out
}

/// AES-256-GCM open; `ciphertext_and_tag` = ct||tag(16). None on mismatch.
pub fn aes_gcm_open(
    key: &[u8; 32],
    iv: &[u8; 12],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> Option<Vec<u8>> {
    if ciphertext_and_tag.len() < 16 {
        return None;
    }
    let (ct, tag) = ciphertext_and_tag.split_at(ciphertext_and_tag.len() - 16);
    let expected = gcm_tag(key, iv, aad, ct);
    // Constant-time-ish compare.
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= expected[i] ^ tag[i];
    }
    if diff != 0 {
        return None;
    }
    Some(gcm_crypt(key, iv, ct))
}

// ---------------------------------------------------------------------------
// openssl plumbing: raw-seed PEM reconstruction, Ed25519 sign, X25519 derive
// ---------------------------------------------------------------------------

fn pem_encode(label: &str, der: &[u8]) -> String {
    let b64 = BASE64.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

pub fn ed25519_private_pem(seed: &[u8; 32]) -> String {
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(seed);
    pem_encode("PRIVATE KEY", &der)
}

pub fn x25519_private_pem(seed: &[u8; 32]) -> String {
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x6e, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(seed);
    pem_encode("PRIVATE KEY", &der)
}

pub fn ed25519_public_pem(raw: &[u8; 32]) -> String {
    let mut der = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    der.extend_from_slice(raw);
    pem_encode("PUBLIC KEY", &der)
}

pub fn x25519_public_pem(raw: &[u8; 32]) -> String {
    let mut der = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x6e, 0x03, 0x21, 0x00,
    ];
    der.extend_from_slice(raw);
    pem_encode("PUBLIC KEY", &der)
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Result<Self, ApiError> {
        let dir = std::env::temp_dir().join(format!(
            "paperclip-{tag}-{}-{}",
            std::process::id(),
            b64url_encode(&crate::routes_tool_machine_signin::urandom_bytes(6).unwrap_or_default())
        ));
        std::fs::create_dir_all(&dir).map_err(|_| ApiError::internal("temp dir unavailable"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self(dir))
    }
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_private(path: &std::path::Path, pem: &str) -> Result<(), ApiError> {
    std::fs::write(path, pem).map_err(|_| ApiError::internal("temp write failed"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn run_openssl(args: &[&str]) -> Result<Vec<u8>, ApiError> {
    let out = std::process::Command::new("openssl")
        .args(args)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .map_err(|_| ApiError::validation("OpenSSL is required on the Paperclip runtime"))?;
    if !out.status.success() {
        return Err(ApiError::internal("openssl operation failed"));
    }
    Ok(out.stdout)
}

/// Ed25519 sign (raw input, per RFC 8032 via pkeyutl -rawin).
pub fn ed25519_sign(seed: &[u8; 32], message: &[u8]) -> Result<Vec<u8>, ApiError> {
    let dir = TempDir::new("cloud-sign")?;
    let key_path = dir.path("sign.pem");
    let msg_path = dir.path("msg.bin");
    write_private(&key_path, &ed25519_private_pem(seed))?;
    std::fs::write(&msg_path, message).map_err(|_| ApiError::internal("temp write failed"))?;
    let sig = run_openssl(&[
        "pkeyutl",
        "-sign",
        "-inkey",
        &key_path.to_string_lossy(),
        "-rawin",
        "-in",
        &msg_path.to_string_lossy(),
    ])?;
    if sig.len() != 64 {
        return Err(ApiError::internal("bad signature length"));
    }
    Ok(sig)
}

/// Ed25519 verify (raw input) via openssl pkeyutl -verify -rawin.
pub fn ed25519_verify(public_raw: &[u8; 32], message: &[u8], signature: &[u8]) -> bool {
    if signature.len() != 64 {
        return false;
    }
    let Ok(dir) = TempDir::new("cloud-verify") else {
        return false;
    };
    let pub_path = dir.path("pub.pem");
    let msg_path = dir.path("msg.bin");
    let sig_path = dir.path("sig.bin");
    if std::fs::write(&pub_path, ed25519_public_pem(public_raw)).is_err()
        || std::fs::write(&msg_path, message).is_err()
        || std::fs::write(&sig_path, signature).is_err()
    {
        return false;
    }
    let out = std::process::Command::new("openssl")
        .args([
            "pkeyutl",
            "-verify",
            "-pubin",
            "-inkey",
            &pub_path.to_string_lossy(),
            "-rawin",
            "-in",
            &msg_path.to_string_lossy(),
            "-sigfile",
            &sig_path.to_string_lossy(),
        ])
        .env("PATH", "/usr/bin:/bin")
        .output();
    matches!(out, Ok(o) if o.status.success())
}

/// Generate a raw 32-byte seed keypair for Ed25519 or X25519 via openssl;
/// returns (seed, public_raw).
pub fn generate_raw_keypair(algorithm: &str) -> Result<([u8; 32], [u8; 32]), ApiError> {
    let dir = TempDir::new("cloud-keygen")?;
    let key_path = dir.path("key.pem");
    let key_s = key_path.to_string_lossy().into_owned();
    let algo = if algorithm == "ed25519" {
        "ED25519"
    } else {
        "X25519"
    };
    run_openssl(&["genpkey", "-algorithm", algo, "-out", &key_s])?;
    let priv_pem = std::fs::read_to_string(&key_path)
        .map_err(|_| ApiError::internal("keygen output unreadable"))?;
    let der = pem_to_der(&priv_pem)?;
    if der.len() < 32 {
        return Err(ApiError::internal("bad key material"));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&der[der.len() - 32..]);
    let pub_pem = String::from_utf8(run_openssl(&["pkey", "-in", &key_s, "-pubout"])?)
        .map_err(|_| ApiError::internal("bad key output"))?;
    let pub_der = pem_to_der(&pub_pem)?;
    if pub_der.len() < 32 {
        return Err(ApiError::internal("bad key material"));
    }
    let mut public = [0u8; 32];
    public.copy_from_slice(&pub_der[pub_der.len() - 32..]);
    Ok((seed, public))
}

fn pem_to_der(pem: &str) -> Result<Vec<u8>, ApiError> {
    let b64: String = pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .concat();
    BASE64
        .decode(b64.trim())
        .map_err(|_| ApiError::internal("bad PEM"))
}

/// Derive the public raw half from a private seed (via openssl pkey -pubout).
pub fn public_from_private_seed(algorithm: &str, seed: &[u8; 32]) -> Result<[u8; 32], ApiError> {
    let dir = TempDir::new("cloud-pub")?;
    let key_path = dir.path("key.pem");
    let pem = if algorithm == "ed25519" {
        ed25519_private_pem(seed)
    } else {
        x25519_private_pem(seed)
    };
    write_private(&key_path, &pem)?;
    let pub_pem = String::from_utf8(run_openssl(&[
        "pkey",
        "-in",
        &key_path.to_string_lossy(),
        "-pubout",
    ])?)
    .map_err(|_| ApiError::internal("bad key output"))?;
    let pub_der = pem_to_der(&pub_pem)?;
    if pub_der.len() < 32 {
        return Err(ApiError::internal("bad key material"));
    }
    let mut public = [0u8; 32];
    public.copy_from_slice(&pub_der[pub_der.len() - 32..]);
    Ok(public)
}

/// X25519 ECDH: shared secret from (private seed, peer public raw).
pub fn x25519_derive(
    private_seed: &[u8; 32],
    peer_public_raw: &[u8; 32],
) -> Result<Vec<u8>, ApiError> {
    let dir = TempDir::new("cloud-ecdh")?;
    let priv_path = dir.path("priv.pem");
    let pub_path = dir.path("pub.pem");
    write_private(&priv_path, &x25519_private_pem(private_seed))?;
    std::fs::write(&pub_path, x25519_public_pem(peer_public_raw))
        .map_err(|_| ApiError::internal("temp write failed"))?;
    run_openssl(&[
        "pkeyutl",
        "-derive",
        "-inkey",
        &priv_path.to_string_lossy(),
        "-peerkey",
        &pub_path.to_string_lossy(),
    ])
}

// ---------------------------------------------------------------------------
// Sealed envelope (open side used by the claim callback; seal for tests)
// ---------------------------------------------------------------------------

pub const SEAL_ALGORITHM: &str = "X25519-HKDF-SHA256-A256GCM";

pub fn seal_aad(
    purpose: &str,
    instance_id: &str,
    environment: &str,
    provider: &str,
    profile: &str,
    scopes: &[String],
) -> Vec<u8> {
    let mut sorted = scopes.to_vec();
    sorted.sort();
    [
        "1",
        SEAL_ALGORITHM,
        purpose,
        instance_id,
        environment,
        provider,
        profile,
        &sorted.join(" "),
    ]
    .join("\n")
    .into_bytes()
}

fn envelope_key(
    shared: &[u8],
    epk_raw: &[u8; 32],
    recipient_raw: &[u8; 32],
    aad: &[u8],
    provider: &str,
    profile: &str,
) -> [u8; 32] {
    let mut salt = Vec::with_capacity(64);
    salt.extend_from_slice(epk_raw);
    salt.extend_from_slice(recipient_raw);
    let info: Vec<u8> = if provider == "google" && profile == "workspace.all" {
        Sha256::digest(aad).to_vec()
    } else {
        aad.to_vec()
    };
    let derived = hkdf_sha256(&salt, shared, &info, 32);
    let mut key = [0u8; 32];
    key.copy_from_slice(&derived);
    key
}

/// Open a sealed envelope with the recipient (instance seal) private seed.
/// Binding params must match the envelope exactly or this returns Err.
pub fn open_envelope(
    envelope: &serde_json::Value,
    seal_private_seed: &[u8; 32],
    instance_id: &str,
    environment: &str,
    provider: &str,
    profile: &str,
    scopes: &[String],
) -> Result<serde_json::Value, ApiError> {
    let bad =
        || ApiError::validation("Paperclip Cloud connector returned an invalid sealed credential");
    if envelope.get("alg").and_then(serde_json::Value::as_str) != Some(SEAL_ALGORITHM) {
        return Err(bad());
    }
    if envelope.get("provider").and_then(serde_json::Value::as_str) != Some(provider)
        || envelope.get("profile").and_then(serde_json::Value::as_str) != Some(profile)
    {
        return Err(bad());
    }
    let purpose = envelope
        .get("purpose")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(bad)?;
    let epk_raw_vec = b64url_decode(
        envelope
            .get("epk")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(bad)?,
    )?;
    if epk_raw_vec.len() != 32 {
        return Err(bad());
    }
    let mut epk_raw = [0u8; 32];
    epk_raw.copy_from_slice(&epk_raw_vec);
    let iv_vec = b64url_decode(
        envelope
            .get("iv")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(bad)?,
    )?;
    if iv_vec.len() != 12 {
        return Err(bad());
    }
    let mut iv = [0u8; 12];
    iv.copy_from_slice(&iv_vec);
    let ct = b64url_decode(
        envelope
            .get("ct")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(bad)?,
    )?;
    let recipient_raw = public_from_private_seed("x25519", seal_private_seed)?;
    let shared = x25519_derive(seal_private_seed, &epk_raw)?;
    let aad = seal_aad(purpose, instance_id, environment, provider, profile, scopes);
    let key = envelope_key(&shared, &epk_raw, &recipient_raw, &aad, provider, profile);
    let plaintext = aes_gcm_open(&key, &iv, &aad, &ct).ok_or_else(bad)?;
    serde_json::from_slice(&plaintext).map_err(|_| bad())
}

/// Seal a plaintext envelope for a recipient public raw half (tests +
/// future broker-client symmetry). Ephemeral seed supplied by caller.
#[allow(clippy::too_many_arguments)]
pub fn seal_envelope(
    plaintext: &[u8],
    recipient_public_raw: &[u8; 32],
    ephemeral_seed: &[u8; 32],
    purpose: &str,
    instance_id: &str,
    environment: &str,
    provider: &str,
    profile: &str,
    scopes: &[String],
    iv: &[u8; 12],
) -> Result<serde_json::Value, ApiError> {
    let epk_raw = public_from_private_seed("x25519", ephemeral_seed)?;
    let shared = x25519_derive(ephemeral_seed, recipient_public_raw)?;
    let aad = seal_aad(purpose, instance_id, environment, provider, profile, scopes);
    let key = envelope_key(
        &shared,
        &epk_raw,
        recipient_public_raw,
        &aad,
        provider,
        profile,
    );
    let ct = aes_gcm_seal(&key, iv, &aad, plaintext);
    Ok(serde_json::json!({
        "v": 1,
        "alg": SEAL_ALGORITHM,
        "purpose": purpose,
        "provider": provider,
        "profile": profile,
        "epk": b64url_encode(&epk_raw),
        "iv": b64url_encode(iv),
        "ct": b64url_encode(&ct),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    #[test]
    fn aes_block_fips197() {
        let key: [u8; 32] = [
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
            24, 25, 26, 27, 28, 29, 30, 31,
        ];
        let pt: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let ct = Aes256::new(&key).encrypt_block(&pt);
        assert_eq!(ct.to_vec(), unhex("8ea2b7ca516745bfeafc49904b496089"));
    }

    #[test]
    fn aes_g256_gcm_vector_zero() {
        let key = [0u8; 32];
        let iv = [0u8; 12];
        let pt = [0u8; 16];
        let out = aes_gcm_seal(&key, &iv, &[], &pt);
        assert_eq!(
            out,
            unhex("cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919")
        );
        let opened = aes_gcm_open(&key, &iv, &[], &out).expect("open");
        assert_eq!(opened, pt.to_vec());
    }

    #[test]
    fn aes_g256_gcm_vector_aad() {
        let mut key = [0u8; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = i as u8;
        }
        let iv: [u8; 12] = *b"123456789012";
        let out = aes_gcm_seal(&key, &iv, b"aad-test", b"hello paperclip world");
        assert_eq!(
            out,
            unhex("3c544a63816488fa19437a14ad4ef046285f2911219df8c49926e3f827dce51290b96ca232")
        );
        assert!(aes_gcm_open(&key, &iv, b"wrong-aad", &out).is_none());
    }

    #[test]
    fn hkdf_rfc5869_vector() {
        // RFC 5869 test case 1 (SHA-256).
        let ikm = vec![0x0bu8; 22];
        let salt = unhex("000102030405060708090a0b0c");
        let info = unhex("f0f1f2f3f4f5f6f7f8f9");
        let okm = hkdf_sha256(&salt, &ikm, &info, 42);
        assert_eq!(
            okm,
            unhex(
                "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
            )
        );
    }

    #[test]
    fn envelope_roundtrip_and_binding() {
        let (seal_seed, seal_pub) = generate_raw_keypair("x25519").expect("keygen");
        let (eph_seed, _) = generate_raw_keypair("x25519").expect("eph keygen");
        let plaintext = br#"{"accessToken":"tok","v":1}"#;
        let envelope = seal_envelope(
            plaintext,
            &seal_pub,
            &eph_seed,
            "initial",
            "inst_test",
            "test",
            "google",
            "gmail",
            &["scope.read".to_string()],
            &[7u8; 12],
        )
        .expect("seal");
        let opened = open_envelope(
            &envelope,
            &seal_seed,
            "inst_test",
            "test",
            "google",
            "gmail",
            &["scope.read".to_string()],
        )
        .expect("open");
        assert_eq!(
            opened
                .get("accessToken")
                .and_then(serde_json::Value::as_str),
            Some("tok")
        );
        // Wrong scope binding must fail.
        assert!(
            open_envelope(
                &envelope,
                &seal_seed,
                "inst_test",
                "test",
                "google",
                "gmail",
                &["scope.other".to_string()],
            )
            .is_err()
        );
    }

    #[test]
    fn ed25519_verify_roundtrip() {
        let (seed, public) = generate_raw_keypair("ed25519").expect("keygen");
        let sig = ed25519_sign(&seed, b"hello").expect("sign");
        assert!(ed25519_verify(&public, b"hello", &sig));
        assert!(!ed25519_verify(&public, b"hellp", &sig));
        let mut bad = sig.clone();
        bad[0] ^= 1;
        assert!(!ed25519_verify(&public, b"hello", &bad));
    }

    #[test]
    fn ed25519_sign_deterministic_shape() {
        let (seed, _public) = generate_raw_keypair("ed25519").expect("keygen");
        let sig = ed25519_sign(&seed, b"hello").expect("sign");
        assert_eq!(sig.len(), 64);
        let sig2 = ed25519_sign(&seed, b"hello").expect("sign2");
        assert_eq!(sig, sig2);
    }
}
