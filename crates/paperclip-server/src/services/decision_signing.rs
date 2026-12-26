//! Decision spec signing: HMAC-SHA256 over a canonical-JSON spec
//! (Phase 10 contract section S2.2; upstream
//! `server/src/services/decision-signing.ts`).
//!
//! Secret resolution is pinned: env
//! `PAPERCLIP_DECISION_SIGNING_SECRET` (trimmed, >= 32 chars else
//! boot fail; unset/empty falls through to file), else
//! `<paperclip_home>/secrets/decision-signing.key` (sibling of
//! `master.key`), generated as 32 random bytes base64, published
//! 0600-tmp + hardlink so a racing creator's key wins. The HMAC
//! key is the secret UTF-8 string. Permissions posture is the
//! Rust best-effort tighten (recorded divergence vs upstream
//! fail-loud owner/mode checks, consistent with
//! `services/secrets.rs`).
//!
//! INT boot wiring (contract expectation): resolve once
//! fail-fast at startup and store the `String` on `AppState` as
//! `decision_signing_secret` (never a OnceLock); this module
//! stays pure of `AppState` so the wiring is one call site.

use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

const VERSION: &str = "decision-spec-v1";
const MIN_SECRET_LENGTH: usize = 32;
pub const ENV_VAR: &str = "PAPERCLIP_DECISION_SIGNING_SECRET";

#[derive(Debug, Clone, thiserror::Error)]
pub enum SigningError {
    #[error(
        "PAPERCLIP_DECISION_SIGNING_SECRET must be at least {MIN_SECRET_LENGTH} characters when set (unset it to use an auto-generated key)"
    )]
    ShortEnvSecret,
    #[error(
        "invalid signing key at {path} (must be at least {MIN_SECRET_LENGTH} characters); remove the file to regenerate it or set the secret in the environment"
    )]
    InvalidKeyFile { path: String },
    #[error("decision signing key file not found at {0}")]
    KeyFileNotFound(String),
    #[error("failed to load decision signing key: {0}")]
    Io(String),
}

pub type SigningResult<T> = Result<T, SigningError>;

/// `<home>/secrets/decision-signing.key` (sibling of `master.key`).
pub fn decision_signing_key_path(home: &Path) -> PathBuf {
    home.join("secrets").join("decision-signing.key")
}

/// Resolve the signing secret: a trimmed non-empty env value wins
/// (>= 32 chars or `ShortEnvSecret`); otherwise the key file is
/// loaded, or created when `allow_create` (upstream
/// `resolveDecisionSigningSecret`).
pub fn resolve_decision_signing_secret(
    env_value: Option<&str>,
    key_path: &Path,
    allow_create: bool,
) -> SigningResult<String> {
    if let Some(raw) = env_value.map(str::trim).filter(|v| !v.is_empty()) {
        if raw.chars().count() < MIN_SECRET_LENGTH {
            return Err(SigningError::ShortEnvSecret);
        }
        return Ok(raw.to_owned());
    }
    if allow_create {
        load_or_create_key_file(key_path)
    } else {
        match read_key_file(key_path) {
            Some(existing) => existing,
            None => Err(SigningError::KeyFileNotFound(
                key_path.display().to_string(),
            )),
        }
    }
}

/// The secret that is kept in this file, made when there is none.
pub fn kept_secret(path: &Path) -> SigningResult<String> {
    load_or_create_key_file(path)
}

fn read_key_file(path: &Path) -> Option<SigningResult<String>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            tighten_permissions(path, 0o600);
            let existing = raw.trim();
            if existing.chars().count() < MIN_SECRET_LENGTH {
                return Some(Err(SigningError::InvalidKeyFile {
                    path: path.display().to_string(),
                }));
            }
            Some(Ok(existing.to_owned()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => Some(Err(SigningError::Io(err.to_string()))),
    }
}

fn load_or_create_key_file(path: &Path) -> SigningResult<String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    // Dir 0700-attempt (best effort, recorded divergence).
    let _ = std::fs::create_dir_all(parent);
    tighten_permissions(parent, 0o700);
    if let Some(existing) = read_key_file(path) {
        return existing;
    }
    let mut generated = [0u8; 32];
    getrandom::fill(&mut generated)
        .map_err(|_| SigningError::Io("failed to generate decision signing key".to_owned()))?;
    let encoded = B64.encode(generated);
    let mut suffix = [0u8; 6];
    getrandom::fill(&mut suffix)
        .map_err(|_| SigningError::Io("failed to generate decision signing key".to_owned()))?;
    let suffix_hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let tmp_path = parent.join(format!(
        "{}.{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("decision-signing.key"),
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
        return Err(SigningError::Io(err.to_string()));
    }
    // Publish only a complete key: a hard link is atomic and never
    // replaces a key another process created first.
    let link_result = std::fs::hard_link(&tmp_path, path);
    let _ = std::fs::remove_file(&tmp_path);
    match link_result {
        Ok(()) => {
            tighten_permissions(path, 0o600);
            Ok(encoded)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => read_key_file(path)
            .unwrap_or_else(|| {
                Err(SigningError::Io(
                    "decision signing key vanished during publish".to_owned(),
                ))
            }),
        Err(err) => Err(SigningError::Io(err.to_string())),
    }
}

/// Best-effort mode tightening (Rust precedent, `secrets.rs:292`).
fn tighten_permissions(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path)
            && meta.permissions().mode() & 0o777 != mode & 0o777
        {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

/// Manual recursive key-sorted canonical JSON (upstream
/// `canonical`): object keys sorted, arrays in order, scalars via
/// JSON encoding. Numbers/strings only appear in signed specs by
/// contract construction (no float-key ambiguity).
pub fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let parts: Vec<String> = entries
                .iter()
                .map(|(key, item)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_json(item)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_owned()),
    }
}

type HmacSha256 = Hmac<Sha256>;

fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(data);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `decision-spec-v1.<hex hmac>` over `{VERSION}:{canonical}` with
/// the secret UTF-8 string as the HMAC key.
pub fn sign_decision_spec(secret: &str, spec: &serde_json::Value) -> String {
    let message = format!("{VERSION}:{}", canonical_json(spec));
    format!(
        "{VERSION}.{}",
        hmac_sha256_hex(secret.as_bytes(), message.as_bytes())
    )
}

/// Length-checked constant-time verification.
pub fn verify_decision_spec(secret: &str, spec: &serde_json::Value, signature: &str) -> bool {
    let expected = sign_decision_spec(secret, spec);
    expected.len() == signature.len() && bool::from(expected.as_bytes().ct_eq(signature.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "paperclip-decision-signing-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp home");
        dir
    }

    #[test]
    fn canonical_sorts_keys_recursively() {
        let value = json!({"b": 1, "a": {"d": [3, {"z": 1, "y": 2}], "c": true}});
        assert_eq!(
            canonical_json(&value),
            "{\"a\":{\"c\":true,\"d\":[3,{\"y\":2,\"z\":1}]},\"b\":1}"
        );
        // Key order in the source object does not change the form.
        let reordered = json!({"a": {"c": true, "d": [3, {"y": 2, "z": 1}]}, "b": 1});
        assert_eq!(canonical_json(&value), canonical_json(&reordered));
    }

    #[test]
    fn sign_verify_round_trip_and_tamper_fails() {
        let secret = "s".repeat(32);
        let spec = json!({
            "decisionId": "d-1",
            "options": [{"id": "yes", "label": "Yes", "effects": []}],
            "targetSnapshots": {"i-1": {"status": "todo"}},
        });
        let signature = sign_decision_spec(&secret, &spec);
        assert!(signature.starts_with("decision-spec-v1."));
        assert_eq!(signature.len(), "decision-spec-v1.".len() + 64);
        assert!(verify_decision_spec(&secret, &spec, &signature));

        let tampered = json!({
            "decisionId": "d-1",
            "options": [{"id": "no", "label": "No", "effects": []}],
            "targetSnapshots": {"i-1": {"status": "todo"}},
        });
        assert!(!verify_decision_spec(&secret, &tampered, &signature));
        assert!(!verify_decision_spec(
            &secret,
            &spec,
            "decision-spec-v1.short"
        ));
        assert!(!verify_decision_spec(&"x".repeat(32), &spec, &signature));
    }

    #[test]
    fn short_env_secret_is_boot_error() {
        let home = temp_home("short-env");
        let path = decision_signing_key_path(&home);
        let err = resolve_decision_signing_secret(Some("too-short"), &path, true)
            .expect_err("short env must fail");
        assert!(matches!(err, SigningError::ShortEnvSecret));
        // Whitespace-only env falls through to the file.
        assert!(resolve_decision_signing_secret(Some("   "), &path, true).is_ok());
    }

    #[test]
    fn file_created_0600_reused_and_env_continuity() {
        let home = temp_home("file");
        let path = decision_signing_key_path(&home);
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("decision-signing.key")
        );
        let first = resolve_decision_signing_secret(None, &path, true).expect("create");
        assert!(first.chars().count() >= MIN_SECRET_LENGTH);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("key file")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "key file must be 0600");
        }
        let second = resolve_decision_signing_secret(None, &path, true).expect("reuse");
        assert_eq!(first, second);

        // A pre-existing file wins over generation (hardlink race outcome).
        let raced = temp_home("race");
        let race_path = decision_signing_key_path(&raced);
        std::fs::create_dir_all(race_path.parent().expect("parent")).expect("dir");
        let planted = "p".repeat(40);
        std::fs::write(&race_path, &planted).expect("plant");
        assert_eq!(
            resolve_decision_signing_secret(None, &race_path, true).expect("planted"),
            planted
        );

        // Env-after-file continuity: a spec signed under the file
        // secret verifies when the same material arrives via env.
        let spec = json!({"decisionId": "d-9", "options": [], "targetSnapshots": {}});
        let signature = sign_decision_spec(&first, &spec);
        let via_env = resolve_decision_signing_secret(Some(&first), &path, true).expect("env");
        assert!(verify_decision_spec(&via_env, &spec, &signature));

        // allow_create=false on a missing file errors loudly.
        let missing = decision_signing_key_path(&temp_home("missing"));
        assert!(matches!(
            resolve_decision_signing_secret(None, &missing, false),
            Err(SigningError::KeyFileNotFound(_))
        ));
    }
}
