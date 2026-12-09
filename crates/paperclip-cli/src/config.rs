//! Path resolution, instance config, context profiles and onboarding writes.
//!
//! Layout (ARCHITECTURE.md "Config and data dirs"): home defaults to
//! `~/.paperclip-rs` (or `$PAPERCLIP_HOME`); the default instance lives at
//! `<home>/instances/default/` with `config.json`, `.env` and
//! `secrets/master.key`. `-d/--data-dir` instead names an instance directory
//! directly. The user-level context store is `<home>/context.json`.

use anyhow::Context as _;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub fn home_dir() -> PathBuf {
    if let Ok(value) = std::env::var("PAPERCLIP_HOME")
        && !value.trim().is_empty()
    {
        return PathBuf::from(value);
    }
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home).join(".paperclip-rs"),
        _ => PathBuf::from(".paperclip-rs"),
    }
}

pub fn instance_dir(data_dir: Option<&Path>) -> PathBuf {
    match data_dir {
        Some(dir) => dir.to_path_buf(),
        None => home_dir().join("instances").join("default"),
    }
}

pub fn config_path(explicit: Option<&Path>, instance: &Path) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Ok(value) = std::env::var("PAPERCLIP_CONFIG")
        && !value.trim().is_empty()
    {
        return PathBuf::from(value);
    }
    instance.join("config.json")
}

pub fn context_path(home: &Path) -> PathBuf {
    home.join("context.json")
}

/// Normalize a configured bind value to a literal host for binding/printing.
pub fn normalize_bind(bind: &str) -> String {
    match bind.trim() {
        "loopback" | "localhost" => "127.0.0.1".to_owned(),
        other => other.to_owned(),
    }
}

pub fn config_port(config: Option<&Value>) -> Option<u16> {
    config?
        .get("server")?
        .get("port")?
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
}

pub fn config_bind(config: Option<&Value>) -> Option<String> {
    config?
        .get("server")?
        .get("bind")?
        .as_str()
        .map(|s| s.to_owned())
}

/// Read and JSON-parse a config file; `Ok(None)` when the file is absent.
pub fn read_config_file(path: &Path) -> anyhow::Result<Option<Value>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let value: Value = serde_json::from_str(&text)
                .with_context(|| format!("config {} does not parse as JSON", path.display()))?;
            Ok(Some(value))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read config {}", path.display())),
    }
}

/// Quickstart defaults written by `onboard -y` (upstream-shaped values).
pub fn quickstart_config(bind: Option<&str>) -> Value {
    json!({
        "server": {
            "port": 3100,
            "bind": bind.unwrap_or("loopback"),
        },
        "database": {
            "mode": "sqlite",
        },
    })
}

/// Load `<instance>/.env` with dotenvy no-override semantics (best effort).
pub fn load_instance_dotenv(instance: &Path) {
    let dotenv_path = instance.join(".env");
    if dotenv_path.is_file() {
        let _ = dotenvy::from_path(&dotenv_path);
    }
}

#[derive(Debug, Default, Clone)]
pub struct ContextProfile {
    pub api_base: Option<String>,
    pub company_id: Option<String>,
    pub api_key: Option<String>,
}

fn profile_from_value(value: &Value) -> ContextProfile {
    let pick = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|k| value.get(*k).and_then(|v| v.as_str()))
            .map(|s| s.to_owned())
            .filter(|s| !s.trim().is_empty())
    };
    ContextProfile {
        api_base: pick(&["apiBase", "api_base", "baseUrl", "base_url"]),
        company_id: pick(&["companyId", "company_id"]),
        api_key: pick(&["apiKey", "api_key"]),
    }
}

pub fn read_context_value(home: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(context_path(home)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Effective profile: `profiles[<current or "default">]` when present,
/// otherwise top-level apiBase/companyId keys. `None` when no file/value.
pub fn read_context_profile(home: &Path) -> Option<ContextProfile> {
    let value = read_context_value(home)?;
    if let Some(profiles) = value.get("profiles").and_then(|p| p.as_object()) {
        let current = value
            .get("current")
            .and_then(|c| c.as_str())
            .unwrap_or("default");
        if let Some(profile) = profiles.get(current).or_else(|| profiles.get("default")) {
            return Some(profile_from_value(profile));
        }
        if let Some((_, first)) = profiles.iter().next() {
            return Some(profile_from_value(first));
        }
    }
    let profile = profile_from_value(&value);
    if profile.api_base.is_some() || profile.company_id.is_some() || profile.api_key.is_some() {
        Some(profile)
    } else {
        None
    }
}

pub fn list_context_profiles(home: &Path) -> Vec<String> {
    let Some(value) = read_context_value(home) else {
        return Vec::new();
    };
    match value.get("profiles").and_then(|p| p.as_object()) {
        Some(map) => {
            let mut names: Vec<String> = map.keys().cloned().collect();
            names.sort();
            names
        }
        None => Vec::new(),
    }
}

/// Write quickstart instance files that do not exist yet. Existing files are
/// preserved (in particular an existing `secrets/master.key` is never
/// regenerated, which would invalidate material encrypted under it).
pub fn write_onboard_files(
    home: &Path,
    instance: &Path,
    bind: Option<&str>,
) -> anyhow::Result<Vec<String>> {
    std::fs::create_dir_all(instance.join("secrets"))
        .with_context(|| format!("cannot create {}", instance.display()))?;
    let mut lines = Vec::new();

    let config = instance.join("config.json");
    if config.exists() {
        lines.push(format!("exists  {}", config.display()));
    } else {
        let text = serde_json::to_string_pretty(&quickstart_config(bind))?;
        std::fs::write(&config, format!("{text}\n"))
            .with_context(|| format!("cannot write {}", config.display()))?;
        lines.push(format!("wrote   {}", config.display()));
    }

    let dotenv_path = instance.join(".env");
    if dotenv_path.exists() {
        lines.push(format!("exists  {}", dotenv_path.display()));
    } else {
        let host = normalize_bind(bind.unwrap_or("loopback"));
        let db_path = instance.join("paperclip.db");
        let content = format!(
            "PORT=3100\nHOST={host}\nPAPERCLIP_HOME={}\nDATABASE_URL=sqlite://{}\n",
            home.display(),
            db_path.display()
        );
        // .env may hold secrets: create it mode 0600 on unix, like master.key.
        write_secret_file(&dotenv_path, &content)?;
        lines.push(format!("wrote   {}", dotenv_path.display()));
    }

    let key_path = instance.join("secrets").join("master.key");
    if key_path.exists() {
        restrict_key_permissions(&key_path);
        lines.push(format!("exists  {} (mode 0600)", key_path.display()));
    } else {
        let mut material = [0u8; 32];
        getrandom::fill(&mut material)
            .map_err(|e| anyhow::anyhow!("cannot generate random master key: {e}"))?;
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(material);
        write_secret_file(&key_path, &format!("{encoded}\n"))?;
        lines.push(format!("wrote   {} (mode 0600)", key_path.display()));
    }
    Ok(lines)
}

#[cfg(unix)]
fn restrict_key_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_key_permissions(_path: &Path) {}

fn write_secret_file(path: &Path, content: &str) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        file.write_all(content.as_bytes())
            .with_context(|| format!("cannot write {}", path.display()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, content).with_context(|| format!("cannot write {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quickstart_defaults_are_loopback_sqlite_3100() {
        let v = quickstart_config(None);
        assert_eq!(v["server"]["port"], 3100);
        assert_eq!(v["server"]["bind"], "loopback");
        assert_eq!(v["database"]["mode"], "sqlite");
        assert_eq!(
            quickstart_config(Some("0.0.0.0"))["server"]["bind"],
            "0.0.0.0"
        );
    }

    #[test]
    fn normalize_bind_maps_loopback() {
        assert_eq!(normalize_bind("loopback"), "127.0.0.1");
        assert_eq!(normalize_bind("0.0.0.0"), "0.0.0.0");
    }

    #[test]
    fn profile_shapes_flat_and_profiles_map() {
        let flat: Value = serde_json::json!({"apiBase": "http://x:9", "companyId": "c1"});
        let p = profile_from_value(&flat);
        assert_eq!(p.api_base.as_deref(), Some("http://x:9"));
        assert_eq!(p.company_id.as_deref(), Some("c1"));
        let nested: Value = serde_json::json!({
            "current": "prod",
            "profiles": {"prod": {"api_base": "http://y:9", "api_key": "k"}}
        });
        let p2 = profile_from_value(&nested["profiles"]["prod"]);
        assert_eq!(p2.api_base.as_deref(), Some("http://y:9"));
        assert_eq!(p2.api_key.as_deref(), Some("k"));
    }
}
