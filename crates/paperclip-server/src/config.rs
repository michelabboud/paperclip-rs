//! Environment-first configuration (ARCHITECTURE.md "Config and data dirs").
//!
//! Precedence: real env > `.env` (loaded no-override) > defaults.
//! Startup refuses `local_trusted` on a non-loopback bind: implicit board
//! access must never be reachable from another host.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;

/// In `PAPERCLIP_HIDDEN_SETTINGS`: companies do not choose the model for short
/// acknowledgements themselves.
pub const FAST_RESPONSES_HIDDEN: &str = "company.connections.fastResponses";
/// There too: nothing is brought in from packages.
pub const COMPANY_IMPORT_HIDDEN: &str = "company.import";
/// And there: who runs the instance sees to the adapters.
pub const ADAPTERS_HIDDEN: &str = "instance.adapters";
/// How large a zip file with a company may be, when nobody says otherwise. A few
/// times as much is in memory while it is read.
const IMPORT_ZIP_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Nobody needs more, and it must not overflow when it is multiplied.
const IMPORT_ZIP_MOST_BYTES: u64 = 64 * 1024 * 1024 * 1024;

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
    #[error("invalid {0}: {1:?} (expected true|false|1|0)")]
    InvalidBoolEnv(&'static str, String),
    #[error("invalid PAPERCLIP_INSTANCE_ID {0:?}: expected non-empty [A-Za-z0-9_-]+")]
    InvalidInstanceId(String),
    #[error("local_trusted deployment requires a loopback bind host, got {0:?}")]
    LocalTrustedRequiresLoopback(String),
    /// Deliberately carries no secret value: errors must never echo the
    /// configured signing secret into logs.
    #[error("invalid PAPERCLIP_DEPLOYMENT_EXPOSURE: {0} (expected private|public)")]
    InvalidExposure(String),
    #[error("invalid PAPERCLIP_SIGNING_SECRET: {0}")]
    InvalidSigningSecret(&'static str),
    /// Deliberately carries no key value: errors must never echo the
    /// configured secrets master key into logs.
    #[error("invalid PAPERCLIP_SECRETS_MASTER_KEY: {0}")]
    InvalidSecretsMasterKey(&'static str),
    /// File `database.mode` the Rust runtime cannot act on. The
    /// pinned `sqlite` message matches the CLI validator exactly.
    #[error("unsupported database.mode {0:?}: use DATABASE_URL")]
    UnsupportedDatabaseMode(String),
    /// Instance config file present but unparseable. Carries the path
    /// and the parser reason only — never file contents.
    #[error("invalid instance config file {path}: {reason}")]
    InvalidConfigFile { path: String, reason: String },
    /// `PAPERCLIP_SETTING_DEFAULTS` malformed or carrying an invalid
    /// known value (W2-14). Deliberately carries no environment value:
    /// boot fails closed without echoing operator input.
    #[error(
        "invalid PAPERCLIP_SETTING_DEFAULTS: expected a JSON object with a valid feedbackDataSharingPreference"
    )]
    InvalidGeneralSettingDefaults,
}

/// The known placeholder from example configs. Refused in every mode: a
/// signing secret everyone can read off a README signs nothing.
pub const SIGNING_SECRET_PLACEHOLDER: &str = "change-me-local-dev-only";
/// Minimum signing-secret length in authenticated mode.
pub const MIN_AUTHENTICATED_SECRET_LEN: usize = 16;
/// Known upstream placeholder for the secrets master key. Refused:
/// a master key everyone can read off a README encrypts nothing.
pub const SECRETS_MASTER_KEY_PLACEHOLDER: &str =
    "change-me-in-production-paperclip-secrets-master-key";

pub type ConfigResult<T> = Result<T, ConfigError>;

const ONE_DAY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
/// So that no date is out of range.
const MOST_DAYS: f64 = 36_500.0;
/// The largest file somebody may upload, unless it is said.
const MOST_ATTACHMENT: u64 = 10 * 1024 * 1024;
const ATTACHMENT_MAX: &str = "PAPERCLIP_ATTACHMENT_MAX_BYTES";
const REAPER_COOLDOWN: &str = "PAPERCLIP_WORKSPACE_REAPER_COOLDOWN_DAYS";

#[derive(Clone)]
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
    /// `PAPERCLIP_PLUGIN_DIR`: local plugin discovery directory.
    /// Unset disables discovery entirely (nothing spawns).
    pub plugin_dir: Option<PathBuf>,
    /// Extra `Host` values accepted besides loopback, from
    /// `PAPERCLIP_ALLOWED_HOSTNAMES` (comma-separated, port-insensitive,
    /// case-insensitive). Stored normalized: lowercased, port stripped.
    pub allowed_hostnames: Vec<String>,
    /// `PAPERCLIP_DEPLOYMENT_EXPOSURE`: private (default) or public.
    /// local_trusted forces private at startup (config validation).
    pub deployment_exposure: String,
    /// `PAPERCLIP_AUTH_DISABLE_SIGN_UP`: refuse new board sign-ups.
    /// Default: true in authenticated mode, false in local_trusted.
    pub auth_disable_sign_up: bool,
    /// `PAPERCLIP_INSTANCE_ID`, default `default` (JWT instance binding).
    pub instance_id: String,
    /// `PAPERCLIP_SECRETS_MASTER_KEY` override (base64/hex/raw 32-byte).
    pub secrets_master_key: Option<String>,
    /// Strict secret mode: defaults true in authenticated mode.
    pub secrets_strict_mode: bool,
    /// Cloud-managed signal (Phase 8 contract section 7 item 8):
    /// `PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN` or
    /// `PAPERCLIP_MANAGED_CONFIG` present (non-blank). Drives the
    /// platform-provisioned environment floor only; the values
    /// themselves are never read here.
    pub cloud_managed: bool,
    /// `PAPERCLIP_CLOUD_STACK_ID` (W2-50): trimmed stack identifier
    /// pinning the Cloud primary company. Blank values normalize
    /// to `None`; omitted from `Debug` like the secret fields.
    pub cloud_stack_id: Option<String>,
    /// `PAPERCLIP_WORKSPACE_REAPER_COOLDOWN_DAYS`, default 1: how long
    /// the worktree of a finished task stays before it is closed by
    /// itself. What is no number of days counts as not set (TS).
    pub workspace_reaper_cooldown: std::time::Duration,
    /// `PAPERCLIP_STORAGE_LOCAL_DIR`, default `data/storage` of the instance:
    /// where uploaded files are kept. None when they were to be kept in S3,
    /// which this server cannot do yet.
    pub storage_dir: Option<PathBuf>,
    pub backups: BackupSettings,
    /// `PAPERCLIP_ATTACHMENT_MAX_BYTES`, default 10 MB.
    pub attachment_max_bytes: u64,
    /// `PAPERCLIP_ALLOWED_ATTACHMENT_TYPES`: types, and beginnings of types
    /// as `image/*`, instead of the usual ones.
    pub attachment_types: Vec<String>,
    /// `PAPERCLIP_SERVER_METRICS` (W2-52), default off: enables
    /// the instance server-metrics snapshot route.
    pub server_metrics_enabled: bool,
    /// `PAPERCLIP_GITHUB_API_BASE_URL`, default `https://api.github.com`
    /// (Phase 40 E40-16): operator-configured GitHub API base for
    /// the production skill-scan reader. Operator configuration,
    /// never request input.
    pub github_api_base_url: String,
    /// `PAPERCLIP_GITHUB_TOKEN` (E40-16): single deployment token
    /// for GitHub API reads and git fetch; unset/empty = anonymous.
    /// Secret: never formatted or logged (the `signing_secret`
    /// precedent).
    pub github_token: Option<String>,
    /// `PAPERCLIP_ANNOUNCEMENTS_ENABLED`: whether the board shows news of
    /// the maker of the program. On unless it is `false`.
    pub announcements_enabled: bool,
    /// `PAPERCLIP_IMPORT_ZIP_MAX_BYTES`: how large a zip file with a company
    /// may be.
    pub import_zip_max_bytes: usize,
    /// `PAPERCLIP_ANNOUNCEMENTS_FEED_URL`: where those are read.
    pub announcements_feed_url: String,
    /// `PAPERCLIP_GITHUB_WEB_BASE_URL` (W3-01), default
    /// `https://github.com`: web host for operator-App OAuth
    /// (authorize/token/revoke). `..._set` records whether the
    /// operator configured it (the API-host 422 rule keys off
    /// web-unset, contract shared rules).
    pub github_web_base_url: String,
    pub github_web_base_url_set: bool,
    /// `PAPERCLIP_HIDDEN_SETTINGS` general suffixes (W2-14): fields
    /// of `instance.general` the hosting operator manages. Only the
    /// three recognized field-backed keys are collected; all other
    /// entries are ignored here.
    pub general_hidden_fields: std::collections::BTreeSet<String>,
    /// `PAPERCLIP_SETTING_DEFAULTS.feedbackDataSharingPreference`
    /// (W2-14): read-time operator default for the feedback sharing
    /// preference; never persisted.
    pub general_feedback_default: Option<String>,
    /// W3-28 Public MCP OAuth origin inputs (raw env values,
    /// validated by `services::public_mcp_oauth`): the first
    /// non-blank of PAPERCLIP_PUBLIC_URL /
    /// PAPERCLIP_AUTH_PUBLIC_BASE_URL / BETTER_AUTH_URL /
    /// BETTER_AUTH_BASE_URL / PAPERCLIP_MANAGED_RUNTIME_PUBLIC_URL.
    pub public_mcp_origin: Option<String>,
    /// `PAPERCLIP_MCP_AUTHORIZATION_ORIGIN` (W3-28): optional
    /// distinct browser consent origin.
    pub public_mcp_authorization_origin: Option<String>,
    /// `PAPERCLIP_CLOUD_API_ORIGIN` (W3-28): describe-request
    /// setupUrl base (https only, enforced at read time).
    pub cloud_api_origin: Option<String>,
}

/// Copies of the database that the server makes by itself (P68).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupSettings {
    pub enabled: bool,
    pub every: std::time::Duration,
    pub dir: PathBuf,
    /// The last one is told to be old after so many hours.
    pub max_age_hours: u64,
    /// Is there when a copy could not be taken to somewhere else.
    pub alert_file: Option<PathBuf>,
}

/// Manual `Debug` (latent-leak guard): the three secret
/// fields render as presence booleans only, so any future
/// `{:?}` log of a full `Config` cannot print the signing
/// secret, the secrets master key, or the GitHub token.
/// Mirrors `HttpGitHubRead`'s redacted `Debug`.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("port", &self.port)
            .field("host", &self.host)
            .field("database_url", &self.database_url)
            .field("paperclip_home", &self.paperclip_home)
            .field("deployment_mode", &self.deployment_mode)
            .field("signing_secret", &self.signing_secret.is_some())
            .field("serve_ui", &self.serve_ui)
            .field("ui_dir", &self.ui_dir)
            .field("plugin_dir", &self.plugin_dir)
            .field("allowed_hostnames", &self.allowed_hostnames)
            .field("deployment_exposure", &self.deployment_exposure)
            .field("auth_disable_sign_up", &self.auth_disable_sign_up)
            .field("instance_id", &self.instance_id)
            .field("secrets_master_key", &self.secrets_master_key.is_some())
            .field("secrets_strict_mode", &self.secrets_strict_mode)
            .field("cloud_managed", &self.cloud_managed)
            .field("github_token", &self.github_token.is_some())
            .field("github_web_base_url", &self.github_web_base_url)
            .field("github_web_base_url_set", &self.github_web_base_url_set)
            .field("general_hidden_fields", &self.general_hidden_fields)
            .field("general_feedback_default", &self.general_feedback_default)
            .finish()
    }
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
        // Instance config file merge (Phase 9 contract section 8.2):
        // env > file > default per consumed key. Discovery precedence:
        // PAPERCLIP_CONFIG > ancestor `.paperclip/config.json` >
        // `<PAPERCLIP_HOME>/instances/default/config.json`.
        let file = load_instance_config_file()?;
        Self::from_getter_and_file(|key| std::env::var(key).ok(), file.as_ref())
    }

    /// Resolve configuration through a getter instead of the process
    /// environment. This is the testable seam behind [`Config::from_env`]
    /// and keeps tests free of shared process-env mutation.
    pub fn from_getter<F>(get: F) -> ConfigResult<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::from_getter_and_file(get, None)
    }

    /// [`Config::from_getter`] with an optional parsed instance
    /// config file merged underneath the environment (env > file >
    /// default for `server.port`/`server.host`; unrecognized file
    /// keys are preserved unread, never acted on).
    pub fn from_getter_with_file<F>(get: F, file: Option<&serde_json::Value>) -> ConfigResult<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::from_getter_and_file(get, file)
    }

    fn from_getter_and_file<F>(get: F, file: Option<&serde_json::Value>) -> ConfigResult<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(file) = file {
            validate_file_config(file)?;
        }
        // `get_raw` preserves present-but-empty values: a few keys
        // (instance id) must error on those instead of treating them
        // as unset. `get` is the usual empty-means-unset view.
        let get_raw = get;
        let get = |key: &str| get_raw(key).filter(|v| !v.trim().is_empty());

        let port = match get("PORT") {
            Some(raw) => raw
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or(ConfigError::InvalidPort(raw))?,
            None => file
                .and_then(|f| f.get("server").and_then(|s| s.get("port")))
                .and_then(|p| p.as_u64())
                .and_then(|n| u16::try_from(n).ok())
                .filter(|p| *p > 0)
                .unwrap_or(3100),
        };

        let host = get("HOST")
            .or_else(|| get("PAPERCLIP_BIND"))
            .or_else(|| file.and_then(file_bind_host))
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
        // A present secret must clear the length floor in every mode:
        // a short secret signs run tokens even in local_trusted mode.
        if let Some(secret) = &signing_secret
            && secret.len() < MIN_AUTHENTICATED_SECRET_LEN
        {
            return Err(ConfigError::InvalidSigningSecret(
                "PAPERCLIP_SIGNING_SECRET must be at least 16 characters when set",
            ));
        }
        if deployment_mode == DeploymentMode::Authenticated && signing_secret.is_none() {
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
        // Default: sign-ups closed in authenticated mode (the auth
        // route still allows bootstrap when zero users exist), open
        // in local_trusted mode. Explicit values must parse strictly.
        let auth_disable_sign_up = parse_bool_env(
            get("PAPERCLIP_AUTH_DISABLE_SIGN_UP"),
            "PAPERCLIP_AUTH_DISABLE_SIGN_UP",
        )?
        .unwrap_or(deployment_mode == DeploymentMode::Authenticated);
        let instance_id = match get_raw("PAPERCLIP_INSTANCE_ID") {
            None => "default".to_owned(),
            Some(raw) => {
                let value = raw.trim();
                if value.is_empty()
                    || !value
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    return Err(ConfigError::InvalidInstanceId(raw));
                }
                value.to_owned()
            }
        };
        let instance = paperclip_home.join("instances").join(&instance_id);
        let storage_dir = storage_dir(get, file, instance.join("data").join("storage"));
        let backups = backup_settings(get, file, instance.join("data").join("backups"));
        let secrets_master_key = get("PAPERCLIP_SECRETS_MASTER_KEY");
        if let Some(value) = &secrets_master_key {
            let trimmed = value.trim();
            if trimmed == SECRETS_MASTER_KEY_PLACEHOLDER {
                return Err(ConfigError::InvalidSecretsMasterKey(
                    "the known placeholder value is not a secret; set a real PAPERCLIP_SECRETS_MASTER_KEY",
                ));
            }
            if !crate::services::secrets::master_key_valid(trimmed) {
                return Err(ConfigError::InvalidSecretsMasterKey(
                    "expected 32-byte base64, 64-char hex, or raw 32-char string",
                ));
            }
        }
        let secrets_strict_mode = parse_bool_env(
            get("PAPERCLIP_SECRETS_STRICT_MODE"),
            "PAPERCLIP_SECRETS_STRICT_MODE",
        )?
        .unwrap_or(deployment_mode == DeploymentMode::Authenticated);

        let serve_ui = match get("SERVE_UI") {
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                _ => return Err(ConfigError::InvalidServeUi(raw)),
            },
            None => true,
        };

        // Phase 40 E40-16: `get` already treats present-but-blank
        // as unset, so a blank base falls back to the default and a
        // blank token means anonymous.
        let github_api_base_url = get("PAPERCLIP_GITHUB_API_BASE_URL")
            .map(|raw| raw.trim().to_owned())
            .unwrap_or_else(|| "https://api.github.com".to_owned());
        let github_token = get("PAPERCLIP_GITHUB_TOKEN").map(|raw| raw.trim().to_owned());
        let import_zip_max_bytes = get("PAPERCLIP_IMPORT_ZIP_MAX_BYTES")
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|most| *most > 0)
            .and_then(|most| usize::try_from(most.min(IMPORT_ZIP_MOST_BYTES)).ok())
            .unwrap_or(IMPORT_ZIP_MAX_BYTES);
        let announcements_enabled = get("PAPERCLIP_ANNOUNCEMENTS_ENABLED")
            .is_none_or(|raw| !raw.trim().eq_ignore_ascii_case("false"));
        let announcements_feed_url = get("PAPERCLIP_ANNOUNCEMENTS_FEED_URL")
            .map(|raw| raw.trim().to_owned())
            .unwrap_or_else(|| crate::services::announcement_feed::USUAL_FEED.to_owned());
        // W3-01: `get` treats present-but-blank as unset, so the
        // returned Option is exactly the operator-set signal.
        let github_web_raw = get("PAPERCLIP_GITHUB_WEB_BASE_URL").map(|raw| raw.trim().to_owned());
        let github_web_base_url_set = github_web_raw.is_some();
        let github_web_base_url = github_web_raw.unwrap_or_else(|| "https://github.com".to_owned());

        // W2-14 operator inputs for instance general settings. The
        // hidden-settings list is comma-separated and trimmed; only
        // the recognized field keys below are
        // collected here, everything else is ignored. Setting
        // defaults must be a JSON object; unknown keys are ignored
        // and a bad known value fails boot closed.
        let general_hidden_fields: std::collections::BTreeSet<String> =
            get("PAPERCLIP_HIDDEN_SETTINGS")
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter_map(|entry| match entry {
                            "instance.general.censorUsernameInLogs" => {
                                Some("censorUsernameInLogs".to_owned())
                            }
                            "instance.general.backupRetention" => {
                                Some("backupRetention".to_owned())
                            }
                            "instance.general.feedbackDataSharingPreference" => {
                                Some("feedbackDataSharingPreference".to_owned())
                            }
                            // W3-36: plugin management visibility (TS
                            // `instance.plugins` hidden section).
                            "instance.plugins" => Some("instance.plugins".to_owned()),
                            // W4-23: who runs the instance chose the model.
                            FAST_RESPONSES_HIDDEN => Some(FAST_RESPONSES_HIDDEN.to_owned()),
                            COMPANY_IMPORT_HIDDEN => Some(COMPANY_IMPORT_HIDDEN.to_owned()),
                            ADAPTERS_HIDDEN => Some(ADAPTERS_HIDDEN.to_owned()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
        let general_feedback_default = match get("PAPERCLIP_SETTING_DEFAULTS") {
            None => None,
            Some(raw) => {
                let parsed: serde_json::Value = serde_json::from_str(&raw)
                    .map_err(|_| ConfigError::InvalidGeneralSettingDefaults)?;
                let Some(object) = parsed.as_object() else {
                    return Err(ConfigError::InvalidGeneralSettingDefaults);
                };
                match object.get("feedbackDataSharingPreference") {
                    None => None,
                    Some(serde_json::Value::String(value))
                        if matches!(value.as_str(), "allowed" | "not_allowed" | "prompt") =>
                    {
                        Some(value.clone())
                    }
                    Some(_) => return Err(ConfigError::InvalidGeneralSettingDefaults),
                }
            }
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
            plugin_dir: get("PAPERCLIP_PLUGIN_DIR").map(|v| PathBuf::from(v.trim())),
            allowed_hostnames,
            deployment_exposure,
            auth_disable_sign_up,
            instance_id,
            secrets_master_key,
            secrets_strict_mode,
            cloud_managed: get("PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN").is_some()
                || get("PAPERCLIP_MANAGED_CONFIG").is_some(),
            storage_dir,
            backups,
            attachment_max_bytes: get(ATTACHMENT_MAX).map_or(MOST_ATTACHMENT, |most| {
                let most = most.trim().parse().ok().filter(|most| *most > 0);
                most.unwrap_or_else(|| {
                    tracing::warn!("{ATTACHMENT_MAX} is no number of bytes, so it is 10 MB");
                    MOST_ATTACHMENT
                })
            }),
            attachment_types: crate::services::file_types::allowed_types(
                get("PAPERCLIP_ALLOWED_ATTACHMENT_TYPES").as_deref(),
            ),
            workspace_reaper_cooldown: get(REAPER_COOLDOWN).map_or(ONE_DAY, |days| {
                let days = days.trim();
                match days.parse::<f64>() {
                    // More than that means never.
                    Ok(days) if days >= 0.0 => ONE_DAY.mul_f64(days.min(MOST_DAYS)),
                    _ if days.is_empty() => ONE_DAY,
                    _ => {
                        tracing::warn!("{REAPER_COOLDOWN} is no number of days, so it is one day");
                        ONE_DAY
                    }
                }
            }),
            cloud_stack_id: get("PAPERCLIP_CLOUD_STACK_ID")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
            server_metrics_enabled: {
                let raw = get("PAPERCLIP_SERVER_METRICS").filter(|value| !value.trim().is_empty());
                match parse_bool_env(raw, "PAPERCLIP_SERVER_METRICS") {
                    Ok(value) => value.unwrap_or(false),
                    Err(ConfigError::InvalidBoolEnv(key, _)) => {
                        return Err(ConfigError::InvalidBoolEnv(key, "[REDACTED]".to_owned()));
                    }
                    Err(err) => return Err(err),
                }
            },
            github_api_base_url,
            github_token,
            announcements_enabled,
            import_zip_max_bytes,
            announcements_feed_url,
            github_web_base_url,
            github_web_base_url_set,
            general_hidden_fields,
            general_feedback_default,
            public_mcp_origin: [
                "PAPERCLIP_PUBLIC_URL",
                "PAPERCLIP_AUTH_PUBLIC_BASE_URL",
                "BETTER_AUTH_URL",
                "BETTER_AUTH_BASE_URL",
                "PAPERCLIP_MANAGED_RUNTIME_PUBLIC_URL",
            ]
            .iter()
            .find_map(|key| get(key))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
            public_mcp_authorization_origin: get("PAPERCLIP_MCP_AUTHORIZATION_ORIGIN")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
            cloud_api_origin: get("PAPERCLIP_CLOUD_API_ORIGIN")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
        })
    }

    /// Where nobody has to sign in, nobody is asked for this secret either: it
    /// is made once and kept with the others. The tokens of runs need it.
    pub fn keep_signing_secret(
        &mut self,
    ) -> Result<(), crate::services::decision_signing::SigningError> {
        if self.is_local_trusted() && self.signing_secret.is_none() {
            let file = self.paperclip_home.join("secrets").join("run-tokens.key");
            let kept = crate::services::decision_signing::kept_secret(&file)?;
            self.signing_secret = Some(kept);
        }
        Ok(())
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

/// Loud subset validation for a merged instance config file:
/// `database.mode` must be absent, `embedded-postgres`, `postgres`
/// (or legacy `pglite`, migrated before this runs) — anything else,
/// `sqlite` included, is refused with the pinned message. A present
/// `server.port` must be an integer in 1..=65535. Unknown keys pass
/// (preserved unread). RECORDED DIVERGENCE: a valid `database.mode`
/// is validated+preserved only; the runtime still uses
/// `DATABASE_URL`, never the file value.
fn validate_file_config(file: &serde_json::Value) -> ConfigResult<()> {
    if let Some(mode) = file
        .get("database")
        .and_then(|d| d.get("mode"))
        .and_then(|m| m.as_str())
        && !matches!(mode, "embedded-postgres" | "postgres" | "pglite")
    {
        return Err(ConfigError::UnsupportedDatabaseMode(mode.to_owned()));
    }
    if let Some(port) = file.get("server").and_then(|s| s.get("port"))
        && port.as_u64().is_none_or(|n| !(1..=65535).contains(&n))
    {
        return Err(ConfigError::InvalidPort(
            port.to_string().trim_matches('"').to_owned(),
        ));
    }
    Ok(())
}

/// Where uploaded files are kept. The environment comes before the file.
fn storage_dir(
    get: impl Fn(&str) -> Option<String>,
    file: Option<&serde_json::Value>,
    usual: PathBuf,
) -> Option<PathBuf> {
    let storage = file.map(|file| &file["storage"]);
    let said = |path: &str| {
        let said = storage.and_then(|storage| storage.pointer(path))?.as_str();
        said.map(str::to_owned)
    };
    let known = |name: &String| ["local_disk", "s3"].contains(&name.as_str());
    let provider = get("PAPERCLIP_STORAGE_PROVIDER").filter(known);
    if provider.or_else(|| said("/provider")).as_deref() == Some("s3") {
        tracing::warn!("this server cannot keep files in S3 yet, so none can be uploaded or read");
        return None;
    }
    let dir = get("PAPERCLIP_STORAGE_LOCAL_DIR").or_else(|| said("/localDisk/baseDir"));
    Some(dir.map_or(usual, |dir| from_home(dir.trim())))
}

/// A path that can begin with `~/`.
fn from_home(path: &str) -> PathBuf {
    let home = path.strip_prefix("~/").zip(dirs::home_dir());
    home.map_or_else(|| PathBuf::from(path), |(rest, home)| home.join(rest))
}

/// How the database is copied. The environment comes before the file.
fn backup_settings(
    get: impl Fn(&str) -> Option<String>,
    file: Option<&serde_json::Value>,
    usual: PathBuf,
) -> BackupSettings {
    const USUAL_MINUTES: u64 = 60;
    /// A year. Times can be reckoned with it.
    const MOST_MINUTES: u64 = 366 * 24 * 60;
    let said = file.and_then(|file| file.pointer("/database/backup"));
    let said = |name: &str| said.and_then(|said| said.get(name));
    let number = |key: &str| {
        let number = get(key).and_then(|text| text.trim().parse::<u64>().ok());
        number.filter(|number| *number > 0)
    };
    let enabled = match get("PAPERCLIP_DB_BACKUP_ENABLED") {
        Some(value) => value.trim() == "true",
        None => said("enabled").and_then(serde_json::Value::as_bool) != Some(false),
    };
    let in_file = said("intervalMinutes").and_then(serde_json::Value::as_u64);
    let minutes = number("PAPERCLIP_DB_BACKUP_INTERVAL_MINUTES")
        .or(in_file.filter(|minutes| *minutes > 0))
        .unwrap_or(USUAL_MINUTES)
        .min(MOST_MINUTES);
    let dir = get("PAPERCLIP_DB_BACKUP_DIR")
        .or_else(|| said("dir").and_then(|dir| dir.as_str().map(str::to_owned)))
        .filter(|dir| !dir.trim().is_empty());
    BackupSettings {
        enabled,
        every: std::time::Duration::from_secs(minutes.saturating_mul(60)),
        dir: dir.map_or(usual, |dir| from_home(dir.trim())),
        max_age_hours: number("PAPERCLIP_DB_BACKUP_MAX_AGE_HOURS")
            .unwrap_or_else(|| minutes.div_ceil(30).max(26)),
        alert_file: get("PAPERCLIP_DB_BACKUP_ALERT_FILE").map(|path| from_home(path.trim())),
    }
}

/// File-side host derivation: explicit `server.host` wins; otherwise
/// `server.bind` maps loopback->127.0.0.1, lan->0.0.0.0,
/// custom->`customBindHost`, tailnet->explicit host only (no address
/// invented).
fn file_bind_host(file: &serde_json::Value) -> Option<String> {
    let server = file.get("server")?;
    if let Some(host) = server
        .get("host")
        .and_then(|h| h.as_str())
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        return Some(host.to_owned());
    }
    match server.get("bind").and_then(|b| b.as_str()) {
        Some("loopback") => Some("127.0.0.1".to_owned()),
        Some("lan") => Some("0.0.0.0".to_owned()),
        Some("custom") => server
            .get("customBindHost")
            .and_then(|h| h.as_str())
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_owned),
        _ => None,
    }
}

/// Legacy `pglite` -> `embedded-postgres` remap for file values
/// (mirrors the CLI migration; server-local copy).
fn migrate_legacy_file_config(value: &mut serde_json::Value) {
    if let Some(db) = value.get_mut("database").and_then(|d| d.as_object_mut())
        && db.get("mode").and_then(|m| m.as_str()) == Some("pglite")
    {
        db.insert(
            "mode".to_owned(),
            serde_json::Value::String("embedded-postgres".to_owned()),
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
}

/// Ancestor `.paperclip/config.json` discovery from `start` upward.
fn find_ancestor_config_file(start: &std::path::Path) -> Option<PathBuf> {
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

/// Discover + parse the instance config file for `from_env`.
/// Precedence: `PAPERCLIP_CONFIG` > ancestor walk from cwd >
/// `<PAPERCLIP_HOME>/instances/default/config.json` > none.
fn load_instance_config_file() -> ConfigResult<Option<serde_json::Value>> {
    let path = if let Ok(value) = std::env::var("PAPERCLIP_CONFIG")
        && !value.trim().is_empty()
    {
        Some(PathBuf::from(value.trim()))
    } else if let Some(found) = std::env::current_dir()
        .ok()
        .and_then(|cwd| find_ancestor_config_file(&cwd))
    {
        Some(found)
    } else if let Ok(home) = std::env::var("PAPERCLIP_HOME")
        && !home.trim().is_empty()
    {
        Some(
            PathBuf::from(home.trim())
                .join("instances")
                .join("default")
                .join("config.json"),
        )
    } else {
        None
    };
    let Some(path) = path else {
        return Ok(None);
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(ConfigError::InvalidConfigFile {
                path: path.display().to_string(),
                reason: e.to_string(),
            });
        }
    };
    let mut value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| ConfigError::InvalidConfigFile {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
    migrate_legacy_file_config(&mut value);
    Ok(Some(value))
}

/// Strict boolean env parsing: `true`/`false`/`1`/`0`, case-insensitive
/// and trimmed. Any other present value is a [`ConfigError`], never a
/// silent default.
fn parse_bool_env(raw: Option<String>, key: &'static str) -> ConfigResult<Option<bool>> {
    match raw {
        None => Ok(None),
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(Some(true)),
            "false" | "0" => Ok(Some(false)),
            _ => Err(ConfigError::InvalidBoolEnv(key, value)),
        },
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config_from(vars: &[(&str, &str)]) -> ConfigResult<Config> {
        let map: HashMap<&str, &str> = vars.iter().copied().collect();
        Config::from_getter(|key| map.get(key).map(|v| (*v).to_owned()))
    }

    const AUTHENTICATED: (&str, &str) = ("PAPERCLIP_DEPLOYMENT_MODE", "authenticated");
    const LONG_SECRET: (&str, &str) = ("PAPERCLIP_SIGNING_SECRET", "test-master-key-0123456789");

    #[test]
    fn auth_disable_sign_up_defaults_by_mode() {
        let local = config_from(&[]).expect("local_trusted defaults");
        assert!(!local.auth_disable_sign_up);
        let authenticated = config_from(&[AUTHENTICATED, LONG_SECRET]).expect("authenticated");
        assert!(authenticated.auth_disable_sign_up);
    }

    #[test]
    fn the_database_is_copied_as_it_is_said() {
        let home = ("PAPERCLIP_HOME", "/home");
        let usual = config_from(&[home]).expect("config").backups;
        let expected = BackupSettings {
            enabled: true,
            every: std::time::Duration::from_secs(3600),
            dir: PathBuf::from("/home/instances/default/data/backups"),
            max_age_hours: 26,
            alert_file: None,
        };
        assert_eq!(usual, expected);
        let own = [
            home,
            ("PAPERCLIP_DB_BACKUP_ENABLED", "false"),
            ("PAPERCLIP_DB_BACKUP_INTERVAL_MINUTES", "1440"),
            ("PAPERCLIP_DB_BACKUP_DIR", "/copies"),
        ];
        let own = config_from(&own).expect("config").backups;
        assert!(!own.enabled);
        assert_eq!(own.every, std::time::Duration::from_secs(86_400));
        assert_eq!(own.dir, PathBuf::from("/copies"));
        assert_eq!(own.max_age_hours, 48);
        let file = serde_json::json!({ "database": { "backup": {
            "enabled": false, "intervalMinutes": 5, "dir": "/from-file",
        } } });
        let none = |_: &str| None;
        let from_file = backup_settings(none, Some(&file), PathBuf::from("/usual"));
        assert!(!from_file.enabled);
        assert_eq!(from_file.every, std::time::Duration::from_secs(300));
        assert_eq!(from_file.dir, PathBuf::from("/from-file"));
        let never = [
            home,
            (
                "PAPERCLIP_DB_BACKUP_INTERVAL_MINUTES",
                "18446744073709551615",
            ),
        ];
        let never = config_from(&never).expect("config").backups;
        assert_eq!(never.every, std::time::Duration::from_secs(366 * 86_400));
    }

    #[test]
    fn files_are_kept_where_it_is_said() {
        let home = ("PAPERCLIP_HOME", "/home");
        let config = config_from(&[home]).expect("config");
        let usual = PathBuf::from("/home/instances/default/data/storage");
        assert_eq!(config.storage_dir, Some(usual));
        assert_eq!(config.attachment_max_bytes, MOST_ATTACHMENT);
        let own = [
            home,
            ("PAPERCLIP_STORAGE_LOCAL_DIR", "/files"),
            ("PAPERCLIP_STORAGE_PROVIDER", "else"),
            (ATTACHMENT_MAX, "5"),
        ];
        let config = config_from(&own).expect("config");
        assert_eq!(config.storage_dir, Some(PathBuf::from("/files")));
        assert_eq!(config.attachment_max_bytes, 5);
        let config = config_from(&[("PAPERCLIP_STORAGE_PROVIDER", "s3"), (ATTACHMENT_MAX, "x")]);
        let config = config.expect("config");
        assert_eq!(config.storage_dir, None);
        assert_eq!(config.attachment_max_bytes, MOST_ATTACHMENT);
    }

    #[test]
    fn a_finished_worktree_stays_for_as_long_as_it_is_said() {
        for (said, days) in [
            ("0", 0.0),
            (" 0.5 ", 0.5),
            ("7", 7.0),
            ("100000", MOST_DAYS),
            ("inf", MOST_DAYS),
            ("-1", 1.0),
            ("NaN", 1.0),
            ("7d", 1.0),
            ("", 1.0),
        ] {
            let config = config_from(&[(REAPER_COOLDOWN, said)]).expect("config");
            let expected = ONE_DAY.mul_f64(days);
            assert_eq!(config.workspace_reaper_cooldown, expected, "{said}");
        }
        let config = config_from(&[]).expect("config");
        assert_eq!(config.workspace_reaper_cooldown, ONE_DAY);
    }

    #[test]
    fn bool_envs_parse_strict_spellings() {
        for (raw, expected) in [
            ("true", true),
            ("TRUE", true),
            (" True ", true),
            ("1", true),
            ("false", false),
            ("FALSE", false),
            ("0", false),
        ] {
            let config = config_from(&[
                AUTHENTICATED,
                LONG_SECRET,
                ("PAPERCLIP_AUTH_DISABLE_SIGN_UP", raw),
                ("PAPERCLIP_SECRETS_STRICT_MODE", raw),
            ])
            .unwrap_or_else(|e| panic!("{raw:?} parses: {e}"));
            assert_eq!(config.auth_disable_sign_up, expected, "{raw:?}");
            assert_eq!(config.secrets_strict_mode, expected, "{raw:?}");
        }
    }

    #[test]
    fn bool_envs_reject_unrecognized_values() {
        for key in [
            "PAPERCLIP_AUTH_DISABLE_SIGN_UP",
            "PAPERCLIP_SECRETS_STRICT_MODE",
        ] {
            for raw in ["yes", "no", "maybe", "on", "2"] {
                let result = config_from(&[AUTHENTICATED, LONG_SECRET, (key, raw)]);
                assert!(result.is_err(), "{key}={raw:?} must error");
            }
        }
        // SERVE_UI already errors on unrecognized values.
        assert!(config_from(&[("SERVE_UI", "maybe")]).is_err());
    }

    #[test]
    fn secrets_strict_mode_defaults_by_mode() {
        let local = config_from(&[]).expect("local_trusted defaults");
        assert!(!local.secrets_strict_mode);
        let authenticated = config_from(&[AUTHENTICATED, LONG_SECRET]).expect("authenticated");
        assert!(authenticated.secrets_strict_mode);
    }

    #[test]
    fn instance_id_unset_defaults_and_valid_values_pass() {
        assert_eq!(config_from(&[]).expect("unset").instance_id, "default");
        let config =
            config_from(&[("PAPERCLIP_INSTANCE_ID", " inst-1_A ")]).expect("trimmed valid id");
        assert_eq!(config.instance_id, "inst-1_A");
    }

    #[test]
    fn instance_id_invalid_values_error_instead_of_defaulting() {
        for raw in ["", "   ", "bad id!", "a/b", "a.b"] {
            let result = config_from(&[("PAPERCLIP_INSTANCE_ID", raw)]);
            assert!(result.is_err(), "{raw:?} must error, not fall back");
        }
    }

    #[test]
    fn a_secret_for_the_tokens_of_runs_is_made_once() {
        let home = std::env::temp_dir().join(format!("paperclip-p103-{}", uuid::Uuid::new_v4()));
        let at = home.to_string_lossy().into_owned();
        let started = |own: Option<&'static str>| {
            let at = at.clone();
            let mut config = Config::from_getter(move |key| match key {
                "PAPERCLIP_HOME" => Some(at.clone()),
                "PAPERCLIP_SIGNING_SECRET" => own.map(str::to_owned),
                _ => None,
            })
            .unwrap();
            config.keep_signing_secret().unwrap();
            config.signing_secret.unwrap()
        };
        let made = started(None);
        assert!(made.len() >= MIN_AUTHENTICATED_SECRET_LEN);
        assert_eq!(started(None), made);
        assert_eq!(
            started(Some("one-that-is-set-0123")),
            "one-that-is-set-0123"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn short_signing_secret_errors_in_any_mode() {
        // Present-but-short is refused even in local_trusted mode.
        assert!(config_from(&[("PAPERCLIP_SIGNING_SECRET", "short")]).is_err());
        // Absent is fine in local_trusted, refused in authenticated.
        assert!(config_from(&[]).is_ok());
        assert!(config_from(&[AUTHENTICATED]).is_err());
        assert!(config_from(&[AUTHENTICATED, LONG_SECRET]).is_ok());
        // Placeholder stays refused in every mode.
        assert!(config_from(&[("PAPERCLIP_SIGNING_SECRET", SIGNING_SECRET_PLACEHOLDER)]).is_err());
    }

    #[test]
    fn secrets_master_key_validated_without_echoing_value() {
        // Raw 32-char tier passes.
        let valid = config_from(&[(
            "PAPERCLIP_SECRETS_MASTER_KEY",
            "01234567890123456789012345678901",
        )])
        .expect("raw 32-char master key");
        assert_eq!(
            valid.secrets_master_key.as_deref(),
            Some("01234567890123456789012345678901")
        );
        // Unset stays unset (file-backed key).
        assert!(
            config_from(&[])
                .expect("unset")
                .secrets_master_key
                .is_none()
        );

        let invalid = config_from(&[(
            "PAPERCLIP_SECRETS_MASTER_KEY",
            "not-a-valid-master-key-value",
        )])
        .expect_err("invalid master key refused");
        assert!(
            !invalid.to_string().contains("not-a-valid-master-key-value"),
            "error must never echo the key value: {invalid}"
        );

        let placeholder = config_from(&[(
            "PAPERCLIP_SECRETS_MASTER_KEY",
            SECRETS_MASTER_KEY_PLACEHOLDER,
        )])
        .expect_err("placeholder master key refused");
        assert!(
            !placeholder
                .to_string()
                .contains(SECRETS_MASTER_KEY_PLACEHOLDER),
            "error must never echo the key value: {placeholder}"
        );
    }

    #[test]
    fn file_merge_env_wins_then_file_then_default() {
        let file = serde_json::json!({
            "server": {"port": 4100, "bind": "loopback", "host": "127.0.0.2"},
            "database": {"mode": "embedded-postgres"},
        });
        let from_file = Config::from_getter_with_file(|_| None, Some(&file)).expect("file config");
        assert_eq!(from_file.port, 4100);
        assert_eq!(from_file.host, "127.0.0.2");
        // database.mode is validated+preserved only: the runtime
        // still derives DATABASE_URL itself.
        assert!(from_file.database_url.starts_with("sqlite://"));

        let env_wins = Config::from_getter_with_file(
            |k| match k {
                "PORT" => Some("4200".to_owned()),
                _ => None,
            },
            Some(&file),
        )
        .expect("env wins");
        assert_eq!(env_wins.port, 4200);
    }

    #[test]
    fn file_merge_sqlite_mode_is_loud_and_pglite_migrates() {
        let sqlite = serde_json::json!({"database": {"mode": "sqlite"}});
        let err =
            Config::from_getter_with_file(|_| None, Some(&sqlite)).expect_err("sqlite refused");
        assert_eq!(
            err.to_string(),
            "unsupported database.mode \"sqlite\": use DATABASE_URL"
        );

        let mut pglite = serde_json::json!({
            "database": {"mode": "pglite", "pgliteDataDir": "/tmp/pg", "pglitePort": 54330},
            "server": {"port": 3101},
        });
        migrate_legacy_file_config(&mut pglite);
        assert_eq!(pglite["database"]["mode"], "embedded-postgres");
        let config = Config::from_getter_with_file(|_| None, Some(&pglite)).expect("migrated ok");
        assert_eq!(config.port, 3101);
    }

    #[test]
    fn debug_redacts_secret_fields() {
        let config = config_from(&[
            AUTHENTICATED,
            LONG_SECRET,
            (
                "PAPERCLIP_SECRETS_MASTER_KEY",
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            ),
            ("PAPERCLIP_GITHUB_TOKEN", "github-token-value-xyz"),
            (
                "PAPERCLIP_GITHUB_API_BASE_URL",
                "https://example.invalid/?key=fake-private-base-value",
            ),
        ])
        .expect("config with secrets");
        let rendered = format!("{config:?}");
        assert!(
            !rendered.contains("test-master-key-0123456789"),
            "signing secret leaked into Debug: {rendered}"
        );
        assert!(
            !rendered.contains("0123456789abcdef0123456789abcdef"),
            "master key leaked into Debug: {rendered}"
        );
        assert!(
            !rendered.contains("github-token-value-xyz"),
            "github token leaked into Debug: {rendered}"
        );
        assert!(!rendered.contains("fake-private-base-value"));
        assert!(
            rendered.contains("signing_secret: true"),
            "Debug must show secret presence: {rendered}"
        );
        assert!(
            rendered.contains("secrets_master_key: true"),
            "Debug must show secret presence: {rendered}"
        );
        assert!(
            rendered.contains("github_token: true"),
            "Debug must show secret presence: {rendered}"
        );
    }
}
