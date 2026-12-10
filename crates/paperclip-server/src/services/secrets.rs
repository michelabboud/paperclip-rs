//! Secrets encryption: the `local_encrypted` provider (Phase 1.5).
//!
//! Parity with upstream `server/src/secrets/local-encrypted-provider.ts`:
//! master-key material is parsed in tiers (64-char hex, 32-byte base64,
//! raw 32-byte string); an env override (`PAPERCLIP_SECRETS_MASTER_KEY`)
//! wins, otherwise `<home>/secrets/master.key` is loaded or auto-created
//! with 0600 permissions. One deliberate deviation: upstream encrypts
//! directly under the master key and stores iv/tag/ciphertext as
//! separate base64 fields; here the AES-256-GCM key is HKDF-SHA256
//! derived (salt = 32 zero bytes, info `paperclip-rs/secrets/v1`) and
//! the stored form is a single base64 blob `nonce || ciphertext||tag`.
//! Error messages never carry key material or plaintext.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::config::Config;

/// HKDF info separating the secrets encryption key from any other
/// key derived from the same master key.
const HKDF_INFO: &[u8] = b"paperclip-rs/secrets/v1";
const NONCE_LEN: usize = 12;
const KEY_FILE_NAME: &str = "master.key";

#[derive(Debug, Clone, thiserror::Error)]
pub enum SecretError {
    #[error(
        "invalid secrets master key: expected 32-byte base64, 64-char hex, or raw 32-char string"
    )]
    InvalidMasterKey,
    #[error(
        "secrets master key file is invalid: expected 32-byte base64, 64-char hex, or raw 32-char string"
    )]
    InvalidKeyFile,
    #[error("{0}")]
    Io(String),
    #[error("secret encryption failed")]
    EncryptionFailed,
    #[error("secret decryption failed")]
    DecryptionFailed,
    #[error("stored secret ciphertext is malformed")]
    InvalidCiphertext,
    #[error("unsupported secrets provider {0:?} in Phase 1.5 (only local_encrypted is available)")]
    UnsupportedProvider(String),
}

pub type SecretResult<T> = Result<T, SecretError>;

/// Encryption boundary for managed secret values. Implementations store
/// only opaque ciphertext strings; plaintext exists only transiently.
pub trait SecretProvider: Send + Sync {
    /// Encrypt under a context bound to the immutable `company_id`:
    /// ciphertext minted for one company cannot be decrypted under
    /// another (AES-GCM AAD), even if the ciphertext is transplanted.
    fn encrypt(&self, company_id: &str, plaintext: &str) -> SecretResult<String>;
    fn decrypt(&self, company_id: &str, stored: &str) -> SecretResult<String>;
}

/// Additional authenticated data binding a ciphertext to its company.
fn aad(company_id: &str) -> String {
    format!("paperclip-rs/secrets/v1/company:{company_id}")
}

/// `local_encrypted` provider: AES-256-GCM under an HKDF-derived key.
pub struct LocalEncryptedProvider {
    /// HKDF-derived AES-256 key (never the raw master key itself).
    key: [u8; 32],
}

impl LocalEncryptedProvider {
    /// Build from raw 32-byte master-key material, deriving the AES key.
    pub fn from_master_key(master: &[u8; 32]) -> Self {
        let derived = hkdf_sha256(&[0u8; 32], master, HKDF_INFO, 32);
        let mut key = [0u8; 32];
        key.copy_from_slice(&derived[..32]);
        Self { key }
    }

    /// Load the master key from `env_key` when set, else from (or create
    /// at) `<home>/secrets/master.key`, mirroring upstream
    /// `loadOrCreateMasterKey` auto-create semantics.
    pub fn load_or_create(home: &Path, env_key: Option<&str>) -> SecretResult<Self> {
        if let Some(raw) = env_key.map(str::trim).filter(|v| !v.is_empty()) {
            let master = decode_master_key(raw).ok_or(SecretError::InvalidMasterKey)?;
            return Ok(Self::from_master_key(&master));
        }
        let master = load_or_create_key_file(&home.join("secrets").join(KEY_FILE_NAME))?;
        Ok(Self::from_master_key(&master))
    }
}

impl SecretProvider for LocalEncryptedProvider {
    fn encrypt(&self, company_id: &str, plaintext: &str) -> SecretResult<String> {
        let key = Key::<Aes256Gcm>::try_from(self.key.as_slice())
            .map_err(|_| SecretError::EncryptionFailed)?;
        let cipher = Aes256Gcm::new(&key);
        let mut nonce_bytes = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce_bytes).map_err(|_| SecretError::EncryptionFailed)?;
        let aad = aad(company_id);
        let ciphertext = cipher
            .encrypt(
                &Nonce::try_from(nonce_bytes.as_slice())
                    .map_err(|_| SecretError::EncryptionFailed)?,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| SecretError::EncryptionFailed)?;
        let mut stored = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        stored.extend_from_slice(&nonce_bytes);
        stored.extend_from_slice(&ciphertext);
        Ok(B64.encode(stored))
    }

    fn decrypt(&self, company_id: &str, stored: &str) -> SecretResult<String> {
        let raw = B64
            .decode(stored.trim())
            .map_err(|_| SecretError::InvalidCiphertext)?;
        // Need at least a nonce plus the 16-byte GCM tag.
        if raw.len() < NONCE_LEN + 16 {
            return Err(SecretError::InvalidCiphertext);
        }
        let (nonce_bytes, ciphertext) = raw.split_at(NONCE_LEN);
        let key = Key::<Aes256Gcm>::try_from(self.key.as_slice())
            .map_err(|_| SecretError::DecryptionFailed)?;
        let cipher = Aes256Gcm::new(&key);
        let nonce = Nonce::try_from(nonce_bytes).map_err(|_| SecretError::InvalidCiphertext)?;
        let aad = aad(company_id);
        let plaintext = cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| SecretError::DecryptionFailed)?;
        String::from_utf8(plaintext).map_err(|_| SecretError::DecryptionFailed)
    }
}

/// Provider selection for Phase 1.5: only `local_encrypted` exists.
/// `Config` carries no provider field yet, so the env var is consulted
/// directly: unset or `local_encrypted` selects the local provider, any
/// other value is an explicit unsupported-provider error.
pub fn provider_from_config(config: &Config) -> SecretResult<Arc<dyn SecretProvider>> {
    if let Some(name) = std::env::var("PAPERCLIP_SECRETS_PROVIDER")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        && name != "local_encrypted"
    {
        return Err(SecretError::UnsupportedProvider(name));
    }
    let provider = LocalEncryptedProvider::load_or_create(
        &config.paperclip_home,
        config.secrets_master_key.as_deref(),
    )?;
    Ok(Arc::new(provider))
}

static GLOBAL_PROVIDER: OnceLock<Result<Arc<dyn SecretProvider>, SecretError>> = OnceLock::new();

/// Process-wide provider, initialized once from the first `config`
/// seen. Initialization failure is cached and returned to every caller
/// (routes map it to 500) instead of panicking.
pub fn global_provider(config: &Config) -> SecretResult<Arc<dyn SecretProvider>> {
    match GLOBAL_PROVIDER.get_or_init(|| provider_from_config(config)) {
        Ok(provider) => Ok(provider.clone()),
        Err(err) => Err(err.clone()),
    }
}

/// Best-effort secret-access-event funnel (Phase 16 X2 pin 3):
/// records one event through the store and swallows store
/// errors, mirroring upstream's `.catch` posture and the
/// existing `touch_secret_resolved` best-effort at the resolve
/// route. Callers must never put a plaintext value, ciphertext,
/// fingerprint, or raw error string in any event field:
/// `error_code` is the fixed subset (`provider_error` for a
/// decrypt failure, `version_missing` for an unavailable pinned
/// version) and `outcome` is `success` or `failure` this slice.
pub async fn record_secret_access_event(
    store: &paperclip_db::Store,
    event: paperclip_db::NewSecretAccessEvent,
) {
    let _ = store.record_secret_access_event(&event).await;
}

// -- master key material ----------------------------------------------------

/// Parse master-key material in upstream tier order: 64-char hex,
/// base64 decoding to exactly 32 bytes, raw 32-byte string.
pub(crate) fn decode_master_key(raw: &str) -> Option<[u8; 32]> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut key = [0u8; 32];
        for (i, pair) in trimmed.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let hex = std::str::from_utf8(pair).ok()?;
            key[i] = u8::from_str_radix(hex, 16).ok()?;
        }
        return Some(key);
    }
    if let Ok(decoded) = B64.decode(trimmed)
        && decoded.len() == 32
    {
        let mut key = [0u8; 32];
        key.copy_from_slice(&decoded);
        return Some(key);
    }
    if trimmed.len() == 32 {
        let mut key = [0u8; 32];
        key.copy_from_slice(trimmed.as_bytes());
        return Some(key);
    }
    None
}

/// Whether `raw` parses as master-key material in any supported
/// tier. For config validation by other lanes.
pub(crate) fn master_key_valid(raw: &str) -> bool {
    decode_master_key(raw).is_some()
}

fn key_file_error(context: &str, err: &std::io::Error) -> SecretError {
    SecretError::Io(format!("{context}: {err}"))
}

/// Load `<path>` or auto-create it. Creation publishes through a
/// `0600` temp file hard-linked into place (upstream semantics): a
/// racing creator's key wins and this caller re-reads it, so two
/// processes never end up with different master keys.
fn load_or_create_key_file(path: &Path) -> SecretResult<[u8; 32]> {
    if path.exists() {
        return read_key_file(path);
    }
    let parent: PathBuf = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent)
        .map_err(|e| key_file_error("failed to create secrets directory", &e))?;

    let mut generated = [0u8; 32];
    getrandom::fill(&mut generated)
        .map_err(|_| SecretError::Io("failed to generate secrets master key".to_owned()))?;
    let encoded = B64.encode(generated);

    let mut suffix = [0u8; 6];
    getrandom::fill(&mut suffix)
        .map_err(|_| SecretError::Io("failed to generate secrets master key".to_owned()))?;
    let suffix_hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let tmp_path = parent.join(format!(
        "{}.{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(KEY_FILE_NAME),
        std::process::id(),
        suffix_hex
    ));
    let write_tmp = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(encoded.as_bytes())?;
        file.flush()
    })();
    if let Err(err) = write_tmp {
        return Err(key_file_error("failed to write secrets master key", &err));
    }
    let link_result = std::fs::hard_link(&tmp_path, path);
    let _ = std::fs::remove_file(&tmp_path);
    match link_result {
        Ok(()) => Ok(generated),
        // A competitor published first (or the file appeared): their
        // key is authoritative now.
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => read_key_file(path),
        Err(err) => Err(key_file_error("failed to publish secrets master key", &err)),
    }
}

fn read_key_file(path: &Path) -> SecretResult<[u8; 32]> {
    tighten_key_file_permissions(path);
    let raw = std::fs::read_to_string(path)
        .map_err(|e| key_file_error("failed to read secrets master key file", &e))?;
    decode_master_key(&raw).ok_or(SecretError::InvalidKeyFile)
}

/// Best-effort 0600 tightening, upstream parity. Never fails the load:
/// permission problems surface in health checks, not on the hot path.
fn tighten_key_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path)
            && meta.permissions().mode() & 0o077 != 0
        {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

// -- HKDF-SHA256 (RFC 5869, manual extract+expand over hmac+sha2) -----------

type HmacSha256 = Hmac<Sha256>;

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    // HMAC accepts keys of any length; new_from_slice cannot fail here,
    // but stay total instead of expecting.
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], len: usize) -> Vec<u8> {
    let prk = hmac_sha256(salt, ikm);
    let mut okm = Vec::with_capacity(len);
    let mut t: Vec<u8> = Vec::new();
    let mut counter: u8 = 1;
    while okm.len() < len {
        let mut data = t.clone();
        data.extend_from_slice(info);
        data.push(counter);
        t = hmac_sha256(&prk, &data);
        okm.extend_from_slice(&t);
        counter = counter.wrapping_add(1);
    }
    okm.truncate(len);
    okm
}

#[cfg(test)]
mod tests {
    use super::*;

    fn master(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    const COMPANY_A: &str = "company-a";
    const COMPANY_B: &str = "company-b";

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let provider = LocalEncryptedProvider::from_master_key(&master(7));
        let stored = provider
            .encrypt(COMPANY_A, "s3cret-value")
            .expect("encrypt");
        assert!(!stored.contains("s3cret-value"));
        let plain = provider.decrypt(COMPANY_A, &stored).expect("decrypt");
        assert_eq!(plain, "s3cret-value");
        // Random nonce: same plaintext encrypts differently each time.
        let again = provider
            .encrypt(COMPANY_A, "s3cret-value")
            .expect("encrypt again");
        assert_ne!(stored, again);
    }

    #[test]
    fn wrong_company_fails() {
        // AAD binds ciphertext to its company: transplanting company
        // A's ciphertext under company B must fail even with the
        // correct master key.
        let provider = LocalEncryptedProvider::from_master_key(&master(7));
        let stored = provider
            .encrypt(COMPANY_A, "s3cret-value")
            .expect("encrypt");
        assert_eq!(
            provider.decrypt(COMPANY_A, &stored).expect("decrypt"),
            "s3cret-value"
        );
        assert!(provider.decrypt(COMPANY_B, &stored).is_err());
    }

    #[test]
    fn wrong_key_fails() {
        let provider = LocalEncryptedProvider::from_master_key(&master(7));
        let other = LocalEncryptedProvider::from_master_key(&master(9));
        let stored = provider
            .encrypt(COMPANY_A, "s3cret-value")
            .expect("encrypt");
        assert!(other.decrypt(COMPANY_A, &stored).is_err());
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let provider = LocalEncryptedProvider::from_master_key(&master(7));
        let mut raw = B64
            .decode(
                provider
                    .encrypt(COMPANY_A, "s3cret-value")
                    .expect("encrypt"),
            )
            .unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        assert!(provider.decrypt(COMPANY_A, &B64.encode(raw)).is_err());
        assert!(provider.decrypt(COMPANY_A, "not base64!!").is_err());
        assert!(provider.decrypt(COMPANY_A, "").is_err());
    }

    #[test]
    fn hkdf_rfc5869_case_1() {
        // RFC 5869 Test Case 1 (SHA-256): IKM 22x0x0b, salt 0x00..0x0c,
        // info 0xf0..0xf9, L=42.
        let ikm = [0x0bu8; 22];
        let salt: Vec<u8> = (0u8..=12).collect();
        let info: Vec<u8> = (0xf0u8..=0xf9).collect();
        let okm = hkdf_sha256(&salt, &ikm, &info, 42);
        let expected = hex_bytes(
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf3\
             4007208d5b887185865",
        );
        assert_eq!(okm, expected);
    }

    #[test]
    fn master_key_tiers_parse() {
        let raw32 = *b"01234567890123456789012345678901";
        // Raw 32-char tier.
        assert_eq!(
            decode_master_key("01234567890123456789012345678901"),
            Some(raw32)
        );
        // 64-char hex tier.
        let hexed: String = raw32.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(decode_master_key(&hexed), Some(raw32));
        // Base64-of-32 tier.
        assert_eq!(decode_master_key(&B64.encode(raw32)), Some(raw32));
        // Anything else is refused.
        assert_eq!(decode_master_key("too-short"), None);
        assert!(master_key_valid("01234567890123456789012345678901"));
        assert!(!master_key_valid("too-short"));
        assert_eq!(decode_master_key(&B64.encode([1u8; 16])), None);
    }

    #[test]
    fn load_or_create_file_roundtrip_and_perms() {
        let dir = std::env::temp_dir().join(format!(
            "paperclip-secrets-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let first = LocalEncryptedProvider::load_or_create(&dir, None).expect("create");
        let key_path = dir.join("secrets").join("master.key");
        assert!(key_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Second load reads the same key back: ciphertext decrypts.
        let second = LocalEncryptedProvider::load_or_create(&dir, None).expect("reload");
        let stored = first.encrypt(COMPANY_A, "persisted").expect("encrypt");
        assert_eq!(
            second.decrypt(COMPANY_A, &stored).expect("decrypt"),
            "persisted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        cleaned
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
            .collect()
    }
}
