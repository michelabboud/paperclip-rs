//! Environment-first configuration (ARCHITECTURE.md "Config and data dirs").
//!
//! Precedence: real env > `.env` (loaded no-override) > defaults.
//! Startup refuses `local_trusted` on a non-loopback bind: implicit board
//! access must never be reachable from another host.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;

/// Deployment mode. `local_trusted` grants implicit board access on a
/// loopback bind only; `authenticated` requires real credentials (browser
/// sessions land in Phase 1.5, agent API keys work in both modes now).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentMode {
    LocalTrusted,
    Authenticated,
}

impl DeploymentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalTrusted => "local_trusted",
            Self::Authenticated => "authenticated",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid PORT {0:?}: expected an integer in 1..=65535")]
    InvalidPort(String),
    #[error("invalid PAPERCLIP_DEPLOYMENT_MODE {0:?}: expected local_trusted or authenticated")]
    InvalidDeploymentMode(String),
    #[error("invalid SERVE_UI {0:?}: expected true or false")]
    InvalidServeUi(String),
    #[error("local_trusted deployment requires a loopback bind host, got {0:?}")]
    LocalTrustedRequiresLoopback(String),
    /// Deliberately carries no secret value: errors must never echo the
    /// configured signing secret into logs.
    #[error("invalid PAPERCLIP_DEPLOYMENT_EXPOSURE: {0} (expected private|public)")]
    InvalidExposure(String),
    #[error("invalid PAPERCLIP_SIGNING_SECRET: {0}")]
    InvalidSigningSecret(&'static str),
}

/// The known placeholder from example configs. Refused in every mode: a
/// signing secret everyone can read off a README signs nothing.
pub const SIGNING_SECRET_PLACEHOLDER: &str = "change-me-local-dev-only";
/// Minimum signing-secret length in authenticated mode.
pub const MIN_AUTHENTICATED_SECRET_LEN: usize = 16;

pub type ConfigResult<T> = Result<T, ConfigError>;

#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    /// Bind host from `HOST`, else `PAPERCLIP_BIND`, else `127.0.0.1`.
    pub host: String,
    pub database_url: String,
    /// `PAPERCLIP_HOME`, default `~/.paperclip-rs` (distinct from upstream
    /// `~/.paperclip` so both installs can coexist).
    pub paperclip_home: PathBuf,
    pub deployment_mode: DeploymentMode,
    pub signing_secret: Option<String>,
    pub serve_ui: bool,
    pub ui_dir: Option<PathBuf>,
    /// Extra `Host` values accepted besides loopback, from
    /// `PAPERCLIP_ALLOWED_HOSTNAMES` (comma-separated, port-insensitive,
    /// case-insensitive). Stored normalized: lowercased, port stripped.
    pub allowed_hostnames: Vec<String>,
    /// `PAPERCLIP_DEPLOYMENT_EXPOSURE`: private (default) or public.
    /// local_trusted forces private at startup (config validation).
    pub deployment_exposure: String,
    /// `PAPERCLIP_AUTH_DISABLE_SIGN_UP`: refuse new board sign-ups.
    pub auth_disable_sign_up: bool,
    /// `PAPERCLIP_INSTANCE_ID`, default `default` (JWT instance binding).
    pub instance_id: String,
    /// `PAPERCLIP_SECRETS_MASTER_KEY` override (base64/hex/raw 32-byte).
    pub secrets_master_key: Option<String>,
    /// Strict secret mode: defaults true in authenticated mode.
    pub secrets_strict_mode: bool,
}

impl Config {
    /// Load `.env` files (no-override), then read the real environment.
    ///
    /// `.env` beside the process working directory and beside
    /// `PAPERCLIP_HOME` (when set) are loaded; values already present in
    /// the real environment always win (dotenvy no-override semantics).
    pub fn from_env() -> ConfigResult<Self> {
        if let Some(home) = std::env::var("PAPERCLIP_HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
        {
            let _ = dotenvy::from_path(PathBuf::from(&home).join(".env"));
        }
        let _ = dotenvy::dotenv();
        Self::from_getter(|key| std::env::var(key).ok())
    }

    /// Resolve configuration through a getter instead of the process
    /// environment. This is the testable seam behind [`Config::from_env`]
    /// and keeps tests free of shared process-env mutation.
    pub fn from_getter<F>(get: F) -> ConfigResult<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let get = |key: &str| get(key).filter(|v| !v.trim().is_empty());

        let port = match get("PORT") {
            Some(raw) => raw
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or(ConfigError::InvalidPort(raw))?,
            None => 3100,
        };

        let host = get("HOST")
            .or_else(|| get("PAPERCLIP_BIND"))
            .unwrap_or_else(|| "127.0.0.1".to_owned());

        let paperclip_home = match get("PAPERCLIP_HOME") {
            Some(raw) => PathBuf::from(raw.trim()),
            None => default_home(),
        };

        let database_url = match get("DATABASE_URL") {
            Some(raw) => raw.trim().to_owned(),
            None => default_database_url(&paperclip_home),
        };

        let deployment_mode = match get("PAPERCLIP_DEPLOYMENT_MODE") {
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "local_trusted" => DeploymentMode::LocalTrusted,
                "authenticated" => DeploymentMode::Authenticated,
                _ => return Err(ConfigError::InvalidDeploymentMode(raw)),
            },
            None => DeploymentMode::LocalTrusted,
        };

        if deployment_mode == DeploymentMode::LocalTrusted && !is_loopback_host(&host) {
            return Err(ConfigError::LocalTrustedRequiresLoopback(host));
        }

        let signing_secret = get("PAPERCLIP_SIGNING_SECRET");
        if signing_secret.as_deref() == Some(SIGNING_SECRET_PLACEHOLDER) {
            return Err(ConfigError::InvalidSigningSecret(
                "the known placeholder value is not a secret; set a real PAPERCLIP_SIGNING_SECRET",
            ));
        }
        if deployment_mode == DeploymentMode::Authenticated
            && signing_secret.as_ref().map(|s| s.len()).unwrap_or(0) < MIN_AUTHENTICATED_SECRET_LEN
        {
            return Err(ConfigError::InvalidSigningSecret(
                "authenticated mode requires PAPERCLIP_SIGNING_SECRET of at least 16 characters",
            ));
        }

        let allowed_hostnames = get("PAPERCLIP_ALLOWED_HOSTNAMES")
            .map(|raw| {
                raw.split(',')
                    .map(normalize_host)
                    .filter(|entry| !entry.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let deployment_exposure = match get("PAPERCLIP_DEPLOYMENT_EXPOSURE") {
            Some(raw) => {
                let v = raw.trim().to_ascii_lowercase();
                if v == "private" || v == "public" {
                    v
                } else {
                    return Err(ConfigError::InvalidExposure(raw));
                }
            }
            None => "private".to_owned(),
        };
        let deployment_exposure = if deployment_mode == DeploymentMode::LocalTrusted {
            "private".to_owned()
        } else {
            deployment_exposure
        };
        let auth_disable_sign_up = matches!(
            get("PAPERCLIP_AUTH_DISABLE_SIGN_UP")
                .map(|v| v.trim().to_ascii_lowercase()),
            Some(v) if v == "true" || v == "1" || v == "yes"
        );
        let instance_id = get("PAPERCLIP_INSTANCE_ID")
            .map(|v| v.trim().to_owned())
            .filter(|v| {
                !v.is_empty()
                    && v.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            })
            .unwrap_or_else(|| "default".to_owned());
        let secrets_master_key = get("PAPERCLIP_SECRETS_MASTER_KEY");
        let secrets_strict_mode = match get("PAPERCLIP_SECRETS_STRICT_MODE") {
            Some(raw) => !matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no"
            ),
            None => deployment_mode == DeploymentMode::Authenticated,
        };

        let serve_ui = match get("SERVE_UI") {
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                _ => return Err(ConfigError::InvalidServeUi(raw)),
            },
            None => true,
        };

        Ok(Self {
            port,
            host,
            database_url,
            paperclip_home,
            deployment_mode,
            signing_secret,
            serve_ui,
            ui_dir: get("PAPERCLIP_UI_DIR").map(|v| PathBuf::from(v.trim())),
            allowed_hostnames,
            deployment_exposure,
            auth_disable_sign_up,
            instance_id,
            secrets_master_key,
            secrets_strict_mode,
        })
    }

    pub fn is_local_trusted(&self) -> bool {
        self.deployment_mode == DeploymentMode::LocalTrusted
    }

    /// Resolve the configured host/port to a bindable socket address.
    /// `localhost` resolves through the system resolver; IP literals are
    /// used directly.
    pub fn bind_addr(&self) -> std::io::Result<SocketAddr> {
        if let Ok(ip) = self.host.parse::<IpAddr>() {
            return Ok(SocketAddr::new(ip, self.port));
        }
        let mut addrs = (self.host.as_str(), self.port).to_socket_addrs()?;
        addrs.next().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "host did not resolve")
        })
    }

    /// File path for a SQLite `DATABASE_URL`, if it names one. The parent
    /// directory is created by the binary before connecting (`mode=rwc`
    /// creates the file, not its directories).
    pub fn database_path(&self) -> Option<PathBuf> {
        let rest = self.database_url.strip_prefix("sqlite://")?;
        let path = rest.split('?').next()?;
        if path.is_empty() || path == ":memory:" {
            return None;
        }
        Some(PathBuf::from(path))
    }
}

/// `~/.paperclip-rs` via the platform home directory (`dirs`), never a
/// hand-rolled `HOME` lookup. Falls back to a relative `.paperclip-rs`
/// only when the platform reports no home.
fn default_home() -> PathBuf {
    match dirs::home_dir() {
        Some(home) => home.join(".paperclip-rs"),
        None => PathBuf::from(".paperclip-rs"),
    }
}

/// Default database: embedded SQLite under `PAPERCLIP_HOME`
/// (`<home>/data/paperclip.db`). The server never probes or connects to
/// an existing Postgres unless the operator sets `DATABASE_URL`
/// explicitly. `mode=rwc` lets sqlx create the file on first connect.
fn default_database_url(paperclip_home: &std::path::Path) -> String {
    format!(
        "sqlite://{}?mode=rwc",
        paperclip_home.join("data").join("paperclip.db").display()
    )
}

/// Normalize a host or authority for allowlist comparison: trim,
/// lowercase, strip brackets and any port. `[::1]:3100` becomes `::1`.
pub fn normalize_host(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if let Some(rest) = value.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest).to_owned();
    }
    value.split(':').next().unwrap_or(&value).to_owned()
}

/// True only for hosts provably on this machine: a loopback IP literal or
/// `localhost`. Unknown hostnames fail closed.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}
