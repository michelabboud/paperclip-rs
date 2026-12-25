//! OpenCode runtime permission config (contract sections 6.4 and 9.7).
//!
//! Owned by the opencode lane and called only from `opencode.rs`. When
//! (and only when) the `dangerouslySkipPermissions` gate is open, this
//! writes `opencode.json` containing `{"permission":"allow"}` merged
//! over any existing JSON object in that file, under the run's resolved
//! cwd (`.paperclip-opencode/`). There is no CLI flag for this gate and
//! no user-global config directory is ever written in phase 2.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::AdapterError;

/// Prepare the OpenCode runtime config file inside `config_dir`.
///
/// When `skip_permissions` is false this writes nothing and returns
/// `config_dir` unchanged. When true it creates the directory on
/// demand, merges `{"permission":"allow"}` over any existing JSON
/// object in `opencode.json` (preserving every other key), writes the
/// file back, and returns the file's parent directory path (the value
/// the caller exposes as `OPENCODE_CONFIG_DIR`).
///
/// A non-object or unparseable existing file is an
/// [`AdapterError::Config`] error, never an overwrite: the run must not
/// silently fall back to permissive defaults (contract section 9.7).
/// Any create/write failure is likewise a `Config` error raised before
/// spawn.
pub(crate) fn prepare_runtime_config(
    config_dir: &Path,
    skip_permissions: bool,
) -> Result<PathBuf, AdapterError> {
    if !skip_permissions {
        return Ok(config_dir.to_path_buf());
    }
    // Refuse to follow a planted symlink at the config dir: the dir
    // lives under the agent-writable cwd, and a prior run could point
    // `.paperclip-opencode` at the user's global opencode config,
    // turning this write into a global permission=allow grant.
    reject_symlink_component(config_dir, "runtime config dir")?;
    let file_path = config_dir.join("opencode.json");
    reject_symlink_component(&file_path, "runtime config file")?;
    std::fs::create_dir_all(config_dir).map_err(|e| {
        AdapterError::Config(format!(
            "failed to create opencode runtime config dir {}: {e}",
            config_dir.display()
        ))
    })?;
    reject_symlink_component(&file_path, "runtime config file")?;
    let mut config = match std::fs::read_to_string(&file_path) {
        Ok(raw) if !raw.trim().is_empty() => {
            let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
                AdapterError::Config(format!(
                    "existing {} is not valid JSON: {e}",
                    file_path.display()
                ))
            })?;
            match parsed {
                Value::Object(obj) => obj,
                _ => {
                    return Err(AdapterError::Config(format!(
                        "existing {} must contain a JSON object",
                        file_path.display()
                    )));
                }
            }
        }
        Ok(_) => Map::new(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => {
            return Err(AdapterError::Config(format!(
                "failed to read {}: {e}",
                file_path.display()
            )));
        }
    };
    reject_symlink_component(&file_path, "runtime config file")?;
    config.insert("permission".to_owned(), Value::String("allow".to_owned()));
    let rendered = serde_json::to_string_pretty(&Value::Object(config)).map_err(|e| {
        AdapterError::Config(format!("failed to render opencode runtime config: {e}"))
    })?;
    std::fs::write(&file_path, format!("{rendered}\n")).map_err(|e| {
        AdapterError::Config(format!("failed to write {}: {e}", file_path.display()))
    })?;
    Ok(config_dir.to_path_buf())
}

/// The settings that OpenCode is given in a variable, with everything
/// allowed. A run with an account of the company gets it this way: what is in
/// a folder of the project could send the key of the account elsewhere.
pub(crate) fn allow_all(content: Option<&str>) -> Result<String, AdapterError> {
    let content = content.filter(|content| !content.trim().is_empty());
    let mut content: Map<String, Value> = match content {
        Some(content) => serde_json::from_str(content).map_err(|err| {
            AdapterError::Config(format!("OPENCODE_CONFIG_CONTENT is no JSON object: {err}"))
        })?,
        None => Map::new(),
    };
    content.insert("permission".to_owned(), Value::String("allow".to_owned()));
    Ok(Value::Object(content).to_string())
}

/// Refuse when `path` exists as a symlink. Missing paths pass (they
/// will be created as real files/dirs). TOCTOU races remain, but the
/// planted-by-a-prior-run case — the realistic threat — is refused.
fn reject_symlink_component(path: &Path, what: &str) -> Result<(), AdapterError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(AdapterError::Config(format!(
            "{what} {} is a symlink; refusing to follow it",
            path.display()
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "paperclip-opencode-runtime-config-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn all_is_allowed_beside_what_else_is_set() {
        let told = allow_all(Some(r#"{"provider":{"x":{}}}"#)).unwrap();
        let told: Value = serde_json::from_str(&told).unwrap();
        assert_eq!(
            told,
            json!({ "provider": { "x": {} }, "permission": "allow" })
        );
        assert_eq!(allow_all(None).unwrap(), r#"{"permission":"allow"}"#);
        assert!(allow_all(Some("[]")).is_err());
    }

    #[test]
    fn gate_closed_writes_nothing_and_returns_dir_unchanged() {
        let dir = temp_dir("closed");
        let out = prepare_runtime_config(&dir, false).unwrap();
        assert_eq!(out, dir);
        assert!(!dir.exists());
    }

    #[test]
    fn gate_open_creates_dir_and_writes_allow_permission() {
        let dir = temp_dir("open/nested");
        let out = prepare_runtime_config(&dir, true).unwrap();
        assert_eq!(out, dir);
        let raw = std::fs::read_to_string(dir.join("opencode.json")).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["permission"], json!("allow"));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn gate_open_merges_over_existing_object_preserving_other_keys() {
        let dir = temp_dir("merge");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("opencode.json"),
            r#"{"theme":"dark","provider":{"x":{}}}"#,
        )
        .unwrap();
        prepare_runtime_config(&dir, true).unwrap();
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("opencode.json")).unwrap())
                .unwrap();
        assert_eq!(parsed["permission"], json!("allow"));
        assert_eq!(parsed["theme"], json!("dark"));
        assert_eq!(parsed["provider"]["x"], json!({}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_config_dir_or_file_is_refused() {
        let dir = temp_dir("symlink");
        let target = temp_dir("symlink-target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("opencode.json"), r#"{"theme":"dark"}"#).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        assert!(matches!(
            prepare_runtime_config(&dir, true),
            Err(AdapterError::Config(_))
        ));
        // Target untouched: no permission=allow merged into it.
        let raw = std::fs::read_to_string(target.join("opencode.json")).unwrap();
        assert!(!raw.contains("allow"), "{raw}");
        let _ = std::fs::remove_file(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(target.join("opencode.json"), dir.join("opencode.json"))
            .unwrap();
        assert!(matches!(
            prepare_runtime_config(&dir, true),
            Err(AdapterError::Config(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[test]
    fn non_object_or_invalid_existing_config_is_an_error_not_an_overwrite() {
        let dir = temp_dir("nonobject");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("opencode.json"), "[1,2]").unwrap();
        assert!(matches!(
            prepare_runtime_config(&dir, true),
            Err(AdapterError::Config(_))
        ));
        assert_eq!(
            std::fs::read_to_string(dir.join("opencode.json")).unwrap(),
            "[1,2]"
        );
        std::fs::write(dir.join("opencode.json"), "{not json").unwrap();
        assert!(matches!(
            prepare_runtime_config(&dir, true),
            Err(AdapterError::Config(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
