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

/// Instance dir for an explicit instance id (`run --instance <id>`):
/// `-d/--data-dir` still wins; otherwise `<home>/instances/<id>`.
pub fn instance_dir_for(data_dir: Option<&Path>, instance_id: &str) -> PathBuf {
    match data_dir {
        Some(dir) => dir.to_path_buf(),
        None => home_dir().join("instances").join(instance_id),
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
    if let Some(found) = find_ancestor_config(&std::env::current_dir().unwrap_or_default()) {
        return found;
    }
    instance.join("config.json")
}

/// Ancestor discovery (upstream `cli/src/config/store.ts:15`–`:45`):
/// walk up from `start` looking for `.paperclip/config.json`.
pub fn find_ancestor_config(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start.to_path_buf());
    while let Some(dir) = current {
        let candidate = dir.join(".paperclip").join("config.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        current = dir.parent().map(|p| p.to_path_buf());
    }
    None
}

/// Current UTC time as RFC3339 with millisecond precision (`Z` suffix).
/// Hand-rolled civil conversion: the CLI crate carries no date crate.
pub fn rfc3339_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as i64;
    let millis = now.subsec_millis();
    let days = secs.div_euclid(86_400);
    let day_secs = secs.rem_euclid(86_400);
    let (hour, minute, second) = (day_secs / 3600, (day_secs % 3600) / 60, day_secs % 60);
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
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

fn opt_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|v| v.as_str())
}

fn is_loopback_bind_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn is_all_interfaces_host(host: &str) -> bool {
    matches!(host.trim(), "0.0.0.0" | "::")
}

/// Validate the known-key subset of an instance config (upstream
/// `config-schema.ts` shapes + cross-field rules `:144`–`:190` and
/// `network-bind.ts` `validateConfiguredBindMode`). Unknown keys are
/// PRESERVED (passthrough): validation never rejects them, and the
/// `Value` round-trip carries them untouched. Errors are
/// `<path>: <msg>` joined with `; `, except the pinned `sqlite`
/// database-mode refusal, which is emitted verbatim. Legacy
/// `pglite` is accepted here (migrated by [`migrate_legacy_config`]
/// before validation in the read path).
pub fn validate_config(value: &Value) -> anyhow::Result<()> {
    let mut issues: Vec<String> = Vec::new();
    let Some(root) = value.as_object() else {
        anyhow::bail!("config: expected a JSON object");
    };
    let empty = Value::Object(Default::default());
    let section = |name: &str| root.get(name).unwrap_or(&empty);

    // database
    let mode = opt_str(section("database"), "mode");
    match mode {
        Some("sqlite") => {
            return Err(anyhow::anyhow!(
                "unsupported database.mode \"sqlite\": use DATABASE_URL"
            ));
        }
        Some("embedded-postgres" | "postgres" | "pglite") => {}
        Some(other) => issues.push(format!(
            "database.mode: invalid database.mode {other:?} (expected embedded-postgres or postgres)"
        )),
        None => {}
    }
    if let Some(port) = section("database").get("embeddedPostgresPort")
        && port.as_u64().is_none_or(|n| !(1..=65535).contains(&n))
    {
        issues.push("database.embeddedPostgresPort: expected an integer in 1..=65535".to_owned());
    }
    if let Some(cs) = section("database").get("connectionString")
        && !cs.is_string()
    {
        issues.push("database.connectionString: expected a string".to_owned());
    }

    // server
    let server = section("server");
    if let Some(port) = server.get("port")
        && port.as_u64().is_none_or(|n| !(1..=65535).contains(&n))
    {
        issues.push("server.port: expected an integer in 1..=65535".to_owned());
    }
    let deployment_mode = opt_str(server, "deploymentMode");
    if let Some(m) = deployment_mode
        && !matches!(m, "local_trusted" | "authenticated")
    {
        issues.push(format!(
            "server.deploymentMode: invalid deploymentMode {m:?} (expected local_trusted or authenticated)"
        ));
    }
    let exposure = opt_str(server, "exposure");
    if let Some(e) = exposure
        && !matches!(e, "private" | "public")
    {
        issues.push(format!(
            "server.exposure: invalid exposure {e:?} (expected private or public)"
        ));
    }
    let bind = opt_str(server, "bind");
    if let Some(b) = bind
        && !matches!(b, "loopback" | "lan" | "tailnet" | "custom")
    {
        issues.push(format!(
            "server.bind: invalid bind {b:?} (expected loopback, lan, tailnet or custom)"
        ));
    }
    if let Some(serve_ui) = server.get("serveUi")
        && !serve_ui.is_boolean()
    {
        issues.push("server.serveUi: expected a boolean".to_owned());
    }
    if let Some(hosts) = server.get("allowedHostnames") {
        let ok = hosts.as_array().is_some_and(|arr| {
            arr.iter()
                .all(|h| h.as_str().is_some_and(|s| !s.is_empty()))
        });
        if !ok {
            issues
                .push("server.allowedHostnames: expected an array of non-empty strings".to_owned());
        }
    }

    // auth
    let auth = section("auth");
    let base_url_mode = opt_str(auth, "baseUrlMode");
    if let Some(m) = base_url_mode
        && !matches!(m, "auto" | "explicit")
    {
        issues.push(format!(
            "auth.baseUrlMode: invalid baseUrlMode {m:?} (expected auto or explicit)"
        ));
    }
    let public_base_url = opt_str(auth, "publicBaseUrl");
    if let Some(url) = public_base_url
        && !(url.starts_with("http://") || url.starts_with("https://"))
    {
        issues.push("auth.publicBaseUrl: expected an http(s) URL".to_owned());
    }
    if let Some(disable) = auth.get("disableSignUp")
        && !disable.is_boolean()
    {
        issues.push("auth.disableSignUp: expected a boolean".to_owned());
    }

    // Cross-field rules (upstream config-schema superRefine).
    if deployment_mode == Some("local_trusted") && exposure.is_some_and(|e| e != "private") {
        issues.push(
            "server.exposure: server.exposure must be private when deploymentMode is local_trusted"
                .to_owned(),
        );
    }
    // validateConfiguredBindMode port.
    let host = opt_str(server, "host").unwrap_or("");
    let inferred_bind = if host.trim().is_empty() || is_loopback_bind_host(host) {
        "loopback"
    } else if is_all_interfaces_host(host) {
        "lan"
    } else {
        "custom"
    };
    let effective_bind = bind.unwrap_or(inferred_bind);
    if deployment_mode == Some("local_trusted") && effective_bind != "loopback" {
        issues.push("server.bind: local_trusted requires server.bind=loopback".to_owned());
    }
    if effective_bind == "custom" {
        let custom = opt_str(server, "customBindHost")
            .map(str::trim)
            .unwrap_or("");
        let legacy_ok = !host.trim().is_empty()
            && !is_loopback_bind_host(host)
            && !is_all_interfaces_host(host);
        if custom.is_empty() && !legacy_ok {
            issues.push(
                "server.customBindHost: server.customBindHost is required when server.bind=custom"
                    .to_owned(),
            );
        }
    }
    if deployment_mode == Some("authenticated")
        && exposure == Some("public")
        && effective_bind == "tailnet"
    {
        issues.push(
            "server.bind: server.bind=tailnet is only supported for authenticated/private deployments"
                .to_owned(),
        );
    }
    if base_url_mode == Some("explicit") && public_base_url.is_none() {
        issues.push(
            "auth.publicBaseUrl: auth.publicBaseUrl is required when auth.baseUrlMode is explicit"
                .to_owned(),
        );
    }
    if exposure == Some("public") {
        if base_url_mode.unwrap_or("auto") != "explicit" {
            issues.push(
                "auth.baseUrlMode: auth.baseUrlMode must be explicit when deploymentMode=authenticated and exposure=public"
                    .to_owned(),
            );
        }
        if public_base_url.is_none() {
            issues.push(
                "auth.publicBaseUrl: auth.publicBaseUrl is required when deploymentMode=authenticated and exposure=public"
                    .to_owned(),
            );
        }
    }

    if issues.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{}", issues.join("; ")))
    }
}

/// Legacy `pglite` remap (upstream `store.ts migrateLegacyConfig`):
/// `pglite` -> `embedded-postgres`, carrying data-dir/port fields
/// forward only when the new keys are absent.
pub fn migrate_legacy_config(value: &Value) -> Value {
    let mut out = value.clone();
    if let Some(db) = out.get_mut("database").and_then(|d| d.as_object_mut())
        && db.get("mode").and_then(|m| m.as_str()) == Some("pglite")
    {
        db.insert(
            "mode".to_owned(),
            Value::String("embedded-postgres".to_owned()),
        );
        if !db.contains_key("embeddedPostgresDataDir")
            && let Some(dir) = db.get("pgliteDataDir").cloned()
        {
            db.insert("embeddedPostgresDataDir".to_owned(), dir);
        }
        if !db.contains_key("embeddedPostgresPort")
            && let Some(port) = db.get("pglitePort").cloned()
            && port.is_number()
        {
            db.insert("embeddedPostgresPort".to_owned(), port);
        }
    }
    out
}

/// Read and JSON-parse a config file, applying the legacy migration
/// and known-subset validation; `Ok(None)` when the file is absent.
pub fn read_config_file(path: &Path) -> anyhow::Result<Option<Value>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let parsed: Value = serde_json::from_str(&text)
                .with_context(|| format!("config {} does not parse as JSON", path.display()))?;
            let migrated = migrate_legacy_config(&parsed);
            validate_config(&migrated)
                .with_context(|| format!("Invalid config at {}", path.display()))?;
            Ok(Some(migrated))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read config {}", path.display())),
    }
}

/// Full upstream-shaped quickstart config written by `onboard -y`
/// (all sections + defaults + `$meta`; NO `database.mode` key is
/// written as `sqlite` — absent means upstream default
/// `embedded-postgres`; the Rust runtime still uses `DATABASE_URL`).
/// `bind` accepts a bind mode or a legacy host value, mapped onto
/// `server.bind`/`server.host`/`server.customBindHost`.
pub fn quickstart_config(instance: &Path, bind: Option<&str>) -> Value {
    let data_dir = instance.join("data");
    let (bind_mode, host, custom_bind_host): (&str, &str, Option<String>) =
        match bind.map(str::trim).filter(|b| !b.is_empty()) {
            None | Some("loopback" | "127.0.0.1" | "localhost" | "::1") => {
                ("loopback", "127.0.0.1", None)
            }
            Some("lan" | "0.0.0.0" | "::") => ("lan", "0.0.0.0", None),
            Some("tailnet") => ("tailnet", "127.0.0.1", None),
            Some("custom") => ("custom", "127.0.0.1", None),
            Some(other) => ("custom", other, Some(other.to_owned())),
        };
    let mut server = json!({
        "deploymentMode": "local_trusted",
        "exposure": "private",
        "bind": bind_mode,
        "host": host,
        "port": 3100,
        "allowedHostnames": [],
        "serveUi": true,
    });
    if let Some(custom) = custom_bind_host {
        server["customBindHost"] = json!(custom);
    }
    json!({
        "$meta": {
            "version": 1,
            "updatedAt": rfc3339_now(),
            "source": "onboard",
        },
        "database": {
            "embeddedPostgresDataDir": instance.join("db").display().to_string(),
            "embeddedPostgresPort": 54329,
            "backup": {
                "enabled": true,
                "intervalMinutes": 60,
                "retentionDays": 7,
                "dir": data_dir.join("backups").display().to_string(),
            },
        },
        "logging": {
            "mode": "file",
            "logDir": instance.join("logs").display().to_string(),
        },
        "server": server,
        "telemetry": {
            "enabled": true,
        },
        "updates": {
            "checkEnabled": true,
        },
        "auth": {
            "baseUrlMode": "auto",
            "disableSignUp": false,
        },
        "storage": {
            "provider": "local_disk",
            "localDisk": {
                "baseDir": data_dir.join("storage").display().to_string(),
            },
            "s3": {
                "bucket": "paperclip",
                "region": "us-east-1",
                "prefix": "",
                "forcePathStyle": false,
            },
        },
        "secrets": {
            "provider": "local_encrypted",
            "strictMode": false,
            "localEncrypted": {
                "keyFilePath": instance.join("secrets").join("master.key").display().to_string(),
            },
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
        // Preserved after validation (never overwrite); an invalid
        // existing config is a loud error, not a silent pass.
        match read_config_file(&config) {
            Ok(_) => lines.push(format!("exists  {}", config.display())),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "existing config {} is invalid; refusing to onboard over it",
                        config.display()
                    )
                });
            }
        }
    } else {
        let text = serde_json::to_string_pretty(&quickstart_config(instance, bind))?;
        std::fs::write(&config, format!("{text}\n"))
            .with_context(|| format!("cannot write {}", config.display()))?;
        lines.push(format!("wrote   {}", config.display()));
    }

    let dotenv_path = instance.join(".env");
    if dotenv_path.exists() {
        // Ensure the two signing secrets exist (create-once, never
        // regenerate): append any missing key to the existing file.
        let existing = std::fs::read_to_string(&dotenv_path)
            .with_context(|| format!("cannot read {}", dotenv_path.display()))?;
        // The file holds (or is about to gain) signing secrets:
        // tighten a pre-existing loose mode like master.key below.
        restrict_key_permissions(&dotenv_path);
        let mut additions = String::new();
        for key in [
            "PAPERCLIP_AGENT_JWT_SECRET",
            "PAPERCLIP_TOOL_ACTION_SIGNING_SECRET",
        ] {
            if !dotenv_has_key(&existing, key) {
                additions.push_str(&format!("{key}={}\n", random_hex_secret()?));
            }
        }
        if additions.is_empty() {
            lines.push(format!("exists  {}", dotenv_path.display()));
        } else {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&dotenv_path)
                .with_context(|| format!("cannot append {}", dotenv_path.display()))?;
            if !existing.ends_with('\n') {
                file.write_all(b"\n")
                    .with_context(|| format!("cannot append {}", dotenv_path.display()))?;
            }
            file.write_all(additions.as_bytes())
                .with_context(|| format!("cannot append {}", dotenv_path.display()))?;
            lines.push(format!(
                "updated {} (added signing secrets)",
                dotenv_path.display()
            ));
        }
    } else {
        let host = normalize_bind(bind.unwrap_or("loopback"));
        let db_path = instance.join("paperclip.db");
        let content = format!(
            "PORT=3100\nHOST={host}\nPAPERCLIP_HOME={}\nDATABASE_URL=sqlite://{}\nPAPERCLIP_AGENT_JWT_SECRET={}\nPAPERCLIP_TOOL_ACTION_SIGNING_SECRET={}\n",
            home.display(),
            db_path.display(),
            random_hex_secret()?,
            random_hex_secret()?,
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

fn dotenv_has_key(content: &str, key: &str) -> bool {
    content
        .lines()
        .any(|line| line.trim_start().starts_with(&format!("{key}=")))
}

/// 32 random bytes as 64 hex chars (signing-secret material).
fn random_hex_secret() -> anyhow::Result<String> {
    let mut material = [0u8; 32];
    getrandom::fill(&mut material)
        .map_err(|e| anyhow::anyhow!("cannot generate random secret: {e}"))?;
    Ok(material.iter().map(|b| format!("{b:02x}")).collect())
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
    fn quickstart_is_full_upstream_shape_without_sqlite_mode() {
        let instance = Path::new("/tmp/inst");
        let v = quickstart_config(instance, None);
        assert_eq!(v["server"]["port"], 3100);
        assert_eq!(v["server"]["bind"], "loopback");
        assert_eq!(v["server"]["host"], "127.0.0.1");
        assert_eq!(v["server"]["deploymentMode"], "local_trusted");
        assert_eq!(v["$meta"]["version"], 1);
        assert_eq!(v["$meta"]["source"], "onboard");
        assert!(
            v["$meta"]["updatedAt"]
                .as_str()
                .is_some_and(|s| s.ends_with('Z'))
        );
        assert!(
            v["database"].get("mode").is_none(),
            "never writes sqlite mode"
        );
        assert_eq!(v["database"]["embeddedPostgresPort"], 54329);
        assert!(v["logging"]["mode"].as_str().is_some());
        assert!(v["storage"]["localDisk"]["baseDir"].as_str().is_some());
        assert_eq!(v["secrets"]["provider"], "local_encrypted");
        // The full shape validates clean.
        validate_config(&v).expect("quickstart shape validates");
        // Legacy host binds map onto enum + host fields.
        let lan = quickstart_config(instance, Some("0.0.0.0"));
        assert_eq!(lan["server"]["bind"], "lan");
        assert_eq!(lan["server"]["host"], "0.0.0.0");
        let custom = quickstart_config(instance, Some("192.0.2.7"));
        assert_eq!(custom["server"]["bind"], "custom");
        assert_eq!(custom["server"]["customBindHost"], "192.0.2.7");
    }

    #[test]
    fn validate_config_rejects_sqlite_and_cross_field_violations() {
        let sqlite = json!({"database": {"mode": "sqlite"}});
        let err = validate_config(&sqlite).expect_err("sqlite refused");
        assert_eq!(
            err.to_string(),
            "unsupported database.mode \"sqlite\": use DATABASE_URL"
        );

        let exposed = json!({
            "server": {"deploymentMode": "local_trusted", "exposure": "public", "bind": "loopback", "host": "127.0.0.1", "port": 3100},
            "auth": {"baseUrlMode": "auto"},
        });
        let err = validate_config(&exposed).expect_err("cross-field refused");
        let msg = err.to_string();
        assert!(msg.contains("server.exposure must be private"), "{msg}");
        assert!(msg.contains("auth.publicBaseUrl is required"), "{msg}");

        // Unknown keys are preserved (passthrough), never rejected.
        let with_unknown = json!({
            "server": {"port": 3100, "bind": "loopback", "host": "127.0.0.1"},
            "futureSection": {"anything": true},
        });
        validate_config(&with_unknown).expect("unknown keys pass");
        assert_eq!(with_unknown["futureSection"]["anything"], true);

        // Bad port.
        let bad_port = json!({"server": {"port": 70000}});
        let err = validate_config(&bad_port).expect_err("bad port refused");
        assert!(err.to_string().contains("server.port"), "{err}");
    }

    #[test]
    fn legacy_pglite_migrates_to_embedded_postgres() {
        let legacy = json!({
            "database": {"mode": "pglite", "pgliteDataDir": "/tmp/pg", "pglitePort": 54330},
        });
        let migrated = migrate_legacy_config(&legacy);
        assert_eq!(migrated["database"]["mode"], "embedded-postgres");
        assert_eq!(migrated["database"]["embeddedPostgresDataDir"], "/tmp/pg");
        assert_eq!(migrated["database"]["embeddedPostgresPort"], 54330);
        validate_config(&migrated).expect("migrated validates");
    }

    #[test]
    fn ancestor_discovery_walks_up() {
        let base = std::env::temp_dir().join(format!(
            "paperclip-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let nested = base.join("a").join("b").join("c");
        std::fs::create_dir_all(&nested).expect("nested");
        std::fs::create_dir_all(base.join(".paperclip")).expect("config dir");
        let expected = base.join(".paperclip").join("config.json");
        std::fs::write(&expected, "{}").expect("seed config");
        assert_eq!(find_ancestor_config(&nested), Some(expected));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn onboard_tightens_preexisting_env_mode_when_appending_secrets() {
        let base = std::env::temp_dir().join(format!(
            "paperclip-config-env-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let instance = base.join("instance");
        std::fs::create_dir_all(&instance).expect("instance dir");
        let dotenv_path = instance.join(".env");
        std::fs::write(&dotenv_path, "PORT=3100\n").expect("seed .env");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dotenv_path, std::fs::Permissions::from_mode(0o644))
                .expect("seed mode");
        }
        write_onboard_files(&base, &instance, None).expect("onboard files");
        let content = std::fs::read_to_string(&dotenv_path).expect("read .env");
        assert!(
            dotenv_has_key(&content, "PAPERCLIP_AGENT_JWT_SECRET"),
            "{content}"
        );
        assert!(
            dotenv_has_key(&content, "PAPERCLIP_TOOL_ACTION_SIGNING_SECRET"),
            "{content}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&dotenv_path)
                .expect(".env meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "appending secrets tightens .env to 0600");
        }
        let _ = std::fs::remove_dir_all(&base);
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
